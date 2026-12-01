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

struct Remote {
    directory: std::path::PathBuf,
    pr: Mutex<Option<serde_json::Value>>,
    pushes: AtomicUsize,
    creates: AtomicUsize,
    lose_create: AtomicBool,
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
        Box::pin(async move {
            let count = request
                .messages
                .iter()
                .filter(|message| message.tool_result.is_some())
                .count();
            let call = if request.worker_id.as_str().starts_with("review-") {
                if count == 0 {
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
                if count == 0 {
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
}

pub(super) async fn run(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    credential: &CredentialId,
    fixture: (&std::path::Path, Case),
) {
    let (projects_root, case) = fixture;
    let lose_create = matches!(case, Case::LostResponse);
    let writes = matches!(case, Case::Writes);
    // Seed existing history before the assignment. This specifically tests delivery of genuinely
    // committed source; writable-task automatic commit preparation is a separate public case.
    let repository = projects_root.join(project.as_str()).join("repository");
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
    let remote = Arc::new(Remote {
        directory: remote_dir,
        pr: Mutex::new(None),
        pushes: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        lose_create: AtomicBool::new(lose_create),
    });
    let helper = temporary.path().join("delivery-scripted-child");
    command_cases::prepare_scripted_helper(&helper).await;
    let backend = backend
        .clone()
        .with_publication_writer(remote.clone())
        .with_project_github(remote.clone())
        .with_command_runner(Arc::new(
            ironloom_workers::sandbox::Runner::new(helper, "/usr/bin/bwrap".into()).unwrap(),
        ));
    let global = backend.configuration(session.clone(), None).await.unwrap();
    let mut setup = serde_json::to_value(&global.setup).unwrap();
    setup["publish_branch"] = json!(true);
    let mut models = serde_json::to_value(&global.models).unwrap();
    models[0]["generation_controls"]["max_duration_ms"] = json!("30000");
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"delivery-consent","project_id":null,"expected_revision":global.revision,"changes":{"setup":setup,"models":models}})).unwrap())).await.unwrap();
    let local = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    Box::pin(backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"delivery-destination","project_id":project,"expected_revision":local.revision,"changes":{
        "publication":{"destination":{"repository":"fixture/output","credential_id":credential,"branch":"delivery/exact","base_branch":"main"}},
        "validation":{"required_gates":[{"gate_id":"delivery-check","argv":["/bin/sh","-c","test -f delivered.txt"],"timeout_ms":"5000"}],"reviewer_role_id":"product-manager"}}})).unwrap())).await.unwrap();
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"delivery-conversation","project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":"delivery-input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Deliver the approved exact source"}}})).unwrap())).await.unwrap();
    let proposal = store
        .claim_next(
            node,
            &id("delivery-plan-owner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    Box::pin(backend.publish_plan(&proposal,serde_json::from_value(json!({"plan_id":"delivery-plan","revision":"1","project_id":project,"scope":"Publish exact approved source",
        "assumptions":[],"integration_order":[],"tasks":[{"task_id":"inspect-source","role_id":"product-manager","brief":"Inspect committed source","write_files":if writes { vec!["delivered.txt"] } else { vec![] },"write_directories":[],"depends_on":[]}],
        "acceptance_criteria":["Current gates and independent review pass"],"content_hash":"untrusted","model_assignments":["fixture-profile"],"allowed_permissions":if writes {vec!["publication.publish","workspace.write"]} else {vec!["publication.publish"]}})).unwrap())).await.unwrap();
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    Box::pin(backend.command(session.clone(),serde_json::from_value(json!({"command_id":"delivery-plan-approval","project_id":project,"expected_revision":snapshot.revision,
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
    });
    let providers = BTreeMap::from([(
        id("fixture"),
        provider.clone() as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    let first = Arc::new(backend.clone())
        .start_assignment_finalization(claim.clone(), providers.clone())
        .await
        .unwrap();
    let progress = if lose_create {
        assert!(matches!(first, Err(ServiceError::Conflict)));
        let gate = SchedulerGate::open().await;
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
            .unwrap()
            .unwrap();
        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            requests,
            "reconciliation must not restart completed role work"
        );
        result
    } else {
        first.unwrap()
    };
    let AssignmentProgress::Delivered(result) = progress else {
        panic!("exact publication must complete")
    };
    assert_eq!(result.request.commit.as_str(), remote.head());
    assert_eq!(
        result.pull_request.url,
        "https://github.com/fixture/output/pull/23"
    );
    if writes {
        let output = tokio::process::Command::new("/usr/bin/git")
            .env_clear()
            .arg("--git-dir")
            .arg(&remote.directory)
            .args([
                "show",
                &format!("{}:delivered.txt", result.request.commit.as_str()),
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
            "production must prepare the actual mapped worker commit round"
        );
        assert_eq!(rounds[0].1.body["purpose"]["kind"], "source_commit");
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
    let pending:i64=sqlx::query_scalar("SELECT count(*) FROM ironloom.external_mutations WHERE assignment_id=$1 AND state IN ('pending','uncertain')").bind(claim.assignment_id.as_str()).fetch_one(&SchedulerGate::open().await.pool).await.unwrap();
    assert_eq!(pending, 0);
}
