//! Actual ownership/ledger boundaries with inert drivers; no model or hardware execution.
use super::*;
use ironloom_models::providers::AdapterError;

const BOUND: Duration = Duration::from_secs(5);

async fn entered(signal: &tokio::sync::Semaphore) {
    tokio::time::timeout(BOUND, signal.acquire())
        .await
        .expect("original task must reach its held boundary")
        .unwrap()
        .forget();
}
fn stop_gate(driver: &ScriptDriver) -> Arc<ScriptStop> {
    let gate = Arc::new(ScriptStop {
        entered: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    });
    *driver.kernel.stop_gate.lock().unwrap() = Some(gate.clone());
    gate
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shutdown_joins_original_load_and_stop_after_both_callers_disappear() {
    const LEASE_MS: u64 = 900;
    let (fixture, database) = fresh_fixture(LEASE_MS).await;
    let binding = fixture.case("shutdown-original", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
    let gate = stop_gate(&driver);
    let original = owner.clone();
    let loading = tokio::spawn(async move { original.load().await });
    entered(&driver.entered).await;
    loading.abort();
    assert!(loading.await.unwrap_err().is_cancelled());
    let original = owner.clone();
    let shutdown = tokio::spawn(async move { original.shutdown().await });
    // Original residency renewal must keep protecting the held physical work.
    tokio::time::sleep(Duration::from_millis(LEASE_MS * 2)).await;
    assert!(!shutdown.is_finished());
    let held = fixture.state().await;
    let row = resident_row(&held.1, &admission.resident_id);
    assert_eq!(row["state"], "loading");
    assert!(
        row["owner"]["expires_at_ms"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > admission.owner.expires_at_ms.get()
    );
    assert!(
        !held.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    driver.release.add_permits(1);
    entered(&gate.entered).await;
    assert_eq!(
        resident_row(&fixture.state().await.1, &admission.resident_id)["state"],
        "unloading"
    );
    shutdown.abort();
    assert!(shutdown.await.unwrap_err().is_cancelled());
    let original = owner.clone();
    let joined = tokio::spawn(async move { original.shutdown().await });
    assert!(
        owner.load().await.is_err(),
        "closed owner cannot launch a second load"
    );
    assert!(driver.kernel.alive.load(Ordering::SeqCst));
    assert_eq!(
        gate.entered.available_permits(),
        0,
        "same stop, not a replacement"
    );
    gate.release.add_permits(1);
    tokio::time::timeout(BOUND, joined)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    assert_eq!(driver.entered.available_permits(), 0);
    assert_eq!(gate.entered.available_permits(), 0);
    let stopped = fixture.state().await;
    assert_eq!(
        resident_row(&stopped.1, &admission.resident_id)["state"],
        "stopped"
    );
    assert!(
        stopped.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    owner.shutdown().await.unwrap();
    assert_eq!(
        fixture.state().await,
        stopped,
        "shared shutdown is idempotent"
    );
    drop(owner);
    drop(driver);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shutdown_retains_unknown_stop_and_settles_proven_never_started_handle() {
    for never_started in [true, false] {
        let (fixture, database) = fresh_fixture(60_000).await;
        let binding = fixture.case("shutdown-disposition", "4096").await;
        let admission = fixture
            .backend
            .reserve_engine(&binding, &requirements())
            .await
            .unwrap();
        let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
        if !never_started {
            driver.release.add_permits(1);
            owner.load().await.unwrap();
            driver.kernel.fail_stop.store(true, Ordering::SeqCst);
        }
        let before = fixture.state().await;
        let outcome = owner.shutdown().await;
        let after = fixture.state().await;
        let row = resident_row(&after.1, &admission.resident_id);
        if never_started {
            outcome.unwrap();
            assert_eq!(row["state"], "stopped");
            assert!(
                after.1["ledger"]["reservations"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(driver.entered.available_permits(), 0);
        } else {
            assert_eq!(outcome, Err(AdapterError::Unavailable));
            assert_eq!(row["state"], "uncertain");
            assert_eq!(
                after.1["ledger"]["reservations"],
                before.1["ledger"]["reservations"]
            );
            assert!(driver.kernel.alive.load(Ordering::SeqCst));
            assert!(owner.shutdown().await.is_err());
            assert_eq!(
                fixture.state().await,
                after,
                "unknown stop is not retried/adopted"
            );
        }
        assert!(owner.load().await.is_err());
        drop(owner);
        drop(driver);
        database.cleanup(fixture).await;
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn owners_shutdown_joins_preparation_even_after_shutdown_caller_disappears() {
    use ironloom_runtime::local_engines::LocalEngineOwners;
    let (mut fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture.case("shutdown-preparation", "4096").await;
    let driver = scripted_driver(&binding);
    let gate = stop_gate(&driver);
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.release.add_permits(1);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        binding.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader,
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
            driver: driver.clone(),
            complete: true,
        })])
        .unwrap()
        .with_observer(observer),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    let original = owners.clone();
    let backend = fixture.backend.clone();
    let request = binding.clone();
    let preparing = tokio::spawn(async move {
        original
            .prepare_role(
                backend,
                request.claim,
                request.worker_id,
                request.role_id,
                "Synthetic local role preparation",
            )
            .await
    });
    entered(&driver.entered).await;
    let original = owners.clone();
    let (registered, started) = tokio::sync::oneshot::channel();
    let shutdown = tokio::spawn(async move {
        let mut pending = Box::pin(original.shutdown());
        assert!(futures_util::poll!(&mut pending).is_pending());
        registered.send(()).unwrap();
        pending.await
    });
    tokio::time::timeout(BOUND, started).await.unwrap().unwrap();
    assert!(
        !shutdown.is_finished(),
        "preparation owns the original load until settlement"
    );
    shutdown.abort();
    assert!(shutdown.await.unwrap_err().is_cancelled());
    driver.release.add_permits(1);
    let _ = tokio::time::timeout(BOUND, preparing)
        .await
        .unwrap()
        .unwrap();
    // No replacement shutdown request has been made: the original cleanup must reach stop.
    entered(&gate.entered).await;
    let original = owners.clone();
    let shutdown = tokio::spawn(async move { original.shutdown().await });
    assert!(
        owners
            .prepare_role(
                fixture.backend.clone(),
                binding.claim,
                binding.worker_id,
                binding.role_id,
                "Synthetic local role preparation"
            )
            .await
            .is_err()
    );
    assert_eq!(
        driver.entered.available_permits(),
        0,
        "no second physical load"
    );
    gate.release.add_permits(1);
    tokio::time::timeout(BOUND, shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    owners.shutdown().await.unwrap();
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shutdown_waits_for_original_output_drain_after_viewer_loss() {
    use ironloom_models::providers::Provider;
    use ironloom_workers::factory::StreamKind;
    let (fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture.case("shutdown-drain", "4096").await;
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    let (owner, driver) = owned_fixture_engine(&fixture, &binding, &admission);
    let gate = stop_gate(&driver);
    driver.release.add_permits(1);
    owner.load().await.unwrap();
    let provider = owner.provider(binding.clone()).await.unwrap();
    let viewer: Arc<dyn Provider> = Arc::new(LostViewer(provider));
    let backend = fixture.backend.clone();
    let response = tokio::spawn(async move {
        backend
            .start_role_response(
                binding.claim,
                binding.worker_id,
                binding.role_id,
                "Synthetic local role preparation".into(),
                BTreeMap::from([(id("scripted"), viewer)]),
            )
            .await
    });
    tokio::time::timeout(BOUND, async {
        while driver.kernel.requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let _ = tokio::time::timeout(BOUND, response)
        .await
        .unwrap()
        .unwrap();
    let original = owner.clone();
    let shutdown = tokio::spawn(async move { original.shutdown().await });
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished());
    assert_eq!(
        gate.entered.available_permits(),
        0,
        "cannot stop before original drain"
    );
    assert!(
        !resident_row(&fixture.state().await.1, &admission.resident_id)["active"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    driver.kernel.finish(Some(StreamKind::Completed)).await;
    entered(&gate.entered).await;
    assert!(driver.kernel.active.lock().unwrap().is_none());
    gate.release.add_permits(1);
    tokio::time::timeout(BOUND, shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(driver.kernel.requests.lock().unwrap().len(), 1);
    assert_eq!(
        resident_row(&fixture.state().await.1, &admission.resident_id)["state"],
        "stopped"
    );
    drop(owner);
    drop(driver);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn owners_shutdown_retains_an_eviction_stop_after_its_caller_disappears() {
    use ironloom_runtime::local_engines::LocalEngineOwners;
    let (mut fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture.case("shutdown-eviction", "4096").await;
    let driver = scripted_driver(&binding);
    let gate = stop_gate(&driver);
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.release.add_permits(1);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        binding.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader,
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
            driver: driver.clone(),
            complete: true,
        })])
        .unwrap()
        .with_observer(observer),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    driver.release.add_permits(1);
    owners
        .prepare_role(
            fixture.backend.clone(),
            binding.claim,
            binding.worker_id,
            binding.role_id,
            "Synthetic local role preparation",
        )
        .await
        .unwrap();
    let original = owners.clone();
    let backend = fixture.backend.clone();
    let evicting = tokio::spawn(async move {
        original
            .evict_idle(&backend, &[DeviceId::new("gpu").unwrap()])
            .await
    });
    entered(&gate.entered).await;
    evicting.abort();
    assert!(evicting.await.unwrap_err().is_cancelled());
    let original = owners.clone();
    let shutdown = tokio::spawn(async move { original.shutdown().await });
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished());
    assert!(driver.kernel.alive.load(Ordering::SeqCst));
    gate.release.add_permits(1);
    tokio::time::timeout(BOUND, shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    assert_eq!(
        gate.entered.available_permits(),
        0,
        "shutdown joined the original eviction"
    );
    assert!(
        fixture.state().await.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn shutdown_settles_exact_fresh_reservation_when_closing_wins_committing_admission() {
    use ironloom_runtime::local_engines::LocalEngineOwners;
    const ADMISSION_LOCK: i64 = 731_629;
    let (mut fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture.case("shutdown-fresh-admission", "4096").await;
    let driver = scripted_driver(&binding);
    let reader = Arc::new(ScriptedRefreshRead::default());
    reader.release.add_permits(1);
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        binding.load.selection.devices[0].host_id.clone(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader,
    ));
    let owners = Arc::new(
        LocalEngineOwners::new(vec![Arc::new(ScriptInstallation {
            driver: driver.clone(),
            complete: true,
        })])
        .unwrap()
        .with_observer(observer),
    );
    fixture.backend = Arc::new((*fixture.backend).clone().with_local_engines(&owners));
    // Hold only the actual fresh allocation's write; the preceding pressure refresh has no loads.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION public.engine_admission_barrier() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='resource_authority' AND jsonb_array_length(NEW.body->'loads')>0 THEN PERFORM pg_advisory_xact_lock({ADMISSION_LOCK}); END IF; RETURN NEW; END $$; CREATE TRIGGER engine_admission_barrier BEFORE UPDATE ON ironloom.records FOR EACH ROW EXECUTE FUNCTION public.engine_admission_barrier();"
    ))).execute(&database.pool).await.unwrap();
    let mut held = database.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMISSION_LOCK)
        .execute(&mut *held)
        .await
        .unwrap();
    let original = owners.clone();
    let backend = fixture.backend.clone();
    let preparing = tokio::spawn(async move {
        original
            .prepare_role(
                backend,
                binding.claim,
                binding.worker_id,
                binding.role_id,
                "Synthetic local role preparation",
            )
            .await
    });
    tokio::time::timeout(BOUND, async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND objid::bigint=$1 AND NOT granted)")
                .bind(ADMISSION_LOCK).fetch_one(&database.pool).await.unwrap();
            if blocked { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    let mut shutdown = Box::pin(owners.shutdown());
    assert!(
        futures_util::poll!(&mut shutdown).is_pending(),
        "close admissions before the original commit returns"
    );
    held.rollback().await.unwrap();
    assert!(
        tokio::time::timeout(BOUND, preparing)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    tokio::time::timeout(BOUND, shutdown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        driver.entered.available_permits(),
        0,
        "no original or replacement physical load"
    );
    assert!(!driver.kernel.alive.load(Ordering::SeqCst));
    let final_state = fixture.state().await;
    assert_eq!(
        final_state.1["ledger"]["residents"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        final_state.1["ledger"]["residents"][0]["state"], "stopped",
        "the exact committed fresh admission cannot disappear from shutdown's registry"
    );
    assert!(
        final_state.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    drop(owners);
    drop(driver);
    database.cleanup(fixture).await;
}
