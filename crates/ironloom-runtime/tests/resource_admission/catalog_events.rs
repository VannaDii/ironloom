//! Real catalog transactions and durable scoped notifications; no device or model executes.
use super::*;
use ironloom_storage::postgres::changes::{CHANGE_PAGE_LIMIT, ChangeCursor, ChangeScope};

const PHASE_BOUND: Duration = Duration::from_secs(2);
const HEAD_WAIT: Duration = Duration::from_millis(100);
const LEASE: Duration = Duration::from_secs(3);
const EXPIRY_MARGIN_MS: u64 = 25;

pub(super) async fn cursor(store: &Store, scope: ChangeScope) -> ChangeCursor {
    store
        .get_with_change_cursor("resource_authority", &id("installation"), &scope)
        .await
        .unwrap()
        .1
}
pub(super) async fn assert_next(store: &Store, previous: &ChangeCursor) -> ChangeCursor {
    let events = store.changes(previous, CHANGE_PAGE_LIMIT).await.unwrap();
    assert_eq!(
        events.len(),
        1,
        "one actual catalog mutation publishes one event per affected scope"
    );
    assert_eq!(events[0].cursor.sequence, previous.sequence + 1);
    events[0].cursor.clone()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; resource callbacks are deterministic metadata only"]
async fn catalog_events_commit_with_reservation_physical_result_release_and_exact_replay() {
    let (fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture.case("catalog-events", "4096").await;
    let pool = ChangeScope::ResourcePool(DeviceId::new("gpu").unwrap());
    let mut pool_cursor = cursor(&fixture.store, pool).await;
    let mut node_cursor = cursor(&fixture.store, ChangeScope::Node(fixture.node.clone())).await;
    let mut assignment_cursor = cursor(
        &fixture.store,
        ChangeScope::Assignment(binding.claim.assignment_id.clone()),
    )
    .await;
    let before = fixture.state().await;
    fixture.grants.deny_worker.store(true, Ordering::SeqCst);
    assert!(
        fixture
            .backend
            .reserve_engine(&binding, &requirements())
            .await
            .is_err()
    );
    fixture.grants.deny_worker.store(false, Ordering::SeqCst);
    assert_eq!(fixture.state().await, before);
    assert!(
        fixture
            .store
            .changes(&pool_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .store
            .changes(&assignment_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    let admission = fixture
        .backend
        .reserve_engine(&binding, &requirements())
        .await
        .unwrap();
    pool_cursor = assert_next(&fixture.store, &pool_cursor).await;
    node_cursor = assert_next(&fixture.store, &node_cursor).await;
    assignment_cursor = assert_next(&fixture.store, &assignment_cursor).await;
    let observed: Residency = decode(
        json!({"resident_id":admission.resident_id,"selection":binding.load.selection,"draft":binding.load.options.draft,"observed_cache_bytes":null,"active_requests":"0","last_used_at_ms":"1","reserved_bytes":"60"}),
    );
    // Physical facts remain publishable after current-use authority disappears.
    database.auth.logout(fixture.session.clone()).await.unwrap();
    fixture
        .backend
        .engine_loaded(&admission, &observed)
        .await
        .unwrap();
    pool_cursor = assert_next(&fixture.store, &pool_cursor).await;
    node_cursor = assert_next(&fixture.store, &node_cursor).await;
    assignment_cursor = assert_next(&fixture.store, &assignment_cursor).await;
    let loaded = fixture.state().await;
    fixture
        .backend
        .engine_loaded(&admission, &observed)
        .await
        .unwrap();
    assert_eq!(fixture.state().await, loaded);
    assert!(
        fixture
            .store
            .changes(&pool_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    fixture
        .backend
        .engine_inference_uncertain(&admission, &InferenceId::new("not-active").unwrap())
        .await
        .unwrap();
    assert!(
        fixture
            .store
            .changes(&pool_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    fixture.backend.engine_uncertain(&admission).await.unwrap();
    pool_cursor = assert_next(&fixture.store, &pool_cursor).await;
    node_cursor = assert_next(&fixture.store, &node_cursor).await;
    assignment_cursor = assert_next(&fixture.store, &assignment_cursor).await;
    fixture.backend.engine_unloaded(&admission).await.unwrap();
    pool_cursor = assert_next(&fixture.store, &pool_cursor).await;
    let _ = assert_next(&fixture.store, &node_cursor).await;
    let _ = assert_next(&fixture.store, &assignment_cursor).await;
    assert!(
        fixture.state().await.1["ledger"]["reservations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let stopped = fixture.state().await;
    fixture.backend.engine_unloaded(&admission).await.unwrap();
    assert_eq!(fixture.state().await, stopped);
    assert!(
        fixture
            .store
            .changes(&pool_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    database.cleanup(fixture).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; exact dispatch deadline, no engine starts"]
async fn catalog_head_wait_then_original_claim_expiry_rolls_back_state_and_every_event() {
    let (fixture, database) = fresh_fixture(60_000).await;
    let binding = fixture
        .case_with_lease("catalog-expiry", "4096", LEASE)
        .await;
    let pool_scope = ChangeScope::ResourcePool(DeviceId::new("gpu").unwrap());
    let pool_cursor = cursor(&fixture.store, pool_scope.clone()).await;
    let node_cursor = cursor(&fixture.store, ChangeScope::Node(fixture.node.clone())).await;
    let assignment_cursor = cursor(
        &fixture.store,
        ChangeScope::Assignment(binding.claim.assignment_id.clone()),
    )
    .await;
    let before = fixture.state().await;
    let mut held = database.pool.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(serde_json::to_string(&pool_scope).unwrap())
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let backend = fixture.backend.clone();
    let original = binding.clone();
    let mut pending =
        tokio::spawn(async move { backend.reserve_engine(&original, &requirements()).await });
    assert!(tokio::time::timeout(HEAD_WAIT, &mut pending).await.is_err());
    let blocked: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%ironloom.change_heads%'").fetch_one(&database.pool).await.unwrap();
    assert_eq!(
        blocked, 1,
        "the actual catalog writer must reach the held scoped append before expiry"
    );
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    tokio::time::sleep(Duration::from_millis(
        binding
            .claim
            .expires_at_ms
            .get()
            .saturating_sub(u64::try_from(now).unwrap())
            + EXPIRY_MARGIN_MS,
    ))
    .await;
    // Neither the updated catalog nor any already allocated earlier scope becomes visible.
    assert!(
        fixture
            .store
            .changes(&pool_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .store
            .changes(&node_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .store
            .changes(&assignment_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    held.commit().await.unwrap();
    assert!(
        tokio::time::timeout(PHASE_BOUND, pending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(fixture.state().await, before);
    for previous in [pool_cursor, node_cursor, assignment_cursor] {
        assert!(
            fixture
                .store
                .changes(&previous, CHANGE_PAGE_LIMIT)
                .await
                .unwrap()
                .is_empty()
        );
    }
    database.cleanup(fixture).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted metadata reads only, no hardware discovery"]
async fn identical_pressure_gets_fresh_ordered_pool_events_only_after_actual_commit() {
    let (fixture, database) = fresh_fixture(60_000).await;
    let reader = Arc::new(ScriptedRefreshRead::default());
    let observer = Arc::new(ironloom_models::devices::native::NativeDevices::new(
        HostId::new("host").unwrap(),
        ironloom_models::devices::native::Probe::Nvidia,
        reader.clone(),
    ));
    reader.release.add_permits(1);
    fixture
        .backend
        .refresh_resource_catalog(&fixture.session, &observer)
        .await
        .unwrap();
    reader.entered.acquire().await.unwrap().forget();
    let scope = ChangeScope::ResourcePool(DeviceId::new("gpu").unwrap());
    let first_cursor = cursor(&fixture.store, scope.clone()).await;
    let first = fixture.state().await;
    let mut held = database.pool.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
        .bind(serde_json::to_string(&scope).unwrap())
        .fetch_one(&mut *held)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    let backend = fixture.backend.clone();
    let session = fixture.session.clone();
    let devices = observer.clone();
    let mut second =
        tokio::spawn(async move { backend.refresh_resource_catalog(&session, &devices).await });
    tokio::time::timeout(PHASE_BOUND, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    reader.release.add_permits(1);
    assert!(tokio::time::timeout(HEAD_WAIT, &mut second).await.is_err());
    let blocked: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%ironloom.change_heads%'").fetch_one(&database.pool).await.unwrap();
    assert_eq!(blocked, 1);
    let (visible, watermark) = fixture
        .store
        .get_with_change_cursor("resource_authority", &id("installation"), &scope)
        .await
        .unwrap();
    assert_eq!(visible.unwrap().body, first.1);
    assert_eq!(watermark, first_cursor);
    assert!(
        fixture
            .store
            .changes(&first_cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .is_empty()
    );
    let backend = fixture.backend.clone();
    let session = fixture.session.clone();
    let devices = observer.clone();
    let third =
        tokio::spawn(async move { backend.refresh_resource_catalog(&session, &devices).await });
    held.commit().await.unwrap();
    tokio::time::timeout(PHASE_BOUND, second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let second_cursor = assert_next(&fixture.store, &first_cursor).await;
    tokio::time::timeout(PHASE_BOUND, reader.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let second_state = fixture.state().await;
    // Waiting for the scripted external read is not a probe loop or an observation itself.
    assert_eq!(
        second_state.1["ledger"]["pools"][0]["used_bytes"],
        first.1["ledger"]["pools"][0]["used_bytes"]
    );
    assert_ne!(
        second_state.1["ledger"]["pools"][0]["observed_at_ms"],
        first.1["ledger"]["pools"][0]["observed_at_ms"]
    );
    reader.release.add_permits(1);
    tokio::time::timeout(PHASE_BOUND, third)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let third_cursor = assert_next(&fixture.store, &second_cursor).await;
    assert_eq!(third_cursor.sequence, first_cursor.sequence + 2);
    let last = fixture.state().await;
    assert_eq!(
        last.1["ledger"]["pools"][0]["used_bytes"],
        first.1["ledger"]["pools"][0]["used_bytes"]
    );
    database.cleanup(fixture).await;
}
