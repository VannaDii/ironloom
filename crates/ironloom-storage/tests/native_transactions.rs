use ironloom_core::{ActorId, CommandId, NodeId, OperatorId};
use ironloom_storage::postgres::{DatabaseError, Operation, Store, native::scope};
use serde_json::json;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::str::FromStr;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
async fn native_state_shares_enrollment_lock_without_creating_commands() {
    let options = sqlx::postgres::PgConnectOptions::from_str(
        &std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap(),
    )
    .unwrap()
    .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let database = format!("ironloom_native_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options.database(&database))
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    store
        .initialize(&ActorId::new("fixture").unwrap(), b"fixture-setup")
        .await
        .unwrap();
    let operator = OperatorId::new("alice").unwrap();
    let other = OperatorId::new("bob").unwrap();
    for (id, name) in [(&operator, "alice"), (&other, "bob")] {
        store
            .register_local(id, name, "fixture-hash")
            .await
            .unwrap();
    }
    let session = ActorId::new("session").unwrap();
    store
        .save_session(
            &session,
            &operator,
            b"fixture-token",
            b"fixture-csrf",
            "local",
            300,
        )
        .await
        .unwrap();
    let node = NodeId::new("node").unwrap();
    let record_id = scope(&operator, &node).unwrap();
    let mut tx = store.native_state(&operator, &node).await.unwrap();
    assert!(tx.session_active(&session).await.unwrap());
    assert_eq!(
        tx.put("native_test", &record_id, None, &json!({"generation":"1"}))
            .await
            .unwrap(),
        1
    );
    tx.commit().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ironloom.commands")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let mut tx = store.native_state(&operator, &node).await.unwrap();
    assert_eq!(
        tx.get("native_test", &record_id)
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    assert!(matches!(
        tx.put("native_test", &record_id, None, &json!({})).await,
        Err(DatabaseError::Conflict)
    ));
    drop(tx);
    // A native callback and an ordinary configure command serialize under one scope lock.
    let tx = store.native_state(&operator, &node).await.unwrap();
    let pending_store = store.clone();
    let pending_operator = operator.clone();
    let pending_scope = record_id.clone();
    let pending = tokio::spawn(async move {
        pending_store
            .begin(
                &pending_operator,
                &CommandId::new("configure").unwrap(),
                &json!({}),
                &pending_scope,
            )
            .await
            .unwrap()
    });
    tokio::task::yield_now().await;
    assert!(!pending.is_finished());
    tx.commit().await.unwrap();
    let Operation::Write(batch) = pending.await.unwrap() else {
        panic!("new configure command")
    };
    drop(batch);
    let mut tx = store.native_state(&other, &node).await.unwrap();
    assert!(!tx.session_active(&session).await.unwrap());
    drop(tx);
    let mut authorized = store.native_state(&operator, &node).await.unwrap();
    assert!(authorized.session_active(&session).await.unwrap());
    let logout_store = store.clone();
    let logout_operator = operator.clone();
    let logout_session = session.clone();
    let mut logout = tokio::spawn(async move {
        logout_store
            .revoke_session(&logout_session, &logout_operator)
            .await
            .unwrap();
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut logout)
            .await
            .is_err(),
        "logout must serialize after the authorized native commit"
    );
    authorized.commit().await.unwrap();
    logout.await.unwrap();
    let mut tx = store.native_state(&operator, &node).await.unwrap();
    assert!(!tx.session_active(&session).await.unwrap());
    assert_eq!(
        tx.put(
            "native_test",
            &record_id,
            Some(1),
            &json!({"generation":"2"})
        )
        .await
        .unwrap(),
        2
    );
    assert_eq!(tx.list("native_test", None, 100).await.unwrap().len(), 1);
    tx.commit().await.unwrap();
    let reopened = Store::from_pool(pool);
    assert_eq!(
        reopened
            .get("native_test", &record_id)
            .await
            .unwrap()
            .unwrap()
            .revision,
        2
    );
}
