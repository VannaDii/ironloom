use ironloom_core::*;
use ironloom_native::{items::CompletedItem, rpc::StartHints};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
struct ScriptedAuthority(AtomicBool);
impl Authority for ScriptedAuthority {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async {
            if self.0.load(Ordering::SeqCst) {
                AuthorizationOutcome::Denied
            } else {
                AuthorizationOutcome::Allowed
            }
        })
    }
    fn write(
        &self,
        _: Vec<Relationship>,
        _: Vec<Relationship>,
    ) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
    fn bootstrap(&self, _: OperatorId) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async { Ok(()) })
    }
}
fn hints() -> StartHints {
    StartHints {
        model: None,
        provider: None,
        effort: None,
    }
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn native_commands_retain_original_envelopes_and_only_project_confirmed_item_outcomes() {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(
            &ActorId::new("native-command-fixture").unwrap(),
            b"fixture-setup",
        )
        .await
        .unwrap();
    let authority = Arc::new(ScriptedAuthority(AtomicBool::new(false)));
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
    let user = auth
        .register(
            serde_json::from_value(
                json!({"username":"native-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("fixture-setup"),
        )
        .await
        .unwrap();
    let session = user.session;
    let root = tempfile::tempdir().unwrap();
    let node = NodeId::new("native-node").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new("native-command-fixture").unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("fixture-host").unwrap(),
                approved_by: session.operator_id.clone(),
                public_key: ActorId::new("fixture-public-key").unwrap(),
                key_access_ref: CredentialId::new("fixture-key-reference").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        auth,
        authority.clone(),
        BackendInfrastructure {
            node_id: node.clone(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: root.path().into(),
        },
    )
    .await
    .unwrap();
    let project = ProjectId::new("project").unwrap();
    let Operation::Write(mut seed) = store
        .begin(
            &session.operator_id,
            &CommandId::new("fixture-project").unwrap(),
            &json!({}),
            &ActorId::new("project-fixture").unwrap(),
        )
        .await
        .unwrap()
    else {
        panic!("new fixture")
    };
    seed.create_project(
        &project,
        "Native project",
        Some(&ActorId::new(node.as_str()).unwrap()),
    )
    .await
    .unwrap();
    seed.commit(&json!({"created":true})).await.unwrap();
    let create = CreateConversation::new(CreateConversationData {
        command_id: CommandId::new("native-start").unwrap(),
        project_id: project.clone(),
    })
    .unwrap();
    let mut override_hint = hints();
    override_hint.model = Some(ActorId::new("unselected-model").unwrap());
    assert!(matches!(
        backend
            .native_start(
                session.clone(),
                create.clone(),
                override_hint,
                "invalid-start".into()
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    let mut snapshot = backend
        .native_start(session.clone(), create.clone(), hints(), "start".into())
        .await
        .unwrap();
    let replay = backend
        .native_start(session.clone(), create.clone(), hints(), "start".into())
        .await
        .unwrap();
    assert_eq!(
        replay.session.conversation_id,
        snapshot.session.conversation_id
    );
    assert!(matches!(
        backend
            .native_start(session.clone(), create, hints(), "changed-start".into())
            .await,
        Err(ServiceError::Conflict)
    ));
    let conversation = snapshot.session.conversation_id.clone();
    let context = backend
        .native_context(session.clone(), conversation.clone())
        .await
        .unwrap();
    assert_eq!(context.name, "Native project");
    assert!(context.model.is_none() && context.provider.is_none() && context.effort.is_none());
    assert_eq!(
        context.created_at_ms.get(),
        store.conversation_created_ms(&conversation).await.unwrap()
    );
    assert_eq!(context.sandbox["type"], "externalSandbox");
    let command:Command=serde_json::from_value(json!({"command_id":"input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation,"text":"original input"}}})).unwrap();
    assert!(
        backend
            .native_replay(
                session.clone(),
                command.command_id.clone(),
                "input-hash".into()
            )
            .await
            .unwrap()
            .is_none()
    );
    let retained = backend
        .native_prepare(session.clone(), "input-hash".into(), command.clone())
        .await
        .unwrap();
    assert_eq!(retained, command);
    let mut rebuilt = (*command).clone();
    rebuilt.expected_revision = Counter::new(200);
    let rebuilt = Command::new(rebuilt).unwrap();
    assert_eq!(
        backend
            .native_prepare(session.clone(), "input-hash".into(), rebuilt)
            .await
            .unwrap(),
        command
    );
    assert!(matches!(
        backend
            .native_replay(
                session.clone(),
                command.command_id.clone(),
                "changed".into()
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    let turn = TurnId::new("turn").unwrap();
    let assignment = AssignmentId::new("assignment").unwrap();
    let call = json!({"tool_call_id":"call","name":"file.read","arguments":{"path":"src/lib.rs"}});
    for (index, kind, item, message) in [
        (
            1,
            "text_delta",
            "message",
            json!({"role":"assistant","text":"partial","tool_calls":[]}),
        ),
        (
            2,
            "failed",
            "message",
            json!({"role":"assistant","text":"partial","tool_calls":[]}),
        ),
        (
            3,
            "completed",
            "message",
            json!({"role":"assistant","text":"complete final output","tool_calls":[]}),
        ),
        (
            4,
            "tool_ready",
            "call-item",
            json!({"role":"assistant","text":null,"tool_calls":[call]}),
        ),
        (
            5,
            "failed",
            "result-item",
            json!({"role":"tool","text":null,"tool_calls":[],"tool_result":{"tool_call_id":"call","status":"failed","content":"confirmed tool failure"}}),
        ),
    ] {
        let key = CommandId::new(format!("fixture-event-{index}")).unwrap();
        let Operation::Write(mut batch) = store
            .begin(
                &session.operator_id,
                &key,
                &json!({"fixture":index}),
                &ActorId::new(format!("conversation:{}", conversation.as_str())).unwrap(),
            )
            .await
            .unwrap()
        else {
            panic!("new event")
        };
        let sequence = batch.next_sequence(&conversation).await.unwrap();
        assert_eq!(sequence, index);
        let cursor = ReplayCursor::new(ReplayCursorData {
            conversation_id: conversation.clone(),
            sequence: Counter::new(sequence),
        })
        .unwrap();
        let worker:ironloom_workers::factory::WorkerEvent=serde_json::from_value(json!({"worker_id":"worker","turn_id":turn,"item_id":item,"assignment_id":assignment,"inference_id":"inference","tool_call_id":if kind=="tool_ready"{Some("call")}else{None},"kind":kind,"text":if kind=="tool_ready"{serde_json::to_string(&call).unwrap()}else{String::new()},"state":null,"usage":null})).unwrap();
        let event = ServiceEvent::new(ServiceEventData {
            cursor: cursor.clone(),
            command_id: key,
            project_id: project.clone(),
            event: Some(worker),
            snapshot: None,
        })
        .unwrap();
        batch
            .append_event(
                &conversation,
                sequence,
                &serde_json::to_value(event).unwrap(),
            )
            .await
            .unwrap();
        batch.turn_version(&conversation,&turn,&assignment,sequence,&json!({"turn_id":turn,"conversation_id":conversation,"project_id":project,"assignment_id":assignment,"revision":"1","state":"running","started_at_ms":"1","completed_at_ms":null})).await.unwrap();
        batch.history_version(&conversation,&ItemId::new(item).unwrap(),&turn,sequence,&json!({"conversation_id":conversation,"turn_id":turn,"item_id":item,"message":message})).await.unwrap();
        let mut next = (*snapshot).clone();
        next.cursor = cursor.clone();
        next.revision = Counter::new(snapshot.revision.get() + 1);
        snapshot = ConversationSnapshot::new(next).unwrap();
        batch
            .put(
                "conversation",
                &ActorId::new(conversation.as_str()).unwrap(),
                Some(&project),
                None,
                Some(snapshot.revision.get() - 1),
                &serde_json::to_value(&snapshot).unwrap(),
            )
            .await
            .unwrap();
        batch
            .commit(&json!({"fixture_event":sequence}))
            .await
            .unwrap();
        let completed = backend
            .native_completed(session.clone(), cursor, ItemId::new(item).unwrap())
            .await
            .unwrap();
        match index {
            3 => assert!(
                matches!(completed.as_slice(),[CompletedItem::Message(message)] if message.message.text.as_deref()==Some("complete final output"))
            ),
            5 => assert!(
                matches!(completed.as_slice(),[CompletedItem::Tool{call,result,..}] if call.tool_call_id==result.tool_call_id && result.status==ironloom_models::factory::ToolResultStatus::Failed)
            ),
            _ => assert!(completed.is_empty()),
        }
    }
    assert_eq!(
        backend
            .native_replay(
                session.clone(),
                command.command_id.clone(),
                "input-hash".into()
            )
            .await
            .unwrap(),
        Some(command.clone())
    );
    authority.0.store(true, Ordering::SeqCst);
    assert!(
        backend
            .native_replay(
                session.clone(),
                command.command_id.clone(),
                "input-hash".into()
            )
            .await
            .is_err()
    );
    assert!(
        backend
            .native_completed(
                session,
                snapshot.cursor.clone(),
                ItemId::new("message").unwrap()
            )
            .await
            .is_err()
    );
}
