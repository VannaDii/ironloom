use super::*;
use ironloom_runtime::backend::{AssignmentFinalization, AssignmentProgress, FinalizationFeedback};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};

struct RepairResponse {
    mode: &'static str,
    attempts: AtomicUsize,
}
impl ironloom_models::providers::Provider for RepairResponse {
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
            let repair = request
                .messages
                .iter()
                .filter_map(|message| message.text.as_deref())
                .filter_map(|text| serde_json::from_str::<Value>(text).ok())
                .find_map(|context| context.get("repair").cloned());
            let repaired = repair.is_some();
            let call_done = |id: &str| {
                request.messages.iter().any(|message| {
                    message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str() == id)
                })
            };
            let root = request.worker_id.as_str().ends_with("-root");
            let call = if request.worker_id.as_str().starts_with("review-") {
                PolicyCall {
                    call: "finite-review",
                    name: "workflow",
                    arguments: json!({"action":"review","decision":"approve","summary":"Repaired source is approved"}),
                }
            } else if root {
                let delegated = if repaired {
                    "finite-repair-delegate"
                } else {
                    "finite-delegate"
                };
                if !call_done(delegated) {
                    PolicyCall {
                        call: delegated,
                        name: "workflow",
                        arguments: json!({"action":"delegate_task","task_id":"finite-write"}),
                    }
                } else {
                    PolicyCall {
                        call: if repaired {
                            "finite-repair-root-complete"
                        } else {
                            "finite-root-complete"
                        },
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":if repaired {"Actual repair complete"} else {"Actual initial task complete"}}),
                    }
                }
            } else {
                let written = if repaired {
                    "finite-repair-write"
                } else {
                    "finite-write"
                };
                if !call_done(written) {
                    PolicyCall {
                        call: written,
                        name: "files",
                        arguments: json!({"action":"write","path":"finalized.txt","contents":if repaired && self.mode=="repair-success" {"repaired"} else {"broken"}}),
                    }
                } else {
                    PolicyCall {
                        call: if repaired {
                            "finite-repair-child-complete"
                        } else {
                            "finite-child-complete"
                        },
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":if repaired {"Actual repaired task complete"} else {"Actual initial source complete"}}),
                    }
                }
            };
            policy_calls(request, &[call]).await
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}

async fn case(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    _gate: &Arc<SchedulerGate>,
    mode: &'static str,
) {
    let installation = backend.configuration(session.clone(), None).await.unwrap();
    let mut models = serde_json::to_value(&installation.models).unwrap();
    models[0]["generation_controls"]["max_duration_ms"] = json!("30000");
    Box::pin(
        backend.configure(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":format!("finite-{mode}-duration"),"project_id":null,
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
            &format!("finite-{mode}-policy"),
            project,
            configuration.revision,
            json!({"required_gates":[{"gate_id":"source-check","argv":["/bin/sh","-c","test \"$(cat finalized.txt)\" = repaired"],"timeout_ms":"5000"}],"reviewer_role_id":"product-manager","max_repair_rounds":if mode=="repair-none" {Value::Null} else {json!("1")}}),
        ),
    ))
    .await
    .unwrap();
    let conversation = Box::pin(
        backend.create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":format!("finite-{mode}-conversation"),"project_id":project}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("finite-{mode}-input"),"project_id":project,"expected_revision":"1",
        "action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Complete the approved finalization task"}}})).unwrap())).await.unwrap();
    let original = store
        .claim_next(
            node,
            &id("finite-proposal"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    Box::pin(backend.publish_plan(&original,serde_json::from_value(json!({"plan_id":format!("finite-{mode}-plan"),"revision":"1","project_id":project,
        "scope":"Validate actual completed source","assumptions":[],"integration_order":[],"tasks":[{"task_id":"finite-write","role_id":"product-manager","brief":"Write the finalization source",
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
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("finite-{mode}-approve"),"project_id":project,"expected_revision":snapshot.revision,
        "action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":session.operator_id}}}})).unwrap())).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("finite-owned"),
            std::time::Duration::from_secs(12),
        )
        .await
        .unwrap()
        .unwrap();
    let response = Arc::new(RepairResponse {
        mode,

        attempts: AtomicUsize::new(0),
    });
    let providers = BTreeMap::from([(
        id("fixture"),
        response.clone() as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    let progress = Arc::new(backend.clone())
        .start_assignment_finalization(claim.clone(), providers.clone())
        .await
        .unwrap()
        .unwrap();
    let success = mode == "repair-success";
    if success {
        assert!(
            matches!(progress,AssignmentProgress::Finalization(result) if matches!(*result,AssignmentFinalization::ReadyForIntegration(_)))
        );
    } else {
        assert!(
            matches!(progress,AssignmentProgress::Finalization(result) if matches!(*result,AssignmentFinalization::NeedsRoleDecision(FinalizationFeedback::RequiredGatesFailed(_))))
        );
    }
    let records = store
        .assignment_records("assignment_finalization", &claim.assignment_id, None, 100)
        .await
        .unwrap();
    let repair = records
        .iter()
        .find(|(_, row)| row.body.get("cycle").is_some());
    if mode == "repair-none" {
        assert!(
            repair.is_none(),
            "None must not admit an automatic repair or replacement request"
        );
        assert_eq!(response.attempts.load(Ordering::SeqCst), 4);
    } else {
        let record = &repair.unwrap().1.body;
        assert_eq!(record["cycle"]["ordinal"], "1");
        assert_eq!(
            record["participants"].as_object().unwrap().len(),
            2,
            "same original root and task participate"
        );
        let task_workers = store
            .assignment_records("plan_task_worker", &claim.assignment_id, None, 100)
            .await
            .unwrap();
        assert_eq!(
            task_workers.len(),
            1,
            "repair must reuse the actual mapped worker"
        );
        let outcomes = store
            .assignment_records("role_outcome", &claim.assignment_id, None, 100)
            .await
            .unwrap();
        for worker in record["participants"].as_object().unwrap().keys() {
            let outcome = outcomes
                .iter()
                .find(|(id, _)| id.as_str() == worker)
                .unwrap();
            assert!(
                outcome.1.revision > record["participants"][worker].as_u64().unwrap(),
                "old Complete cannot satisfy repair"
            );
        }
        assert_eq!(
            response.attempts.load(Ordering::SeqCst),
            if success { 9 } else { 8 }
        );
    }
    let attempts = response.attempts.load(Ordering::SeqCst);
    let replay = Arc::new(backend.clone())
        .start_assignment_finalization(claim.clone(), providers)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(replay, AssignmentProgress::Finalization(_)));
    assert_eq!(
        response.attempts.load(Ordering::SeqCst),
        attempts,
        "replay/exhaustion cannot replace requests or reset the ordinal"
    );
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
            &format!("finite-{mode}-cancel"),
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
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":format!("finite-{mode}-restore-duration"),"project_id":null,"expected_revision":current.revision,"changes":{"models":installation.models}})).unwrap())).await.unwrap();
}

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
    command_cases::prepare_scripted_helper(&helper).await;
    let backend = backend.clone().with_command_runner(Arc::new(
        ironloom_workers::sandbox::Runner::new(helper, "/usr/bin/bwrap".into()).unwrap(),
    ));
    for mode in ["repair-none", "repair-exhaust", "repair-success"] {
        Box::pin(case(&backend, store, session, project, node, gate, mode)).await;
    }
}
