//! Production composition with deterministic metadata; no physical device or SDK is invoked.
use super::*;
use ironloom_models::devices::native::{NativeDevices, Probe};
use ironloom_storage::postgres::changes::ChangeScope;

const BOUND: Duration = Duration::from_secs(5);
struct EnrolledDevices(Arc<NativeDevices>);
impl ironloom_runtime::backend::LocalDeviceFactory for EnrolledDevices {
    fn bind(
        &self,
        enrollment: ironloom_storage::factory::NodeEnrollment,
    ) -> BoxFuture<'_, Result<Arc<NativeDevices>, ServiceError>> {
        Box::pin(async move {
            assert_eq!(enrollment.host_id, self.0.descriptor().host);
            Ok(self.0.clone())
        })
    }
}

#[derive(Default)]
struct MetalMetadata {
    unified: bool,
    calls: std::sync::atomic::AtomicUsize,
}
impl ironloom_models::devices::native::ProbeRunner for MetalMetadata {
    fn configuration_binding(&self, probe: Probe) -> ActorId {
        assert_eq!(probe, Probe::Metal);
        id("scripted-packaged-metal-metadata")
    }
    fn read(
        &self,
        probe: Probe,
    ) -> BoxFuture<'_, Result<Vec<u8>, ironloom_models::providers::AdapterError>> {
        Box::pin(async move {
            assert_eq!(probe, Probe::Metal);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut devices = vec![
                json!({"registry_id":"17","ordinal":"0","system_default":true,"has_unified_memory":self.unified}),
            ];
            if self.unified {
                devices.push(json!({"registry_id":"18","ordinal":"1","system_default":false,"has_unified_memory":true}));
            }
            Ok(serde_json::to_vec(&json!({"devices":devices,"host_memory":self.unified.then(|| json!({"total_bytes":"1000","free_bytes":"400"}))})).unwrap())
        })
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted Metal metadata only, no native helper execution"]
async fn composed_metal_metadata_never_turns_identity_into_capacity() {
    metal_supply_case(false).await;
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted unified host metadata only"]
async fn composed_unified_aliases_share_one_fresh_host_budget() {
    metal_supply_case(true).await;
}
async fn metal_supply_case(unified: bool) {
    let (fixture, database) = fresh_fixture_with_catalog(120_000, 2, 120_000, 0, false).await;
    let reader = Arc::new(MetalMetadata {
        unified,
        ..Default::default()
    });
    let devices = Arc::new(NativeDevices::new(
        HostId::new("host").unwrap(),
        Probe::Metal,
        reader.clone(),
    ));
    assert!(
        matches!(
            (*fixture.backend)
                .clone()
                .start_local_resources_deferred(
                    fixture.root.path().join("models"),
                    vec![],
                    Arc::new(EnrolledDevices(devices.clone())),
                )
                .await,
            Err(ServiceError::Conflict)
        ),
        "explicit fixture resources cannot become a deferred fallback"
    );
    assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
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
    .start_local_resources_deferred(
        fixture.root.path().join("models"),
        vec![],
        Arc::new(EnrolledDevices(devices.clone())),
    )
    .await
    .unwrap();
    let backend = composition.backend();
    let discovered = tokio::time::timeout(BOUND, async {
        loop {
            events.next().await.unwrap();
            if let Some(views) = backend.discovered_resource_views(&devices).await.unwrap() {
                break views;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(discovered.len(), if unified { 3 } else { 1 });
    assert_eq!(
        discovered[0].resources.total_bytes.map(Counter::get),
        unified.then_some(1000)
    );
    assert_eq!(
        discovered[0].resources.used_bytes.map(Counter::get),
        unified.then_some(600)
    );
    assert!(discovered[0].resources.external_used_bytes.is_none());
    let settings = backend
        .configuration(fixture.session.clone(), None)
        .await
        .unwrap();
    assert_eq!(settings.discovered_devices.len(), discovered.len());
    assert!(
        settings
            .discovered_devices
            .iter()
            .all(|device| device.reconciled)
    );
    let pool = settings
        .discovered_devices
        .iter()
        .find(|device| device.parent_id.is_none())
        .unwrap()
        .device_id
        .clone();
    if unified {
        assert_eq!(
            pool,
            ironloom_models::devices::native::host_memory_device_id(&HostId::new("host").unwrap())
                .unwrap()
        );
        for leaf in settings
            .discovered_devices
            .iter()
            .filter(|device| device.parent_id.is_some())
        {
            assert_eq!(leaf.parent_id.as_ref(), Some(&pool));
        }
        let initial = catalog_state(&fixture.store).await.1;
        assert!(
            initial["ledger"]["pools"].as_array().unwrap().is_empty(),
            "discovery alone cannot authorize pressure"
        );
    }
    let mut pressure = fixture
        .store
        .subscribe_current_changes(ChangeScope::ResourcePool(pool.clone()))
        .await
        .unwrap();
    backend.configure(fixture.session.clone(),decode(json!({
        "command_id":"metal-explicit-policy","project_id":null,"expected_revision":"2",
        "changes":{"pool_policies":[{"pool_id":pool,"headroom_bytes":"0","concurrency":if unified { "2" } else { "1" },"observation_max_age_ms":"120000"}]}
    }))).await.unwrap();
    let mapped = tokio::time::timeout(BOUND, async {
        loop {
            pressure.next().await.unwrap();
            let state = catalog_state(&fixture.store).await.1;
            if state["ledger"]["pools"][0]["observed_at_ms"] != "0" {
                break state;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(mapped["ledger"]["pools"].as_array().unwrap().len(), 1);
    assert_eq!(
        mapped["ledger"]["pools"][0]["total_bytes"],
        if unified { json!("1000") } else { Value::Null }
    );
    assert_eq!(
        mapped["ledger"]["pools"][0]["used_bytes"],
        if unified { json!("600") } else { Value::Null }
    );
    assert_eq!(
        mapped["ledger"]["pools"][0]["external_used_bytes"],
        Value::Null
    );
    if unified {
        use ironloom_policy::resources::{AdmissionFailure, PoolDemand, ledger::ResourceLedger};
        let ledger: ResourceLedger = decode(mapped["ledger"].clone());
        let now = ledger.pools[0].observed_at_ms;
        let mut demand = PoolDemand {
            device_id: pool.clone(),
            bytes: 400,
            concurrency: 1,
        };
        assert_eq!(ledger.check_capacity(&[demand.clone()], now), Ok(()));
        demand.bytes = 401;
        assert_eq!(
            ledger.check_capacity(&[demand.clone()], now),
            Err(AdmissionFailure::Memory)
        );
        let leaves = ledger
            .devices
            .iter()
            .filter(|mapping| mapping.evidence.parent_id.is_some())
            .collect::<Vec<_>>();
        assert_eq!(leaves.len(), 2);
        assert!(leaves.iter().all(|mapping| mapping.pool_id == pool));
        use ironloom_policy::resources::ledger::{LoadIntent, PoolAllocation};
        let first = LoadIntent {
            resident_id: ResidentModelId::new("shared-metal-first").unwrap(),
            key: id("first-metal-key"),
            node_id: fixture.node.clone(),
            instance: id("scripted-original"),
            expires_at_ms: Counter::new(now.get() + 120_000),
            requested: vec![PoolAllocation {
                reservation_id: ReservationId::new("shared-metal-reservation").unwrap(),
                demand: PoolDemand {
                    device_id: pool.clone(),
                    bytes: 300,
                    concurrency: 1,
                },
                partition_id: Some(leaves[0].evidence.view_id.clone()),
            }],
        };
        let reserved = ledger.reserve(&first, now).unwrap();
        assert_eq!(reserved.reservations[0].device_id, pool);
        assert_eq!(
            reserved.reservations[0].partition_id.as_ref(),
            Some(&leaves[0].evidence.view_id)
        );
        let mut other_leaf = first.clone();
        other_leaf.resident_id = ResidentModelId::new("shared-metal-second").unwrap();
        other_leaf.key = id("second-metal-key");
        other_leaf.requested[0].reservation_id =
            ReservationId::new("second-metal-reservation").unwrap();
        other_leaf.requested[0].partition_id = Some(leaves[1].evidence.view_id.clone());
        assert!(
            reserved.reserve(&other_leaf, now).is_err(),
            "a different execution leaf cannot allocate an independent host budget"
        );
        assert_eq!(reserved.reservations.len(), 1);
        assert_eq!(
            reserved.check_capacity(
                &[PoolDemand {
                    device_id: pool.clone(),
                    bytes: 101,
                    concurrency: 1
                }],
                now
            ),
            Err(AdmissionFailure::Memory),
            "retained reservation is added to global observed use"
        );
        // Aliases share a single budget; repeated pool demand is not independent capacity.
        assert_eq!(
            ledger.check_capacity(&[demand.clone(), demand], now),
            Err(AdmissionFailure::Invalid)
        );
    }
    assert!(mapped["ledger"]["residents"].as_array().unwrap().is_empty());
    assert!(
        mapped["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    composition.finish().await.unwrap();
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        2,
        "only actual discovery and the policy-bound capture"
    );
    assert!(
        backend
            .discovered_resource_views(&devices)
            .await
            .unwrap()
            .is_some()
    );
    drop(pressure);
    drop(events);
    drop(backend);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; production lifecycle joins only inert original engine work"]
async fn composed_finish_retains_original_engine_load_and_stop_after_caller_loss() {
    for caller_loss in [false, true] {
        let (fixture, database) = fresh_fixture(120_000).await;
        let binding = fixture.case("composed-engine-cleanup", "4096").await;
        let driver = scripted_driver(&binding);
        let gate = Arc::new(ScriptStop {
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        *driver.kernel.stop_gate.lock().unwrap() = Some(gate.clone());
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
        let composition = (*fixture.backend)
            .clone()
            .start_local_resources(
                fixture.root.path().join("models"),
                vec![Arc::new(ScriptInstallation {
                    driver: driver.clone(),
                    complete: true,
                })],
                Some(devices.clone()),
            )
            .await
            .unwrap();
        let backend = composition.backend();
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
        let mut pressure = fixture
            .store
            .subscribe_current_changes(ChangeScope::ResourcePool(DeviceId::new("gpu").unwrap()))
            .await
            .unwrap();
        backend.configure(fixture.session.clone(), decode(json!({
            "command_id":"composed-engine-policy","project_id":null,"expected_revision":"2",
            "changes":{"pool_policies":[{"pool_id":"gpu","headroom_bytes":"0","concurrency":"2","observation_max_age_ms":"120000"}]}
        }))).await.unwrap();
        reader.release.add_permits(1);
        tokio::time::timeout(BOUND, async {
            loop {
                pressure.next().await.unwrap();
                if catalog_state(&fixture.store).await.1["ledger"]["pools"][0]["total_bytes"]
                    .as_str()
                    .and_then(|value| value.parse::<u64>().ok())
                    == Some(SCRIPTED_REFRESH_TOTAL_BYTES)
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let work = backend
            .clone()
            .start_configured_assignment(binding.claim.clone());
        match tokio::time::timeout(BOUND, driver.entered.acquire()).await {
            Ok(permit) => permit.unwrap().forget(),
            Err(_) => {
                assert!(
                    !work.is_finished(),
                    "configured scheduler returned before load: {:?}",
                    work.await.map(|result| result.map(|_| ()))
                );
                panic!("configured scheduler did not reach original load");
            }
        }
        let (begun, started) = tokio::sync::oneshot::channel();
        let finish = tokio::spawn(async move {
            let mut original = Box::pin(composition.finish());
            assert!(futures_util::poll!(&mut original).is_pending());
            begun.send(()).unwrap();
            original.await
        });
        tokio::time::timeout(BOUND, started).await.unwrap().unwrap();
        assert!(
            !finish.is_finished(),
            "finish must retain the original pending load"
        );
        if caller_loss {
            finish.abort();
        }
        driver.release.add_permits(1);
        tokio::time::timeout(BOUND, gate.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        assert!(driver.kernel.alive.load(Ordering::SeqCst));
        assert_eq!(driver.entered.available_permits(), 0, "no replacement load");
        let held = catalog_state(&fixture.store).await.1;
        assert_eq!(held["ledger"]["residents"][0]["state"], "unloading");
        assert!(
            !held["ledger"]["reservations"]
                .as_array()
                .unwrap()
                .is_empty(),
            "storage stays open and original allocation protected during stop"
        );
        let mut released = fixture
            .store
            .subscribe_current_changes(ChangeScope::Node(fixture.node.clone()))
            .await
            .unwrap();
        gate.release.add_permits(1);
        if caller_loss {
            assert!(finish.await.unwrap_err().is_cancelled());
            tokio::time::timeout(BOUND, async {
                loop {
                    released.next().await.unwrap();
                    if catalog_state(&fixture.store).await.1["ledger"]["residents"][0]["state"]
                        == "stopped"
                    {
                        break;
                    }
                }
            })
            .await
            .unwrap();
        } else {
            tokio::time::timeout(BOUND, finish)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        let _ = tokio::time::timeout(BOUND, work).await.unwrap().unwrap();
        assert!(!driver.kernel.alive.load(Ordering::SeqCst));
        assert_eq!(gate.entered.available_permits(), 0, "no replacement stop");
        assert!(
            catalog_state(&fixture.store).await.1["ledger"]["reservations"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        drop(released);
        drop(pressure);
        drop(events);
        drop(backend);
        database.cleanup(fixture).await;
    }
}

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
            composition.finish().await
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
    tokio::time::timeout(BOUND, finish)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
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
    tokio::time::timeout(BOUND, finish)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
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

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual blocked initial policy transaction and owned stop"]
async fn initial_policy_wait_shutdown_settles_without_starting_another_observer() {
    const HEAD_WAIT: Duration = Duration::from_millis(100);
    let (fixture, database) = fresh_fixture_with_catalog(120_000, 2, 120_000, 0, false).await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let devices = Arc::new(NativeDevices::new(
        HostId::new("host").unwrap(),
        Probe::Nvidia,
        reader.clone(),
    ));
    let original = fixture
        .backend
        .start_resource_observer(&devices, &id("original-discovery"))
        .await
        .unwrap();
    reader.release.add_permits(1);
    fixture
        .backend
        .discover_owned_resource_catalog(&original, &devices)
        .await
        .unwrap();
    original.finish(&fixture.backend).await.unwrap();
    let prior = fixture
        .store
        .resource_observer_snapshot(&HostId::new("host").unwrap())
        .await
        .unwrap()
        .owner
        .unwrap();
    assert!(prior.1);
    let discovered = catalog_state(&fixture.store).await.1;
    let pool = discovered["ledger"]["devices"][0]["pool_id"]
        .as_str()
        .unwrap();
    fixture.backend.configure(fixture.session.clone(), decode(json!({"command_id":"initial-blocked-policy","project_id":null,"expected_revision":"2","changes":{"pool_policies":[{"pool_id":pool,"headroom_bytes":"0","concurrency":"2","observation_max_age_ms":"120000"}]}}))).await.unwrap();
    let mut held = database.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *held)
        .await
        .unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(
            serde_json::to_string(&ChangeScope::ResourcePool(DeviceId::new(pool).unwrap()))
                .unwrap(),
        )
        .fetch_one(&mut *held)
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
    sqlx::query("SELECT pg_sleep($1)")
        .bind(HEAD_WAIT.as_secs_f64())
        .execute(&mut *held)
        .await
        .unwrap();
    let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')")
        .bind(blocker).fetch_one(&mut *held).await.unwrap();
    assert!(
        blocked,
        "the initial policy write must be waiting at its actual owning scope head"
    );
    let finish = composition.finish();
    tokio::pin!(finish);
    assert!(
        futures_util::poll!(&mut finish).is_pending(),
        "stop retains the already-admitted metadata transaction until it settles"
    );
    held.commit().await.unwrap();
    tokio::time::timeout(BOUND, finish).await.unwrap().unwrap();
    let after = fixture
        .store
        .resource_observer_snapshot(&HostId::new("host").unwrap())
        .await
        .unwrap()
        .owner
        .unwrap();
    assert_eq!(
        after, prior,
        "shutdown during initial preparation cannot admit another observer fence"
    );
    assert_eq!(
        reader.calls.load(Ordering::SeqCst),
        1,
        "only the original seeded discovery ran"
    );
    assert_eq!(
        catalog_state(&fixture.store).await.1["ledger"]["pools"][0]["concurrency"],
        "2",
        "the original policy transaction settled instead of being dropped"
    );
    drop(devices);
    drop(reader);
    database.cleanup(fixture).await;
}
