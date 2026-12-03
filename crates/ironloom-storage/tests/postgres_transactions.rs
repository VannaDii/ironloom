use ironloom_core::{
    ActorId, CommandCleanupReceipt, CommandExecutionFacts, CommandId, CommandPayloadExit,
    CommandProcessIdentity, CommandStopCause, CommandStopTrigger, CommandStreamError,
    CommandStreamState, ConversationId, Counter, LinuxCommandScope, OperatorId, ProjectId,
};
use ironloom_storage::factory::{CommandClaim, FactoryStore, StoredCommand, StoredCommandData};
use ironloom_storage::postgres::{DatabaseError, Operation, Store};
use serde_json::json;
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::str::FromStr;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
async fn concurrent_bootstrap_idempotency_sessions_and_rollback_survive_reconnect() {
    let url = std::env::var("IRONLOOM_TEST_DATABASE_URL").expect("explicit fixture server");
    let options = sqlx::postgres::PgConnectOptions::from_str(&url)
        .unwrap()
        .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let database = format!("ironloom_fixture_{}", uuid::Uuid::new_v4().simple());
    // The identifier contains only this fixed prefix and UUID hex, never request input.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options.database(&database))
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    let installation = ActorId::new("installation-fixture").unwrap();
    store
        .initialize(&installation, b"fixture-bootstrap-token")
        .await
        .unwrap();
    assert!(matches!(
        store.initialize(&installation, b"replacement-token").await,
        Err(DatabaseError::Conflict)
    ));
    let alice = OperatorId::new("alice").unwrap();
    let bob = OperatorId::new("bob").unwrap();
    store
        .register_local(&alice, "alice", "fixture-password-hash-a")
        .await
        .unwrap();
    store
        .register_local(&bob, "bob", "fixture-password-hash-b")
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        store.redeem_bootstrap(&alice, b"fixture-bootstrap-token"),
        store.redeem_bootstrap(&bob, b"fixture-bootstrap-token")
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let (_, winner, ready) = store.installation().await.unwrap();
    let winner = winner.unwrap();
    assert!(!ready);
    store.bootstrap_grants_ready(&winner).await.unwrap();
    assert!(
        !store
            .setup_token_valid(b"fixture-bootstrap-token")
            .await
            .unwrap()
    );
    let session = ActorId::new("session-1").unwrap();
    store
        .save_session(
            &session,
            &alice,
            b"opaque-session",
            b"csrf-proof",
            "local",
            300,
        )
        .await
        .unwrap();
    assert!(
        store
            .session(b"opaque-session", None)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .session(b"opaque-session", Some(b"wrong-proof"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .session(b"opaque-session", Some(b"csrf-proof"))
            .await
            .unwrap()
            .is_some()
    );
    store.revoke_session(&session, &alice).await.unwrap();
    assert!(
        store
            .session(b"opaque-session", None)
            .await
            .unwrap()
            .is_none()
    );
    // Installation setup has durable replay and CAS before any project/conversation exists.
    let setup_scope = ActorId::new("installation-fixture").unwrap();
    let setup_id = CommandId::new("initial-setup").unwrap();
    let setup_payload = json!({"lesson_handling":"project_only"});
    let Operation::Write(mut setup) = store
        .begin(&alice, &setup_id, &setup_payload, &setup_scope)
        .await
        .unwrap()
    else {
        panic!("new setup");
    };
    setup
        .put(
            "configuration",
            &setup_scope,
            None,
            None,
            None,
            &setup_payload,
        )
        .await
        .unwrap();
    (*setup).commit(&json!({"revision":"1"})).await.unwrap();
    assert!(matches!(
        store
            .begin(&alice, &setup_id, &setup_payload, &setup_scope)
            .await
            .unwrap(),
        Operation::Replay(_)
    ));
    let Operation::Write(mut stale) = store
        .begin(
            &alice,
            &CommandId::new("stale-setup").unwrap(),
            &json!({}),
            &setup_scope,
        )
        .await
        .unwrap()
    else {
        panic!("new setup");
    };
    assert!(matches!(
        stale
            .put("configuration", &setup_scope, None, None, None, &json!({}))
            .await,
        Err(DatabaseError::Conflict)
    ));
    drop(stale);
    let setup_record = store
        .get("configuration", &setup_scope)
        .await
        .unwrap()
        .unwrap();
    assert!(setup_record.project.is_none());
    assert_eq!(setup_record.revision, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ironloom.projects")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ironloom.conversations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    // Exercise the public command port, not just the concrete transaction helper.
    let stored = StoredCommand::new(StoredCommandData {
        operator_id: alice.clone(),
        command_id: CommandId::new("installation-port-command").unwrap(),
        conversation_id: None,
        project_id: None,
        payload_hash: ActorId::new("setup-fingerprint").unwrap(),
        receipt: json!({"revision":"1"}),
        first_event: None,
    })
    .unwrap();
    assert_eq!(
        store.commit_command(stored.clone()).await.unwrap(),
        CommandClaim::New
    );
    assert_eq!(
        store.commit_command(stored.clone()).await.unwrap(),
        CommandClaim::Existing
    );
    let mut changed: StoredCommandData =
        serde_json::from_value(serde_json::to_value(&stored).unwrap()).unwrap();
    changed.payload_hash = ActorId::new("changed-fingerprint").unwrap();
    assert_eq!(
        store
            .commit_command(StoredCommand::new(changed).unwrap())
            .await
            .unwrap(),
        CommandClaim::Conflict
    );
    let scope = ActorId::new("project-fixture").unwrap();
    let project = ProjectId::new(scope.as_str()).unwrap();
    let command = CommandId::new("create-project").unwrap();
    let payload = json!({"create":"project"});
    let Operation::Write(mut batch) = store
        .begin(&alice, &command, &payload, &scope)
        .await
        .unwrap()
    else {
        panic!("new command expected")
    };
    batch
        .create_project(&project, "Fixture project", None)
        .await
        .unwrap();
    batch
        .put(
            "configuration",
            &scope,
            Some(&project),
            None,
            None,
            &json!({"value":1}),
        )
        .await
        .unwrap();
    (*batch).commit(&json!({"created":true})).await.unwrap();
    let Operation::Replay(receipt) = store
        .begin(&alice, &command, &payload, &scope)
        .await
        .unwrap()
    else {
        panic!("replay expected")
    };
    assert_eq!(receipt, json!({"created":true}));
    assert!(matches!(
        store
            .begin(&alice, &command, &json!({"create":"different"}), &scope)
            .await,
        Err(DatabaseError::Conflict)
    ));
    let conversation = ConversationId::new("empty-conversation").unwrap();
    let creation_id = CommandId::new("create-empty-conversation").unwrap();
    let creation_payload = json!({"project_id":project,"create_conversation":true});
    let empty_snapshot = json!({"session":{"conversation_id":conversation,"active_turn_id":null,"project_id":project,"archived":false,"last_human_interaction_ms":"1"},"cursor":{"conversation_id":conversation,"sequence":"0"},"revision":"1","execution_state":null,"plan":null,"approval":null,"pending_questions":[],"budget":null,"active_assignment_id":null});
    let Operation::Write(mut creation) = store
        .begin(&alice, &creation_id, &creation_payload, &scope)
        .await
        .unwrap()
    else {
        panic!("new conversation");
    };
    creation
        .create_conversation(&conversation, &project)
        .await
        .unwrap();
    creation
        .put(
            "snapshot",
            &ActorId::new(conversation.as_str()).unwrap(),
            Some(&project),
            None,
            None,
            &empty_snapshot,
        )
        .await
        .unwrap();
    (*creation).commit(&empty_snapshot).await.unwrap();
    assert!(
        store
            .events(&conversation, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let Operation::Replay(replayed) = store
        .begin(&alice, &creation_id, &creation_payload, &scope)
        .await
        .unwrap()
    else {
        panic!("creation replay");
    };
    assert_eq!(replayed, empty_snapshot);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ironloom.outbox")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let stored = StoredCommand::new(StoredCommandData {
        operator_id: alice.clone(),
        command_id: CommandId::new("empty-conversation-port-command").unwrap(),
        conversation_id: Some(conversation.clone()),
        project_id: Some(project.clone()),
        payload_hash: ActorId::new("empty-fingerprint").unwrap(),
        receipt: empty_snapshot,
        first_event: None,
    })
    .unwrap();
    assert_eq!(
        store.commit_command(stored).await.unwrap(),
        CommandClaim::New
    );
    assert!(
        store
            .events(&conversation, 0, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let Operation::Write(mut first_event) = store
        .begin(
            &alice,
            &CommandId::new("first-real-event").unwrap(),
            &json!({}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("new event");
    };
    assert_eq!(first_event.next_sequence(&conversation).await.unwrap(), 1);
    drop(first_event);
    for (command, wrong_project, wrong_assignment) in [
        (
            "wrong-project",
            Some(ProjectId::new("other-project").unwrap()),
            None,
        ),
        (
            "wrong-assignment",
            Some(project.clone()),
            Some(ActorId::new("other-assignment").unwrap()),
        ),
    ] {
        let Operation::Write(mut mutation) = store
            .begin(
                &alice,
                &CommandId::new(command).unwrap(),
                &json!({}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("new mismatch command");
        };
        assert!(matches!(
            mutation
                .put(
                    "configuration",
                    &scope,
                    wrong_project.as_ref(),
                    wrong_assignment.as_ref(),
                    Some(1),
                    &json!({"value":"must-not-change"})
                )
                .await,
            Err(DatabaseError::Conflict)
        ));
        drop(mutation);
        let unchanged = store.get("configuration", &scope).await.unwrap().unwrap();
        assert_eq!(unchanged.revision, 1);
        assert_eq!(unchanged.project.as_ref(), Some(&project));
        assert_eq!(unchanged.body, json!({"value":1}));
    }
    let abandoned = CommandId::new("abandoned-change").unwrap();
    let Operation::Write(mut batch) = store
        .begin(&alice, &abandoned, &json!({}), &scope)
        .await
        .unwrap()
    else {
        panic!("new command expected")
    };
    batch
        .put(
            "configuration",
            &scope,
            Some(&project),
            None,
            Some(1),
            &json!({"value":2}),
        )
        .await
        .unwrap();
    drop(batch);
    assert_eq!(
        store
            .get("configuration", &scope)
            .await
            .unwrap()
            .unwrap()
            .body,
        json!({"value":1})
    );
    let (_, same_winner, grants) = store.installation().await.unwrap();
    assert_eq!(same_winner, Some(winner.clone()));
    assert!(grants);
    // Claims are node-local and instance-fenced; an expired lease is not process termination.
    let node = ironloom_core::NodeId::new("dispatch-node").unwrap();
    store
        .enroll_node(
            ironloom_storage::factory::NodeEnrollment::new(
                ironloom_storage::factory::NodeEnrollmentData {
                    installation_id: ironloom_core::InstallationId::new(installation.as_str())
                        .unwrap(),
                    node_id: node.clone(),
                    host_id: ironloom_core::HostId::new("dispatch-host").unwrap(),
                    approved_by: winner.clone(),
                    public_key: ActorId::new("fixture-public-key").unwrap(),
                    key_access_ref: ironloom_core::CredentialId::new("fixture-key-reference")
                        .unwrap(),
                    protocol_revision: ironloom_core::Counter::new(1),
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let assignment = ironloom_core::AssignmentId::new("dispatch-assignment").unwrap();
    let lesson = ironloom_storage::factory::Lesson::new(ironloom_storage::factory::LessonData {
        lesson_id: ironloom_core::LessonId::new("lesson-local").unwrap(),
        revision: ironloom_core::Counter::new(1),
        origin_project: project.clone(),
        origin_assignment: assignment.clone(),
        source: ActorId::new("source-reference").unwrap(),
        scope: ironloom_storage::factory::RecordScope::Project,
        content: "Apply locally now".into(),
    })
    .unwrap();
    store.save_lesson(lesson.clone()).await.unwrap();
    let rows = store
        .lesson_rows(&project, None, None, None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.assignment.as_ref(), Some(&assignment));
    assert_eq!(
        serde_json::from_value::<ironloom_storage::factory::Lesson>(rows[0].1.body.clone())
            .unwrap(),
        lesson
    );
    let mut restricted = (*lesson).clone();
    restricted.lesson_id = ironloom_core::LessonId::new("lesson-restricted").unwrap();
    restricted.scope = ironloom_storage::factory::RecordScope::Assignment;
    store
        .save_lesson(ironloom_storage::factory::Lesson::new(restricted).unwrap())
        .await
        .unwrap();
    assert_eq!(
        store
            .lesson_rows(&project, None, None, None, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store
            .lesson_rows(
                &project,
                Some(&ironloom_core::AssignmentId::new("another-assignment").unwrap()),
                None,
                None,
                10
            )
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .lesson_rows(
                &project,
                None,
                Some(&ironloom_storage::factory::RecordScope::Project),
                None,
                10
            )
            .await
            .unwrap()
            .len(),
        1
    );
    let instance_a = ActorId::new("instance-a").unwrap();
    let instance_b = ActorId::new("instance-b").unwrap();
    let lease_duration = std::time::Duration::from_secs(30);
    let Operation::Write(mut queued) = store
        .begin(
            &alice,
            &CommandId::new("queue-dispatch").unwrap(),
            &json!({"fixture":"dispatch"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh dispatch command");
    };
    queued
        .enqueue_dispatch(
            &assignment,
            &project,
            &node,
            &json!({"fixture":"scripted-role"}),
        )
        .await
        .unwrap();
    (*queued).commit(&json!({"queued":true})).await.unwrap();
    assert!(
        store
            .claim_next(
                &ironloom_core::NodeId::new("another-node").unwrap(),
                &instance_a,
                lease_duration
            )
            .await
            .unwrap()
            .is_none()
    );
    let (first, second) = tokio::join!(
        store.claim_next(&node, &instance_a, lease_duration),
        store.claim_next(&node, &instance_b, lease_duration)
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(
        usize::from(first.is_some()) + usize::from(second.is_some()),
        1
    );
    let claim = first.or(second).unwrap();
    assert_eq!(claim.fence.get(), 1);
    let renewed = store.renew_claim(&claim, lease_duration).await.unwrap();
    assert!(renewed.expires_at_ms >= claim.expires_at_ms);
    let mut forged = claim.clone();
    forged.instance = ActorId::new("different-instance").unwrap();
    assert!(matches!(
        store.renew_claim(&forged, lease_duration).await,
        Err(DatabaseError::Conflict)
    ));
    use ironloom_storage::postgres::requests::InferenceState;
    let inference = ironloom_core::InferenceId::new("execution-request").unwrap();
    let request_worker = ironloom_core::WorkerId::new("execution-worker").unwrap();
    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/contracts/decode.json")).unwrap();
    let mut request = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "role-and-tool-roundtrip")
        .unwrap()["input"]
        .clone();
    request["assignment_id"] = json!(assignment);
    request["worker_id"] = json!(request_worker);
    request["inference_id"] = json!(inference);
    for (name, new) in [
        ("prepare-inference", true),
        ("replay-inference-identity", false),
    ] {
        let Operation::Write(mut batch) = store
            .begin(
                &alice,
                &CommandId::new(name).unwrap(),
                &json!({"fixture":name}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("new inference fixture")
        };
        assert_eq!(
            batch
                .prepare_inference(&claim, &request_worker, &inference, &request)
                .await
                .unwrap(),
            new
        );
        if new {
            batch
                .observe_inference(&claim, &inference, InferenceState::Running, None)
                .await
                .unwrap();
        }
        (*batch).commit(&json!({"prepared":new})).await.unwrap();
    }
    let Operation::Write(mut changed) = store
        .begin(
            &alice,
            &CommandId::new("changed-inference-payload").unwrap(),
            &json!({"fixture":"changed"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("new conflict fixture")
    };
    let mut changed_request = request.clone();
    changed_request["controls"]["max_output_tokens"] = json!("999");
    assert!(matches!(
        changed
            .prepare_inference(&claim, &request_worker, &inference, &changed_request)
            .await,
        Err(DatabaseError::Conflict)
    ));
    drop(changed);
    use ironloom_storage::postgres::paths::{PathAccess, PathArea, PathOperation};
    let worker = ironloom_core::WorkerId::new("path-worker").unwrap();
    for id in ["path-process-a", "path-process-b"] {
        let Operation::Write(mut prepared) = store
            .begin(
                &alice,
                &CommandId::new(format!("prepare-{id}")).unwrap(),
                &json!({"fixture":id}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh paths intent")
        };
        prepared
            .prepare_process(
                &claim,
                &ActorId::new(id).unwrap(),
                &worker,
                &ActorId::new("fixture-boot").unwrap(),
                &json!({"fixture":id}),
            )
            .await
            .unwrap();
        (*prepared).commit(&json!({"prepared":true})).await.unwrap();
    }
    async fn try_paths(
        store: &Store,
        operator: &OperatorId,
        claim: &ironloom_storage::postgres::dispatch::DispatchLease,
        worker: &ironloom_core::WorkerId,
        id: &str,
        path: PathAccess,
    ) -> bool {
        let Operation::Write(mut batch) = store
            .begin(
                operator,
                &CommandId::new(id).unwrap(),
                &json!({"fixture":id}),
                &ActorId::new(id).unwrap(),
            )
            .await
            .unwrap()
        else {
            panic!("fresh path command")
        };
        match batch
            .acquire_paths(
                claim,
                worker,
                &PathOperation::Process(ActorId::new(id).unwrap()),
                &[path],
            )
            .await
        {
            Ok(()) => {
                (*batch).commit(&json!({"owned":true})).await.unwrap();
                true
            }
            Err(DatabaseError::Conflict) => false,
            Err(error) => panic!("unexpected path failure: {error}"),
        }
    }
    let (a, b) = tokio::join!(
        try_paths(
            &store,
            &alice,
            &claim,
            &worker,
            "path-process-a",
            PathAccess::new(PathArea::Workspace, "src".into(), true).unwrap()
        ),
        try_paths(
            &store,
            &alice,
            &claim,
            &worker,
            "path-process-b",
            PathAccess::new(PathArea::Workspace, "src/file".into(), false).unwrap()
        )
    );
    assert_ne!(
        a, b,
        "overlapping directory/file operations cannot both acquire ownership"
    );
    for id in ["path-process-a", "path-process-b"] {
        let Operation::Write(mut batch) = store
            .begin(
                &alice,
                &CommandId::new(format!("release-running-{id}")).unwrap(),
                &json!({"fixture":id}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh release")
        };
        assert!(matches!(
            batch
                .release_paths(&claim, &PathOperation::Process(ActorId::new(id).unwrap()))
                .await,
            Err(DatabaseError::Conflict)
        ));
    }
    use ironloom_storage::postgres::processes::ProcessState;
    let owned_process = ActorId::new("owned-blocked-command").unwrap();
    let boot = ActorId::new("original-kernel-boot").unwrap();
    let launch = json!({"tool_call_id":"original-call","argv":["/bin/true"]});
    for (name, fresh) in [("process-intent", true), ("process-intent-replay", false)] {
        let Operation::Write(mut batch) = store
            .begin(
                &alice,
                &CommandId::new(name).unwrap(),
                &json!({"fixture":name}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh process observation")
        };
        assert_eq!(
            batch
                .prepare_process(&claim, &owned_process, &worker, &boot, &launch)
                .await
                .unwrap(),
            fresh
        );
        (*batch).commit(&json!({"prepared":fresh})).await.unwrap();
    }
    let Operation::Write(mut scoped) = store
        .begin(
            &alice,
            &CommandId::new("original-cgroup").unwrap(),
            &json!({}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh scope")
    };
    let command_scope = LinuxCommandScope {
        boot: boot.clone(),
        operation: owned_process.clone(),
        kernel_id: Counter::new(42),
    };
    assert!(
        scoped
            .process_scope(&claim, &owned_process, &command_scope)
            .await
            .unwrap()
    );
    assert!(
        !scoped
            .process_scope(&claim, &owned_process, &command_scope)
            .await
            .unwrap()
    );
    let mut foreign_scope = command_scope.clone();
    foreign_scope.kernel_id = Counter::new(43);
    assert!(matches!(
        scoped
            .process_scope(&claim, &owned_process, &foreign_scope)
            .await,
        Err(DatabaseError::Conflict)
    ));
    (*scoped).commit(&json!({"scope":true})).await.unwrap();
    let pending = store.process(&owned_process).await.unwrap().unwrap();
    assert_eq!(pending.state, ProcessState::Prepared);
    assert!(pending.pid.is_none());
    assert_eq!(pending.launch, launch);
    sqlx::query("UPDATE ironloom.dispatch SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE assignment_id=$1").bind(assignment.as_str()).execute(&pool).await.unwrap();
    assert!(matches!(
        store.renew_claim(&claim, lease_duration).await,
        Err(DatabaseError::Conflict)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM ironloom.file_owners WHERE assignment_id=$1"
        )
        .bind(assignment.as_str())
        .fetch_one(&pool)
        .await
        .unwrap(),
        1,
        "lease expiry never releases path ownership"
    );
    // A child may exist when the lease expires before its PID observation commits.
    // Persisting that original identity is legal, while releasing its command remains fenced.
    let Operation::Write(mut observed) = store
        .begin(
            &alice,
            &CommandId::new("expired-process-identity").unwrap(),
            &json!({"fixture":"observed"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh observation")
    };
    observed
        .process_started(
            &claim,
            &owned_process,
            &CommandProcessIdentity::Linux {
                boot: boot.clone(),
                pid: 4242,
                start: ironloom_core::Counter::new(9876),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        observed
            .process_stage(
                &forged,
                &owned_process,
                &CommandProcessIdentity::Linux {
                    boot: boot.clone(),
                    pid: 4243,
                    start: ironloom_core::Counter::new(9880)
                }
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    observed
        .process_stage(
            &claim,
            &owned_process,
            &CommandProcessIdentity::Linux {
                boot: boot.clone(),
                pid: 4243,
                start: ironloom_core::Counter::new(9880),
            },
        )
        .await
        .unwrap();
    observed
        .process_stage(
            &claim,
            &owned_process,
            &CommandProcessIdentity::Linux {
                boot: boot.clone(),
                pid: 4243,
                start: ironloom_core::Counter::new(9880),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        observed
            .process_stage(
                &claim,
                &owned_process,
                &CommandProcessIdentity::Linux {
                    boot: boot.clone(),
                    pid: 4244,
                    start: ironloom_core::Counter::new(9881)
                }
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        observed.require_dispatch(&claim).await,
        Err(DatabaseError::Conflict)
    ));
    (*observed).commit(&json!({"observed":true})).await.unwrap();
    let saved = store.process(&owned_process).await.unwrap().unwrap();
    assert_eq!(saved.pid, Some(4242));
    assert_eq!(
        saved.identity,
        Some(CommandProcessIdentity::Linux {
            boot: boot.clone(),
            pid: 4242,
            start: ironloom_core::Counter::new(9876)
        })
    );
    assert_eq!(
        saved.stage,
        Some(CommandProcessIdentity::Linux {
            boot: boot.clone(),
            pid: 4243,
            start: ironloom_core::Counter::new(9880)
        })
    );
    assert_eq!(saved.boot, boot);
    assert_eq!(saved.instance, claim.instance);
    let Operation::Write(mut stopped) = store
        .begin(
            &alice,
            &CommandId::new("expired-process-stop").unwrap(),
            &json!({"fixture":"stopped"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh stop")
    };
    let mut facts = CommandExecutionFacts::empty();
    facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
        scope: saved.scope.clone().unwrap(),
    });
    assert!(matches!(
        stopped.process_facts(&forged, &owned_process, &facts).await,
        Err(DatabaseError::Conflict)
    ));
    let mut foreign = facts.clone();
    foreign.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
        scope: LinuxCommandScope {
            kernel_id: Counter::new(43),
            ..saved.scope.clone().unwrap()
        },
    });
    assert!(
        matches!(
            stopped
                .process_facts(&claim, &owned_process, &foreign)
                .await,
            Err(DatabaseError::Conflict)
        ),
        "same boot is not exact scope"
    );
    assert!(matches!(
        stopped
            .observe_process(&claim, &owned_process, ProcessState::NotStarted)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        matches!(
            stopped
                .observe_process(&claim, &owned_process, ProcessState::Stopped)
                .await,
            Err(DatabaseError::Conflict)
        ),
        "state cannot fabricate closure"
    );
    assert!(
        stopped
            .process_facts(&claim, &owned_process, &facts)
            .await
            .unwrap()
    );
    assert!(
        !stopped
            .process_facts(&claim, &owned_process, &facts)
            .await
            .unwrap(),
        "original fact replay is silent"
    );
    facts.stdout.state = CommandStreamState::Failed {
        error: CommandStreamError::Read,
    };
    facts.stderr.state = CommandStreamState::Complete;
    assert!(
        stopped
            .process_facts(&claim, &owned_process, &facts)
            .await
            .unwrap()
    );
    assert!(matches!(
        stopped
            .observe_process(&claim, &owned_process, ProcessState::Running)
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(matches!(
        stopped
            .prepare_process(
                &claim,
                &ActorId::new("stale-new-process").unwrap(),
                &worker,
                &boot,
                &launch
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    (*stopped).commit(&json!({"stopped":true})).await.unwrap();
    assert_eq!(
        store.process(&owned_process).await.unwrap().unwrap().state,
        ProcessState::Stopped
    );
    assert!(
        store
            .process(&ActorId::new("stale-new-process").unwrap())
            .await
            .unwrap()
            .is_none()
    );
    for id in ["path-process-a", "path-process-b"] {
        let Operation::Write(mut batch) = store
            .begin(
                &alice,
                &CommandId::new(format!("release-stopped-{id}")).unwrap(),
                &json!({"fixture":id}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh release")
        };
        batch
            .observe_process(&claim, &ActorId::new(id).unwrap(), ProcessState::NotStarted)
            .await
            .unwrap();
        batch
            .release_paths(&claim, &PathOperation::Process(ActorId::new(id).unwrap()))
            .await
            .unwrap();
        (*batch).commit(&json!({"released":true})).await.unwrap();
    }

    assert!(
        store
            .claim_next(&node, &instance_b, lease_duration)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.uncertain_claims(&node, None).await.unwrap().len(), 1);
    sqlx::query("INSERT INTO ironloom.processes(process_id,assignment_id,node_id,fence,os_pid,boot_identity,state,body) VALUES('fixture-process',$1,$2,1,NULL,'fixture-boot','running','{}')").bind(assignment.as_str()).bind(node.as_str()).execute(&pool).await.unwrap();
    for process_stopped in [false, true] {
        if process_stopped {
            sqlx::query(
                "UPDATE ironloom.processes SET state='stopped',body='{\"facts\":{\"stdout\":{\"state\":{\"type\":\"complete\"}},\"stderr\":{\"state\":{\"type\":\"complete\"}}}}' WHERE process_id='fixture-process'",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO ironloom.external_mutations(mutation_id,assignment_id,fence,operation,state,body) VALUES('fixture-mutation',$1,1,'fixture-git','uncertain','{}')").bind(assignment.as_str()).execute(&pool).await.unwrap();
        }
        let Operation::Write(mut recovery) = store
            .begin(
                &alice,
                &CommandId::new(if process_stopped {
                    "blocked-mutation"
                } else {
                    "blocked-process"
                })
                .unwrap(),
                &json!({"fixture":"recovery"}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh recovery command");
        };
        assert!(matches!(
            recovery.reconcile_claim(&claim, true).await,
            Err(DatabaseError::Conflict)
        ));
        drop(recovery);
    }
    sqlx::query("UPDATE ironloom.external_mutations SET state='applied' WHERE mutation_id='fixture-mutation'").execute(&pool).await.unwrap();
    let Operation::Write(mut observation) = store
        .begin(
            &alice,
            &CommandId::new("uncertain-inference").unwrap(),
            &json!({"fixture":"uncertain"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("new observation")
    };
    assert!(
        observation
            .observe_inference(
                &claim,
                &inference,
                InferenceState::Uncertain,
                Some(&json!({"transport":"lost"})),
            )
            .await
            .unwrap()
    );
    assert!(
        !observation
            .observe_inference(
                &claim,
                &inference,
                InferenceState::Uncertain,
                Some(&json!({"transport":"lost"}))
            )
            .await
            .unwrap()
    );
    (*observation)
        .commit(&json!({"uncertain":true}))
        .await
        .unwrap();
    assert_late_inference_cancel(&store, &alice, &scope, &claim, &inference).await;
    let Operation::Write(mut recovery) = store
        .begin(
            &alice,
            &CommandId::new("blocked-inference-recovery").unwrap(),
            &json!({"fixture":"blocked"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("new recovery")
    };
    assert!(matches!(
        recovery.reconcile_claim(&claim, true).await,
        Err(DatabaseError::Conflict)
    ));
    drop(recovery);
    let Operation::Write(mut observation) = store
        .begin(
            &alice,
            &CommandId::new("confirmed-inference-stop").unwrap(),
            &json!({"fixture":"confirmed"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("new observation")
    };
    let mut wrong_owner = claim.clone();
    wrong_owner.instance = ActorId::new("not-the-owner").unwrap();
    assert!(matches!(
        observation
            .observe_inference(
                &wrong_owner,
                &inference,
                InferenceState::TerminationConfirmed,
                None
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    assert!(
        observation
            .observe_inference(
                &claim,
                &inference,
                InferenceState::TerminationConfirmed,
                Some(&json!({"owned_execution":"ended"})),
            )
            .await
            .unwrap()
    );
    assert!(
        !observation
            .observe_inference(
                &claim,
                &inference,
                InferenceState::TerminationConfirmed,
                Some(&json!({"owned_execution":"ended"}))
            )
            .await
            .unwrap()
    );
    (*observation)
        .commit(&json!({"confirmed":true}))
        .await
        .unwrap();
    assert_eq!(
        store
            .inference_record(&inference)
            .await
            .unwrap()
            .unwrap()
            .state,
        InferenceState::TerminationConfirmed
    );
    assert_late_inference_cancel(&store, &alice, &scope, &claim, &inference).await;

    let Operation::Write(mut recovery) = store
        .begin(
            &alice,
            &CommandId::new("reconciled-dispatch").unwrap(),
            &json!({"fixture":"reconciled"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh recovery");
    };
    recovery.reconcile_claim(&claim, true).await.unwrap();
    (*recovery)
        .commit(&json!({"reconciled":true}))
        .await
        .unwrap();
    let replacement = store
        .claim_next(&node, &instance_b, lease_duration)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replacement.fence.get(), 2);
    let Operation::Write(mut repeated) = store
        .begin(
            &alice,
            &CommandId::new("completed-request-does-not-redispatch").unwrap(),
            &json!({"fixture":"no-redispatch"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("new identity check")
    };
    assert!(
        !repeated
            .prepare_inference(&replacement, &request_worker, &inference, &request)
            .await
            .unwrap()
    );
    assert!(matches!(
        repeated
            .observe_inference(&claim, &inference, InferenceState::Running, None)
            .await,
        Err(DatabaseError::Conflict)
    ));
    (*repeated)
        .commit(&json!({"dispatch":false}))
        .await
        .unwrap();

    assert!(matches!(
        store.uncertain_claim(&claim).await,
        Err(DatabaseError::Conflict)
    ));
    let Operation::Write(mut stale) = store
        .begin(
            &alice,
            &CommandId::new("stale-fenced-write").unwrap(),
            &json!({"fixture":"stale"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh stale attempt");
    };
    assert!(matches!(
        stale.require_claim(&claim).await,
        Err(DatabaseError::Conflict)
    ));
    drop(stale);
    let Operation::Write(mut finished) = store
        .begin(
            &alice,
            &CommandId::new("finish-fenced-dispatch").unwrap(),
            &json!({"fixture":"finish"}),
            &scope,
        )
        .await
        .unwrap()
    else {
        panic!("fresh finish");
    };
    finished.finish_claim(&replacement).await.unwrap();
    (*finished).commit(&json!({"finished":true})).await.unwrap();
    assert!(
        store
            .claim_next(&node, &instance_a, lease_duration)
            .await
            .unwrap()
            .is_none()
    );
    assert_original_scope_settlement_after_owner_loss(
        &store,
        &pool,
        &alice,
        &project,
        &node,
        &instance_a,
    )
    .await;
    store.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

// Historical exact closure settles only original resources, independently from expired authority.
async fn assert_original_scope_settlement_after_owner_loss(
    store: &Store,
    pool: &sqlx::PgPool,
    operator: &OperatorId,
    project: &ProjectId,
    node: &ironloom_core::NodeId,
    instance: &ActorId,
) {
    use ironloom_storage::postgres::{
        paths::{PathAccess, PathArea, PathOperation},
        processes::ProcessState,
    };
    let worker = ironloom_core::WorkerId::new("mac-owner-worker").unwrap();
    let boot = ActorId::new("mac-owner-boot").unwrap();
    let root = CommandProcessIdentity::Linux {
        boot: boot.clone(),
        pid: 6000,
        start: Counter::new(11000),
    };
    let payload = CommandProcessIdentity::Linux {
        boot: boot.clone(),
        pid: 6001,
        start: Counter::new(11001),
    };
    for loss in ["expired", "lost"] {
        let assignment = ironloom_core::AssignmentId::new(format!("mac-owner-{loss}")).unwrap();
        let key = ActorId::new(format!("mac-process-{loss}")).unwrap();
        let body = json!({"fixture":loss});
        let Operation::Write(mut queued) = store
            .begin(
                operator,
                &CommandId::new(format!("mac-queue-{loss}")).unwrap(),
                &body,
                &key,
            )
            .await
            .unwrap()
        else {
            panic!("fresh queue")
        };
        queued
            .enqueue_dispatch(&assignment, project, node, &body)
            .await
            .unwrap();
        (*queued).commit(&body).await.unwrap();
        let claim = store
            .claim_next(node, instance, std::time::Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.assignment_id, assignment);
        let Operation::Write(mut launched) = store
            .begin(
                operator,
                &CommandId::new(format!("mac-stage-{loss}")).unwrap(),
                &body,
                &key,
            )
            .await
            .unwrap()
        else {
            panic!("fresh stage")
        };
        assert!(
            launched
                .prepare_process(&claim, &key, &worker, &boot, &body)
                .await
                .unwrap()
        );
        let command_scope = LinuxCommandScope {
            boot: boot.clone(),
            operation: key.clone(),
            kernel_id: Counter::new(100),
        };
        launched
            .process_scope(&claim, &key, &command_scope)
            .await
            .unwrap();
        for created in [false, true] {
            let early = ActorId::new(format!("pre-root-stop-{loss}-{created}")).unwrap();
            launched
                .prepare_process(&claim, &early, &worker, &boot, &body)
                .await
                .unwrap();
            launched
                .request_process_stop(&claim, &early, CommandStopCause::Cancellation)
                .await
                .unwrap();
            if created {
                let early_scope = LinuxCommandScope {
                    boot: boot.clone(),
                    operation: early.clone(),
                    kernel_id: Counter::new(101),
                };
                launched
                    .process_scope(&claim, &early, &early_scope)
                    .await
                    .unwrap();
                // Actual scope exists, but cancellation wins its durable root-write race.
                launched
                    .process_started(&claim, &early, &root)
                    .await
                    .unwrap();
                launched
                    .process_stage(&claim, &early, &payload)
                    .await
                    .unwrap();
                assert!(matches!(
                    launched.request_process_release(&claim, &early).await,
                    Err(DatabaseError::Conflict)
                ));
                let mut closed = CommandExecutionFacts::empty();
                closed.closure =
                    Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope: early_scope });
                closed.stdout.state = CommandStreamState::Complete;
                closed.stderr.state = CommandStreamState::Complete;
                launched
                    .process_facts(&claim, &early, &closed)
                    .await
                    .unwrap();
            } else {
                launched
                    .observe_process(&claim, &early, ProcessState::NotStarted)
                    .await
                    .unwrap();
                assert!(matches!(
                    launched.process_started(&claim, &early, &root).await,
                    Err(DatabaseError::Conflict)
                ));
                let mut no_scope = CommandExecutionFacts::empty();
                no_scope.stdout.state = CommandStreamState::Complete;
                no_scope.stderr.state = CommandStreamState::Complete;
                no_scope.physical_stop = Some(CommandStopTrigger {
                    cause: CommandStopCause::Cancellation,
                    order: Counter::new(1),
                });
                launched
                    .process_facts(&claim, &early, &no_scope)
                    .await
                    .unwrap();
            }
        }
        let identityless = ActorId::new(format!("helper-no-identity-{loss}")).unwrap();
        launched
            .prepare_process(&claim, &identityless, &worker, &boot, &body)
            .await
            .unwrap();
        launched
            .acquire_paths(
                &claim,
                &worker,
                &PathOperation::Process(identityless.clone()),
                &[
                    PathAccess::new(PathArea::Artifacts, format!("identityless-{loss}"), true)
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        let mut reaped_without_identity = CommandExecutionFacts::empty();
        reaped_without_identity.closure =
            Some(CommandCleanupReceipt::ScopeNotCreated { helper: None });
        assert!(
            launched
                .process_facts(&claim, &identityless, &reaped_without_identity)
                .await
                .unwrap()
        );
        assert!(
            !launched
                .process_facts(&claim, &identityless, &reaped_without_identity)
                .await
                .unwrap()
        );
        assert!(
            launched
                .release_paths(&claim, &PathOperation::Process(identityless.clone()))
                .await
                .unwrap()
        );
        assert!(matches!(
            launched.process_started(&claim, &identityless, &root).await,
            Err(DatabaseError::Conflict)
        ));
        reaped_without_identity.stdout.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        reaped_without_identity.stderr.state = CommandStreamState::Complete;
        launched
            .process_facts(&claim, &identityless, &reaped_without_identity)
            .await
            .unwrap();
        let no_scope = ActorId::new(format!("helper-never-requested-{loss}")).unwrap();
        launched
            .prepare_process(&claim, &no_scope, &worker, &boot, &body)
            .await
            .unwrap();
        let mac_helper = CommandProcessIdentity::Mac {
            boot: boot.clone(),
            pid: 7000,
            birth_absolute: Counter::new(12000),
        };
        launched
            .process_started(&claim, &no_scope, &mac_helper)
            .await
            .unwrap();
        launched
            .acquire_paths(
                &claim,
                &worker,
                &PathOperation::Process(no_scope.clone()),
                &[PathAccess::new(PathArea::Artifacts, format!("no-scope-{loss}"), true).unwrap()],
            )
            .await
            .unwrap();
        let mut reaped = CommandExecutionFacts::empty();
        reaped.closure = Some(CommandCleanupReceipt::ScopeNotCreated {
            helper: Some(mac_helper.clone()),
        });
        assert!(
            launched
                .process_facts(&claim, &no_scope, &reaped)
                .await
                .unwrap()
        );
        assert!(
            !launched
                .process_facts(&claim, &no_scope, &reaped)
                .await
                .unwrap()
        );
        assert!(
            launched
                .release_paths(&claim, &PathOperation::Process(no_scope.clone()))
                .await
                .unwrap()
        );
        reaped.stdout.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        reaped.stderr.state = CommandStreamState::Complete;
        launched
            .process_facts(&claim, &no_scope, &reaped)
            .await
            .unwrap();
        let mac_key = ActorId::new(format!("mac-best-effort-{loss}")).unwrap();
        let mac_payload = CommandProcessIdentity::Mac {
            boot: boot.clone(),
            pid: 7001,
            birth_absolute: Counter::new(12001),
        };
        launched
            .prepare_process(&claim, &mac_key, &worker, &boot, &body)
            .await
            .unwrap();
        launched
            .process_started(&claim, &mac_key, &mac_helper)
            .await
            .unwrap();
        launched
            .process_stage(&claim, &mac_key, &mac_payload)
            .await
            .unwrap();
        launched
            .acquire_paths(
                &claim,
                &worker,
                &PathOperation::Process(mac_key.clone()),
                &[
                    PathAccess::new(PathArea::Artifacts, format!("best-effort-{loss}"), true)
                        .unwrap(),
                ],
            )
            .await
            .unwrap();
        assert!(
            launched
                .request_process_release(&claim, &mac_key)
                .await
                .unwrap()
        );
        launched.process_started(&claim, &key, &root).await.unwrap();
        launched
            .process_stage(&claim, &key, &payload)
            .await
            .unwrap();
        launched
            .acquire_paths(
                &claim,
                &worker,
                &PathOperation::Process(key.clone()),
                &[PathAccess::new(PathArea::Workspace, "mac-owned".into(), true).unwrap()],
            )
            .await
            .unwrap();
        assert!(
            launched
                .request_process_release(&claim, &key)
                .await
                .unwrap()
        );
        assert!(
            !launched
                .request_process_release(&claim, &key)
                .await
                .unwrap(),
            "release cannot be resent"
        );
        (*launched).commit(&body).await.unwrap();
        if loss == "expired" {
            sqlx::query("UPDATE ironloom.dispatch SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE assignment_id=$1").bind(assignment.as_str()).execute(pool).await.unwrap();
        } else {
            store.uncertain_claim(&claim).await.unwrap();
        }
        let Operation::Write(mut observed) = store
            .begin(
                operator,
                &CommandId::new(format!("mac-observe-{loss}")).unwrap(),
                &body,
                &key,
            )
            .await
            .unwrap()
        else {
            panic!("fresh observation")
        };
        assert!(
            !observed
                .request_process_release(&claim, &key)
                .await
                .unwrap(),
            "expiry cannot permit resending original release"
        );
        assert!(matches!(
            observed.require_dispatch(&claim).await,
            Err(DatabaseError::Conflict)
        ));
        assert!(
            observed
                .request_process_stop(&claim, &key, CommandStopCause::Cancellation)
                .await
                .unwrap()
        );
        assert!(
            !observed
                .request_process_stop(&claim, &key, CommandStopCause::Cancellation)
                .await
                .unwrap()
        );
        let mut facts = CommandExecutionFacts::empty();
        facts.payload = Some(CommandPayloadExit::Signal { signal: 15 });
        facts.stdout.captured = b"partial".to_vec();
        facts.stdout.total_bytes = Counter::new(7);
        facts.physical_stop = Some(CommandStopTrigger {
            cause: CommandStopCause::Timeout,
            order: Counter::new(1),
        });
        assert!(observed.process_facts(&claim, &key, &facts).await.unwrap());
        (*observed).commit(&body).await.unwrap();
        let partial = store.process(&key).await.unwrap().unwrap();
        assert_eq!(partial.facts.payload, facts.payload);
        assert_eq!(partial.accepted_stops, vec![CommandStopCause::Cancellation]);
        assert_eq!(
            partial.facts.physical_stop.as_ref().unwrap().cause,
            CommandStopCause::Timeout,
            "durable request order cannot rewrite physical cause"
        );
        let Operation::Write(mut settled) = store
            .begin(
                operator,
                &CommandId::new(format!("scope-close-{loss}")).unwrap(),
                &body,
                &key,
            )
            .await
            .unwrap()
        else {
            panic!("fresh closure")
        };
        assert!(matches!(
            settled
                .release_paths(&claim, &PathOperation::Process(key.clone()))
                .await,
            Err(DatabaseError::Conflict)
        ));
        let mut mac_facts = CommandExecutionFacts::empty();
        mac_facts.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
            helper: mac_helper.clone(),
            payload: Some(mac_payload.clone()),
        });
        assert!(
            matches!(
                settled.process_facts(&claim, &mac_key, &mac_facts).await,
                Err(DatabaseError::Conflict)
            ),
            "Mac best-effort release requires joined final collection"
        );
        mac_facts.stdout.state = CommandStreamState::Complete;
        mac_facts.stderr.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        let mut foreign_mac = mac_facts.clone();
        foreign_mac.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
            helper: mac_helper.clone(),
            payload: None,
        });
        assert!(matches!(
            settled.process_facts(&claim, &mac_key, &foreign_mac).await,
            Err(DatabaseError::Conflict)
        ));
        assert!(
            settled
                .process_facts(&claim, &mac_key, &mac_facts)
                .await
                .unwrap()
        );
        assert!(
            !settled
                .process_facts(&claim, &mac_key, &mac_facts)
                .await
                .unwrap()
        );
        assert!(
            settled
                .release_paths(&claim, &PathOperation::Process(mac_key.clone()))
                .await
                .unwrap()
        );
        assert!(
            !settled
                .release_paths(&claim, &PathOperation::Process(mac_key.clone()))
                .await
                .unwrap()
        );
        assert!(
            !settled
                .request_process_release(&claim, &mac_key)
                .await
                .unwrap()
        );
        assert!(matches!(
            settled.require_dispatch(&claim).await,
            Err(DatabaseError::Conflict)
        ));
        facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: command_scope.clone(),
        });
        assert!(settled.process_facts(&claim, &key, &facts).await.unwrap());
        assert!(
            settled
                .release_paths(&claim, &PathOperation::Process(key.clone()))
                .await
                .unwrap(),
            "authenticated closure releases original paths after owner loss"
        );
        assert!(
            !settled
                .release_paths(&claim, &PathOperation::Process(key.clone()))
                .await
                .unwrap()
        );
        (*settled).commit(&body).await.unwrap();
        let closed = store.process(&key).await.unwrap().unwrap();
        assert!(closed.facts.closure.is_some());
        assert!(
            !closed.settled(),
            "committed closure still has pending collection"
        );
        let Operation::Write(mut settled) = store
            .begin(
                operator,
                &CommandId::new(format!("collect-final-{loss}")).unwrap(),
                &body,
                &key,
            )
            .await
            .unwrap()
        else {
            panic!("fresh final collection")
        };
        assert!(
            matches!(
                settled.reconcile_claim(&claim, false).await,
                Err(DatabaseError::Conflict)
            ),
            "actual assignment quiescence rejects closure with Pending streams"
        );
        facts.stdout.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        facts.stderr.state = CommandStreamState::Complete;
        assert!(settled.process_facts(&claim, &key, &facts).await.unwrap());
        assert!(
            !settled
                .request_process_stop(&claim, &key, CommandStopCause::Shutdown)
                .await
                .unwrap(),
            "settled facts cannot be rewritten by late requests"
        );
        let mut conflict = facts.clone();
        conflict.payload = Some(CommandPayloadExit::Code { code: 0 });
        assert!(matches!(
            settled.process_facts(&claim, &key, &conflict).await,
            Err(DatabaseError::Conflict)
        ));
        settled.reconcile_claim(&claim, false).await.unwrap();
        (*settled).commit(&body).await.unwrap();
        let saved = store.process(&key).await.unwrap().unwrap();
        assert_eq!(saved.state, ProcessState::Stopped);
        assert_eq!(saved.facts, facts);
        assert!(saved.settled());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM ironloom.file_owners WHERE assignment_id=$1"
            )
            .bind(assignment.as_str())
            .fetch_one(pool)
            .await
            .unwrap(),
            0
        );
        assert!(
            store
                .claim_next(node, instance, std::time::Duration::from_secs(30))
                .await
                .unwrap()
                .is_none()
        );
    }
}

// Cancellation is an intent, not a replacement for an already persisted execution fact.
async fn assert_late_inference_cancel(
    store: &Store,
    operator: &OperatorId,
    scope: &ActorId,
    claim: &ironloom_storage::postgres::dispatch::DispatchLease,
    inference: &ironloom_core::InferenceId,
) {
    use ironloom_storage::postgres::requests::InferenceState;
    let previous = store.inference_record(inference).await.unwrap().unwrap();
    let command = CommandId::new(format!("late-cancel-{}", previous.state.name())).unwrap();
    let intent = json!({"cancellation_requested":true});
    let Operation::Write(mut batch) = store
        .begin(operator, &command, &intent, scope)
        .await
        .unwrap()
    else {
        panic!("fresh cancellation intent");
    };
    let mut stale = claim.clone();
    stale.instance = ActorId::new("not-the-original-inference-owner").unwrap();
    assert!(matches!(
        batch
            .observe_inference(
                &stale,
                inference,
                InferenceState::CancellationRequested,
                Some(&intent)
            )
            .await,
        Err(DatabaseError::Conflict)
    ));
    batch
        .observe_inference(
            claim,
            inference,
            InferenceState::CancellationRequested,
            Some(&intent),
        )
        .await
        .unwrap();
    (*batch).commit(&intent).await.unwrap();
    let current = store.inference_record(inference).await.unwrap().unwrap();
    assert_eq!(
        current.state, previous.state,
        "late cancellation must preserve execution facts"
    );
    assert_eq!(current.outcome, previous.outcome);
    assert!(matches!(
        store
            .begin(operator, &command, &intent, scope)
            .await
            .unwrap(),
        Operation::Replay(_)
    ));
}
