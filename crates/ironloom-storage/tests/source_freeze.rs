//! Actual PostgreSQL source admission and drain ordering, without filesystem/process execution.
use ironloom_core::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{
        Batch, DatabaseError, Operation, Store,
        mutations::MutationState,
        paths::{PathAccess, PathArea, PathOperation},
        processes::ProcessState,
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
        panic!("fresh operation")
    };
    *batch
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL via IRONLOOM_TEST_DATABASE_URL"]
async fn freeze_blocks_new_source_writes_while_original_observations_drain_and_resume_invalidates()
{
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
    let name = format!("ironloom_source_freeze_{}", uuid::Uuid::new_v4().simple());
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
    let worker = WorkerId::new("worker").unwrap();
    let mutation = id("original-mutation");
    let process = id("original-process");
    let mut original = batch(&store, &operator, "admit-original").await;
    assert!(
        original
            .prepare_mutation(
                &claim,
                &mutation,
                &id("source-write"),
                &json!({"path":"source.rs"})
            )
            .await
            .unwrap()
    );
    original
        .acquire_paths(
            &claim,
            &worker,
            &PathOperation::Mutation(mutation.clone()),
            &[PathAccess::new(PathArea::Workspace, "source.rs".into(), false).unwrap()],
        )
        .await
        .unwrap();
    assert!(
        original
            .prepare_process(&claim, &process, &worker, &id("fixture-boot"), &json!({}))
            .await
            .unwrap()
    );
    original
        .acquire_paths(
            &claim,
            &worker,
            &PathOperation::Process(process.clone()),
            &[PathAccess::new(PathArea::Workspace, "other.rs".into(), false).unwrap()],
        )
        .await
        .unwrap();
    original.commit(&json!({})).await.unwrap();
    let mut freezing = batch(&store, &operator, "freeze").await;
    let frozen = freezing.freeze_source(&claim).await.unwrap();
    assert!(frozen.frozen && !frozen.drained);
    // Different operation scopes still serialize through the same actual dispatch row.
    let contender_store = store.clone();
    let contender_operator = operator.clone();
    let contender_claim = claim.clone();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let mut contender = tokio::spawn(async move {
        let mut batch = batch(&contender_store, &contender_operator, "racing-write").await;
        entered.send(()).unwrap();
        batch
            .prepare_mutation(
                &contender_claim,
                &id("racing-mutation"),
                &id("source-write"),
                &json!({}),
            )
            .await
    });
    waiting.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut contender)
            .await
            .is_err()
    );
    freezing.commit(&json!({})).await.unwrap();
    let mut held_commit = batch(&store, &operator, "deny-commit-before-drain").await;
    assert!(matches!(
        held_commit
            .prepare_source_commit(
                &claim,
                frozen.revision,
                &id("fixed-commit"),
                &json!({"paths":["source.rs"]})
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        matches!(
            held_commit
                .require_frozen_source_commit(
                    &claim,
                    frozen.revision,
                    &mutation,
                    &json!({"path":"source.rs"})
                )
                .await,
            Err(DatabaseError::Conflict)
        ),
        "a source-write journal never becomes a Git metadata exception"
    );
    drop(held_commit);
    assert!(store.mutation(&id("fixed-commit")).await.unwrap().is_none());

    assert!(matches!(
        contender.await.unwrap(),
        Err(DatabaseError::Conflict)
    ));
    assert!(
        store
            .mutation(&id("racing-mutation"))
            .await
            .unwrap()
            .is_none()
    );
    let mut blocked = batch(&store, &operator, "blocked-path").await;
    assert!(matches!(
        blocked
            .acquire_paths(
                &claim,
                &worker,
                &PathOperation::Process(process.clone()),
                &[PathAccess::new(PathArea::Workspace, "new.rs".into(), false).unwrap()]
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    drop(blocked);
    let mut reads = batch(&store, &operator, "read-path-checks").await;
    for path in ["source.rs", "other.rs"] {
        assert!(
            matches!(
                reads
                    .require_read_paths(
                        &claim,
                        &[PathAccess::new(PathArea::Workspace, path.into(), false).unwrap()]
                    )
                    .await,
                Err(DatabaseError::Conflict)
            ),
            "unresolved original writer excludes read of {path}"
        );
    }
    reads
        .require_read_paths(
            &claim,
            &[PathAccess::new(PathArea::Workspace, "unowned.rs".into(), false).unwrap()],
        )
        .await
        .unwrap();
    reads.commit(&json!({})).await.unwrap();
    let scope = ironloom_storage::postgres::changes::ChangeScope::Assignment(assignment.clone());
    let mut completions = store.subscribe_current_changes(scope).await.unwrap();
    let mut rolled_back = batch(&store, &operator, "rollback-original-observation").await;
    assert!(
        rolled_back
            .observe_mutation(&claim, &mutation, MutationState::Uncertain)
            .await
            .unwrap()
    );
    let changes = rolled_back.dispatch_changes(&assignment).await.unwrap();
    rolled_back.append_changes(&changes).await.unwrap();
    drop(rolled_back);
    assert_eq!(
        store.mutation(&mutation).await.unwrap().unwrap().state,
        MutationState::Pending
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), completions.next())
            .await
            .is_err(),
        "rolled-back completion metadata cannot wake a subscriber"
    );
    let mut observe = batch(&store, &operator, "observe-original").await;
    assert!(
        observe
            .observe_mutation(&claim, &mutation, MutationState::Uncertain)
            .await
            .unwrap()
    );
    assert!(
        !observe
            .observe_mutation(&claim, &mutation, MutationState::Uncertain)
            .await
            .unwrap()
    );
    assert!(matches!(
        observe.require_source_frozen(&claim, frozen.revision).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        observe
            .observe_mutation(&claim, &mutation, MutationState::Applied)
            .await
            .unwrap()
    );
    assert!(
        !observe
            .observe_mutation(&claim, &mutation, MutationState::Applied)
            .await
            .unwrap()
    );
    assert!(
        observe
            .release_paths(&claim, &PathOperation::Mutation(mutation.clone()))
            .await
            .unwrap()
    );
    assert!(
        !observe
            .release_paths(&claim, &PathOperation::Mutation(mutation.clone()))
            .await
            .unwrap()
    );
    assert!(
        matches!(
            observe.require_source_frozen(&claim, frozen.revision).await,
            Err(DatabaseError::Conflict)
        ),
        "the original process still owns source paths"
    );
    // Prepared with no PID has a genuine no-launch outcome; never fabricate a stopped process.
    assert!(
        observe
            .observe_process(&claim, &process, ProcessState::NotStarted)
            .await
            .unwrap()
    );
    assert!(
        !observe
            .observe_process(&claim, &process, ProcessState::NotStarted)
            .await
            .unwrap()
    );
    observe
        .release_paths(&claim, &PathOperation::Process(process))
        .await
        .unwrap();
    let drained = observe
        .require_source_frozen(&claim, frozen.revision)
        .await
        .unwrap();
    assert!(drained.drained);
    let changes = observe.dispatch_changes(&assignment).await.unwrap();
    observe.append_changes(&changes).await.unwrap();
    observe.commit(&json!({})).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), completions.next())
        .await
        .unwrap()
        .unwrap();
    let commit_id = id("fixed-commit");
    let commit_inputs =
        json!({"paths":["source.rs"], "parent":"original-parent", "index":"original-tree"});
    let mut metadata = batch(&store, &operator, "prepare-frozen-commit").await;
    assert!(matches!(
        metadata
            .prepare_source_commit(&claim, frozen.revision + 1, &commit_id, &commit_inputs)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        metadata
            .prepare_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await
            .unwrap()
    );
    assert!(
        metadata
            .require_frozen_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await
            .unwrap()
            .drained
    );
    assert!(
        !metadata
            .prepare_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await
            .unwrap(),
        "pending replay is observation, never another native dispatch"
    );
    metadata.commit(&json!({})).await.unwrap();
    let original_commit = store.mutation(&commit_id).await.unwrap().unwrap();
    let mut continuation = batch(&store, &operator, "continue-frozen-commit").await;
    for (key, revision, inputs) in [
        (
            commit_id.clone(),
            frozen.revision,
            json!({"paths":["outside.rs"]}),
        ),
        (
            commit_id.clone(),
            frozen.revision + 1,
            commit_inputs.clone(),
        ),
        (id("unowned-commit"), frozen.revision, commit_inputs.clone()),
    ] {
        assert!(matches!(
            continuation
                .require_frozen_source_commit(&claim, revision, &key, &inputs)
                .await,
            Err(DatabaseError::Conflict)
        ));
    }
    let mut forged = claim.clone();
    forged.fence = Counter::new(claim.fence.get() + 1);
    assert!(matches!(
        continuation
            .require_frozen_source_commit(&forged, frozen.revision, &commit_id, &commit_inputs)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        continuation
            .require_source_frozen(&claim, frozen.revision)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        continuation.resume_source(&claim, frozen.revision).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        continuation
            .prepare_source_commit(
                &claim,
                frozen.revision,
                &id("competing-commit"),
                &commit_inputs
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        continuation
            .prepare_mutation(
                &claim,
                &id("frozen-source-edit"),
                &id("source-write"),
                &json!({})
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        continuation
            .require_frozen_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await
            .unwrap()
            .drained
    );
    continuation
        .observe_mutation(&claim, &commit_id, MutationState::Uncertain)
        .await
        .unwrap();
    assert!(matches!(
        continuation
            .require_frozen_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        continuation
            .prepare_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        matches!(
            continuation.resume_source(&claim, frozen.revision).await,
            Err(DatabaseError::Conflict)
        ),
        "uncertain native metadata cannot reopen source edits"
    );
    continuation.commit(&json!({})).await.unwrap();
    assert_eq!(
        store.mutation(&commit_id).await.unwrap().unwrap().body,
        original_commit.body
    );
    assert!(
        store
            .mutation(&id("competing-commit"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .mutation(&id("frozen-source-edit"))
            .await
            .unwrap()
            .is_none()
    );
    let mut physical_result = batch(&store, &operator, "observe-frozen-commit").await;
    physical_result
        .observe_mutation(&claim, &commit_id, MutationState::Applied)
        .await
        .unwrap();
    assert!(
        physical_result
            .require_source_frozen(&claim, frozen.revision)
            .await
            .unwrap()
            .drained
    );
    assert!(
        !physical_result
            .prepare_source_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
            .await
            .unwrap(),
        "confirmed results are never redispatched"
    );
    physical_result.commit(&json!({})).await.unwrap();

    let integration_id = id("fixed-integration-commit");
    let integration_inputs = json!({"parents":["original-destination","approved-source"],"tree":"combined-reviewed-tree"});
    let mut integration = batch(&store, &operator, "prepare-integration-commit").await;
    assert!(
        matches!(
            integration
                .prepare_integration_commit(&claim, frozen.revision, &commit_id, &commit_inputs)
                .await,
            Err(DatabaseError::Conflict)
        ),
        "a single-parent source operation cannot become a two-parent integration"
    );
    assert!(
        integration
            .prepare_integration_commit(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await
            .unwrap()
    );
    assert!(
        !integration
            .prepare_integration_commit(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await
            .unwrap()
    );
    assert!(
        integration
            .require_frozen_integration_commit(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await
            .unwrap()
            .drained
    );
    assert!(matches!(
        integration
            .require_frozen_source_commit(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        integration
            .require_source_commit_observer(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        integration
            .require_source_frozen(&claim, frozen.revision)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        integration.resume_source(&claim, frozen.revision).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        integration
            .prepare_mutation(
                &claim,
                &id("integration-cannot-edit-source"),
                &id("source-write"),
                &json!({})
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    integration
        .observe_mutation(&claim, &integration_id, MutationState::Uncertain)
        .await
        .unwrap();
    assert!(matches!(
        integration
            .require_frozen_integration_commit(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    integration
        .require_integration_commit_observer(
            &claim,
            frozen.revision,
            &integration_id,
            &integration_inputs,
        )
        .await
        .unwrap();
    assert!(matches!(
        integration
            .prepare_integration_commit(
                &claim,
                frozen.revision,
                &integration_id,
                &integration_inputs
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    integration
        .observe_mutation(&claim, &integration_id, MutationState::Applied)
        .await
        .unwrap();
    assert!(
        integration
            .require_source_frozen(&claim, frozen.revision)
            .await
            .unwrap()
            .drained
    );
    integration.commit(&json!({})).await.unwrap();
    assert!(
        store
            .mutation(&id("integration-cannot-edit-source"))
            .await
            .unwrap()
            .is_none()
    );

    let mut outputs = batch(&store, &operator, "artifact-output").await;
    let output = id("artifact-process");
    outputs
        .prepare_process(&claim, &output, &worker, &id("fixture-boot"), &json!({}))
        .await
        .unwrap();
    outputs
        .acquire_paths(
            &claim,
            &worker,
            &PathOperation::Process(output.clone()),
            &[PathAccess::new(PathArea::Artifacts, "validation-output".into(), true).unwrap()],
        )
        .await
        .unwrap();
    assert!(
        outputs
            .require_source_frozen(&claim, frozen.revision)
            .await
            .unwrap()
            .drained,
        "read-only source with artifact-only output does not reopen source mutation"
    );
    outputs
        .observe_process(&claim, &output, ProcessState::NotStarted)
        .await
        .unwrap();
    outputs
        .release_paths(&claim, &PathOperation::Process(output))
        .await
        .unwrap();
    outputs.commit(&json!({})).await.unwrap();
    let mut reopen = batch(&store, &operator, "resume").await;
    assert!(matches!(
        reopen.resume_source(&claim, frozen.revision + 1).await,
        Err(DatabaseError::Conflict)
    ));
    let resumed = reopen.resume_source(&claim, frozen.revision).await.unwrap();
    assert!(!resumed.frozen && resumed.revision > frozen.revision);
    assert!(matches!(
        reopen.require_source_frozen(&claim, frozen.revision).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        reopen
            .prepare_mutation(
                &claim,
                &id("corrective-edit"),
                &id("source-write"),
                &json!({})
            )
            .await
            .unwrap()
    );
    reopen
        .observe_mutation(&claim, &id("corrective-edit"), MutationState::NotApplied)
        .await
        .unwrap();
    let next = reopen.freeze_source(&claim).await.unwrap();
    assert!(next.frozen && next.drained && next.revision > resumed.revision);
    let mut foreign = claim.clone();
    foreign.fence = Counter::new(claim.fence.get() + 1);
    assert!(matches!(
        reopen.resume_source(&foreign, next.revision).await,
        Err(DatabaseError::Conflict)
    ));
    reopen.commit(&json!({})).await.unwrap();
    // Actual dispatch recovery retains the freeze until the new owner explicitly captures a
    // fresh frozen generation. Lease expiry alone neither reopens writes nor reuses results.
    let expiring = store
        .renew_claim(&claim, Duration::from_millis(30))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let mut recovery = batch(&store, &operator, "recover-claim").await;
    recovery.reconcile_claim(&expiring, true).await.unwrap();
    recovery.commit(&json!({})).await.unwrap();
    let current = store
        .claim_next(&node, &id("replacement-instance"), Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    assert!(current.fence > claim.fence);
    let mut replacement = batch(&store, &operator, "capture-new-freeze").await;
    assert!(matches!(
        replacement.require_source_mutable(&current).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        replacement.resume_source(&current, next.revision).await,
        Err(DatabaseError::Conflict)
    ));
    let captured = replacement.freeze_source(&current).await.unwrap();
    assert!(captured.frozen && captured.drained && captured.revision > next.revision);
    assert_eq!(captured.dispatch_fence, current.fence);
    assert!(matches!(
        replacement
            .require_source_frozen(&current, next.revision)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        replacement.freeze_source(&claim).await,
        Err(DatabaseError::Conflict)
    ));
    replacement
        .resume_source(&current, captured.revision)
        .await
        .unwrap();
    replacement.commit(&json!({})).await.unwrap();
    let uncertain_assignment = AssignmentId::new("uncertain-assignment").unwrap();
    let mut pending_setup = batch(&store, &operator, "pending-assignment").await;
    pending_setup
        .put(
            "assignment",
            &id(uncertain_assignment.as_str()),
            Some(&project),
            None,
            None,
            &json!({}),
        )
        .await
        .unwrap();
    pending_setup
        .enqueue_dispatch(&uncertain_assignment, &project, &node, &json!({}))
        .await
        .unwrap();
    pending_setup.commit(&json!({})).await.unwrap();
    let pending_claim = store
        .claim_next(&node, &id("uncertain-instance"), Duration::from_millis(100))
        .await
        .unwrap()
        .unwrap();
    let pending_mutation = id("uncertain-source-mutation");
    let mut pending = batch(&store, &operator, "retain-uncertain").await;
    pending
        .prepare_mutation(
            &pending_claim,
            &pending_mutation,
            &id("source-write"),
            &json!({}),
        )
        .await
        .unwrap();
    pending
        .observe_mutation(&pending_claim, &pending_mutation, MutationState::Uncertain)
        .await
        .unwrap();
    let uncertain_process = id("uncertain-source-process");
    pending
        .prepare_process(
            &pending_claim,
            &uncertain_process,
            &worker,
            &id("fixture-boot"),
            &json!({}),
        )
        .await
        .unwrap();
    pending
        .acquire_paths(
            &pending_claim,
            &worker,
            &PathOperation::Process(uncertain_process.clone()),
            &[PathAccess::new(PathArea::Workspace, "held-source.rs".into(), false).unwrap()],
        )
        .await
        .unwrap();
    pending
        .observe_process(
            &pending_claim,
            &uncertain_process,
            ProcessState::CancellationRequested,
        )
        .await
        .unwrap();
    let held = pending.freeze_source(&pending_claim).await.unwrap();
    assert!(held.frozen && !held.drained);
    pending.commit(&json!({})).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    // A late original mutation observation is allowed, but does not prove the independent
    // uncertain source process or its affected paths stopped.
    let mut late_observation = batch(&store, &operator, "late-observation").await;
    late_observation
        .observe_mutation(&pending_claim, &pending_mutation, MutationState::Applied)
        .await
        .unwrap();
    late_observation.commit(&json!({})).await.unwrap();
    let mut denied_recovery = batch(&store, &operator, "deny-uncertain-recovery").await;
    assert!(matches!(
        denied_recovery.reconcile_claim(&pending_claim, true).await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        denied_recovery
            .resume_source(&pending_claim, held.revision)
            .await,
        Err(DatabaseError::Conflict)
    ));
    drop(denied_recovery);
    assert!(
        store
            .claim_next(
                &node,
                &id("cannot-adopt-uncertain"),
                Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .mutation(&pending_mutation)
            .await
            .unwrap()
            .unwrap()
            .state,
        MutationState::Applied
    );
    assert_eq!(
        store
            .process(&uncertain_process)
            .await
            .unwrap()
            .unwrap()
            .state,
        ProcessState::CancellationRequested
    );
    drop(completions);
    store.close().await;
    drop(store);
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
