use ironloom_core::*;
use ironloom_native::{
    relay::{Payload, RelayError, RelayStore},
    views::{View, ViewStore},
};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    native::NativeRuntime,
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{Operation, Store, native::scope},
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct Grants(AtomicBool);
impl Authority for Grants {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async {
            if self.0.load(Ordering::SeqCst) {
                AuthorizationOutcome::Allowed
            } else {
                AuthorizationOutcome::Denied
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
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn enrollment(operator: &OperatorId) -> NativeEnrollment {
    let cases: Value =
        serde_json::from_str(include_str!("../../../fixtures/contracts/decode.json")).unwrap();
    let mut value = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| {
            case["contract"] == "native_enrollment"
                && case["expected_errors"].as_array().unwrap().is_empty()
        })
        .unwrap()["input"]
        .clone();
    value["operator_id"] = json!(operator);
    value["installation_id"] = json!("fixture");
    value["node_id"] = json!("node");
    serde_json::from_value(value).unwrap()
}
fn current(enrollment: &NativeEnrollment, session: &AuthenticatedSession) -> Value {
    json!({"operator_id":session.operator_id,"node_id":enrollment.node_id,"session":session,"generation":enrollment.authentication_generation,"enabled":true,"state":{"node_id":enrollment.node_id,"generation":enrollment.authentication_generation,"status":"connected","enrollment":enrollment},"registration_id":enrollment.control_registration_ref})
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn relay_restarts_replay_and_view_prompts_are_generation_scoped_and_recheck_current_authority()
 {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(&id("fixture"), b"fixture-setup")
        .await
        .unwrap();
    let operator = OperatorId::new("alice").unwrap();
    store
        .register_local(&operator, "alice", "fixture-hash")
        .await
        .unwrap();
    let session_id = id("session");
    let expiry = store
        .save_session(
            &session_id,
            &operator,
            b"fixture-token",
            b"fixture-csrf",
            "local",
            300,
        )
        .await
        .unwrap();
    let session = AuthenticatedSession::new(AuthenticatedSessionData {
        operator_id: operator.clone(),
        session_id: session_id.clone(),
        method: LoginMethod::Local,
        expires_at_ms: Counter::new(expiry),
    })
    .unwrap();
    let grants = Arc::new(Grants(AtomicBool::new(true)));
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            grants.clone(),
            SecretCipher::new(&[7; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let enrollment = enrollment(&operator);
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth,
            grants.clone(),
            BackendInfrastructure {
                node_id: enrollment.node_id.clone(),
                providers: BTreeSet::new(),
                engines: vec![],
                devices: vec![],
                sandbox_available: false,
                projects_root: "/fixture/projects".into(),
            },
        )
        .await
        .unwrap(),
    );
    let project = ProjectId::new("project").unwrap();
    let conversation = ConversationId::new("conversation").unwrap();
    let Operation::Write(mut batch) = store
        .begin(
            &operator,
            &CommandId::new("fixture-project").unwrap(),
            &json!({}),
            &id("fixture-project"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh fixture")
    };
    batch
        .create_project(&project, "Fixture", None)
        .await
        .unwrap();
    batch
        .create_conversation(&conversation, &project)
        .await
        .unwrap();
    let snapshot: ConversationSnapshot = serde_json::from_value(json!({"session":{"conversation_id":conversation,"project_id":project,"archived":false,"last_human_interaction_ms":"1"},"cursor":{"conversation_id":conversation,"sequence":"0"},"revision":"1","pending_questions":[]})).unwrap();
    batch
        .put(
            "conversation",
            &id(conversation.as_str()),
            Some(&project),
            None,
            None,
            &serde_json::to_value(&snapshot).unwrap(),
        )
        .await
        .unwrap();
    batch.commit(&json!({})).await.unwrap();
    let key = scope(&operator, &enrollment.node_id).unwrap();
    let mut tx = store
        .native_state(&operator, &enrollment.node_id)
        .await
        .unwrap();
    tx.put(
        "native_connection",
        &key,
        None,
        &current(&enrollment, &session),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let make = |enrollment: NativeEnrollment| {
        NativeRuntime::new(
            store.clone(),
            backend.clone(),
            enrollment,
            session.clone(),
            "/fixture/home".into(),
            "/fixture/projects".into(),
        )
        .unwrap()
    };
    let runtime = make(enrollment.clone());
    let peer = runtime
        .peer(id("client"), Some(id("stream")), true)
        .await
        .unwrap();
    assert_eq!(
        ironloom_native::rpc::NativeAuthority::session(&runtime, peer.clone())
            .await
            .unwrap(),
        session
    );
    assert_eq!(
        ironloom_native::rpc::NativeAuthority::home(&runtime, session.clone())
            .await
            .unwrap(),
        std::path::PathBuf::from("/fixture/home")
    );
    let catalog = ironloom_native::rpc::NativeAuthority::turns(
        &runtime,
        session.clone(),
        ironloom_native::rpc::NativeTurnQuery {
            as_of: snapshot.cursor.clone(),
            direction: HistoryDirection::Forward,
            anchor: None,
            inclusive: false,
            limit: Counter::new(10),
        },
    )
    .await
    .unwrap();
    assert!(catalog.turns.is_empty());
    assert!(catalog.next_anchor.is_none());
    assert!(
        ironloom_native::rpc::NativeAuthority::items(
            &runtime,
            session.clone(),
            snapshot.cursor.clone(),
            TurnId::new("unknown").unwrap(),
            vec![]
        )
        .await
        .is_err()
    );

    runtime
        .consumed(
            peer.clone(),
            Some(Counter::new(7)),
            Some("opaque-subscribe-cursor".into()),
        )
        .await
        .unwrap();
    let reply = runtime
        .enqueue(
            peer.clone(),
            Payload::ServerMessage {
                message: json!({"id":"rpc","result":{"text":"private result"}}),
            },
            vec![conversation.clone()],
        )
        .await
        .unwrap();
    let restarted = make(enrollment.clone());
    assert_eq!(
        restarted
            .peer(id("client"), Some(peer.stream.clone()), true)
            .await
            .unwrap(),
        peer
    );
    assert_eq!(
        restarted
            .inbound(peer.clone())
            .await
            .unwrap()
            .unwrap()
            .get(),
        7
    );
    let resumed = restarted.resume().await.unwrap();
    assert_eq!(resumed.cursor.as_deref(), Some("opaque-subscribe-cursor"));
    assert_eq!(resumed.outbound.len(), 1);
    assert_eq!(resumed.outbound[0].sequence, reply.sequence);
    let chunked = restarted
        .enqueue(
            peer.clone(),
            Payload::ServerMessage {
                message: json!({"id":"chunked", "result":{"text":"x".repeat(250_000)}}),
            },
            vec![conversation.clone()],
        )
        .await
        .unwrap();
    restarted
        .acknowledge(peer.clone(), chunked.sequence, Some(Counter::new(0)))
        .await
        .unwrap();
    let partial = make(enrollment.clone()).resume().await.unwrap();
    assert_eq!(partial.outbound.len(), 1);
    assert_eq!(partial.outbound[0].sequence, chunked.sequence);
    assert_eq!(partial.outbound[0].first_segment.unwrap().get(), 1);
    let view = View {
        peer: peer.clone(),
        cursor: snapshot.cursor.clone(),
        snapshot_cursor: snapshot.cursor.clone(),
        snapshot_revision: snapshot.revision,
        active_turn_id: None,
    };
    restarted.watch(view.clone()).await.unwrap();
    let prompt = json!({"id":"question","method":"item/tool/requestUserInput","params":{"threadId":conversation,"questions":[]}});
    restarted
        .commit(
            view.clone(),
            view.clone(),
            vec![],
            Some(vec![prompt.clone()]),
        )
        .await
        .unwrap();
    let count = restarted.resume().await.unwrap().outbound.len();
    restarted
        .commit(
            view.clone(),
            view.clone(),
            vec![],
            Some(vec![prompt.clone()]),
        )
        .await
        .unwrap();
    assert_eq!(restarted.resume().await.unwrap().outbound.len(), count);
    let mut changed = prompt.clone();
    changed["params"]["questions"] = json!(["different"]);
    assert!(
        restarted
            .commit(view.clone(), view.clone(), vec![], Some(vec![changed]))
            .await
            .is_err()
    );
    restarted
        .commit(view.clone(), view.clone(), vec![], Some(vec![]))
        .await
        .unwrap();
    let resumed = restarted.resume().await.unwrap();
    assert!(resumed.outbound.iter().any(|output| matches!(&output.payload, Payload::ServerMessage { message } if message["method"] == "serverRequest/resolved")));
    let other = restarted
        .peer(id("other-client"), None, true)
        .await
        .unwrap();
    restarted
        .enqueue(
            other.clone(),
            Payload::Pong {
                status: "active".into(),
            },
            vec![],
        )
        .await
        .unwrap();
    grants.0.store(false, Ordering::SeqCst);
    assert!(matches!(
        restarted.delivery(&chunked).await,
        Err(RelayError::Authentication)
    ));
    let remaining = restarted.resume().await.unwrap();
    assert_eq!(remaining.outbound.len(), 1);
    assert_eq!(remaining.outbound[0].peer, other);
    assert!(restarted.views(peer.clone()).await.unwrap().is_empty());
    grants.0.store(true, Ordering::SeqCst);
    assert_eq!(restarted.resume().await.unwrap().outbound.len(), 1);
    restarted.closed(peer.clone()).await.unwrap();
    assert!(restarted.views(peer.clone()).await.unwrap().is_empty());
    assert!(!restarted.resume().await.unwrap().outbound.is_empty());
    let mut next = (*enrollment).clone();
    next.authentication_generation = Counter::new(enrollment.authentication_generation.get() + 1);
    let next = NativeEnrollment::new(next).unwrap();
    let mut tx = store
        .native_state(&operator, &enrollment.node_id)
        .await
        .unwrap();
    tx.put(
        "native_connection",
        &key,
        Some(1),
        &current(&next, &session),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        restarted.resume().await,
        Err(RelayError::Authentication)
    ));
    assert!(
        ironloom_native::rpc::NativeAuthority::home(&restarted, session.clone())
            .await
            .is_err()
    );
    let next_runtime = make(next);
    assert!(next_runtime.resume().await.unwrap().outbound.is_empty());
    store.revoke_session(&session_id, &operator).await.unwrap();
    assert!(matches!(
        next_runtime.resume().await,
        Err(RelayError::Authentication)
    ));
    backend.close_subscriptions();
    store.close().await;
}
