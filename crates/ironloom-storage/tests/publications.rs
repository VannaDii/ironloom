//! Exact original frozen-source publication journals on actual PostgreSQL; no network effects.
use ironloom_core::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{
        Batch, DatabaseError, Operation, Store,
        mutations::MutationState,
        publications::{BRANCH_PUBLICATION_OPERATION, PR_PUBLICATION_OPERATION},
    },
};
use serde_json::json;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{str::FromStr, time::Duration};
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
async fn batch(store: &Store, operator: &OperatorId, name: &str) -> Batch {
    let Operation::Write(batch) = store
        .begin(
            operator,
            &CommandId::new(name).unwrap(),
            &json!({"operation":name}),
            &id(name),
        )
        .await
        .unwrap()
    else {
        panic!("fresh fixture operation")
    };
    *batch
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL via IRONLOOM_TEST_DATABASE_URL"]
async fn frozen_publication_journals_admit_once_keep_uncertainty_and_exclude_only_exact_original() {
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
    let name = format!("ironloom_publication_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options.database(&name))
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    let operator = OperatorId::new("operator").unwrap();
    let project = ProjectId::new("project").unwrap();
    let assignment = AssignmentId::new("assignment").unwrap();
    let node = NodeId::new("node").unwrap();
    store
        .initialize(&id("installation"), b"fixture-bootstrap")
        .await
        .unwrap();
    store
        .register_local(&operator, "operator", "fixture-password-hash")
        .await
        .unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new("installation").unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("host").unwrap(),
                approved_by: operator.clone(),
                public_key: id("fixture-key"),
                key_access_ref: CredentialId::new("key").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let mut setup = batch(&store, &operator, "setup").await;
    setup
        .create_project(&project, "Fixture", None)
        .await
        .unwrap();
    setup
        .put(
            "assignment",
            &id(assignment.as_str()),
            Some(&project),
            None,
            None,
            &json!({}),
        )
        .await
        .unwrap();
    setup
        .enqueue_dispatch(&assignment, &project, &node, &json!({}))
        .await
        .unwrap();
    setup.commit(&json!({})).await.unwrap();
    let claim = store
        .claim_next(&node, &id("instance"), Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let branch = id(BRANCH_PUBLICATION_OPERATION);
    let pr = id(PR_PUBLICATION_OPERATION);
    let original = id("original-branch");
    let body = json!({"commit":"exact-original","branch":"delivery/exact"});
    let mut initial = batch(&store, &operator, "initial-freeze").await;
    let frozen = initial.freeze_source(&claim).await.unwrap();
    assert!(frozen.drained);
    initial.commit(&json!({})).await.unwrap();
    let mut original_admission = batch(&store, &operator, "original-admission").await;
    assert!(
        original_admission
            .prepare_publication(&claim, frozen.revision, &original, &branch, &body)
            .await
            .unwrap()
    );
    assert!(
        original_admission
            .require_publication_source(&claim, frozen.revision, &original, &branch, &body)
            .await
            .unwrap()
            .drained
    );
    assert!(
        matches!(
            original_admission
                .require_source_frozen(&claim, frozen.revision)
                .await,
            Err(DatabaseError::Conflict)
        ),
        "ordinary frozen guards must still see the admitted effect"
    );
    original_admission.commit(&json!({})).await.unwrap();
    let mut replay = batch(&store, &operator, "replay").await;
    assert!(
        !replay
            .prepare_publication(&claim, frozen.revision, &original, &branch, &body)
            .await
            .unwrap()
    );
    assert!(matches!(
        replay
            .require_publication_source(
                &claim,
                frozen.revision,
                &original,
                &branch,
                &json!({"commit":"replacement"})
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        replay
            .prepare_publication(&claim, frozen.revision, &id("newer-pr"), &pr, &body)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        replay
            .prepare_publication(
                &claim,
                frozen.revision,
                &id("arbitrary-effect"),
                &id("source.write"),
                &body
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    drop(replay);
    let mut uncertain = batch(&store, &operator, "actual-original-uncertain").await;
    uncertain
        .observe_mutation(&claim, &original, MutationState::Uncertain)
        .await
        .unwrap();
    uncertain.commit(&json!({})).await.unwrap();
    let mut recovery = batch(&store, &operator, "uncertain-no-resend").await;
    assert!(
        !recovery
            .prepare_publication(&claim, frozen.revision, &original, &branch, &body)
            .await
            .unwrap()
    );
    assert!(matches!(
        recovery
            .require_publication_source(&claim, frozen.revision, &original, &branch, &body)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        recovery
            .prepare_publication(&claim, frozen.revision, &id("newer-branch"), &branch, &body)
            .await,
        Err(DatabaseError::Conflict)
    ));
    drop(recovery);
    let mut observation = batch(&store, &operator, "original-positive-observation").await;
    observation
        .observe_mutation(&claim, &original, MutationState::Applied)
        .await
        .unwrap();
    observation.commit(&json!({})).await.unwrap();
    let mut next = batch(&store, &operator, "pr-after-exact-positive-branch").await;
    assert!(
        next.prepare_publication(&claim, frozen.revision, &id("original-pr"), &pr, &body)
            .await
            .unwrap()
    );
    next.commit(&json!({})).await.unwrap();
    assert_eq!(
        store.mutation(&original).await.unwrap().unwrap().state,
        MutationState::Applied
    );
    store.close().await;
    drop(store);
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
