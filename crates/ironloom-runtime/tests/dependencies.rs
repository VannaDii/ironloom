//! Real selected-binary lifecycle fixtures. Run only inside the isolated Linux native fixture.
use ironloom_config::infrastructure::DependencyConfiguration;
use ironloom_core::ActorId;
use ironloom_runtime::dependencies::{DependencyMode, DependencyServices};
use ironloom_storage::postgres::Store;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

fn config(root: &Path) -> DependencyConfiguration {
    DependencyConfiguration {
        database_url: None,
        openfga_url: None,
        openfga_token: None,
        openfga_database_url: None,
        managed_root: Some(root.join("database")),
        state_root: Some(root.join("private-state")),
        postgres_bin: Some(PathBuf::from(
            std::env::var("IRONLOOM_NATIVE_TEST_POSTGRES_BIN").unwrap(),
        )),
        openfga_bin: PathBuf::from(std::env::var("IRONLOOM_NATIVE_TEST_OPENFGA_BIN").unwrap()),
        config_key: Some([11; 32]),
    }
}
async fn initialize_application(url: &str) {
    let store = Store::connect(url).await.unwrap();
    store
        .initialize(
            &ActorId::new("native-fixture-installation").unwrap(),
            b"fixture-installer-token",
        )
        .await
        .unwrap();
    store.close().await;
}
async fn reachable(url: &str) -> bool {
    match Store::connect(url).await {
        Ok(store) => {
            store.close().await;
            true
        }
        Err(_) => false,
    }
}
async fn sql(config: &DependencyConfiguration, url: &str, statement: &str) -> String {
    let result = tokio::process::Command::new(config.postgres_bin.as_ref().unwrap().join("psql"))
        .arg("--dbname")
        .arg(url)
        .args([
            "--no-psqlrc",
            "--set=ON_ERROR_STOP=1",
            "--tuples-only",
            "--no-align",
            "--command",
            statement,
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "fixture SQL failed without changing selected storage"
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}
fn schema_url(url: &str, schema: &str) -> String {
    let mut url = url::Url::parse(url).unwrap();
    url.query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    url.into()
}
#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18 and pinned OpenFGA1.23 binaries; no Mac qualification"]
async fn owner_and_attachers_preserve_identity_and_stop_only_exclusively_owned_children() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    assert!(
        DependencyServices::open(&config, DependencyMode::Serve)
            .await
            .is_err()
    );
    assert!(
        !config.state_root.as_ref().unwrap().exists(),
        "Serve never creates missing private state"
    );
    let owner = DependencyServices::open(&config, DependencyMode::Initialize)
        .await
        .unwrap();
    let database = owner.database_url().to_owned();
    let endpoint = owner.openfga_url().unwrap().to_owned();
    initialize_application(&database).await;
    let attached = DependencyServices::open(&config, DependencyMode::Serve)
        .await
        .unwrap();
    assert_eq!(attached.database_url(), database);
    assert_eq!(attached.openfga_url(), Some(endpoint.as_str()));
    attached.shutdown().await.unwrap();
    assert!(
        reachable(&database).await,
        "attacher shutdown must not stop owner"
    );
    let store = Store::connect(&database).await.unwrap();
    assert!(
        store
            .initialize(
                &ActorId::new("replacement-is-forbidden").unwrap(),
                b"other-token"
            )
            .await
            .is_err()
    );
    assert_eq!(
        store.installation().await.unwrap().0.as_str(),
        "native-fixture-installation"
    );
    store.close().await;
    owner.shutdown().await.unwrap();
    assert!(
        !reachable(&database).await,
        "exclusive owner stops its own PostgreSQL child"
    );
    assert!(
        reqwest::get(format!("{endpoint}healthz")).await.is_err(),
        "exclusive owner stops its own FGA child"
    );
    let restarted = DependencyServices::open(&config, DependencyMode::Serve)
        .await
        .unwrap();
    assert_eq!(restarted.database_url(), database);
    assert_eq!(restarted.openfga_url(), Some(endpoint.as_str()));
    let store = Store::connect(&database).await.unwrap();
    assert_eq!(
        store.installation().await.unwrap().0.as_str(),
        "native-fixture-installation"
    );
    store.close().await;
    restarted.shutdown().await.unwrap();
}
#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18 and pinned OpenFGA1.23 binaries; no Mac qualification"]
async fn other_consumers_and_recovered_processes_survive_owner_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let config = config(root.path());
    let owner = DependencyServices::open(&config, DependencyMode::Initialize)
        .await
        .unwrap();
    let database = owner.database_url().to_owned();
    let endpoint = owner.openfga_url().unwrap().to_owned();
    initialize_application(&database).await;
    let attached = DependencyServices::open(&config, DependencyMode::Serve)
        .await
        .unwrap();
    owner.shutdown().await.unwrap();
    assert!(
        reachable(&database).await,
        "another lifetime handle retains services"
    );
    attached.shutdown().await.unwrap();
    let recovered = DependencyServices::open(&config, DependencyMode::Serve)
        .await
        .unwrap();
    assert_eq!(recovered.database_url(), database);
    recovered.shutdown().await.unwrap();
    assert!(
        reachable(&database).await,
        "a new owner cannot terminate recovered children"
    );
    assert!(
        reqwest::get(format!("{endpoint}healthz"))
            .await
            .unwrap()
            .status()
            .is_success()
    );
    // These deliberately retained fixture processes/data belong to the disposable Linux container;
    // its owning caller removes that container after the test, never shared deployment state.
    let _retained = root.keep();
}
#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18 and pinned OpenFGA1.23 binaries; no Mac qualification"]
async fn pinned_initializer_uses_only_fresh_selected_schema_and_preserves_application_namespace() {
    let root = tempfile::tempdir().unwrap();
    let pg_config = config(root.path());
    let owner = DependencyServices::open(&pg_config, DependencyMode::InitializeDatabase)
        .await
        .unwrap();
    let database = owner.database_url().to_owned();
    initialize_application(&database).await;
    sql(&pg_config,&database,"CREATE SCHEMA native_grants; CREATE TABLE public.fixture_sentinel(value text); INSERT INTO public.fixture_sentinel VALUES ('preserved')").await;
    let mut fga_config = config(&root.path().join("schema-service"));
    fga_config.database_url = Some(database.clone());
    fga_config.managed_root = None;
    fga_config.openfga_database_url = Some(schema_url(&database, "native_grants"));
    let fga = match DependencyServices::open(&fga_config, DependencyMode::Initialize).await {
        Ok(fga) => fga,
        Err(error) => {
            let _retained = root.keep();
            panic!("selected-schema fixture startup failed: {error}");
        }
    };
    assert_eq!(sql(&pg_config,&database,"SELECT to_regclass('native_grants.store') IS NOT NULL AND to_regclass('native_grants.goose_db_version') IS NOT NULL AND to_regclass('public.store') IS NULL AND to_regclass('ironloom.store') IS NULL").await,"t");
    assert_eq!(
        sql(
            &pg_config,
            &database,
            "SELECT value FROM public.fixture_sentinel"
        )
        .await,
        "preserved"
    );
    fga.shutdown().await.unwrap();
    for schema in ["native_grants", "ironloom", "public"] {
        let mut denied = config(&root.path().join(format!("denied-{schema}")));
        denied.database_url = Some(database.clone());
        denied.managed_root = None;
        denied.openfga_database_url = Some(schema_url(&database, schema));
        assert!(
            DependencyServices::open(&denied, DependencyMode::Initialize)
                .await
                .is_err(),
            "nonfresh/application namespace refused"
        );
    }
    let mut unsupported = config(&root.path().join("unsupported-selector"));
    unsupported.database_url = Some(database.clone());
    unsupported.managed_root = None;
    let mut selector = url::Url::parse(&database).unwrap();
    selector
        .query_pairs_mut()
        .append_pair("search_path", "native_grants");
    unsupported.openfga_database_url = Some(selector.into());
    assert!(
        DependencyServices::open(&unsupported, DependencyMode::Initialize)
            .await
            .is_err()
    );
    assert_eq!(
        sql(
            &pg_config,
            &database,
            "SELECT value FROM public.fixture_sentinel"
        )
        .await,
        "preserved"
    );
    assert_eq!(
        sql(
            &pg_config,
            &database,
            "SELECT to_regclass('ironloom.goose_db_version') IS NULL"
        )
        .await,
        "t"
    );
    owner.shutdown().await.unwrap();
}
#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18 and pinned OpenFGA1.23 binaries; no Mac qualification"]
async fn configured_external_failure_never_creates_or_selects_managed_storage() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config(root.path());
    config.database_url = Some("postgresql://fixture:fixture@127.0.0.1:1/absent".into());
    let result = DependencyServices::open(&config, DependencyMode::InitializeDatabase).await;
    assert!(result.is_err());
    assert!(!config.state_root.as_ref().unwrap().exists());
    assert!(!config.managed_root.as_ref().unwrap().exists());
}
