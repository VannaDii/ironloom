//! Real catalog transactions and durable scoped notifications; no device or model executes.
use super::*;
use ironloom_storage::postgres::changes::{ChangeCursor, ChangeScope};

async fn cursor(store: &Store, scope: ChangeScope) -> ChangeCursor {
    store
        .get_with_change_cursor("resource_authority", &id("installation"), &scope)
        .await
        .unwrap()
        .1
}
async fn assert_next(store: &Store, previous: &ChangeCursor) -> ChangeCursor {
    let events = store.changes(previous, 100).await.unwrap();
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
            .changes(&pool_cursor, 100)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .store
            .changes(&assignment_cursor, 100)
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
            .changes(&pool_cursor, 100)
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
            .changes(&pool_cursor, 100)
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
            .changes(&pool_cursor, 100)
            .await
            .unwrap()
            .is_empty()
    );
    database.cleanup(fixture).await;
}
