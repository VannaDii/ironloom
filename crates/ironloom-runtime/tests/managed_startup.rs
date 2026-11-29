//! Actual command composition against isolated pinned Linux dependencies, without inference.
#![cfg(unix)]
use base64::Engine;
use ironloom_config::infrastructure::*;
use ironloom_core::*;
use ironloom_runtime::dependencies::{DependencyMode, DependencyServices};
use ironloom_storage::postgres::Store;
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

const WAIT: Duration = Duration::from_secs(45);
fn native_environment(root: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            ironloom_config::IRONLOOM_STATE_ROOT_ENV.into(),
            root.join("private").to_str().unwrap().into(),
        ),
        (
            MANAGED_DATABASE_ROOT_ENV.into(),
            root.join("database").to_str().unwrap().into(),
        ),
        (
            ironloom_config::IRONLOOM_CONFIG_KEY_ENV.into(),
            base64::engine::general_purpose::STANDARD.encode([11; 32]),
        ),
        (
            "IRONLOOM_POSTGRES_BIN_DIR".into(),
            std::env::var("IRONLOOM_NATIVE_TEST_POSTGRES_BIN").unwrap(),
        ),
        (
            "IRONLOOM_OPENFGA_BIN".into(),
            std::env::var("IRONLOOM_NATIVE_TEST_OPENFGA_BIN").unwrap(),
        ),
        (
            ironloom_config::IRONLOOM_INSTALLER_TOKEN_ENV.into(),
            "scripted-initializer-token".into(),
        ),
    ])
}
fn command(operation: &str, values: &BTreeMap<String, String>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ironloom"));
    command
        .arg(operation)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(values)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}
async fn exit(operation: &str, values: &BTreeMap<String, String>) -> bool {
    tokio::time::timeout(WAIT, command(operation, values).status())
        .await
        .unwrap()
        .unwrap()
        .success()
}
#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18/OpenFGA1.23 binaries; no native Mac qualification"]
async fn actual_initialize_serve_and_shutdown_preserve_the_selected_installation() {
    let root = tempfile::tempdir().unwrap();
    let mut values = native_environment(root.path());
    assert!(exit("initialize", &values).await);
    assert!(
        !exit("initialize", &values).await,
        "existing installation must never be reset"
    );
    let config = dependency_configuration(&values).unwrap();
    let services = DependencyServices::open(&config, DependencyMode::Serve)
        .await
        .unwrap();
    let store = Store::connect(services.database_url()).await.unwrap();
    let installation = store.installation().await.unwrap().0;
    store.close().await;
    services.shutdown().await.unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    values.insert(
        ironloom_config::DOWNLOAD_MAX_FILE_BYTES_ENV.into(),
        "1024".into(),
    );
    values.insert(
        ironloom_config::DOWNLOAD_MAX_TRANSFER_BYTES_ENV.into(),
        "2048".into(),
    );
    values.insert("IRONLOOM_BIND_ADDR".into(), address.to_string());
    values.insert(
        ironloom_config::IRONLOOM_PUBLIC_URL_ENV.into(),
        format!("http://{address}/factory"),
    );
    values.insert(NODE_ID_ENV.into(), "startup-fixture-node".into());
    values.insert(
        PROJECTS_ROOT_ENV.into(),
        root.path().join("projects").to_str().unwrap().into(),
    );
    values.insert(
        MODELS_ROOT_ENV.into(),
        root.path().join("models").to_str().unwrap().into(),
    );
    let mut child = command("serve", &values).spawn().unwrap();
    let client = reqwest::Client::new();
    tokio::time::timeout(WAIT, async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "service exited before readiness"
            );
            if client
                .get(format!("http://{address}/healthz"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client
            .get(format!("http://{address}/factory/api/v1/auth/session"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id().unwrap().try_into().unwrap()),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
    assert!(
        tokio::time::timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let services = DependencyServices::open(&config, DependencyMode::Serve)
        .await
        .unwrap();
    let store = Store::connect(services.database_url()).await.unwrap();
    assert_eq!(store.installation().await.unwrap().0, installation);
    store.close().await;
    services.shutdown().await.unwrap();
}
#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18/OpenFGA1.23 binaries; no native Mac qualification"]
async fn actual_startup_failure_never_initializes_missing_state_or_falls_back_from_external() {
    let root = tempfile::tempdir().unwrap();
    let mut values = native_environment(root.path());
    values.insert(NODE_ID_ENV.into(), "startup-fixture-node".into());
    values.insert(
        PROJECTS_ROOT_ENV.into(),
        root.path().join("projects").to_str().unwrap().into(),
    );
    values.insert(
        MODELS_ROOT_ENV.into(),
        root.path().join("models").to_str().unwrap().into(),
    );
    assert!(!exit("serve", &values).await);
    assert!(!root.path().join("private").exists());
    assert!(!root.path().join("database").exists());
    values.insert(
        DATABASE_URL_ENV.into(),
        "postgres://fixture:fixture@127.0.0.1:1/application".into(),
    );
    assert!(!exit("initialize", &values).await);
    assert!(!root.path().join("private").exists());
    assert!(!root.path().join("database").exists());
    values.remove(DATABASE_URL_ENV);
    values.insert(
        MODELS_ROOT_ENV.into(),
        root.path().join("private/models").to_str().unwrap().into(),
    );
    assert!(!exit("serve", &values).await);
    assert!(!root.path().join("private").exists());
}

#[tokio::test]
#[ignore = "requires isolated Linux PostgreSQL18 binary; no native Mac qualification"]
async fn actual_external_database_initializer_needs_no_native_or_authorization_settings() {
    let root = tempfile::tempdir().unwrap();
    let native = native_environment(root.path());
    let config = database_initialization_configuration(&native).unwrap();
    let owner = DependencyServices::open(&config, DependencyMode::InitializeDatabase)
        .await
        .unwrap();
    assert!(owner.openfga_url().is_none());
    let values = BTreeMap::from([
        (DATABASE_URL_ENV.into(), owner.database_url().to_owned()),
        (
            ironloom_config::IRONLOOM_INSTALLER_TOKEN_ENV.into(),
            "external-initializer-token".into(),
        ),
    ]);
    assert!(exit("initialize", &values).await);
    let store = Store::connect(owner.database_url()).await.unwrap();
    let installation = store.installation().await.unwrap().0;
    assert!(!exit("initialize", &values).await);
    assert_eq!(store.installation().await.unwrap().0, installation);
    store.close().await;
    owner.shutdown().await.unwrap();
}
