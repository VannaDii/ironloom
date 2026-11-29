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

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
async fn claimed_admission_rechecks_database_lease_and_fence_before_resource_commit() {
    use ironloom_core::{AssignmentId, CommandId, ConversationId, Counter, NodeId, ProjectId};
    use ironloom_storage::postgres::Operation;
    use std::time::Duration;

    let url = std::env::var("IRONLOOM_TEST_DATABASE_URL").expect("explicit fixture server");
    let options = sqlx::postgres::PgConnectOptions::from_str(&url)
        .unwrap()
        .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let database = format!("ironloom_resource_claims_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(&database))
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    let installation = ActorId::new("installation").unwrap();
    store
        .initialize(&installation, b"fixture-bootstrap")
        .await
        .unwrap();
    let operator = OperatorId::new("operator").unwrap();
    let session = ActorId::new("session").unwrap();
    store
        .register_local(&operator, "operator", "fixture-password-hash")
        .await
        .unwrap();
    store
        .save_session(
            &session,
            &operator,
            b"fixture-cookie",
            b"fixture-csrf",
            "local",
            300,
        )
        .await
        .unwrap();
    let conversation = ConversationId::new("conversation").unwrap();
    let assignment = AssignmentId::new("assignment").unwrap();
    let project = ProjectId::new("project").unwrap();
    let node = NodeId::new("node").unwrap();
    use ironloom_storage::factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData};
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: ironloom_core::InstallationId::new(installation.as_str()).unwrap(),
                node_id: node.clone(),
                host_id: ironloom_core::HostId::new("physical-host").unwrap(),
                approved_by: operator.clone(),
                public_key: ActorId::new("fixture-public-key").unwrap(),
                key_access_ref: ironloom_core::CredentialId::new("fixture-key-reference").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let instance = ActorId::new("original-instance").unwrap();
    let Operation::Write(mut setup) = store
        .begin(
            &operator,
            &CommandId::new("enqueue").unwrap(),
            &json!({"enqueue":"assignment"}),
            &ActorId::new("fixture-setup").unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!("fresh public setup operation")
    };
    setup
        .create_project(&project, "Resource fixture", None)
        .await
        .unwrap();
    for (kind, id) in [
        ("conversation", conversation.as_str()),
        ("assignment", assignment.as_str()),
    ] {
        setup
            .put(
                kind,
                &ActorId::new(id).unwrap(),
                Some(&project),
                None,
                None,
                &json!({"conversation":conversation,"assignment":assignment}),
            )
            .await
            .unwrap();
    }
    setup
        .enqueue_dispatch(
            &assignment,
            &project,
            &node,
            &json!({"original":"dispatch-body"}),
        )
        .await
        .unwrap();
    (*setup).commit(&json!({"queued":true})).await.unwrap();
    let claim = store
        .claim_next(&node, &instance, Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let original = json!({"resident":"resident","node":claim.node_id,"instance":claim.instance,"fence":claim.fence});
    let mut admitted = store
        .resource_admission(&conversation, &claim)
        .await
        .unwrap();
    assert_eq!(admitted.installation(), &installation);
    assert_eq!(admitted.claim().unwrap().instance, instance);
    assert_eq!(admitted.claim().unwrap().fence, claim.fence);
    assert!(admitted.session_active(&operator, &session).await.unwrap());
    admitted.require_live().await.unwrap();
    assert_eq!(admitted.save(None, &original).await.unwrap(), 1);
    admitted.commit().await.unwrap();

    // A fabricated newer fence cannot borrow the still-current original dispatch.
    let mut foreign = claim.clone();
    foreign.fence = Counter::new(claim.fence.get() + 1);
    assert!(matches!(
        store.resource_admission(&conversation, &foreign).await,
        Err(DatabaseError::Conflict)
    ));
    let mut unchanged = store.resource_observation().await.unwrap();
    let saved = unchanged.state().await.unwrap().unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.body, original);
    unchanged.commit().await.unwrap();

    // The lease is live on entry and expires while the same resource decision is pending.
    let expiring = store
        .renew_claim(&claim, Duration::from_millis(500))
        .await
        .unwrap();
    let mut optimistic_timestamp = expiring.clone();
    optimistic_timestamp.expires_at_ms = Counter::new(u64::MAX);
    let mut pending = store
        .resource_admission(&conversation, &optimistic_timestamp)
        .await
        .unwrap();
    assert!(pending.session_active(&operator, &session).await.unwrap());
    pending.require_live().await.unwrap();
    pending
        .save(
            Some(saved.revision),
            &json!({"resident":"must-rollback","fence":foreign.fence}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let now: String = sqlx::query_scalar(
                "SELECT floor(extract(epoch from clock_timestamp())*1000)::text",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if now.parse::<u64>().unwrap() > expiring.expires_at_ms.get() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the actual database lease must expire");
    assert!(matches!(
        pending.require_live().await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        pending.commit().await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        store
            .resource_admission(&conversation, &optimistic_timestamp)
            .await,
        Err(DatabaseError::Conflict)
    ));

    let reopened = Store::from_pool(pool.clone());
    let mut after = reopened.resource_observation().await.unwrap();
    let retained = after.state().await.unwrap().unwrap();
    assert_eq!(
        retained.revision, saved.revision,
        "rejected pending writes must roll back"
    );
    assert_eq!(
        retained.body, original,
        "resource owner identity must remain unchanged"
    );
    after.commit().await.unwrap();
    let uncertain = reopened.uncertain_claims(&node, None).await.unwrap();
    assert_eq!(uncertain.len(), 1);
    let retained_claim = &uncertain[0];
    assert_eq!(retained_claim.assignment_id, claim.assignment_id);
    assert_eq!(retained_claim.project_id, claim.project_id);
    assert_eq!(retained_claim.node_id, claim.node_id);
    assert_eq!(retained_claim.instance, claim.instance);
    assert_eq!(retained_claim.fence, claim.fence);
    assert_eq!(retained_claim.expires_at_ms, expiring.expires_at_ms);
    assert_eq!(retained_claim.body, claim.body);
    assert!(
        reopened
            .claim_next(
                &node,
                &ActorId::new("replacement-instance").unwrap(),
                Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
