use super::*;
use ironloom_runtime::backend::{AssignmentFinalization, AssignmentProgress, FinalizationFeedback};
use std::sync::atomic::{AtomicUsize, Ordering};

struct FinalizationResponse {
    mode: &'static str,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    attempts: AtomicUsize,
}
impl ironloom_models::providers::Provider for FinalizationResponse {
    fn stream(
        &self,
        request: ironloom_models::factory::InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let count = request
                .messages
                .iter()
                .filter(|message| message.tool_result.is_some())
                .count();
            let calls = if request.worker_id.as_str().starts_with("review-") {
                if self.mode == "held" {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                vec![
                    PolicyCall {
                        call: "finalization-review-read",
                        name: "files",
                        arguments: json!({"action":"read","path":"finalized.txt"}),
                    },
                    PolicyCall {
                        call: "finalization-review",
                        name: "workflow",
                        arguments: json!({"action":"review","decision":if self.mode == "changes" { "changes_requested" } else { "approve" },"summary":"Actual frozen source inspected"}),
                    },
                ]
            } else if request.worker_id.as_str().ends_with("-root") {
                vec![if count == 0 {
                    PolicyCall {
                        call: "finalization-delegate",
                        name: "workflow",
                        arguments: json!({"action":"delegate_task","task_id":"finalization-write"}),
                    }
                } else {
                    PolicyCall {
                        call: "finalization-root-complete",
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Actual approved task completed"}),
                    }
                }]
            } else {
                vec![if count == 0 {
                    PolicyCall {
                        call: "finalization-write",
                        name: "files",
                        arguments: json!({"action":"write","path":"finalized.txt","contents":"Actual task output"}),
                    }
                } else {
                    PolicyCall {
                        call: "finalization-child-complete",
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Scoped source written"}),
                    }
                }]
            };
            policy_calls(request, &calls).await
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Exercises actual same-owner completion, held review, caller loss and immutable replay.
async fn case(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
    mode: &'static str,
) {
    let installation = backend.configuration(session.clone(), None).await.unwrap();
    let mut models = serde_json::to_value(&installation.models).unwrap();
    models[0]["generation_controls"]["max_duration_ms"] = json!("30000");
    Box::pin(
        backend.configure(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":format!("finalization-{mode}-duration"),"project_id":null,
        "expected_revision":installation.revision,"changes":{"models":models}}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    let configuration = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    Box::pin(backend.configure(
        session.clone(),
        policy_command(
            &format!("finalization-{mode}-policy"),
            project,
            configuration.revision,
            json!({"required_gates":[{"gate_id":"source-check","argv":["/bin/sh","-c",if mode == "gate-fail" { "test -f finalized.txt && exit 7" } else { "test -f finalized.txt" }],"timeout_ms":"5000"}],"reviewer_role_id":"product-manager"}),
        ),
    ))
    .await
    .unwrap();
    let conversation = Box::pin(
        backend.create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":format!("finalization-{mode}-conversation"),"project_id":project}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("finalization-{mode}-input"),"project_id":project,"expected_revision":"1",
        "action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Complete the approved finalization task"}}})).unwrap())).await.unwrap();
    let original = store
        .claim_next(
            node,
            &id("finalization-proposal"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    Box::pin(backend.publish_plan(&original,serde_json::from_value(json!({"plan_id":format!("finalization-{mode}-plan"),"revision":"1","project_id":project,
        "scope":"Validate actual completed source","assumptions":[],"integration_order":[],"tasks":[{"task_id":"finalization-write","role_id":"product-manager","brief":"Write the finalization source",
        "write_files":["finalized.txt"],"write_directories":[],"depends_on":[]}],"acceptance_criteria":["Independent review of actual source"],
        "content_hash":"untrusted","model_assignments":["fixture-profile"],"allowed_permissions":["workspace.write"]})).unwrap())).await.unwrap();
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("finalization-{mode}-approve"),"project_id":project,"expected_revision":snapshot.revision,
        "action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":session.operator_id}}}})).unwrap())).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("finalization-owned"),
            std::time::Duration::from_secs(12),
        )
        .await
        .unwrap()
        .unwrap();
    let response = Arc::new(FinalizationResponse {
        mode,
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        attempts: AtomicUsize::new(0),
    });
    let providers = BTreeMap::from([(
        id("fixture"),
        response.clone() as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    if mode != "held" {
        let progress = Arc::new(backend.clone())
            .start_assignment_finalization(claim.clone(), providers)
            .await
            .unwrap()
            .unwrap();
        if mode == "gate-fail" {
            assert!(
                matches!(progress, AssignmentProgress::Finalization(result) if matches!(*result,
                AssignmentFinalization::NeedsRoleDecision(FinalizationFeedback::RequiredGatesFailed(_))))
            );
            let reviews = store
                .assignment_records("review_worker", &claim.assignment_id, None, 10)
                .await
                .unwrap();
            assert!(
                reviews.is_empty(),
                "a failed required gate must never prepare a reviewer"
            );
        } else {
            assert!(
                matches!(progress, AssignmentProgress::Finalization(result) if matches!(*result,
                AssignmentFinalization::NeedsRoleDecision(FinalizationFeedback::ChangesRequested(_))))
            );
        }
    } else {
        let mut caller = tokio::spawn({
            let backend = Arc::new(backend.clone());
            let claim = claim.clone();
            let providers = providers.clone();
            async move {
                backend
                    .start_assignment_finalization(claim, providers)
                    .await
                    .unwrap()
            }
        });
        tokio::select! {
            result = &mut caller => match result.unwrap() {
                Err(error) => panic!("coordinator ended before reviewer admission: {error:?}"),
                Ok(_) => panic!("coordinator returned before reviewer admission"),
            },
            result = tokio::time::timeout(std::time::Duration::from_secs(10), response.entered.notified()) => result.expect("real independently prepared reviewer must be admitted"),
        }
        caller.abort();
        assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let now: i64 = sqlx::query_scalar(
                    "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                )
                .fetch_one(&gate.pool)
                .await
                .unwrap();
                if now as u64 > claim.expires_at_ms.get() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let renewed:bool = sqlx::query_scalar("SELECT claim_instance=$2 AND fence=$3::numeric AND lease_expires_at>clock_timestamp() AND floor(extract(epoch FROM lease_expires_at)*1000)>$4::numeric FROM ironloom.dispatch WHERE assignment_id=$1")
        .bind(claim.assignment_id.as_str()).bind(claim.instance.as_str()).bind(claim.fence.get().to_string()).bind(claim.expires_at_ms.get().to_string()).fetch_one(&gate.pool).await.unwrap();
        assert!(
            renewed,
            "the detached same-owner continuation must renew while its real reviewer is held"
        );
        response.release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(10),async {
        loop {
            let returned:bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.records WHERE kind='assignment_finalization' AND assignment_id=$1 AND body->'stage'->>'kind'='returned')")
                .bind(claim.assignment_id.as_str()).fetch_one(&gate.pool).await.unwrap();
            if returned { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("actual typed review result must be persisted after caller loss");
        let attempts = response.attempts.load(Ordering::SeqCst);
        let progress = Arc::new(backend.clone())
            .start_assignment_finalization(claim.clone(), providers)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(progress,AssignmentProgress::Finalization(result) if matches!(*result,AssignmentFinalization::ReadyForIntegration(_)))
        );
        assert_eq!(
            response.attempts.load(Ordering::SeqCst),
            attempts,
            "replay must consume actual stored outcomes without another inference"
        );
        let current_policy = backend
            .configuration(session.clone(), Some(project.clone()))
            .await
            .unwrap();
        Box::pin(backend.configure(
            session.clone(),
            policy_command(
                "finalization-obsolete-policy",
                project,
                current_policy.revision,
                json!({"required_gates":[],"reviewer_role_id":"instruction-alias"}),
            ),
        ))
        .await
        .unwrap();
        let obsolete = Arc::new(backend.clone())
            .start_assignment_finalization(
                claim.clone(),
                BTreeMap::from([(
                    id("fixture"),
                    response.clone() as Arc<dyn ironloom_models::providers::Provider>,
                )]),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(obsolete, AssignmentProgress::Finalization(result) if matches!(*result,
        AssignmentFinalization::NeedsRoleDecision(FinalizationFeedback::ObsoleteCompletion))),
            "the actual old Complete must never acquire a changed policy/reviewer target"
        );
        assert_eq!(response.attempts.load(Ordering::SeqCst), attempts);
    }
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    Box::pin(backend.command(
        session.clone(),
        control(
            &format!("finalization-{mode}-cancel"),
            project,
            &claim.assignment_id,
            snapshot.revision.get(),
            "cancel",
        ),
    ))
    .await
    .unwrap();
    backend
        .reconcile_control_boundary(&claim)
        .await
        .unwrap()
        .unwrap();
    let current = backend.configuration(session.clone(), None).await.unwrap();
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":format!("finalization-{mode}-restore-duration"),"project_id":null,"expected_revision":current.revision,"changes":{"models":installation.models}})).unwrap())).await.unwrap();
}

/// Exercises actual configured gates, independent opinions and detached same-owner maintenance.
pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
) {
    let temporary = tempfile::tempdir().unwrap();
    let helper = temporary.path().join("finalization-scripted-child");
    command_cases::prepare_command_helper(&helper).await;
    let backend = backend.clone().with_command_runner(Arc::new(
        ironloom_workers::sandbox::Runner::new(
            helper,
            "/usr/bin/bwrap".into(),
            super::command_cgroup_root(),
        )
        .unwrap(),
    ));
    for mode in ["held", "gate-fail", "changes"] {
        Box::pin(case(&backend, store, session, project, node, gate, mode)).await;
    }
}
