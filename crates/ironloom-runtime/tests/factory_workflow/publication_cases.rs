use super::*;
use ironloom_github::{GitHubHttpRequest, GitHubHttpResponse, GitHubTransport};
use ironloom_runtime::backend::{AssignmentProgress, PublicationWriter};
use ironloom_worktrees::{
    lifecycle::Workspace, projects::ProjectToken, publication::GitPublication,
};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Default)]
struct CreateGate {
    entered: tokio::sync::Notify,
    released: Mutex<bool>,
    resume: std::sync::Condvar,
}
impl CreateGate {
    fn hold(&self) {
        self.entered.notify_one();
        let (released, _) = self
            .resume
            .wait_timeout_while(self.released.lock().unwrap(), HUNG, |released| !*released)
            .unwrap();
        assert!(
            *released,
            "test did not release the original admitted create response"
        );
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.resume.notify_all();
    }
}
struct Remote {
    directory: std::path::PathBuf,
    pr: Mutex<Option<serde_json::Value>>,
    pushes: AtomicUsize,
    creates: AtomicUsize,
    lose_create: AtomicBool,
    gate: Option<Arc<CreateGate>>,
}
impl Remote {
    fn head(&self) -> String {
        let output = std::process::Command::new("/usr/bin/git")
            .env_clear()
            .args(["-c", "core.hooksPath=/dev/null", "--git-dir"])
            .arg(&self.directory)
            .args(["rev-parse", "refs/heads/delivery/exact"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().into()
    }
}
impl PublicationWriter for Remote {
    fn push<'a>(
        &'a self,
        workspace: &'a Workspace,
        request: &'a GitPublication,
        _: &'a ProjectToken,
    ) -> BoxFuture<'a, Result<(), ServiceError>> {
        Box::pin(async move {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            let output = tokio::process::Command::new("/usr/bin/git")
                .env_clear()
                .kill_on_drop(true)
                .args(["-c", "core.hooksPath=/dev/null", "-C"])
                .arg(workspace.root())
                .args(["push", "--porcelain", "--no-recurse-submodules", "--"])
                .arg(&self.directory)
                .arg(format!(
                    "{}:refs/heads/{}",
                    request.commit.as_str(),
                    request.branch.as_str()
                ))
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "temporary local push must succeed");
            Ok(())
        })
    }
}
impl GitHubTransport for Remote {
    fn send(&self, request: GitHubHttpRequest) -> GitHubHttpResponse {
        assert!(!request.path.contains("merge"));
        if request.method == "POST" {
            assert_eq!(request.path, "/repos/fixture/output/pulls");
            self.creates.fetch_add(1, Ordering::SeqCst);
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            let pr = json!({"number":23,"state":"open","title":body["title"],"body":body["body"],
                "head":{"ref":body["head"],"sha":self.head(),"repo":{"full_name":"fixture/output"}},
                "base":{"ref":body["base"],"repo":{"full_name":"fixture/output"}}});
            *self.pr.lock().unwrap() = Some(pr.clone());
            if let Some(gate) = &self.gate {
                gate.hold();
            }
            if self.lose_create.swap(false, Ordering::SeqCst) {
                return GitHubHttpResponse {
                    status: 599,
                    body: "lost original response".into(),
                };
            }
            GitHubHttpResponse {
                status: 201,
                body: pr.to_string(),
            }
        } else {
            assert_eq!(request.method, "GET");
            let body = if request
                .path
                .starts_with("/repos/fixture/output/git/ref/heads/")
            {
                json!({"ref":"refs/heads/delivery/exact","object":{"type":"commit","sha":self.head()}})
            } else {
                assert!(request.path.starts_with("/repos/fixture/output/pulls?"));
                json!(self.pr.lock().unwrap().iter().cloned().collect::<Vec<_>>())
            };
            GitHubHttpResponse {
                status: 200,
                body: body.to_string(),
            }
        }
    }
}
struct ReadonlyDelivery {
    requests: AtomicUsize,
    writes: bool,
    integration: bool,
    /// The reviewer proposes this plan instead of a decision.
    reviewer_plan: Option<serde_json::Value>,
}
impl ironloom_models::providers::Provider for ReadonlyDelivery {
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
        self.requests.fetch_add(1, Ordering::SeqCst);
        let writes = self.writes;
        let integration = self.integration;
        let reviewer_plan = self.reviewer_plan.clone();
        Box::pin(async move {
            let count = request
                .messages
                .iter()
                .filter(|message| message.tool_result.is_some())
                .count();
            let call = if request.worker_id.as_str().starts_with("review-") {
                if let Some(arguments) = reviewer_plan {
                    PolicyCall {
                        call: "delivery-review-plan",
                        name: "workflow",
                        arguments,
                    }
                } else if count == 0 {
                    PolicyCall {
                        call: "delivery-review-read",
                        name: "files",
                        arguments: json!({"action":"read","path":"delivered.txt"}),
                    }
                } else {
                    PolicyCall {
                        call: "delivery-review",
                        name: "workflow",
                        arguments: json!({"action":"review","decision":"approve","summary":"Exact committed source inspected"}),
                    }
                }
            } else if request.worker_id.as_str().ends_with("-root") {
                if !request.messages.iter().any(|message| {
                    message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str() == "delivery-delegate")
                }) {
                    PolicyCall {
                        call: "delivery-delegate",
                        name: "workflow",
                        arguments: json!({"action":"delegate_task","task_id":"inspect-source"}),
                    }
                } else {
                    PolicyCall {
                        call: "delivery-root-complete",
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Original approved source inspected for delivery"}),
                    }
                }
            } else if integration
                && request.messages.iter().any(|message| {
                    message
                        .text
                        .as_ref()
                        .is_some_and(|text| text.contains("\"commit_round\""))
                })
            {
                let context: serde_json::Value = request
                    .messages
                    .iter()
                    .filter_map(|message| message.text.as_ref())
                    .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .find(|value| value.get("commit_round").is_some())
                    .unwrap();
                let finalizing =
                    context["commit_round"]["purpose"]["kind"] == "finalize_integration";
                let call_id = if finalizing {
                    "delivery-finalize-integration"
                } else {
                    "delivery-integrate-source"
                };
                let done = request.messages.iter().any(|message| {
                    message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str() == call_id)
                });
                if done {
                    PolicyCall {
                        call: if finalizing {
                            "delivery-integration-complete"
                        } else {
                            "delivery-materialized-complete"
                        },
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Original implementor finished the exact integration decision"}),
                    }
                } else {
                    PolicyCall {
                        call: call_id,
                        name: "workflow",
                        arguments: if finalizing {
                            json!({"action":"finalize_integration","paths":["delivered.txt"],"message":"feat: independently reviewed exact combined source"})
                        } else {
                            json!({"action":"integrate_source","message":"Integrate only the human-approved original source"})
                        },
                    }
                }
            } else if writes
                && request.messages.iter().any(|message| {
                    message
                        .text
                        .as_ref()
                        .is_some_and(|text| text.contains("\"commit_round\""))
                })
            {
                let committed = request.messages.iter().any(|message| {
                    message.tool_result.as_ref().is_some_and(|result| {
                        result.tool_call_id.as_str() == "delivery-source-commit"
                    })
                });
                if !committed {
                    PolicyCall {
                        call: "delivery-source-commit",
                        name: "workflow",
                        arguments: json!({"action":"commit_source","paths":["delivered.txt"],"message":"feat: approved source chosen by original worker"}),
                    }
                } else {
                    PolicyCall {
                        call: "delivery-commit-complete",
                        name: "workflow",
                        arguments: json!({"action":"complete","summary":"Original worker commit decision complete"}),
                    }
                }
            } else if writes && count == 0 {
                PolicyCall {
                    call: "delivery-task-write",
                    name: "files",
                    arguments: json!({"action":"write","path":"delivered.txt","contents":"Actual approved task edits"}),
                }
            } else if count == 0 {
                PolicyCall {
                    call: "delivery-task-read",
                    name: "files",
                    arguments: json!({"action":"read","path":"delivered.txt"}),
                }
            } else {
                PolicyCall {
                    call: "delivery-task-complete",
                    name: "workflow",
                    arguments: json!({"action":"complete","summary":"Exact source inspection complete"}),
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

#[derive(Clone, Copy)]
pub(super) enum Case {
    Committed,
    LostResponse,
    Writes,
    Integration,
    CancelledIntegration,
    ReviewerPlan,
    CallerLoss,
}

pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    credential: &CredentialId,
    fixture: (&TestDatabase, &std::path::Path, Option<&CommitRelay>, Case),
) {
    let (database, projects_root, relay, case) = fixture;
    let lose_create = matches!(case, Case::LostResponse);
    let writes = matches!(case, Case::Writes | Case::LostResponse | Case::CallerLoss);
    let caller_loss = matches!(case, Case::CallerLoss);
    let cancelled = matches!(case, Case::CancelledIntegration);
    let integration = cancelled || matches!(case, Case::Integration);
    let prefix = match case {
        Case::Committed => "committed",
        Case::LostResponse => "lost",
        Case::Writes => "writes",
        Case::Integration => "integration",
        Case::CancelledIntegration => "cancelled",
        Case::ReviewerPlan => "reviewer-plan",
        Case::CallerLoss => "caller-loss",
    };
    let order = if integration {
        Box::pin(run(
            backend,
            store,
            session,
            project,
            node,
            credential,
            (database, projects_root, None, Case::Writes),
        ))
        .await;
        let rows = store
            .list("assignment_source_commit", Some(project), None, 100)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let source = &rows[0].1;
        let assignment = source.assignment.as_ref().unwrap();
        let binding = store
            .get("assignment_workspace", &id(assignment.as_str()))
            .await
            .unwrap()
            .unwrap();
        let plan = &source.body["task"]["plan"];
        json!([{"source_assignment":assignment,"source_start_revision":binding.body["base_revision"],"source_plan_id":plan["plan_id"],"source_plan_revision":plan["revision"],"source_plan_hash":plan["content_hash"],"task_id":"inspect-source"}])
    } else {
        json!([])
    };
    // Seed existing history before the assignment. This specifically tests delivery of genuinely
    // committed source; writable-task automatic commit preparation is a separate public case.
    let repository = projects_root.join(project.as_str()).join("repository");
    if !integration {
        tokio::fs::write(
            repository.join("delivered.txt"),
            "Original committed source",
        )
        .await
        .unwrap();
        for args in [
            vec!["add", "--", "delivered.txt"],
            vec![
                "-c",
                "user.name=Fixture Author",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "existing fixture source",
            ],
        ] {
            assert!(
                tokio::process::Command::new("/usr/bin/git")
                    .env_clear()
                    .args(["-c", "core.hooksPath=/dev/null", "-C"])
                    .arg(&repository)
                    .args(args)
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
            );
        }
    }
    let temporary = tempfile::tempdir().unwrap();
    let remote_dir = temporary.path().join("remote.git");
    assert!(
        tokio::process::Command::new("/usr/bin/git")
            .env_clear()
            .args(["init", "--bare"])
            .arg(&remote_dir)
            .output()
            .await
            .unwrap()
            .status
            .success()
    );
    let gate = caller_loss.then(|| Arc::new(CreateGate::default()));
    let remote = Arc::new(Remote {
        directory: remote_dir,
        pr: Mutex::new(None),
        pushes: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        lose_create: AtomicBool::new(lose_create),
        gate: gate.clone(),
    });
    let helper = temporary.path().join("delivery-scripted-child");
    command_cases::prepare_command_helper(&helper).await;
    let backend = backend
        .clone()
        .with_publication_writer(remote.clone())
        .with_project_github(remote.clone())
        .with_command_runner(Arc::new(
            ironloom_workers::sandbox::Runner::new(
                helper,
                "/usr/bin/bwrap".into(),
                super::command_cgroup_root(),
            )
            .unwrap(),
        ));
    let global = backend.configuration(session.clone(), None).await.unwrap();
    let mut setup = serde_json::to_value(&global.setup).unwrap();
    setup["publish_branch"] = json!(true);
    let mut models = serde_json::to_value(&global.models).unwrap();
    models[0]["generation_controls"]["max_duration_ms"] = json!("30000");
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":format!("{prefix}-delivery-consent"),"project_id":null,"expected_revision":global.revision,"changes":{"setup":setup,"models":models}})).unwrap())).await.unwrap();
    let local = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":format!("{prefix}-delivery-destination"),"project_id":project,"expected_revision":local.revision,"changes":{
        "publication":{"destination":{"repository":"fixture/output","credential_id":credential,"branch":"delivery/exact","base_branch":"main"}},
        "validation":{"required_gates":[{"gate_id":"delivery-check","argv":["/bin/sh","-c","test -f delivered.txt"],"timeout_ms":"5000"}],"reviewer_role_id":"product-manager"}}})).unwrap())).await.unwrap();
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":format!("{prefix}-delivery-conversation"),"project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("{prefix}-delivery-input"),"project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Deliver the approved exact source"}}})).unwrap())).await.unwrap();
    let proposal = store
        .claim_next(
            node,
            &id("delivery-plan-owner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let draft = json!({"plan_id":format!("{prefix}-delivery-plan"),"revision":"1","project_id":project,"scope":"Publish exact approved source",
        "assumptions":[],"integration_order":order,"tasks":[{"task_id":"inspect-source","role_id":"product-manager","brief":"Inspect committed source","write_files":if writes || integration { vec!["delivered.txt"] } else { vec![] },"write_directories":[],"depends_on":[]}],
        "acceptance_criteria":["Current gates and independent review pass"],"content_hash":"untrusted","model_assignments":["fixture-profile"],"allowed_permissions":if writes || integration {vec!["publication.publish","workspace.write"]} else {vec!["publication.publish"]}});
    let reviewer_plan = matches!(case, Case::ReviewerPlan).then(|| {
        let mut arguments = draft.clone();
        for key in ["plan_id", "revision", "project_id", "content_hash"] {
            arguments.as_object_mut().unwrap().remove(key);
        }
        arguments["action"] = json!("plan");
        arguments["scope"] = json!("A scope that the reviewer proposes");
        arguments
    });
    if writes || integration {
        let question = Arc::new(PolicyCall {
            call: "delivery-scope-question",
            name: "workflow",
            arguments: json!({"action":"ask","text":"Confirm the exact delivery scope","choices":["approved-source"],"allow_multiple":false,"allow_text":false}),
        });
        let progress = Arc::new(backend.clone())
            .start_assignment(
                proposal.clone(),
                BTreeMap::from([(
                    id("fixture"),
                    question as Arc<dyn ironloom_models::providers::Provider>,
                )]),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(progress, AssignmentProgress::WaitingForHuman));
        let waiting = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        let question = &waiting.pending_questions[0];
        Box::pin(backend.command(session.clone(), serde_json::from_value(json!({"command_id":format!("{prefix}-scope-answer"),"project_id":project,"expected_revision":waiting.revision,"action":{"type":"answer","data":{"question_id":question.question_id,"turn_id":question.turn_id,"item_id":question.item_id,"expected_revision":question.revision,"choices":["approved-source"],"text":null}}})).unwrap())).await.unwrap();
        let resumed = store
            .claim_next(
                node,
                &id("delivery-plan-resumed"),
                std::time::Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resumed.assignment_id, proposal.assignment_id);
        assert!(resumed.fence > proposal.fence);
        let mut arguments = draft.clone();
        for key in ["plan_id", "revision", "project_id", "content_hash"] {
            arguments.as_object_mut().unwrap().remove(key);
        }
        // The role selects only an existing assignment and task. Production resolves/hash-binds
        // its source plan/start revision before the human sees the proposal.
        arguments["integration_order"] = json!(draft["integration_order"].as_array().unwrap().iter().map(|selection| json!({"source_assignment":selection["source_assignment"],"task_id":selection["task_id"]})).collect::<Vec<_>>());
        arguments["action"] = json!("plan");
        let planner = Arc::new(PolicyCall {
            call: "delivery-approved-plan",
            name: "workflow",
            arguments,
        });
        Arc::new(backend.clone())
            .start_assignment(
                resumed,
                BTreeMap::from([(
                    id("fixture"),
                    planner as Arc<dyn ironloom_models::providers::Provider>,
                )]),
            )
            .await
            .unwrap()
            .unwrap();
    } else {
        Box::pin(backend.publish_plan(&proposal, serde_json::from_value(draft).unwrap()))
            .await
            .unwrap();
    }
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":format!("{prefix}-delivery-plan-approval"),"project_id":project,"expected_revision":snapshot.revision,
        "action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":session.operator_id}}}})).unwrap())).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("delivery-original-owner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let provider = Arc::new(ReadonlyDelivery {
        requests: AtomicUsize::new(0),
        writes,
        integration,
        reviewer_plan,
    });
    let providers = BTreeMap::from([(
        id("fixture"),
        provider.clone() as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    let mut completed = store
        .subscribe_conversation(&conversation.session.conversation_id)
        .await
        .unwrap();
    // The first round of an integration is saved right before the service looks for a cancellation.
    let round = relay.filter(|_| cancelled).map(|relay| {
        relay.hold_record("assignment_decision_history", claim.assignment_id.as_str())
    });
    // Here the owner always notices the released claim before the outcome is reported.
    let release = relay
        .filter(|_| {
            matches!(
                case,
                Case::Writes | Case::CancelledIntegration | Case::ReviewerPlan
            )
        })
        .map(|relay| relay.hold_release(claim_key(&claim)));
    let mut task =
        Arc::new(backend.clone()).start_assignment_finalization(claim.clone(), providers.clone());
    if let Some(round) = round {
        reached(round.reached(), &mut task).await;
        let running = backend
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
                    "cancel-during-integration",
                    project,
                    &claim.assignment_id,
                    running.revision.get(),
                    "cancel",
                ),
            )
            .await
            .unwrap();
        round.release();
        round.finish("still running");
        let progress = task.await.unwrap();
        release
            .unwrap()
            .finish(progress.as_ref().err().map(|error| error.source_error()));
        assert!(
            matches!(answered(progress), AssignmentProgress::Controlled),
            "a confirmed cancellation is reported as one"
        );
        let stopped = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            stopped.execution_state,
            Some(ironloom_queue::factory::ExecutionState::Terminated)
        );
        assert!(stopped.active_assignment_id.is_none());
        assert!(store.uncertain_claims(node, None).await.unwrap().is_empty());
        for kind in ["assignment_integration", "assignment_publication"] {
            let records = store
                .assignment_records(kind, &claim.assignment_id, None, 100)
                .await
                .unwrap();
            assert!(
                records
                    .iter()
                    .all(|(_, record)| record.body["result"].is_null()
                        && record.body["materialized"].is_null()),
                "nothing was merged or delivered after the cancellation: {kind}"
            );
        }
        assert_eq!(remote.pushes.load(Ordering::SeqCst), 0);
        assert_eq!(remote.creates.load(Ordering::SeqCst), 0);
        return;
    }
    if matches!(case, Case::ReviewerPlan) {
        let progress = task.await.unwrap();
        release
            .unwrap()
            .finish(progress.as_ref().err().map(|error| error.source_error()));
        assert!(matches!(
            answered(progress),
            AssignmentProgress::WaitingForHuman
        ));
        let waiting = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            waiting.execution_state,
            Some(ironloom_queue::factory::ExecutionState::WaitingForHuman)
        );
        let proposed = waiting.plan.as_ref().unwrap();
        assert_eq!(proposed.scope, "A scope that the reviewer proposes");
        assert_eq!(proposed.revision.get(), plan.revision.get() + 1);
        assert!(
            waiting.approval.is_none(),
            "a new plan needs a new approval"
        );
        assert!(store.uncertain_claims(node, None).await.unwrap().is_empty());
        assert_eq!(remote.pushes.load(Ordering::SeqCst), 0);
        assert_eq!(remote.creates.load(Ordering::SeqCst), 0);
        return;
    }
    let progress = if caller_loss {
        let gate = gate.as_ref().unwrap();
        reached(gate.entered.notified(), &mut task).await;
        // Losing the caller's result handle does not abort the actual owned continuation.
        drop(task);
        gate.release();
        tokio::time::timeout(HUNG, async {
            loop {
                let snapshot = backend
                    .snapshot(
                        session.clone(),
                        conversation.session.conversation_id.clone(),
                    )
                    .await
                    .unwrap();
                if snapshot.execution_state
                    == Some(ironloom_queue::factory::ExecutionState::Completed)
                {
                    break;
                }
                completed.next().await.unwrap();
            }
        })
        .await
        .expect("the original detached owner did not record completion");
        None
    } else {
        let first = task.await.unwrap();
        if let Some(release) = release {
            release.finish(first.as_ref().err().map(|error| error.source_error()));
        }
        let progress = if lose_create {
            assert!(
                matches!(first, Err(error) if matches!(error.source_error(),ServiceError::Conflict))
            );
            let gate = SchedulerGate::open(database.url()).await;
            let uncertain: i64 = sqlx::query_scalar("SELECT count(*) FROM ironloom.external_mutations WHERE assignment_id=$1 AND operation='github.pr.create' AND state='uncertain'")
            .bind(claim.assignment_id.as_str()).fetch_one(&gate.pool).await.unwrap();
            assert_eq!(
                uncertain, 1,
                "lost response must preserve original uncertain admission"
            );
            assert_ne!(
                backend
                    .snapshot(
                        session.clone(),
                        conversation.session.conversation_id.clone()
                    )
                    .await
                    .unwrap()
                    .execution_state,
                Some(ironloom_queue::factory::ExecutionState::Completed)
            );
            gate.pool.close().await;
            let requests = provider.requests.load(Ordering::SeqCst);
            let result = Arc::new(backend.clone())
                .start_assignment_finalization(claim.clone(), providers)
                .await
                .unwrap();
            let result = answered(result);
            assert_eq!(
                provider.requests.load(Ordering::SeqCst),
                requests,
                "reconciliation must not restart completed role work"
            );
            result
        } else {
            answered(first)
        };
        Some(progress)
    };
    let (request, pull_request) = if let Some(progress) = progress {
        let AssignmentProgress::Delivered(result) = progress else {
            panic!("exact publication must complete")
        };
        (result.request, result.pull_request)
    } else {
        let originals = store
            .assignment_records("assignment_publication", &claim.assignment_id, None, 100)
            .await
            .unwrap();
        assert_eq!(
            originals.len(),
            1,
            "caller loss must retain the same original publication"
        );
        (
            serde_json::from_value::<ironloom_github::publication::PublicationRequest>(
                originals[0].1.body["request"].clone(),
            )
            .unwrap(),
            serde_json::from_value::<ironloom_github::publication::PublishedPullRequest>(
                originals[0].1.body["result"].clone(),
            )
            .unwrap(),
        )
    };
    assert_eq!(request.commit.as_str(), remote.head());
    assert_eq!(
        pull_request.url,
        "https://github.com/fixture/output/pull/23"
    );
    if writes || integration {
        let output = tokio::process::Command::new("/usr/bin/git")
            .env_clear()
            .arg("--git-dir")
            .arg(&remote.directory)
            .args([
                "show",
                &format!("{}:delivered.txt", request.commit.as_str()),
            ])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "Actual approved task edits"
        );
        let rounds = store
            .assignment_records("assignment_decision_round", &claim.assignment_id, None, 100)
            .await
            .unwrap();
        assert_eq!(
            rounds.len(),
            1,
            "production must prepare the actual mapped worker decision"
        );
        assert_eq!(
            rounds[0].1.body["purpose"]["kind"],
            if integration {
                "finalize_integration"
            } else {
                "source_commit"
            }
        );
        if integration {
            let steps = store
                .assignment_records("assignment_integration", &claim.assignment_id, None, 100)
                .await
                .unwrap();
            assert_eq!(steps.len(), 1);
            assert!(!steps[0].1.body["result"].is_null());
            assert!(
                store
                    .assignment_records("assignment_source_commit", &claim.assignment_id, None, 100)
                    .await
                    .unwrap()
                    .is_empty(),
                "integration is not a source-commit substitute"
            );
        }
    }
    assert_eq!(remote.pushes.load(Ordering::SeqCst), 1);
    assert_eq!(remote.creates.load(Ordering::SeqCst), 1);
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Completed)
    );
    assert!(store.uncertain_claims(node, None).await.unwrap().is_empty());
    drop(completed);
    let pending:i64=sqlx::query_scalar("SELECT count(*) FROM ironloom.external_mutations WHERE assignment_id=$1 AND state IN ('pending','uncertain')").bind(claim.assignment_id.as_str()).fetch_one(&SchedulerGate::open(database.url()).await.pool).await.unwrap();
    assert_eq!(pending, 0);
}
