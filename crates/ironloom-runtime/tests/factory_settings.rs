use ironloom_core::*;
use ironloom_policy::live::{Authority, OpenFga, Relationship};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    authorization::LiveAuthority,
    backend::{BackendInfrastructure, FactoryBackend},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{
        Operation, Store,
        changes::{Change, ChangeCursor, ChangeScope},
    },
    secrets::SecretCipher,
};
use ironloom_test_support::{GrantHook, TestDatabase, TestOpenFga};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
async fn assert_changes(store: &Store, scope: ChangeScope, expected: usize) {
    assert_exact_changes(store, scope, &vec![Change::StateChanged {}; expected]).await;
}
async fn assert_exact_changes(store: &Store, scope: ChangeScope, expected: &[Change]) {
    let rows = store
        .changes(
            &ChangeCursor {
                scope: scope.clone(),
                sequence: 0,
            },
            100,
        )
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| &row.change).collect::<Vec<_>>(),
        expected.iter().collect::<Vec<_>>(),
        "only committed owning changes in {scope:?}: {rows:?}"
    );
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.cursor.scope, scope);
        assert_eq!(row.cursor.sequence, (index + 1) as u64);
    }
}
fn config(command: &str, revision: u64, changes: Value) -> ConfigurationCommand {
    serde_json::from_value(json!({"command_id":command,"project_id":null,"expected_revision":revision.to_string(),"changes":changes})).unwrap()
}
fn edit(
    command: &str,
    revision: u64,
    content: &str,
    assignments: Vec<AssignmentId>,
) -> InstructionCommand {
    InstructionCommand::new(InstructionCommandData {
        command_id: CommandId::new(command).unwrap(),
        project_id: None,
        instruction_id: InstructionId::new("planner").unwrap(),
        expected_revision: Counter::new(revision),
        content: content.into(),
        active_update: if assignments.is_empty() {
            ironloom_process_graph::factory::ActiveInstructionUpdate::PreserveCopies
        } else {
            ironloom_process_graph::factory::ActiveInstructionUpdate::UpdateSelectedCopies
        },
        assignments,
    })
    .unwrap()
}
async fn expired_append_rolls_back(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    scope: &ChangeScope,
    assignment: &AssignmentId,
    url: &str,
) {
    use sqlx::Connection;
    for instruction in [false, true] {
        let name = if instruction {
            "instruction-head-expiry"
        } else {
            "configuration-head-expiry"
        };
        let session_id = id(name);
        let expiry = store
            .save_session(
                &session_id,
                &session.operator_id,
                name.as_bytes(),
                name.as_bytes(),
                "local",
                2,
            )
            .await
            .unwrap();
        let short = AuthenticatedSession::new(AuthenticatedSessionData {
            operator_id: session.operator_id.clone(),
            session_id: session_id.clone(),
            method: LoginMethod::Local,
            expires_at_ms: Counter::new(expiry),
        })
        .unwrap();
        let mut connection = sqlx::PgConnection::connect(url).await.unwrap();
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        let mut held = connection.begin().await.unwrap();
        sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(serde_json::to_string(scope).unwrap())
            .fetch_one(&mut *held)
            .await
            .unwrap();
        let action = async {
            if instruction {
                backend
                    .instruction(
                        short,
                        edit(name, 3, "Expired update", vec![assignment.clone()]),
                    )
                    .await
                    .map(|_| ())
            } else {
                backend
                    .configure(short, config(name, 3, json!({"roles":[]})))
                    .await
                    .map(|_| ())
            }
        };
        let release_after_expiry = async {
            // One wait for the real DB deadline. The row lock holds the actual event append;
            // no recurring readiness/status queries and no production test hook are involved.
            sqlx::query("SELECT pg_sleep(GREATEST(EXTRACT(EPOCH FROM expires_at-clock_timestamp())+0.05,0)::double precision) FROM ironloom.sessions WHERE session_id=$1")
                .bind(session_id.as_str()).execute(&mut *held).await.unwrap();
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')")
                .bind(blocker).fetch_one(&mut *held).await.unwrap();
            assert!(
                blocked,
                "the actual owning append must be waiting on this scope head"
            );
            held.commit().await.unwrap();
        };
        let (result, ()) = tokio::join!(Box::pin(action), release_after_expiry);
        assert!(
            matches!(
                result,
                Err(ServiceError::Authentication(
                    AuthenticationError::Unauthenticated
                ))
            ),
            "expired original {name} must not commit after scope-lock wait: {result:?}"
        );
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
async fn durable_settings_before_projects_and_explicit_copy_updates_keep_revision_authority() {
    let database = TestDatabase::create().await;
    let openfga = TestOpenFga::start(GrantHook::Installed).await;
    let url = database.url();
    let fga = openfga.url();
    let grant_reader = openfga.reader_url();
    let store = Store::connect(&url).await.unwrap();
    let installation = id(&format!("settings-{}", uuid::Uuid::new_v4()));
    store
        .initialize(&installation, b"settings-token")
        .await
        .unwrap();
    let authority = LiveAuthority::open(store.clone(), OpenFga::new(fga, None).unwrap())
        .await
        .unwrap();
    assert!(
        authority.subscribe_invalidation().await.is_err(),
        "missing committed invalidation support fails closed"
    );
    let authority = Arc::new(authority.with_grant_reader(grant_reader).await.unwrap());
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[7; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let grant = auth
        .register(
            serde_json::from_value(
                json!({"username":"settings-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("settings-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        grant.session.clone(),
        serde_json::from_value(json!({"token":"settings-token"})).unwrap(),
    )
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let node = NodeId::new("settings-node").unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: node.clone(),
            providers: BTreeSet::from([id("fixture-provider")]),
            engines: vec![],
            devices: vec![],
            sandbox_available: true,
            projects_root: root.path().into(),
        },
    )
    .await
    .unwrap();
    let session = grant.session.clone();
    let installation_scope =
        ChangeScope::Installation(InstallationId::new(installation.as_str()).unwrap());

    let initial = backend.configuration(session.clone(), None).await.unwrap();
    assert_eq!(initial.revision.get(), 1);
    assert!(initial.setup.is_none());
    assert!(!initial.execution_ready);
    let setup = config(
        "initial-settings",
        1,
        json!({"setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":true,"merge":false,"deploy":false}}),
    );
    let result = backend
        .configure(session.clone(), setup.clone())
        .await
        .unwrap();
    assert_eq!(result.revision.get(), 2);
    assert!(result.setup.is_some());
    assert_changes(&store, installation_scope.clone(), 1).await;
    assert_eq!(
        backend.configure(session.clone(), setup).await.unwrap(),
        result
    );
    assert!(matches!(
        backend
            .configure(
                session.clone(),
                config("initial-settings", 1, json!({"roles":[]}))
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    assert_changes(&store, installation_scope.clone(), 1).await;
    // Same revision from independent callers cannot both win, even on the first settings scope.
    let first = config("settings-a", 2, json!({"device_preferences":[]}));
    let second = config("settings-b", 2, json!({"roles":[]}));
    let (a, b) = tokio::join!(
        backend.configure(session.clone(), first),
        backend.configure(session.clone(), second)
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let current = backend.configuration(session.clone(), None).await.unwrap();
    assert_eq!(current.revision.get(), 3);
    assert_changes(&store, installation_scope.clone(), 2).await;
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new(installation.as_str()).unwrap(),
                node_id: node,
                host_id: HostId::new("cpu-fixture").unwrap(),
                approved_by: session.operator_id.clone(),
                public_key: id("fixture-public-key"),
                key_access_ref: CredentialId::new("fixture-key-reference").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let project = ProjectId::new("settings-project").unwrap();
    let assignment = AssignmentId::new("settings-assignment").unwrap();
    let worker = id("settings-worker");
    let Operation::Write(mut seed) = store
        .begin(
            &session.operator_id,
            &CommandId::new("prepare-assignment-fixture").unwrap(),
            &json!({}),
            &id("fixture-seed"),
        )
        .await
        .unwrap()
    else {
        panic!("new fixture command");
    };
    seed.create_project(&project, "Settings fixture", None)
        .await
        .unwrap();
    seed.put(
        "assignment",
        &id(assignment.as_str()),
        Some(&project),
        None,
        None,
        &json!({"project_id":project,"state":"running"}),
    )
    .await
    .unwrap();
    seed.put("instruction_copy",&worker,Some(&project),Some(&id(assignment.as_str())),None,&json!({"instruction_id":"planner","assignment_id":assignment,"revision":"1","acknowledged_revision":"1","content":"Original copied instructions"})).await.unwrap();
    let unrelated_assignment = AssignmentId::new("settings-unselected-assignment").unwrap();
    seed.put(
        "assignment",
        &id(unrelated_assignment.as_str()),
        Some(&project),
        None,
        None,
        &json!({"project_id":project,"state":"running"}),
    )
    .await
    .unwrap();
    seed.put("instruction_copy", &id("unselected-worker"), Some(&project), Some(&id(unrelated_assignment.as_str())), None,
        &json!({"instruction_id":"planner","assignment_id":unrelated_assignment,"revision":"1","acknowledged_revision":"1","content":"Unselected original"})).await.unwrap();
    (*seed).commit(&json!({"prepared":true})).await.unwrap();
    authority
        .write(
            vec![
                Relationship::new(
                    format!("operator:{}", session.operator_id.as_str()),
                    "owner",
                    "project:settings-project",
                )
                .unwrap(),
                Relationship::new(
                    "project:settings-project",
                    "project",
                    "assignment:settings-assignment",
                )
                .unwrap(),
            ],
            vec![],
        )
        .await
        .unwrap();
    let project_scope = ChangeScope::Project(project.clone());
    let local: ConfigurationCommand = serde_json::from_value(json!({
        "command_id":"project-settings", "project_id":project,
        "expected_revision":"1", "changes":{"device_preferences":[]}
    }))
    .unwrap();
    backend
        .configure(session.clone(), local.clone())
        .await
        .unwrap();
    backend.configure(session.clone(), local).await.unwrap();
    assert_changes(&store, project_scope.clone(), 1).await;
    let equal_values: ConfigurationCommand = serde_json::from_value(json!({
        "command_id":"project-settings-equal-values", "project_id":project,
        "expected_revision":"2", "changes":{"device_preferences":[]}
    }))
    .unwrap();
    assert_eq!(
        backend
            .configure(session.clone(), equal_values)
            .await
            .unwrap()
            .revision
            .get(),
        3
    );
    assert_changes(&store, project_scope.clone(), 2).await;
    assert_changes(&store, installation_scope.clone(), 2).await;
    let local_instruction: InstructionCommand = serde_json::from_value(json!({
        "command_id":"project-template", "project_id":project, "instruction_id":"project-notes",
        "expected_revision":"0", "content":"Project-only instructions", "active_update":"preserve_copies", "assignments":[]
    })).unwrap();
    backend
        .instruction(session.clone(), local_instruction.clone())
        .await
        .unwrap();
    backend
        .instruction(session.clone(), local_instruction)
        .await
        .unwrap();
    assert_changes(&store, project_scope.clone(), 3).await;
    assert_changes(&store, installation_scope.clone(), 2).await;
    let page = backend
        .instructions(
            session.clone(),
            InstructionQuery::new(InstructionQueryData {
                project_id: None,
                after: None,
                limit: Counter::new(100),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.instructions.len(), 7);
    backend
        .instruction(
            session.clone(),
            edit(
                "preserve-instructions",
                1,
                "New template for future assignments",
                vec![],
            ),
        )
        .await
        .unwrap();
    let copy: ironloom_process_graph::factory::InstructionCopy = serde_json::from_value(
        store
            .get("instruction_copy", &worker)
            .await
            .unwrap()
            .unwrap()
            .body,
    )
    .unwrap();
    assert_changes(&store, installation_scope.clone(), 3).await;
    assert_changes(&store, ChangeScope::Assignment(assignment.clone()), 0).await;
    assert_eq!(copy.content, "Original copied instructions");
    assert_eq!(copy.acknowledged_revision.get(), 1);
    let selected = edit(
        "update-active-instructions",
        2,
        "Explicit active assignment update",
        vec![assignment.clone()],
    );
    let changed = backend
        .instruction(session.clone(), selected.clone())
        .await
        .unwrap();
    assert_eq!(changed.revision.get(), 3);
    assert_eq!(
        backend
            .instruction(session.clone(), selected)
            .await
            .unwrap(),
        changed
    );
    let copy: ironloom_process_graph::factory::InstructionCopy = serde_json::from_value(
        store
            .get("instruction_copy", &worker)
            .await
            .unwrap()
            .unwrap()
            .body,
    )
    .unwrap();
    assert_changes(&store, installation_scope.clone(), 4).await;
    assert_changes(&store, ChangeScope::Assignment(assignment.clone()), 1).await;
    assert_changes(
        &store,
        ChangeScope::Assignment(unrelated_assignment.clone()),
        0,
    )
    .await;
    assert_changes(&store, project_scope.clone(), 3).await;
    assert!(matches!(
        backend
            .instruction(session.clone(), edit("stale-template", 1, "Stale", vec![]))
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(matches!(
        backend
            .instruction(
                session.clone(),
                edit(
                    "missing-copy",
                    3,
                    "Must roll back",
                    vec![
                        assignment.clone(),
                        AssignmentId::new("missing-assignment").unwrap()
                    ]
                )
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    assert_changes(&store, installation_scope.clone(), 4).await;
    assert_changes(&store, ChangeScope::Assignment(assignment.clone()), 1).await;
    Box::pin(expired_append_rolls_back(
        &backend,
        &store,
        &session,
        &installation_scope,
        &assignment,
        &url,
    ))
    .await;
    assert_changes(&store, installation_scope.clone(), 4).await;
    assert_changes(&store, ChangeScope::Assignment(assignment.clone()), 1).await;
    assert_eq!(
        backend
            .configuration(session.clone(), None)
            .await
            .unwrap()
            .revision
            .get(),
        3
    );
    let retained_copy = store
        .get("instruction_copy", &worker)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        retained_copy.body["content"],
        "Explicit active assignment update"
    );
    assert_eq!(retained_copy.body["revision"], "2");
    assert_eq!(copy.content, "Explicit active assignment update");
    assert_eq!(copy.revision.get(), 2);
    assert_eq!(
        copy.acknowledged_revision.get(),
        1,
        "template update cannot forge worker acknowledgment"
    );
    let create = CreateConversation::new(CreateConversationData {
        command_id: CommandId::new("create-empty-conversation").unwrap(),
        project_id: project.clone(),
    })
    .unwrap();
    let initial = backend
        .create_conversation(session.clone(), create.clone())
        .await
        .unwrap();
    assert_eq!(initial.cursor.sequence.get(), 0);
    assert!(initial.session.active_turn_id.is_none());
    assert_eq!(
        backend
            .create_conversation(session.clone(), create)
            .await
            .unwrap(),
        initial
    );
    assert!(
        store
            .events(&initial.session.conversation_id, 0, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        backend
            .snapshot(session.clone(), initial.session.conversation_id.clone())
            .await
            .unwrap(),
        initial
    );
    let conversation = initial.session.conversation_id.clone();
    let query = |direction,
                 sequence,
                 before: Option<&str>,
                 after: Option<&str>,
                 turn: Option<&str>,
                 limit| {
        HistoryQuery::new(HistoryQueryData {
            as_of: ReplayCursor::new(ReplayCursorData {
                conversation_id: conversation.clone(),
                sequence: Counter::new(sequence),
            })
            .unwrap(),
            direction,
            before: before.map(|id| ItemId::new(id).unwrap()),
            after: after.map(|id| ItemId::new(id).unwrap()),
            turn_id: turn.map(|id| TurnId::new(id).unwrap()),
            limit: Counter::new(limit),
        })
        .unwrap()
    };
    assert!(
        backend
            .history(
                session.clone(),
                query(HistoryDirection::Backward, 0, None, None, None, 10)
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let Operation::Write(mut stream) = store
        .begin(
            &session.operator_id,
            &CommandId::new("scripted-history-events").unwrap(),
            &json!({"fixture":"history"}),
            &id(conversation.as_str()),
        )
        .await
        .unwrap()
    else {
        panic!("new stream fixture");
    };
    for (item, turn, text) in [
        ("z-first", "turn-one", "Original output"),
        ("a-second", "turn-one", "Second output"),
        ("m-third", "turn-two", "Another turn"),
        ("z-first", "turn-one", "Updated output"),
    ] {
        let sequence = stream.next_sequence(&conversation).await.unwrap();
        let history:HistoryItem=serde_json::from_value(json!({"conversation_id":conversation,"turn_id":turn,"item_id":item,"message":{"role":"assistant","text":text,"tool_calls":[],"tool_result":null}})).unwrap();
        let mut current = (*initial).clone();
        current.cursor = ReplayCursor::new(ReplayCursorData {
            conversation_id: conversation.clone(),
            sequence: Counter::new(sequence),
        })
        .unwrap();
        current.revision = Counter::new(2);
        let current = ConversationSnapshot::new(current).unwrap();
        let event = ServiceEvent::new(ServiceEventData {
            command_id: CommandId::new("scripted-history-events").unwrap(),
            cursor: current.cursor.clone(),
            project_id: project.clone(),
            event: None,
            snapshot: Some(current.clone()),
        })
        .unwrap();
        stream
            .append_event(
                &conversation,
                sequence,
                &serde_json::to_value(event).unwrap(),
            )
            .await
            .unwrap();
        stream
            .history_version(
                &conversation,
                &history.item_id,
                &history.turn_id,
                sequence,
                &serde_json::to_value(&history).unwrap(),
            )
            .await
            .unwrap();
        if sequence == 4 {
            stream
                .put(
                    "conversation",
                    &id(conversation.as_str()),
                    Some(&project),
                    None,
                    Some(1),
                    &serde_json::to_value(current).unwrap(),
                )
                .await
                .unwrap();
        }
    }
    (*stream)
        .commit(&json!({"fixture":"history"}))
        .await
        .unwrap();
    let older = backend
        .history(
            session.clone(),
            query(HistoryDirection::Backward, 3, None, None, None, 2),
        )
        .await
        .unwrap();
    assert_eq!(
        older
            .items
            .iter()
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>(),
        ["a-second", "m-third"]
    );
    assert_eq!(older.next_before.as_ref().unwrap().as_str(), "a-second");
    let first = backend
        .history(
            session.clone(),
            query(
                HistoryDirection::Backward,
                3,
                Some("a-second"),
                None,
                None,
                2,
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        first.items[0].message.text.as_deref(),
        Some("Original output")
    );
    assert!(first.next_before.is_none());
    let newer = backend
        .history(
            session.clone(),
            query(
                HistoryDirection::Forward,
                4,
                None,
                None,
                Some("turn-one"),
                1,
            ),
        )
        .await
        .unwrap();
    assert_eq!(newer.items[0].item_id.as_str(), "z-first");
    assert_eq!(
        newer.items[0].message.text.as_deref(),
        Some("Updated output")
    );
    assert_eq!(newer.next_after.as_ref().unwrap().as_str(), "z-first");
    let next = backend
        .history(
            session.clone(),
            query(
                HistoryDirection::Forward,
                4,
                None,
                Some("z-first"),
                Some("turn-one"),
                1,
            ),
        )
        .await
        .unwrap();
    assert_eq!(next.items[0].item_id.as_str(), "a-second");
    assert!(next.next_after.is_none());
    assert!(matches!(
        backend
            .history(
                session.clone(),
                query(
                    HistoryDirection::Forward,
                    4,
                    None,
                    Some("m-third"),
                    Some("turn-one"),
                    1
                )
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(matches!(
        backend
            .history(
                session.clone(),
                query(HistoryDirection::Forward, 5, None, None, None, 1)
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    let replay_from = ReplayCursor::new(ReplayCursorData {
        conversation_id: conversation.clone(),
        sequence: Counter::new(2),
    })
    .unwrap();
    let mut subscription = backend
        .subscribe(session.clone(), replay_from)
        .await
        .unwrap();
    for expected in [3, 4] {
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            subscription.events.recv(),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(event.cursor.sequence.get(), expected);
    }
    let owner = Relationship::new(
        format!("operator:{}", session.operator_id.as_str()),
        "owner",
        "project:settings-project",
    )
    .unwrap();
    authority.write(vec![], vec![owner.clone()]).await.unwrap();
    let revoked = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        subscription.events.recv(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        revoked,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert!(subscription.events.recv().await.is_none());
    let denied_configuration: ConfigurationCommand = serde_json::from_value(json!({
        "command_id":"denied-project-settings", "project_id":project,
        "expected_revision":"3", "changes":{"device_preferences":[]}
    }))
    .unwrap();
    assert!(matches!(
        backend
            .configure(session.clone(), denied_configuration)
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    let denied_instruction: InstructionCommand = serde_json::from_value(json!({
        "command_id":"denied-project-template", "project_id":project, "instruction_id":"project-notes",
        "expected_revision":"1", "content":"Denied", "active_update":"preserve_copies", "assignments":[]
    })).unwrap();
    assert!(matches!(
        backend
            .instruction(session.clone(), denied_instruction)
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert_changes(&store, project_scope.clone(), 3).await;
    // The new conversation got its place under the project: one grant change, recorded and completed.
    let mut expected = vec![Change::StateChanged {}; 4];
    expected.extend(vec![
        Change::GrantIntentChanged {
            operation: id(conversation.as_str()),
        };
        2
    ]);
    assert_exact_changes(&store, installation_scope.clone(), &expected).await;
    authority.write(vec![owner], vec![]).await.unwrap();
    assert_eq!(
        backend
            .snapshot(session.clone(), conversation.clone())
            .await
            .unwrap()
            .cursor
            .sequence
            .get(),
        4
    );
    let later = backend
        .create_conversation(
            session.clone(),
            CreateConversation::new(CreateConversationData {
                command_id: CommandId::new("later-conversation").unwrap(),
                project_id: project.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let Operation::Write(mut touched) = store
        .begin(
            &session.operator_id,
            &CommandId::new("human-interaction-order").unwrap(),
            &json!({"fixture":"human"}),
            &id(conversation.as_str()),
        )
        .await
        .unwrap()
    else {
        panic!("new touch fixture");
    };
    let mut current = (*backend
        .snapshot(session.clone(), conversation.clone())
        .await
        .unwrap())
    .clone();
    current.session = SessionSummary::new(SessionSummaryData {
        last_human_interaction_ms: Counter::new(
            touched
                .conversation_interaction(&conversation)
                .await
                .unwrap(),
        ),
        ..(*current.session).clone()
    })
    .unwrap();
    current.revision = Counter::new(3);
    touched
        .put(
            "conversation",
            &id(conversation.as_str()),
            Some(&project),
            None,
            Some(2),
            &serde_json::to_value(ConversationSnapshot::new(current).unwrap()).unwrap(),
        )
        .await
        .unwrap();
    (*touched)
        .commit(&json!({"fixture":"human"}))
        .await
        .unwrap();
    for (order, expected) in [
        (
            SessionOrder::CreatedAt,
            later.session.conversation_id.clone(),
        ),
        (SessionOrder::HumanInteraction, conversation.clone()),
    ] {
        let query = SessionQuery::new(SessionQueryData {
            order: order.clone(),
            after: None,
            limit: Counter::new(1),
            archived: false,
            provider: None,
            source: None,
        })
        .unwrap();
        let first = backend.sessions(session.clone(), query).await.unwrap();
        assert_eq!(first[0].conversation_id, expected);
        let next = backend
            .sessions(
                session.clone(),
                SessionQuery::new(SessionQueryData {
                    order,
                    after: Some(expected),
                    limit: Counter::new(1),
                    archived: false,
                    provider: None,
                    source: None,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_ne!(first[0].conversation_id, next[0].conversation_id);
    }
    // Quiet streams close on real session revocation or their original DB deadline, without
    // requiring any conversation event or subsequent client status request.
    for (name, lifetime, revoke) in [("push-revoked", 60, true), ("push-expired", 1, false)] {
        store
            .save_session(
                &id(name),
                &session.operator_id,
                name.as_bytes(),
                b"push-csrf",
                "local",
                lifetime,
            )
            .await
            .unwrap();
        let current = auth.authenticate(name, None).await.unwrap();
        let mut quiet = backend
            .subscribe(
                current.clone(),
                ReplayCursor::new(ReplayCursorData {
                    conversation_id: conversation.clone(),
                    sequence: Counter::new(4),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        if revoke {
            store
                .revoke_session(&current.session_id, &current.operator_id)
                .await
                .unwrap();
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), quiet.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated
            ))
        ));
        assert!(quiet.events.recv().await.is_none());
    }
    let mut live = backend
        .subscribe(
            session.clone(),
            ReplayCursor::new(ReplayCursorData {
                conversation_id: conversation.clone(),
                sequence: Counter::new(4),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let Operation::Write(mut burst) = store
        .begin(
            &session.operator_id,
            &CommandId::new("background-event-burst").unwrap(),
            &json!({"fixture":"bounded-live-feed"}),
            &id(conversation.as_str()),
        )
        .await
        .unwrap()
    else {
        panic!("new burst");
    };
    let mut latest = (*backend
        .snapshot(session.clone(), conversation.clone())
        .await
        .unwrap())
    .clone();
    latest.revision = Counter::new(4);
    for expected in 5..=75 {
        let sequence = burst.next_sequence(&conversation).await.unwrap();
        assert_eq!(sequence, expected);
        latest.cursor = ReplayCursor::new(ReplayCursorData {
            conversation_id: conversation.clone(),
            sequence: Counter::new(sequence),
        })
        .unwrap();
        let snapshot = ConversationSnapshot::new(latest.clone()).unwrap();
        let event = ServiceEvent::new(ServiceEventData {
            command_id: CommandId::new("background-event-burst").unwrap(),
            project_id: project.clone(),
            cursor: snapshot.cursor.clone(),
            event: None,
            snapshot: Some(snapshot),
        })
        .unwrap();
        burst
            .append_event(
                &conversation,
                sequence,
                &serde_json::to_value(event).unwrap(),
            )
            .await
            .unwrap();
    }
    burst
        .put(
            "conversation",
            &id(conversation.as_str()),
            Some(&project),
            None,
            Some(3),
            &serde_json::to_value(ConversationSnapshot::new(latest).unwrap()).unwrap(),
        )
        .await
        .unwrap();
    (*burst).commit(&json!({"fixture":"burst"})).await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .cursor
            .sequence
            .get(),
        5
    );
    drop(live);
    let mut slow = backend
        .subscribe(
            session.clone(),
            ReplayCursor::new(ReplayCursorData {
                conversation_id: conversation.clone(),
                sequence: Counter::new(0),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !slow.events.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut delivered = 0;
    while let Some(event) = slow.events.recv().await {
        match event {
            Ok(_) => delivered += 1,
            Err(error) => {
                assert_eq!(error, ServiceError::ResyncRequired);
                break;
            }
        }
    }
    assert!(delivered > 0 && delivered < 75);
    assert_eq!(
        backend
            .snapshot(session.clone(), conversation.clone())
            .await
            .unwrap()
            .cursor
            .sequence
            .get(),
        75
    );
    let transport =
        ironloom_runtime::http::auth::AuthTransport::new(auth, "http://localhost/factory/")
            .unwrap();
    let router = axum::Router::new().nest(
        "/factory",
        ironloom_runtime::http::factory::router(
            ironloom_runtime::http::factory::FactoryTransport::new(Arc::new(backend), transport),
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/factory/api/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let http = reqwest::Client::new();
    let cookie = format!("ironloom_session={}", grant.cookie_token());
    let response = http
        .get(format!("{endpoint}/configuration"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let _: ConfigurationSnapshot = response.json().await.unwrap();
    let response = http
        .get(format!("{endpoint}/instructions?limit=20"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _: InstructionPage = response.json().await.unwrap();
    let watermark = encode_cursor(
        &ReplayCursor::new(ReplayCursorData {
            conversation_id: conversation.clone(),
            sequence: Counter::new(3),
        })
        .unwrap(),
    )
    .unwrap();
    let response = http
        .get(format!(
            "{endpoint}/sessions/{}/history?as_of={watermark}&direction=forward&turn_id=turn-one&limit=1",
            conversation.as_str()
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let history: HistoryPage = response.json().await.unwrap();
    assert_eq!(
        history.items[0].message.text.as_deref(),
        Some("Original output")
    );
    assert_eq!(
        http.post(format!("{endpoint}/sessions"))
            .header("cookie", &cookie)
            .json(&json!({"command_id":"http-create","project_id":project}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let response = http
        .post(format!("{endpoint}/sessions"))
        .header("cookie", &cookie)
        .header("x-ironloom-csrf", grant.csrf_token())
        .json(&json!({"command_id":"http-create","project_id":project}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let empty: ConversationSnapshot = response.json().await.unwrap();
    assert_eq!(empty.cursor.sequence.get(), 0);
    assert_eq!(
        http.get(format!("{endpoint}/configuration"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    // Exercise the actual quiet HTTP SSE transport: committed grant revocation pushes its
    // terminal error and EOF without a new conversation event or a status GET from the client.
    let cursor = ReplayCursor::new(ReplayCursorData {
        conversation_id: conversation.clone(),
        sequence: Counter::new(75),
    })
    .unwrap();
    let response = http
        .get(format!(
            "{endpoint}/events?conversation_id={}",
            conversation.as_str()
        ))
        .header("cookie", &cookie)
        .header("last-event-id", encode_cursor(&cursor).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    authority
        .write(
            vec![],
            vec![
                Relationship::new(
                    format!("operator:{}", session.operator_id.as_str()),
                    "owner",
                    "project:settings-project",
                )
                .unwrap(),
            ],
        )
        .await
        .unwrap();
    let body = tokio::time::timeout(std::time::Duration::from_secs(3), response.text())
        .await
        .unwrap()
        .unwrap();
    assert!(body.contains("event: ironloom.error"));
    assert!(
        body.contains(
            &serde_json::to_string(&ServiceError::Authentication(
                AuthenticationError::Forbidden
            ))
            .unwrap()
        )
    );
    server.abort();
    let _ = server.await;
    authority.close_grant_reader().await;
    store.close().await;
}
