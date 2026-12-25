//! What a test gets from the helper, and that nothing of it is left afterwards.
use ironloom_storage::grant_changes::{GrantChangeReader, require_grant_hook};
use ironloom_test_support::{DATABASE_SETTING, GrantHook, TestDatabase, TestOpenFga};
use sqlx::{Connection, PgConnection};
use std::process::Command;

const CHILD: &str = "IRONLOOM_TEST_SUPPORT_CHILD";

async fn exists(server: &str, query: &'static str, name: &str) -> bool {
    let mut connection = PgConnection::connect(server).await.unwrap();
    let found: i64 = sqlx::query_scalar(query)
        .bind(name)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    found == 1
}
async fn database_exists(server: &str, name: &str) -> bool {
    exists(
        server,
        "SELECT count(*) FROM pg_database WHERE datname=$1",
        name,
    )
    .await
}
async fn role_exists(server: &str, name: &str) -> bool {
    exists(
        server,
        "SELECT count(*) FROM pg_roles WHERE rolname=$1",
        name,
    )
    .await
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn a_database_is_removed_with_its_open_connections_even_after_a_panic() {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let failed = tokio::spawn(async move {
        let database = TestDatabase::create().await;
        let open = PgConnection::connect(&database.url()).await.unwrap();
        let server = database.server_url().to_owned();
        assert!(database_exists(&server, database.name()).await);
        sender.send((server, database.name().to_owned())).unwrap();
        let _open = open;
        panic!("a failing test");
    })
    .await;
    assert!(failed.unwrap_err().is_panic());
    let (server, name) = receiver.await.unwrap();
    assert!(!database_exists(&server, &name).await);
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
async fn two_openfga_servers_are_separate_and_leave_nothing_behind() {
    let (first, second) = tokio::join!(
        TestOpenFga::start(GrantHook::Installed),
        TestOpenFga::start(GrantHook::Missing)
    );
    let client = reqwest::Client::new();
    let created = client
        .post(format!("{}/stores", first.url()))
        .json(&std::collections::BTreeMap::from([(
            "name",
            "only-in-the-first",
        )]))
        .send()
        .await
        .unwrap();
    assert!(created.status().is_success());
    for (openfga, stores) in [(&first, 1), (&second, 0)] {
        let mut connection = PgConnection::connect(&openfga.database().url())
            .await
            .unwrap();
        let found: i64 = sqlx::query_scalar("SELECT count(*) FROM store")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(found, stores, "the probe is gone and stores are not shared");
    }
    require_grant_hook(&first.database().url()).await.unwrap();
    GrantChangeReader::connect(first.reader_url())
        .await
        .unwrap()
        .close()
        .await;
    assert!(require_grant_hook(&second.database().url()).await.is_err());
    assert_ne!(first.reader_role(), second.reader_role());

    let server = first.database().server_url().to_owned();
    let left: Vec<_> = [&first, &second]
        .map(|openfga| {
            let database = openfga.database().name().to_owned();
            (openfga.url(), database, openfga.reader_role().to_owned())
        })
        .into();
    drop((first, second));
    for (url, database, role) in left {
        assert!(client.get(url).send().await.is_err(), "the server ended");
        assert!(!database_exists(&server, &database).await);
        assert!(!role_exists(&server, &role).await);
    }
}

#[test]
fn a_missing_service_fails_the_test() {
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(TestDatabase::create());
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_missing_service_fails_the_test", "--nocapture"])
        .env(CHILD, "1")
        .env_remove(DATABASE_SETTING)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(
        message.contains("IRONLOOM_TEST_DATABASE_URL is not set"),
        "{message}"
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn openfga_does_not_take_settings_from_the_shell() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "two_openfga_servers_are_separate_and_leave_nothing_behind",
        ])
        .env("OPENFGA_AUTHN_METHOD", "preshared")
        .env("OPENFGA_AUTHN_PRESHARED_KEYS", "from-the-shell")
        .output()
        .unwrap();
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
}
