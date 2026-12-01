//! Production composition with deterministic metadata; no physical device or SDK is invoked.
use super::*;
use ironloom_models::devices::native::{NativeDevices, Probe};
use ironloom_storage::postgres::changes::ChangeScope;

const BOUND: Duration = Duration::from_secs(5);
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; production composition with existing scripted device port"]
async fn composed_local_resources_discovers_then_uses_saved_policy_and_joins_read() {
    let (fixture, database) = fresh_fixture_with_catalog(120_000, 2, 120_000, 0, false).await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        HostId::new("host").unwrap(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let mut events = fixture
        .store
        .subscribe_current_changes(ChangeScope::ResourceObserver(HostId::new("host").unwrap()))
        .await
        .unwrap();
    let composition = FactoryBackend::new(
        fixture.store.clone(),
        database.auth.clone(),
        fixture.grants.clone(),
        BackendInfrastructure {
            node_id: fixture.node.clone(),
            projects_root: fixture.root.path().join("projects"),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
        },
    )
    .await
    .unwrap()
    .start_local_resources(
        fixture.root.path().join("models"),
        vec![],
        Some(devices.clone()),
    )
    .await
    .unwrap();
    let backend = composition.backend();
    match tokio::time::timeout(BOUND, reader.entered.acquire()).await {
        Ok(permit) => permit.unwrap().forget(),
        Err(_) => panic!(
            "first capture did not start; lifecycle result: {:?}",
            composition.finish().await.map(|_| ())
        ),
    }
    reader.release.add_permits(1);
    tokio::time::timeout(BOUND, async {
        loop {
            events.next().await.unwrap();
            if backend
                .discovered_resource_views(&devices)
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let discovered = catalog_state(&fixture.store).await.1;
    assert!(
        discovered["ledger"]["pools"].as_array().unwrap().is_empty(),
        "discovery invents no policy or capacity"
    );
    let pool = discovered["ledger"]["devices"][0]["pool_id"]
        .as_str()
        .unwrap();
    let settings = backend
        .configuration(fixture.session.clone(), None)
        .await
        .unwrap();
    assert_eq!(
        settings.discovered_devices.len(),
        1,
        "manual Refresh exposes durable canonical discovery"
    );
    assert_eq!(settings.discovered_devices[0].device_id.as_str(), pool);
    let changed_probe =
        NativeDevices::new(HostId::new("host").unwrap(), Probe::Metal, reader.clone());
    assert!(
        backend
            .discovered_resource_views(&changed_probe)
            .await
            .unwrap()
            .is_none(),
        "another immutable probe descriptor cannot consume original native addresses"
    );
    backend.configure(fixture.session.clone(), decode(json!({"command_id":"composed-pool-policy","project_id":null,"expected_revision":"2","changes":{"pool_policies":[{"pool_id":pool,"headroom_bytes":"0","concurrency":"2","observation_max_age_ms":"120000"}]}}))).await.unwrap();
    tokio::time::timeout(BOUND, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let prepared = catalog_state(&fixture.store).await.1;
    assert_eq!(
        prepared["ledger"]["pools"][0]["total_bytes"],
        Value::Null,
        "saved policy never fabricates fresh pressure"
    );
    assert_eq!(prepared["ledger"]["pools"][0]["concurrency"], "2");
    let finish = tokio::spawn(async move { composition.finish().await });
    tokio::task::yield_now().await;
    assert!(
        !finish.is_finished(),
        "shutdown retains the actual original pending metadata read"
    );
    reader.release.add_permits(1);
    let owners = tokio::time::timeout(BOUND, finish)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(owners);
    assert!(
        backend
            .discovered_resource_views(&devices)
            .await
            .unwrap()
            .is_some(),
        "mapped pressure publication and owner release retain identity provenance"
    );
    let retained = catalog_state(&fixture.store).await.1;
    assert_eq!(
        retained["ledger"]["pools"][0]["total_bytes"],
        SCRIPTED_REFRESH_TOTAL_BYTES.to_string()
    );
    backend.configure(fixture.session.clone(), decode(json!({"command_id":"composed-remove-policy","project_id":null,"expected_revision":"3","changes":{"pool_policies":[]}}))).await.unwrap();
    assert_eq!(
        catalog_state(&fixture.store).await.1,
        retained,
        "removing configured admission does not reset historical capacity or owners"
    );
    sqlx::query("UPDATE ironloom.nodes SET enrollment=jsonb_set(enrollment,'{host_id}',to_jsonb('different-host'::text)) WHERE node_id=$1").bind(fixture.node.as_str()).execute(&database.pool).await.unwrap();
    assert!(
        backend.discovered_resource_views(&devices).await.is_err(),
        "changed enrollment cannot read the old original discovery"
    );
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        2,
        "one discovery and one requested mapped capture, no default cadence"
    );
    drop(events);
    drop(backend);
    drop(devices);
    drop(reader);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; metadata composition preserves an original uncertain reservation"]
async fn saved_policy_composition_preserves_original_uncertain_residency_and_reservations() {
    let (fixture, database) = fresh_fixture(120_000).await;
    let binding = fixture.case("composition-original", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    fixture.backend.engine_uncertain(&admission).await.unwrap();
    let before = catalog_state(&fixture.store).await.1;
    assert!(
        !before["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(before["ledger"]["residents"][0]["state"], "uncertain");
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        HostId::new("host").unwrap(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let mut events = fixture
        .store
        .subscribe_current_changes(ChangeScope::ResourceObserver(HostId::new("host").unwrap()))
        .await
        .unwrap();
    let composition = FactoryBackend::new(
        fixture.store.clone(),
        database.auth.clone(),
        fixture.grants.clone(),
        BackendInfrastructure {
            node_id: fixture.node.clone(),
            projects_root: fixture.root.path().join("projects"),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
        },
    )
    .await
    .unwrap()
    .start_local_resources(
        fixture.root.path().join("models"),
        vec![],
        Some(devices.clone()),
    )
    .await
    .unwrap();
    let backend = composition.backend();
    tokio::time::timeout(BOUND, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    reader.release.add_permits(1);
    tokio::time::timeout(BOUND, async {
        loop {
            events.next().await.unwrap();
            if backend
                .discovered_resource_views(&devices)
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let settings = backend
        .configuration(fixture.session.clone(), None)
        .await
        .unwrap();
    backend.configure(fixture.session.clone(), decode(json!({"command_id":"composition-change-policy","project_id":null,"expected_revision":settings.revision,"changes":{"pool_policies":[{"pool_id":"gpu","headroom_bytes":"5","concurrency":"3","observation_max_age_ms":"120000"}]}}))).await.unwrap();
    tokio::time::timeout(BOUND, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let during = catalog_state(&fixture.store).await.1;
    for field in ["fence", "reservations", "residents"] {
        assert_eq!(
            during["ledger"][field], before["ledger"][field],
            "policy preserves original {field}"
        );
    }
    assert_eq!(during["loads"], before["loads"]);
    assert_eq!(during["ledger"]["pools"][0]["headroom_bytes"], "5");
    assert_eq!(during["ledger"]["pools"][0]["total_bytes"], Value::Null);
    let finish = tokio::spawn(async move { composition.finish().await });
    reader.release.add_permits(1);
    drop(
        tokio::time::timeout(BOUND, finish)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    );
    let after = catalog_state(&fixture.store).await.1;
    for field in ["fence", "reservations", "residents"] {
        assert_eq!(
            after["ledger"][field], before["ledger"][field],
            "capture/release cannot erase uncertain {field}"
        );
    }
    drop(events);
    drop(backend);
    drop(devices);
    drop(reader);
    database.cleanup(fixture).await;
}
