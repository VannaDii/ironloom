use super::*;
use ironloom_storage::postgres::changes::{ChangeCursor, ChangeScope, LeaseTransition};

/// A public cancel followed by logout does not erase an exact owner's confirmed stop observation.
pub(super) async fn revoked_origin_control(
    backend: &FactoryBackend,
    store: &Store,
    auth: &AuthenticationBackend,
    observer: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
) {
    let origin = auth
        .login(
            serde_json::from_value(json!({
                "username":"workflow-owner", "password":"fixture-password-only"
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .session;
    assert_ne!(origin.session_id, observer.session_id);
    let initial = backend
        .create_conversation(
            origin.clone(),
            CreateConversation::new(CreateConversationData {
                command_id: CommandId::new("revoked-origin-conversation").unwrap(),
                project_id: project.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let conversation = initial.session.conversation_id.clone();
    backend.command(origin.clone(), serde_json::from_value(json!({
        "command_id":"revoked-origin-input", "project_id":project, "expected_revision":initial.revision,
        "action":{"type":"input","data":{"conversation_id":conversation,"text":"Exercise the existing owned cancellation boundary with a separate login."}}
    })).unwrap()).await.unwrap();
    let queued = backend
        .snapshot(origin.clone(), conversation.clone())
        .await
        .unwrap();
    let assignment = queued.active_assignment_id.clone().unwrap();
    let claim = store
        .claim_next(
            node,
            &id("revoked-origin-owner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.assignment_id, assignment);

    // Complete a genuine scripted response through the existing public owned request boundary.
    // No successful outcome or quiescence record is manufactured by the fixture.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let providers: BTreeMap<ActorId, Arc<dyn ironloom_models::providers::Provider>> =
        BTreeMap::from([(
            id("fixture"),
            Arc::new(ScriptedResponse(calls.clone()))
                as Arc<dyn ironloom_models::providers::Provider>,
        )]);
    Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            WorkerId::new("revoked-origin-worker").unwrap(),
            id("product-manager"),
            "Complete only the scripted response before the authorized cancellation.".into(),
            providers.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let running = backend
        .snapshot(origin.clone(), conversation.clone())
        .await
        .unwrap();
    backend
        .command(
            origin.clone(),
            control(
                "revoked-origin-cancel",
                project,
                &assignment,
                running.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    let requested = backend
        .snapshot(observer.clone(), conversation.clone())
        .await
        .unwrap();
    assert_eq!(
        requested.execution_state,
        Some(ironloom_queue::factory::ExecutionState::CancellationRequested)
    );
    auth.logout(origin.clone()).await.unwrap();
    assert!(
        !store
            .session_active(&origin.session_id, &origin.operator_id)
            .await
            .unwrap()
    );
    assert!(matches!(
        backend
            .command(
                origin.clone(),
                control(
                    "revoked-origin-new-command",
                    project,
                    &assignment,
                    requested.revision.get(),
                    "pause"
                )
            )
            .await,
        Err(ServiceError::Authentication(
            AuthenticationError::Unauthenticated
        ))
    ));
    assert!(
        Arc::new(backend.clone())
            .start_role_response(
                claim.clone(),
                WorkerId::new("revoked-origin-new-worker").unwrap(),
                id("product-manager"),
                "This new admission must remain denied after logout.".into(),
                providers,
            )
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "logout must not admit another provider request"
    );

    let check = store
        .begin(
            &observer.operator_id,
            &CommandId::new("revoked-origin-quiescence").unwrap(),
            &json!({}),
            &id("revoked-origin-observation"),
        )
        .await
        .unwrap();
    let Operation::Write(mut check) = check else {
        panic!("new observation");
    };
    assert!(
        check.claim_quiescent(&claim).await.unwrap(),
        "actual completed request left no surviving or uncertain effect"
    );
    drop(check);
    let scope = ChangeScope::Assignment(assignment.clone());
    let before = store
        .changes(
            &ChangeCursor {
                scope: scope.clone(),
                sequence: 0,
            },
            100,
        )
        .await
        .unwrap();
    let cursor = before.last().unwrap().cursor.clone();
    // The shared owner confirms its canonical lease before every fresh participant admission.
    // Release must retain the actual locked database deadline, not the earlier caller copy.
    let live = store.observe_claim(&claim).await.unwrap().claim;
    assert_eq!(live.instance, claim.instance);
    assert_eq!(live.fence, claim.fence);
    let observed = backend.reconcile_control_boundary(&claim).await;
    assert!(
        observed.is_ok(),
        "existing exact live owner must record confirmed cancellation after origin logout: {observed:?}"
    );
    let receipt = observed.unwrap().expect("actual requested stop recorded");
    let stopped = backend
        .snapshot(observer.clone(), conversation)
        .await
        .unwrap();
    assert_eq!(
        stopped.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Terminated)
    );
    assert_eq!(&stopped.cursor, receipt.cursor.as_ref().unwrap());
    assert!(stopped.active_assignment_id.is_none());
    let events = store.changes(&cursor, 100).await.unwrap();
    assert_eq!(
        events.len(),
        2,
        "terminal state and exact release are committed together"
    );
    assert_eq!(
        events.last().unwrap().change,
        live.change(LeaseTransition::Released).change
    );
    assert_eq!(
        stopped.session.last_human_interaction_ms,
        requested.session.last_human_interaction_ms
    );
    assert!(matches!(
        store
            .renew_claim(&claim, std::time::Duration::from_secs(30))
            .await,
        Err(ironloom_storage::postgres::DatabaseError::Conflict)
    ));
}
