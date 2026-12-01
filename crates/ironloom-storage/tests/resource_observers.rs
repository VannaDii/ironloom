//! Actual PostgreSQL host election, retained fences and publication provenance without hardware.
use ironloom_core::{ActorId, Counter, DeviceId, HostId, NodeId, OperatorId};
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment},
    postgres::{
        DatabaseError, Store,
        changes::{CHANGE_PAGE_LIMIT, Change, ChangeCursor, ChangeScope},
        resource_observers::{ObserverBinding, ObserverTarget},
    },
};
use serde_json::json;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{str::FromStr, time::Duration};

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
async fn one_physical_host_retains_fences_and_rejects_late_publication_across_node_aliases() {
    let options = sqlx::postgres::PgConnectOptions::from_str(
        &std::env::var("IRONLOOM_TEST_DATABASE_URL").expect("explicit fixture server"),
    )
    .unwrap()
    .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let name = format!("ironloom_observer_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options.database(&name))
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    store
        .initialize(&id("installation"), b"fixture-bootstrap")
        .await
        .unwrap();
    let operator = OperatorId::new("owner").unwrap();
    store
        .register_local(&operator, "owner", "fixture-password-hash")
        .await
        .unwrap();
    for node in ["node-a", "node-b"] {
        let enrollment:NodeEnrollment=serde_json::from_value(json!({"installation_id":"installation","node_id":node,"host_id":"host","approved_by":"owner","public_key":format!("key-{node}"),"key_access_ref":"key-access","protocol_revision":"1"})).unwrap();
        store.enroll_node(enrollment).await.unwrap();
    }
    let host = HostId::new("host").unwrap();
    let mut registered = store
        .subscribe_current_changes(ChangeScope::ResourceObserver(host.clone()))
        .await
        .unwrap();
    let absent = store.resource_observer_snapshot(&host).await.unwrap();
    assert!(absent.owner.is_none());
    assert_eq!(absent.cursor.sequence, 0);
    let original = binding("node-a", "selected-a");
    let alias = binding("node-b", "selected-b");
    let (left, right) = tokio::join!(
        store.claim_resource_observer(&host, &original, Duration::from_secs(2)),
        store.claim_resource_observer(&host, &alias, Duration::from_secs(2))
    );
    assert_ne!(
        left.is_ok(),
        right.is_ok(),
        "different nodes/configurations elect only one host publisher"
    );
    let first = left.or(right).unwrap().claim;
    let snapshot = store.resource_observer_snapshot(&host).await.unwrap();
    assert_eq!(
        snapshot
            .owner
            .as_ref()
            .map(|(claim, released)| (claim.fence, *released)),
        Some((first.fence, false))
    );
    assert_eq!(snapshot.cursor.sequence, 1);
    let event = tokio::time::timeout(Duration::from_secs(5), registered.next())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event,ironloom_storage::postgres::changes::ChangeDelivery::Change(event) if event.cursor==snapshot.cursor)
    );
    let mut tx = store.resource_observation().await.unwrap();
    tx.save(
        None,
        &json!({"physical":"retained","reservations":["original"]}),
    )
    .await
    .unwrap();
    tx.publish_resource_observer(&first, 1).await.unwrap();
    assert!(
        tx.resource_observer_current(&host, &DeviceId::new("pool").unwrap())
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    store.release_resource_observer(&first).await.unwrap();
    let released = store.resource_observer_snapshot(&host).await.unwrap();
    assert_eq!(
        released
            .owner
            .as_ref()
            .map(|(claim, released)| (claim.fence, *released)),
        Some((first.fence, true))
    );
    assert_eq!(released.cursor.sequence, 2);
    store.release_resource_observer(&first).await.unwrap();
    assert!(matches!(
        store
            .renew_resource_observer(&first, Duration::from_secs(2))
            .await,
        Err(DatabaseError::Conflict)
    ));
    let second = store
        .claim_resource_observer(&host, &alias, Duration::from_millis(100))
        .await
        .unwrap()
        .claim;
    assert_eq!(second.fence.get(), first.fence.get() + 1);
    let mut tx = store.resource_observation().await.unwrap();
    assert!(
        matches!(
            tx.resource_observer_current(&host, &DeviceId::new("pool").unwrap())
                .await,
            Err(DatabaseError::Conflict)
        ),
        "recovered pressure is historical until the new fence captures"
    );
    assert!(matches!(
        tx.publish_resource_observer(&first, 1).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        matches!(
            tx.require_resource_capture(&host, None).await,
            Err(DatabaseError::Conflict)
        ),
        "registered mode cannot fall back to an unowned adapter"
    );
    assert_eq!(
        tx.state().await.unwrap().unwrap().body["reservations"],
        json!(["original"])
    );
    drop(tx);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let third = store
        .claim_resource_observer(&host, &original, Duration::from_secs(2))
        .await
        .unwrap()
        .claim;
    assert_eq!(third.fence.get(), second.fence.get() + 1);
    assert!(matches!(
        store
            .renew_resource_observer(&second, Duration::from_secs(2))
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        store.release_resource_observer(&second).await,
        Err(DatabaseError::Conflict)
    ));
    let mut tx = store.resource_observation().await.unwrap();
    assert!(matches!(
        tx.publish_resource_observer(&second, 1).await,
        Err(DatabaseError::Conflict)
    ));
    tx.publish_resource_observer(&third, 1).await.unwrap();
    assert!(
        tx.resource_observer_current(&host, &DeviceId::new("pool").unwrap())
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
    let renewed = store
        .renew_resource_observer(&third, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(renewed.claim.fence, third.fence);
    let snapshot = store.resource_observer_snapshot(&host).await.unwrap();
    assert_eq!(snapshot.owner, Some((renewed.claim.clone(), false)));
    assert_eq!(snapshot.cursor, renewed.cursor);
    assert!(snapshot.database_now_ms >= renewed.database_now_ms);
    assert!(renewed.claim.expires_at_ms > third.expires_at_ms);
    let changes = store
        .changes(
            &ChangeCursor {
                scope: ChangeScope::ResourceObserver(host.clone()),
                sequence: 0,
            },
            CHANGE_PAGE_LIMIT,
        )
        .await
        .unwrap();
    assert_eq!(
        changes.len(),
        5,
        "idempotent release and rejected old operations emit nothing"
    );
    assert!(
        changes
            .iter()
            .all(|event| matches!(event.change, Change::ResourceObserverLease { .. }))
    );
    store.release_resource_observer(&third).await.unwrap();
    let mut discovery = original.clone();
    discovery.target = ObserverTarget::Discovery;
    let discovery = store
        .claim_resource_observer(&host, &discovery, Duration::from_secs(2))
        .await
        .unwrap()
        .claim;
    let mut invalid = original.clone();
    invalid.target = ObserverTarget::Mapped { pools: vec![] };
    assert!(matches!(
        store
            .claim_resource_observer(&host, &invalid, Duration::from_secs(2))
            .await,
        Err(DatabaseError::Conflict)
    ));
    let mut tx = store.resource_observation().await.unwrap();
    tx.save(
        Some(1),
        &json!({"physical":"retained","reservations":["original"]}),
    )
    .await
    .unwrap();
    tx.publish_resource_discovery(&discovery, 2, &json!({"real":"scripted-metadata"}))
        .await
        .unwrap();
    drop(tx);
    let mut tx = store.resource_observation().await.unwrap();
    assert_eq!(tx.state().await.unwrap().unwrap().revision, 1);
    assert!(
        tx.resource_discovery(&host, &original.configuration)
            .await
            .unwrap()
            .is_none(),
        "publication rolls back with catalog"
    );
    tx.save(
        Some(1),
        &json!({"physical":"retained","reservations":["original"]}),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            tx.publish_resource_observer(&discovery, 2).await,
            Err(DatabaseError::Conflict)
        ),
        "discovery is never mapped pressure"
    );
    tx.publish_resource_discovery(&discovery, 2, &json!({"real":"scripted-metadata"}))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = store.resource_observation().await.unwrap();
    assert_eq!(
        tx.resource_discovery(&host, &original.configuration)
            .await
            .unwrap(),
        Some((Counter::new(2), json!({"real":"scripted-metadata"})))
    );
    assert!(
        tx.resource_discovery(&host, &id("other-build"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        tx.resource_observer_current(&host, &DeviceId::new("pool").unwrap())
            .await
            .is_err()
    );
    tx.commit().await.unwrap();
    store.release_resource_observer(&discovery).await.unwrap();
    drop(registered);
    store.close().await;
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn binding(node: &str, configuration: &str) -> ObserverBinding {
    ObserverBinding {
        node_id: NodeId::new(node).unwrap(),
        instance: id("instance"),
        configuration: id(configuration),
        target: ObserverTarget::Mapped {
            pools: vec![DeviceId::new("pool").unwrap()],
        },
    }
}
