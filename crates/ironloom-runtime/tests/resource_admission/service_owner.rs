//! Original SDK service identity cannot be replaced by a caller or helper record.
use super::*;

const OWNER_LEASE_MS: u64 = 60_000;
const FOREIGN_BOOT: &str = "04862417-398d-4829-8aab-2c2d0fa2e612";

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn original_service_identity_guards_admission_and_historical_recovery() {
    let (fixture, database) = fresh_fixture(OWNER_LEASE_MS).await;
    let binding = fixture.case("original-sdk-service", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    fixture
        .backend
        .engine_load_owned(&binding, &admission)
        .await
        .unwrap();
    let original = fixture.state().await;
    let owner = original.1["loads"][0]["process_owner"].clone();
    assert_eq!(
        owner["platform"],
        if cfg!(target_os = "macos") {
            "mac_sdk"
        } else {
            "linux"
        }
    );
    fixture
        .backend
        .reconcile_engine_residencies()
        .await
        .unwrap();
    assert_eq!(
        fixture.state().await,
        original,
        "live original owner retains all protection"
    );
    let mut changed = original.1.clone();
    if cfg!(target_os = "macos") {
        let birth = owner["birth_absolute"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        changed["loads"][0]["process_owner"]["birth_absolute"] = json!((birth + 1).to_string());
    } else {
        let birth = owner["identity"]["start"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        changed["loads"][0]["process_owner"]["identity"]["start"] = json!((birth + 1).to_string());
    }
    save_resource_fixture(&fixture.store, &changed).await;
    let before = fixture.state().await;
    assert!(
        fixture
            .backend
            .engine_load_owned(&binding, &admission)
            .await
            .is_err()
    );
    fixture
        .backend
        .reconcile_engine_residencies()
        .await
        .unwrap();
    assert_eq!(
        fixture.state().await,
        before,
        "different birth never adopts or releases an original owner"
    );

    let mac_owner = json!({"platform":"mac_sdk", "boot_session":FOREIGN_BOOT,
        "pid":std::process::id().to_string(), "birth_absolute":"1"});
    let mut foreign = original.1.clone();
    foreign["loads"][0]["process_owner"] = mac_owner;
    save_resource_fixture(&fixture.store, &foreign).await;
    let before = fixture.state().await;
    fixture
        .backend
        .reconcile_engine_residencies()
        .await
        .unwrap();
    assert_eq!(
        fixture.state().await,
        before,
        "foreign boot/platform cannot establish absence"
    );
    assert!(
        fixture
            .backend
            .engine_load_owned(&binding, &admission)
            .await
            .is_err()
    );

    let mut helper = foreign.clone();
    helper["ledger"]["residents"][0]["helper_id"] = json!("invalid-mac-helper");
    helper["loads"][0]["helper"] = json!({
        "id":"invalid-mac-helper", "parent":{"boot":FOREIGN_BOOT,"pid":"1","start":"1"},
        "child":null, "executable":"/unexecuted/helper", "sha256":"a".repeat(64),
        "launch_hash":"b".repeat(64), "endpoint":"http://127.0.0.1:1234",
        "credential_file":"/unopened/credential", "phase":"intent"
    });
    save_resource_fixture(&fixture.store, &helper).await;
    assert!(
        fixture
            .backend
            .reconcile_engine_residencies()
            .await
            .is_err(),
        "Mac SDK owner must reject helper records"
    );
    for field in ["platform", "birth_absolute", "boot_session"] {
        let mut malformed = foreign.clone();
        malformed["loads"][0]["process_owner"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        save_resource_fixture(&fixture.store, &malformed).await;
        assert!(
            fixture
                .backend
                .reconcile_engine_residencies()
                .await
                .is_err(),
            "no legacy/default decoder: {field}"
        );
    }
    let mut malformed = foreign;
    malformed["loads"][0]["process_owner"]["domain"] = json!({});
    save_resource_fixture(&fixture.store, &malformed).await;
    assert!(
        fixture
            .backend
            .reconcile_engine_residencies()
            .await
            .is_err(),
        "no mixed platform shape"
    );
    save_resource_fixture(&fixture.store, &original.1).await;
    fixture
        .backend
        .engine_load_owned(&binding, &admission)
        .await
        .unwrap();
    database.cleanup(fixture).await;
}
