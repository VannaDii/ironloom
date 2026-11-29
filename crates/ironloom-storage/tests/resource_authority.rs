//! Actual PostgreSQL serialization for the shared installation resource state.
use ironloom_core::{ActorId, OperatorId};
use ironloom_storage::postgres::{DatabaseError, Store};
use serde_json::json;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::str::FromStr;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
async fn concurrent_catalog_updates_share_one_cas_state_and_observation_has_no_dispatch_authority()
{
    let url = std::env::var("IRONLOOM_TEST_DATABASE_URL").expect("explicit fixture server");
    let options = sqlx::postgres::PgConnectOptions::from_str(&url)
        .unwrap()
        .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let database = format!("ironloom_resources_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let first_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.clone().database(&database))
        .await
        .unwrap();
    let second_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(&database))
        .await
        .unwrap();
    let first = Store::from_pool(first_pool.clone());
    let second = Store::from_pool(second_pool.clone());
    first
        .initialize(&ActorId::new("installation").unwrap(), b"fixture-bootstrap")
        .await
        .unwrap();
    // Independent pools represent separate node/container instances. Neither may lose
    // the other's committed registry update by reading an unlocked stale snapshot.
    let (left, right) = tokio::join!(
        update_catalog(&first, "node-a"),
        update_catalog(&second, "node-b")
    );
    let mut revisions = [left, right];
    revisions.sort_unstable();
    assert_eq!(revisions, [1, 2]);
    let mut observation = second.resource_observation().await.unwrap();
    assert!(matches!(
        observation.require_live().await,
        Err(DatabaseError::Conflict)
    ));
    let saved = observation.state().await.unwrap().unwrap();
    assert_eq!(saved.revision, 2);
    assert_eq!(saved.body["updates"], 2);
    assert!(saved.project.is_none() && saved.assignment.is_none());
    assert!(matches!(
        observation.save(Some(0), &json!({"bytes":0})).await,
        Err(DatabaseError::Conflict)
    ));
    drop(observation);
    let mut again = first.resource_configuration().await.unwrap();
    assert_eq!(again.state().await.unwrap().unwrap().body, saved.body);
    assert!(matches!(
        again.save(Some(2), &json!([])).await,
        Err(DatabaseError::Conflict)
    ));
    drop(again);
    // Reconstruction preserves the same current registry; no mutation manufactures dispatch.
    let reopened = Store::from_pool(second_pool.clone());
    let mut current = reopened.resource_observation().await.unwrap();
    assert_eq!(current.state().await.unwrap().unwrap().body, saved.body);
    current.commit().await.unwrap();
    let operator = OperatorId::new("operator").unwrap();
    let session = ActorId::new("session").unwrap();
    first
        .register_local(&operator, "operator", "fixture-password-hash")
        .await
        .unwrap();
    first
        .save_session(
            &session,
            &operator,
            b"fixture-cookie",
            b"fixture-csrf",
            "local",
            1,
        )
        .await
        .unwrap();
    let mut expiring = first.resource_configuration().await.unwrap();
    assert!(expiring.session_active(&operator, &session).await.unwrap());
    expiring.save(Some(2), &json!({"updates":3})).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert!(matches!(
        expiring.commit().await,
        Err(DatabaseError::Conflict)
    ));
    let mut after_expiry = second.resource_observation().await.unwrap();
    assert_eq!(
        after_expiry.state().await.unwrap().unwrap().body,
        saved.body
    );
    after_expiry.commit().await.unwrap();
    first_pool.close().await;
    second_pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
async fn update_catalog(store: &Store, node: &str) -> u64 {
    let mut transaction = store.resource_configuration().await.unwrap();
    let previous = transaction.state().await.unwrap();
    let updates = previous
        .as_ref()
        .map_or(0, |row| row.body["updates"].as_u64().unwrap());
    let revision = transaction
        .save(
            previous.as_ref().map(|row| row.revision),
            &json!({"node":node,"updates":updates+1}),
        )
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    revision
}
