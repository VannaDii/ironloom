use super::*;
use ironloom_runtime::backend::{AssignmentFinalization, AssignmentProgress, FinalizationFeedback};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Original fixture adapters used to reconstruct the backend against the same durable state.
pub(super) struct Restart {
    pub(super) authentication: Arc<AuthenticationBackend>,
    pub(super) authority: Arc<FileGrantFixture>,
    pub(super) projects_root: std::path::PathBuf,
    helper: std::path::PathBuf,
    /// Stands between the store and the database.
    pub(super) relay: Arc<CommitRelay>,
}
impl Restart {
    async fn backend(&self, store: &Store, node: &NodeId) -> FactoryBackend {
        FactoryBackend::new(
            store.clone(),
            self.authentication.clone(),
            self.authority.clone(),
            BackendInfrastructure {
                node_id: node.clone(),
                providers: BTreeSet::from([id("fixture")]),
                engines: vec![],
                devices: vec![],
                sandbox_available: true,
                projects_root: self.projects_root.clone(),
            },
        )
        .await
        .unwrap()
        .with_command_runner(Arc::new(
            ironloom_workers::sandbox::Runner::new(
                self.helper.clone(),
                "/usr/bin/bwrap".into(),
                super::command_cgroup_root(),
            )
            .unwrap(),
        ))
    }
    /// Captures only existing fixture infrastructure; no identities or records are fabricated.
    pub(super) fn new(
        authentication: Arc<AuthenticationBackend>,
        authority: Arc<FileGrantFixture>,
        projects_root: std::path::PathBuf,
        relay: Arc<CommitRelay>,
    ) -> Self {
        Self {
            authentication,
            authority,
            projects_root,
            helper: std::path::PathBuf::new(),
            relay,
        }
    }
}

fn question_mode(mode: &str) -> bool {
    matches!(
        mode,
        "repair-root-question"
            | "repair-task-question"
            | "repair-two-questions"
            | "repair-question-revoked"
            | "repair-question-obsolete"
            | "repair-question-uncertain"
    )
}

struct RepairResponse {
    mode: &'static str,
    gate: Arc<SchedulerGate>,
    attempts: AtomicUsize,
    reviews: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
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
            if repaired
                && self.mode == "repair-obsolete"
                && request.worker_id.as_str().ends_with("-root")
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let call_done = |id: &str| {
                request.messages.iter().any(|message| {
                    message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str() == id)
                })
            };
            let root = request.worker_id.as_str().ends_with("-root");
            let question_mode = question_mode(self.mode);
            let ask = repaired
                && question_mode
                && ((root && self.mode != "repair-task-question")
                    || (!root && self.mode == "repair-task-question"));
            if ask && call_done("finite-repair-question") {
                assert!(
                    request.messages.iter().any(|message| message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str()
                            == "finite-repair-question"
                            && result.content == "Keep the approved scope")),
                    "the same worker must receive the exact actual human answer"
                );
            }
            if ask
                && self.mode == "repair-question-uncertain"
                && !call_done("finite-repair-question")
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let call = if ask
                && self.mode == "repair-two-questions"
                && call_done("finite-repair-question")
                && !call_done("finite-repair-current-question")
            {
                assert!(
                    request.messages.iter().any(|message| message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str()
                            == "finite-repair-sibling-question"
                            && result.status
                                == ironloom_models::factory::ToolResultStatus::Failed)),
                    "the unprepared old sibling must receive Denied before a fresh Question"
                );
                PolicyCall {
                    call: "finite-repair-current-question",
                    name: "workflow",
                    arguments: json!({"action":"ask", "text":"Confirm the fresh scoped decision", "choices":[], "allow_multiple":false, "allow_text":true}),
                }
            } else if ask && !call_done("finite-repair-question") {
                PolicyCall {
                    call: "finite-repair-question",
                    name: "workflow",
                    arguments: json!({"action":"ask", "text":"Confirm the scoped repair", "choices":[], "allow_multiple":false, "allow_text":true}),
                }
            } else if request.worker_id.as_str().starts_with("review-") {
                let changes = self.mode == "repair-review"
                    && self.reviews.fetch_add(1, Ordering::SeqCst) == 0;
                PolicyCall {
                    call: "finite-review",
                    name: "workflow",
                    arguments: json!({"action":"review","decision":if changes {"changes_requested"} else {"approve"},"summary":if changes {"Repair the reviewed source"} else {"Repaired source is approved"}}),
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
                        arguments: json!({"action":"write","path":"finalized.txt","contents":if repaired && (question_mode || matches!(self.mode, "repair-success" | "repair-review")) {"repaired"} else {"broken"}}),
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
            if repaired
                && root
                && self.mode == "repair-complete-obsolete"
                && call.call == "finite-repair-root-complete"
            {
                *self.gate.plan.lock().unwrap() = Some((
                    request.worker_id.clone(),
                    ToolCallId::new(call.call).unwrap(),
                ));
            }
            if self.mode == "repair-question-uncertain" && call.call == "finite-repair-question" {
                *self.gate.plan.lock().unwrap() = Some((
                    request.worker_id.clone(),
                    ToolCallId::new(call.call).unwrap(),
                ));
            }
            if self.mode == "repair-two-questions" && call.call == "finite-repair-question" {
                return policy_calls(request, &[call, PolicyCall { call: "finite-repair-sibling-question", name: "workflow", arguments: json!({"action":"ask", "text":"Old sibling must not be rebound", "choices":[], "allow_multiple":false, "allow_text":true}) }]).await;
            }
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
    restart: &Restart,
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
            json!({"required_gates":[{"gate_id":"source-check","argv":["/bin/sh","-c",if mode=="repair-review" {"test -f finalized.txt"} else {"test \"$(cat finalized.txt)\" = repaired"}],"timeout_ms":"5000"}],"reviewer_role_id":"product-manager","max_repair_rounds":if mode=="repair-none" {Value::Null} else {json!("1")}}),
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
    let mut claim = store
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
        gate: restart.authority.scheduler_gate.clone(),
        attempts: AtomicUsize::new(0),
        reviews: AtomicUsize::new(0),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let providers = BTreeMap::from([(
        id("fixture"),
        response.clone() as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    if mode == "repair-complete-obsolete" {
        restart
            .authority
            .failure
            .store(AUTHORITY_UNAVAILABLE, Ordering::SeqCst);
    }
    // In these two, the owner always notices the released claim before the question is answered.
    let release = matches!(mode, "repair-root-question" | "repair-task-question")
        .then(|| restart.relay.hold_release(claim_key(&claim)));
    let mut running =
        Arc::new(backend.clone()).start_assignment_finalization(claim.clone(), providers.clone());
    if mode == "repair-complete-obsolete" {
        reached(
            restart.authority.scheduler_gate.entered.notified(),
            &mut running,
        )
        .await;
        // Fail only this pure read, then wait for normal owned cleanup and actual lock release.
        // Never abort/revive the owner or hold its metadata locks across configuration writes.
        restart.authority.scheduler_gate.release.notify_one();
        let stopped = tokio::time::timeout(HUNG, &mut running)
            .await
            .expect("failed pure read must drain the owned task")
            .unwrap();
        assert!(
            matches!(stopped, Err(error) if matches!(error.source_error(),ServiceError::Unavailable))
        );
        let live = store
            .observe_claim(&claim)
            .await
            .expect("normal return must not mark owner Lost/reconciliation");
        assert_eq!(live.claim.instance, claim.instance);
        assert_eq!(live.claim.fence, claim.fence);
        let saved = store
            .assignment_records("role_call", &claim.assignment_id, None, 100)
            .await
            .unwrap();
        assert!(
            saved
                .iter()
                .any(|(_, row)| row.body["invocation"]["tool_call_id"]
                    == "finite-repair-root-complete"),
            "the exact original Complete intent must survive result rollback"
        );
        let initial = backend
            .configuration(session.clone(), Some(project.clone()))
            .await
            .unwrap();
        for (label, limit) in [("B", "2"), ("A", "1")] {
            let current = backend
                .configuration(session.clone(), Some(project.clone()))
                .await
                .unwrap();
            let mut policy = serde_json::to_value(current.validation.as_ref().unwrap()).unwrap();
            policy["max_repair_rounds"] = json!(limit);
            let changed = Box::pin(backend.configure(
                session.clone(),
                policy_command(
                    &format!("finite-{mode}-{label}"),
                    project,
                    current.revision,
                    policy,
                ),
            ))
            .await
            .unwrap();
            assert_ne!(changed.validation_revision, initial.validation_revision);
        }
        let reconstructed = restart.backend(store, node).await;
        running =
            Arc::new(reconstructed).start_assignment_finalization(claim.clone(), providers.clone());
    }
    if mode == "repair-obsolete" {
        reached(response.entered.notified(), &mut running).await;
        let initial = backend
            .configuration(session.clone(), Some(project.clone()))
            .await
            .unwrap();
        for (label, limit) in [("B", "2"), ("A", "1")] {
            let current = backend
                .configuration(session.clone(), Some(project.clone()))
                .await
                .unwrap();
            let mut policy = serde_json::to_value(current.validation.as_ref().unwrap()).unwrap();
            policy["max_repair_rounds"] = json!(limit);
            let changed = Box::pin(backend.configure(
                session.clone(),
                policy_command(
                    &format!("finite-{mode}-{label}"),
                    project,
                    current.revision,
                    policy,
                ),
            ))
            .await
            .unwrap();
            assert_ne!(
                changed.validation_revision, initial.validation_revision,
                "restoring values cannot restore an epoch"
            );
        }
        response.release.notify_one();
    }
    if mode == "repair-question-uncertain" {
        reached(response.entered.notified(), &mut running).await;
        let mutation = id("finite-question-original-mutation");
        let Operation::Write(mut batch) = store
            .begin(
                &session.operator_id,
                &CommandId::new("finite-question-admit-original").unwrap(),
                &json!({"fixture":"original uncertain blocker"}),
                &id("finite-question-original"),
            )
            .await
            .unwrap()
        else {
            panic!("fresh mutation");
        };
        assert!(
            batch
                .prepare_mutation(
                    &claim,
                    &mutation,
                    &id("fixture-native"),
                    &json!({"source":"held original"})
                )
                .await
                .unwrap()
        );
        batch
            .observe_mutation(
                &claim,
                &mutation,
                ironloom_storage::postgres::mutations::MutationState::Uncertain,
            )
            .await
            .unwrap();
        (*batch).commit(&json!({})).await.unwrap();
        response.release.notify_one();
        reached(
            restart.authority.scheduler_gate.entered.notified(),
            &mut running,
        )
        .await;
        restart.authority.scheduler_gate.release.notify_one();
        let blocked = tokio::time::timeout(HUNG, &mut running)
            .await
            .expect("the original unknown journal must deny the quiescent yield")
            .unwrap();
        assert!(
            matches!(blocked, Err(error) if matches!(error.source_error(),ServiceError::Conflict))
        );
        assert!(store.observe_claim(&claim).await.is_ok());
        assert!(
            store
                .claim_next(
                    node,
                    &id("must-not-adopt-uncertain"),
                    std::time::Duration::from_secs(90)
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .snapshot(
                    session.clone(),
                    conversation.session.conversation_id.clone()
                )
                .await
                .unwrap()
                .pending_questions
                .is_empty(),
            "failed yield rolls back its Question"
        );
        // This fixture admitted a journal but never dispatched native I/O. Its original owner
        // can truthfully record NotApplied; expiry or a new claimant cannot do so.
        let Operation::Write(mut batch) = store
            .begin(
                &session.operator_id,
                &CommandId::new("finite-question-observe-original").unwrap(),
                &json!({"fixture":"never dispatched"}),
                &id("finite-question-original"),
            )
            .await
            .unwrap()
        else {
            panic!("fresh observation");
        };
        batch
            .observe_mutation(
                &claim,
                &mutation,
                ironloom_storage::postgres::mutations::MutationState::NotApplied,
            )
            .await
            .unwrap();
        let changes = batch.dispatch_changes(&claim.assignment_id).await.unwrap();
        batch.append_changes(&changes).await.unwrap();
        batch.require_dispatch(&claim).await.unwrap();
        (*batch).commit(&json!({})).await.unwrap();
        running = Arc::new(backend.clone())
            .start_assignment_finalization(claim.clone(), providers.clone());
    }
    let progress = running.await.unwrap();
    if let Some(release) = release {
        release.finish(progress.as_ref().err().map(|error| error.source_error()));
    }
    let mut progress = answered(progress);
    let question_mode = question_mode(mode);
    let mut answered_questions = 0;
    while question_mode && matches!(progress, AssignmentProgress::WaitingForHuman) {
        assert!(matches!(progress, AssignmentProgress::WaitingForHuman));
        assert!(
            store.observe_claim(&claim).await.is_err(),
            "the original owner must actually yield"
        );
        let snapshot = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        assert_eq!(snapshot.pending_questions.len(), 1);
        assert_eq!(
            snapshot.execution_state,
            Some(ironloom_queue::factory::ExecutionState::WaitingForHuman)
        );
        assert!(
            store.uncertain_claims(node, None).await.unwrap().is_empty(),
            "a claim that its owner gave up leaves nothing to reconcile"
        );
        let question = &snapshot.pending_questions[0];
        let before = store
            .get(
                "assignment_finalization",
                &id(&format!("repair:{}", claim.assignment_id.as_str())),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.body["cycle"]["ordinal"], "1");
        assert_eq!(
            before.body["continuation"]["fence"],
            serde_json::to_value(claim.fence).unwrap()
        );
        assert_eq!(
            before.body["human_waits"][question.question_id.as_str()]["released"]["fence"],
            serde_json::to_value(claim.fence).unwrap()
        );
        let answer: Command = serde_json::from_value(json!({"command_id":format!("finite-{mode}-answer-{answered_questions}"),"project_id":project,"expected_revision":snapshot.revision,
            "action":{"type":"answer","data":{"question_id":question.question_id,"turn_id":question.turn_id,"item_id":question.item_id,"expected_revision":question.revision,"choices":[],"text":"Keep the approved scope"}}})).unwrap();
        backend
            .command(session.clone(), answer.clone())
            .await
            .unwrap();
        backend.command(session.clone(), answer).await.unwrap();
        let fresh = store
            .claim_next(
                node,
                &id("finite-answer-owner"),
                std::time::Duration::from_secs(90),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.assignment_id, claim.assignment_id);
        assert!(fresh.fence > claim.fence);
        assert!(
            store
                .renew_claim(&claim, std::time::Duration::from_secs(90))
                .await
                .is_err(),
            "old owner cannot renew the fresh fence"
        );
        if mode == "repair-question-obsolete" {
            let key = id(&format!("repair:{}", claim.assignment_id.as_str()));
            let saved = store
                .get("assignment_finalization", &key)
                .await
                .unwrap()
                .unwrap();
            let source = store
                .get("source_freeze", &id(claim.assignment_id.as_str()))
                .await
                .unwrap()
                .unwrap();
            let attempts = response.attempts.load(Ordering::SeqCst);
            for (label, limit) in [("B", "2"), ("A", "1")] {
                let current = backend
                    .configuration(session.clone(), Some(project.clone()))
                    .await
                    .unwrap();
                let mut policy =
                    serde_json::to_value(current.validation.as_ref().unwrap()).unwrap();
                policy["max_repair_rounds"] = json!(limit);
                backend
                    .configure(
                        session.clone(),
                        policy_command(
                            &format!("finite-{mode}-{label}"),
                            project,
                            current.revision,
                            policy,
                        ),
                    )
                    .await
                    .unwrap();
            }
            for _ in 0..2 {
                let denied = Arc::new(restart.backend(store, node).await)
                    .start_assignment_finalization(fresh.clone(), providers.clone())
                    .await
                    .unwrap();
                assert!(
                    matches!(denied, Err(error) if matches!(error.source_error(),ServiceError::ApprovalRequired)),
                    "restored values cannot revive the original policy epoch"
                );
            }
            assert_eq!(response.attempts.load(Ordering::SeqCst), attempts);
            assert_eq!(
                store
                    .get("assignment_finalization", &key)
                    .await
                    .unwrap()
                    .unwrap()
                    .revision,
                saved.revision
            );
            assert_eq!(
                store
                    .get("source_freeze", &id(claim.assignment_id.as_str()))
                    .await
                    .unwrap()
                    .unwrap()
                    .revision,
                source.revision
            );
            assert_eq!(
                store
                    .assignment_records("file_outcome", &claim.assignment_id, None, 100)
                    .await
                    .unwrap()
                    .len(),
                1
            );
            let snapshot = backend
                .snapshot(
                    session.clone(),
                    conversation.session.conversation_id.clone(),
                )
                .await
                .unwrap();
            backend
                .command(
                    session.clone(),
                    control(
                        &format!("finite-{mode}-cancel"),
                        project,
                        &fresh.assignment_id,
                        snapshot.revision.get(),
                        "cancel",
                    ),
                )
                .await
                .unwrap();
            backend
                .reconcile_control_boundary(&fresh)
                .await
                .unwrap()
                .unwrap();
            let current = backend.configuration(session.clone(), None).await.unwrap();
            backend.configure(session.clone(), serde_json::from_value(json!({"command_id":format!("finite-{mode}-restore-duration"),"project_id":null,"expected_revision":current.revision,"changes":{"models":installation.models}})).unwrap()).await.unwrap();
            return;
        }
        if mode == "repair-question-revoked" {
            let delegation = Relationship::new(
                format!(
                    "worker:{}",
                    before.body["cycle"]["owner"]["root"].as_str().unwrap()
                ),
                "delegated",
                format!("assignment:{}", claim.assignment_id.as_str()),
            )
            .unwrap();
            let before_attempts = response.attempts.load(Ordering::SeqCst);
            let saved = store
                .get(
                    "assignment_finalization",
                    &id(&format!("repair:{}", claim.assignment_id.as_str())),
                )
                .await
                .unwrap()
                .unwrap();
            restart
                .authority
                .write(vec![], vec![delegation.clone()])
                .await
                .unwrap();
            let denied = Arc::new(restart.backend(store, node).await)
                .start_assignment_finalization(fresh.clone(), providers.clone())
                .await
                .unwrap();
            assert!(matches!(
                denied,
                Err(error) if matches!(error.source_error(),ServiceError::Authentication(AuthenticationError::Forbidden))
            ));
            let unchanged = store
                .get(
                    "assignment_finalization",
                    &id(&format!("repair:{}", claim.assignment_id.as_str())),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                unchanged.revision, saved.revision,
                "denied continuation must not change its binding or ordinal"
            );
            assert_eq!(
                response.attempts.load(Ordering::SeqCst),
                before_attempts,
                "denied worker cannot start a provider request"
            );
            assert!(
                store.observe_claim(&fresh).await.is_ok(),
                "normal denied preparation is not owner-loss recovery"
            );
            restart
                .authority
                .write(vec![delegation], vec![])
                .await
                .unwrap();
        }
        let reconstructed = restart.backend(store, node).await;
        progress = Arc::new(reconstructed)
            .start_assignment_finalization(fresh.clone(), providers.clone())
            .await
            .unwrap()
            .unwrap();
        let after = store
            .get(
                "assignment_finalization",
                &id(&format!("repair:{}", claim.assignment_id.as_str())),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.body["cycle"], before.body["cycle"],
            "the feedback and consumed allowance remain immutable"
        );
        assert_eq!(
            after.body["continuation"]["fence"],
            serde_json::to_value(fresh.fence).unwrap()
        );
        claim = fresh;
        answered_questions += 1;
    }
    if question_mode {
        assert_eq!(
            answered_questions,
            if mode == "repair-two-questions" { 2 } else { 1 }
        );
    }
    let success = matches!(mode, "repair-success" | "repair-review") || question_mode;
    if success {
        assert!(
            matches!(progress,AssignmentProgress::Finalization(result) if matches!(*result,AssignmentFinalization::ReadyForIntegration(_)))
        );
    } else if matches!(mode, "repair-obsolete" | "repair-complete-obsolete") {
        assert!(
            matches!(progress,AssignmentProgress::Finalization(result) if matches!(*result,AssignmentFinalization::NeedsRoleDecision(FinalizationFeedback::ObsoleteCompletion)))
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
    } else if matches!(mode, "repair-obsolete" | "repair-complete-obsolete") {
        let record = &repair.unwrap().1.body;
        assert_eq!(record["cycle"]["ordinal"], "1");
        let complete = mode == "repair-complete-obsolete";
        assert_eq!(
            record["participants"].as_object().unwrap().len(),
            if complete { 2 } else { 1 }
        );
        assert_eq!(
            response.attempts.load(Ordering::SeqCst),
            if complete { 8 } else { 5 }
        );
        let root = record["cycle"]["owner"]["root"].as_str().unwrap();
        let dialog = store.get("role_dialog", &id(root)).await.unwrap().unwrap();
        assert!(
            dialog.body["messages"].as_array().unwrap().iter().any(
                |message| message["tool_result"]["tool_call_id"]
                    == if complete {
                        "finite-repair-root-complete"
                    } else {
                        "finite-repair-delegate"
                    }
                    && message["tool_result"]["status"] == "failed"
            ),
            "actual obsolete call must resolve without becoming a new intent target"
        );
        let files = store
            .assignment_records("file_outcome", &claim.assignment_id, None, 100)
            .await
            .unwrap();
        assert_eq!(
            files.len(),
            if complete { 2 } else { 1 },
            "no source effect may run after policy turnover"
        );
        let root_outcome = store.get("role_outcome", &id(root)).await.unwrap().unwrap();
        assert_eq!(
            root_outcome.revision,
            record["participants"][root].as_u64().unwrap(),
            "obsolete Complete must not overwrite the prior outcome"
        );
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
            if mode == "repair-two-questions" {
                11
            } else if mode == "repair-review" || question_mode {
                10
            } else if success {
                9
            } else {
                8
            }
        );
    }
    let attempts = response.attempts.load(Ordering::SeqCst);
    let reconstructed = restart.backend(store, node).await;
    let replay = Arc::new(reconstructed)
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
    mut restart: Restart,
) {
    let temporary = tempfile::tempdir().unwrap();
    let helper = temporary.path().join("finalization-scripted-child");
    command_cases::prepare_command_helper(&helper).await;
    restart.helper = helper.clone();
    let backend = backend.clone().with_command_runner(Arc::new(
        ironloom_workers::sandbox::Runner::new(
            helper,
            "/usr/bin/bwrap".into(),
            super::command_cgroup_root(),
        )
        .unwrap(),
    ));
    for mode in [
        "repair-none",
        "repair-exhaust",
        "repair-success",
        "repair-review",
        "repair-obsolete",
        "repair-complete-obsolete",
    ] {
        Box::pin(case(
            &backend, store, session, project, node, &restart, mode,
        ))
        .await;
    }
}

/// Uses the same real fixture and policy path for root and selected-task human waits.
pub(super) async fn run_questions(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    mut restart: Restart,
) {
    let temporary = tempfile::tempdir().unwrap();
    let helper = temporary.path().join("question-scripted-child");
    command_cases::prepare_command_helper(&helper).await;
    restart.helper = helper.clone();
    let backend = backend.clone().with_command_runner(Arc::new(
        ironloom_workers::sandbox::Runner::new(
            helper,
            "/usr/bin/bwrap".into(),
            super::command_cgroup_root(),
        )
        .unwrap(),
    ));
    for mode in [
        "repair-root-question",
        "repair-task-question",
        "repair-two-questions",
        "repair-question-revoked",
        "repair-question-obsolete",
        "repair-question-uncertain",
    ] {
        Box::pin(case(
            &backend, store, session, project, node, &restart, mode,
        ))
        .await;
    }
}
