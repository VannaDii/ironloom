//! Scripted process fixtures exercise service ownership; they do not qualify containment.
use super::*;
use ironloom_models::{
    factory::InferenceRequest,
    providers::{AdapterError, InferenceStream, Provider},
};
use ironloom_runtime::backend::AssignmentProgress;
use std::{path::PathBuf, time::Duration};

pub(super) struct CommandFixture {
    pub backend: FactoryBackend,
    pub store: Store,
    pub session: AuthenticatedSession,
    pub project: ProjectId,
    pub node: NodeId,
    pub authentication: Arc<AuthenticationBackend>,
    pub authority: Arc<dyn Authority>,
    pub projects_root: PathBuf,
    pub failure: Arc<std::sync::atomic::AtomicU8>,
    pub completed_effect: Arc<std::sync::Mutex<Option<ActorId>>>,
}
struct CommandProvider {
    mode: &'static str,
    failure: Arc<std::sync::atomic::AtomicU8>,
    completed_effect: Arc<std::sync::Mutex<Option<ActorId>>>,
    requests: Arc<std::sync::Mutex<Vec<InferenceRequest>>>,
}
impl Provider for CommandProvider {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            let brief = request
                .messages
                .iter()
                .find(|message| message.role == ironloom_models::factory::MessageRole::User)
                .and_then(|message| message.text.as_deref())
                .unwrap();
            let child = brief.starts_with("command child");
            let results = request
                .messages
                .iter()
                .filter(|message| message.tool_result.is_some())
                .count();
            let (name, arguments) = if child && results == 0 {
                let script = match self.mode {
                    "success" => {
                        #[cfg(target_os = "linux")]
                        let script = "printf output; printf error >&2; printf once >> command-owned/executions; sleep 0.2; head -c 131072 /dev/zero; head -c 131072 /dev/zero >&2";
                        // Match the same byte/truncation assertions without granting a new device.
                        #[cfg(target_os = "macos")]
                        let script = "printf output; printf error >&2; printf once >> command-owned/executions; sleep 0.2; printf '%131072s' ''; printf '%131072s' '' >&2";
                        script
                    }
                    "replay" | "revoked" => {
                        "printf protected-output; printf once >> command-owned/executions"
                    }
                    "release-failure" => {
                        "# release-failure\nprintf must-not-run >> command-owned/executions"
                    }
                    "uncertain" => "printf once >> command-owned/executions; sleep 3 & exit 0",
                    "timeout" | "cancel" | "owner-lost" => "printf waiting; sleep 30",
                    _ => "printf must-not-run >> command-owned/executions",
                };
                (
                    "command",
                    json!({"argv":["/bin/sh","-c",script],"timeout_ms":if self.mode=="timeout" {"30"} else {"10000"}}),
                )
            } else if child {
                (
                    "workflow",
                    json!({"action":"complete","summary":"command child accounted"}),
                )
            } else {
                (
                    "workflow",
                    match results {
                        0 => {
                            json!({"action":"plan","scope":"Exercise owned command","assumptions":[],"integration_order":[],"tasks":[{"task_id":"command-child","role_id":"product-manager","brief":format!("command child {}",self.mode),"write_files":["before-restart.txt"],"write_directories":["command-owned"],"depends_on":[]}],"acceptance_criteria":["Original process is observed"],"model_assignments":["fixture-profile"],"allowed_permissions":if self.mode=="denied" {json!(["workspace.write"])} else {json!(["workspace.write","command.execute"])}})
                        }
                        1 => {
                            json!({"action":"delegate_task","task_id":"command-child"})
                        }
                        _ => json!({"action":"complete","summary":"command root accounted"}),
                    },
                )
            };
            let call = json!({"tool_call_id":format!("{}-call-{results}",request.worker_id.as_str()),"name":name,"arguments":arguments});
            if child && results == 0 && matches!(self.mode, "replay" | "revoked") {
                *self.completed_effect.lock().unwrap() = Some(id(&format!(
                    "command-{}-{}",
                    request.worker_id.as_str(),
                    call["tool_call_id"].as_str().unwrap()
                )));
                self.failure.store(7, std::sync::atomic::Ordering::SeqCst);
            }
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            for (kind, text, tool_call_id) in [
                (
                    "tool_ready",
                    call.to_string(),
                    Some(call["tool_call_id"].clone()),
                ),
                ("completed", String::new(), None),
            ] {
                sender.send(serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"usage":null,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":tool_call_id,"kind":kind,"text":text,"state":null})).unwrap()).await.unwrap();
            }
            Ok(receiver)
        })
    }
    fn cancel(&self, _: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
impl CommandFixture {
    fn submit<'a>(
        &'a self,
        backend: &'a FactoryBackend,
        command: Command,
    ) -> BoxFuture<'a, Result<CommandReceipt, ServiceError>> {
        Box::pin(backend.command(self.session.clone(), command))
    }
    pub fn exercise(self) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            let temporary = tempfile::tempdir().unwrap();
            #[cfg(target_os = "linux")]
            let helper = temporary.path().join("scripted-contained-child");
            #[cfg(target_os = "linux")]
            prepare_scripted_helper(&helper).await;
            #[cfg(target_os = "macos")]
            let helper = PathBuf::from(env!("CARGO_BIN_EXE_ironloom"));
            #[cfg(target_os = "macos")]
            let modes = [
                "denied",
                "success",
                "timeout",
                "cancel",
                "replay",
                "revoked",
                "owner-lost",
            ];
            #[cfg(target_os = "linux")]
            let modes = [
                "denied",
                "unavailable",
                "release-failure",
                "success",
                "timeout",
                "cancel",
                "replay",
                "revoked",
                "uncertain",
            ];
            for mode in modes {
                self.case(mode, &helper).await;
            }
        })
    }
    fn case<'a>(&'a self, mode: &'static str, helper: &'a std::path::Path) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let runner = ironloom_workers::sandbox::Runner::new(
                if mode == "unavailable" {
                    PathBuf::from("/missing-scripted-helper")
                } else {
                    helper.into()
                },
                platform_sandbox(),
            )
            .unwrap();
            let backend = Arc::new(self.backend.clone().with_command_runner(Arc::new(runner)));
            let conversation = backend
                .create_conversation(
                    self.session.clone(),
                    CreateConversation::new(CreateConversationData {
                        command_id: CommandId::new(format!("command-{mode}-conversation")).unwrap(),
                        project_id: self.project.clone(),
                    })
                    .unwrap(),
                )
                .await
                .unwrap()
                .session
                .conversation_id
                .clone();
            self.submit(&backend,serde_json::from_value(json!({"command_id":format!("command-{mode}-input"),"project_id":self.project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation,"text":format!("command root {mode}")}}})).unwrap()).await.unwrap();
            let requests = Arc::new(std::sync::Mutex::new(vec![]));
            let providers: BTreeMap<_, Arc<dyn Provider>> = BTreeMap::from([(
                id("fixture"),
                Arc::new(CommandProvider {
                    mode,
                    failure: self.failure.clone(),
                    completed_effect: self.completed_effect.clone(),
                    requests: requests.clone(),
                }) as Arc<dyn Provider>,
            )]);
            let claim = self
                .store
                .claim_next(
                    &self.node,
                    &id(&format!("command-{mode}-plan")),
                    Duration::from_secs(30),
                )
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                backend
                    .clone()
                    .start_assignment(claim, providers.clone())
                    .await
                    .unwrap()
                    .unwrap(),
                AssignmentProgress::WaitingForHuman
            ));
            let snapshot = backend
                .snapshot(self.session.clone(), conversation.clone())
                .await
                .unwrap();
            let plan = snapshot.plan.as_ref().unwrap();
            self.submit(&backend,serde_json::from_value(json!({"command_id":format!("command-{mode}-approval"),"project_id":self.project,"expected_revision":snapshot.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":self.session.operator_id}}}})).unwrap()).await.unwrap();
            let claim = self
                .store
                .claim_next(
                    &self.node,
                    &id(&format!("command-{mode}-execution")),
                    Duration::from_secs(30),
                )
                .await
                .unwrap()
                .unwrap();
            let workspace = backend
                .assignment_workspace(
                    &claim,
                    &WorkerId::new(format!("{}-root", claim.assignment_id.as_str())).unwrap(),
                )
                .await
                .unwrap();
            tokio::fs::create_dir(workspace.root().join("command-owned"))
                .await
                .unwrap();
            let running = backend
                .clone()
                .start_assignment(claim.clone(), providers.clone());
            if mode == "cancel" {
                tokio::time::timeout(Duration::from_secs(5),async {
                    loop {
                        if let Some((worker,call)) = pending_call(&requests) {
                            let process = id(&format!("command-{}-{}",worker.as_str(),call.as_str()));
                            if self.store.process(&process).await.unwrap().is_some_and(|record|record.state==ironloom_storage::postgres::processes::ProcessState::Running)
                                && self.store.events(&conversation, 0, 100).await.unwrap().iter().any(|event| event["event"]["kind"] == "stdout" && event["event"]["tool_call_id"] == call.as_str()) {break;}
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.expect("command did not reach durable running identity");
                let snapshot = backend
                    .snapshot(self.session.clone(), conversation.clone())
                    .await
                    .unwrap();
                self.submit(
                    &backend,
                    control(
                        &format!("command-{mode}-cancel"),
                        &self.project,
                        &claim.assignment_id,
                        snapshot.revision.get(),
                        "cancel",
                    ),
                )
                .await
                .unwrap();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(5), running)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap(),
                    AssignmentProgress::Controlled
                ));
            } else if mode == "owner-lost" {
                let key = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let Some((worker, call)) = pending_call(&requests) {
                            let key = id(&format!("command-{}-{}", worker.as_str(), call.as_str()));
                            if self.store.process(&key).await.unwrap().is_some_and(|record| {
                                record.state == ironloom_storage::postgres::processes::ProcessState::Running && record.stage.is_some()
                            }) && self.store.events(&conversation, 0, 100).await.unwrap().iter().any(|event| {
                                event["event"]["kind"] == "stdout" && event["event"]["tool_call_id"] == call.as_str()
                            }) { break key; }
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.expect("native command did not release its original payload");
                self.store.uncertain_claim(&claim).await.unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_secs(10), running)
                        .await
                        .unwrap()
                        .unwrap()
                        .is_err()
                );
                let process = self.store.process(&key).await.unwrap().unwrap();
                assert_eq!(
                    process.state,
                    ironloom_storage::postgres::processes::ProcessState::Uncertain
                );
                assert!(process.identity.is_some() && process.stage.is_some());
                assert_eq!(process.cleanup, None);
                assert!(
                    self.store
                        .get("command_outcome", &key)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(
                    backend
                        .clone()
                        .start_assignment(claim.clone(), providers)
                        .await
                        .unwrap()
                        .is_err()
                );
                assert!(
                    self.store
                        .claim_next(
                            &self.node,
                            &id("native-owner-loss-replacement"),
                            Duration::from_secs(30)
                        )
                        .await
                        .unwrap()
                        .is_none()
                );
                return;
            } else if mode == "uncertain" {
                assert!(
                    running.await.unwrap().is_err(),
                    "descendant-held output must not become a successful command outcome"
                );
                let (worker, call) = pending_call(&requests).unwrap();
                let key = id(&format!("command-{}-{}", worker.as_str(), call.as_str()));
                let original = self.store.process(&key).await.unwrap().unwrap();
                assert_eq!(
                    original.state,
                    ironloom_storage::postgres::processes::ProcessState::Uncertain
                );
                assert_eq!(original.fence, claim.fence);
                assert_eq!(original.instance, claim.instance);
                assert_eq!(original.node, claim.node_id);
                assert!(original.pid.is_some() && original.identity.is_some());
                assert!(original.stage.is_some());
                assert!(
                    self.store
                        .get("command_outcome", &key)
                        .await
                        .unwrap()
                        .is_none()
                );
                let pool = sqlx::PgPool::connect(
                    &std::env::var("IRONLOOM_WORKFLOW_TEST_DATABASE_URL").unwrap(),
                )
                .await
                .unwrap();
                sqlx::query("UPDATE ironloom.dispatch SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE assignment_id=$1")
                    .bind(claim.assignment_id.as_str()).execute(&pool).await.unwrap();
                pool.close().await;
                assert!(
                    backend
                        .clone()
                        .start_assignment(claim.clone(), providers)
                        .await
                        .unwrap()
                        .is_err()
                );
                assert!(
                    self.store
                        .claim_next(
                            &self.node,
                            &id("command-uncertain-replacement"),
                            Duration::from_secs(30)
                        )
                        .await
                        .unwrap()
                        .is_none()
                );
                let current = self.store.process(&key).await.unwrap().unwrap();
                assert_eq!(current.state, original.state);
                assert_eq!(current.pid, original.pid);
                assert_eq!(current.boot, original.boot);
                assert_eq!(current.identity, original.identity);
                assert_eq!(current.stage, original.stage);
                assert_eq!(current.fence, original.fence);
                assert_eq!(
                    tokio::fs::read(workspace.root().join("command-owned/executions"))
                        .await
                        .unwrap(),
                    b"once"
                );
                return;
            } else if matches!(mode, "replay" | "revoked") {
                let interrupted = running.await.unwrap();
                assert!(
                    matches!(interrupted, Err(error) if matches!(error.source_error(),ServiceError::Authentication(_))),
                    "result delivery must fail after the durable command outcome"
                );
                let (worker, call) = pending_call(&requests).unwrap();
                let key = id(&format!("command-{}-{}", worker.as_str(), call.as_str()));
                let saved = self
                    .store
                    .get("command_outcome", &key)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    tokio::fs::read(workspace.root().join("command-owned/executions"))
                        .await
                        .unwrap(),
                    b"once"
                );
                tokio::fs::write(
                    workspace.root().join("command-owned/executions"),
                    b"retained edit",
                )
                .await
                .unwrap();
                self.failure.store(
                    if mode == "revoked" { 8 } else { 0 },
                    std::sync::atomic::Ordering::SeqCst,
                );
                let reconstructed = FactoryBackend::new(
                    self.store.clone(),
                    self.authentication.clone(),
                    self.authority.clone(),
                    BackendInfrastructure {
                        node_id: self.node.clone(),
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
                    ironloom_workers::sandbox::Runner::new(helper.into(), platform_sandbox())
                        .unwrap(),
                ));
                assert!(matches!(
                    Arc::new(reconstructed)
                        .start_assignment(claim.clone(), providers)
                        .await
                        .unwrap()
                        .unwrap(),
                    AssignmentProgress::RoleWorkFinished(_)
                ));
                assert_eq!(
                    tokio::fs::read(workspace.root().join("command-owned/executions"))
                        .await
                        .unwrap(),
                    b"retained edit"
                );
                let current = self
                    .store
                    .get("command_outcome", &key)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(current.body, saved.body);
                assert_eq!(current.revision, saved.revision);
                let result = result(&requests);
                if mode == "revoked" {
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&result.content).unwrap()["outcome"],
                        "denied"
                    );
                    assert!(!result.content.contains("protected-output"));
                } else {
                    assert!(result.content.contains("protected-output"));
                }
                self.failure.store(0, std::sync::atomic::Ordering::SeqCst);
            } else if mode == "success" {
                drop(running);
                let root = id(&format!("{}-root", claim.assignment_id.as_str()));
                tokio::time::timeout(Duration::from_secs(5), async {
                    while self
                        .store
                        .get("role_outcome", &root)
                        .await
                        .unwrap()
                        .is_none()
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("caller loss stopped owned command scheduling");
                assert_eq!(
                    tokio::fs::read(workspace.root().join("command-owned/executions"))
                        .await
                        .unwrap(),
                    b"once"
                );
                tokio::fs::write(
                    workspace.root().join("command-owned/executions"),
                    b"retained edit",
                )
                .await
                .unwrap();
                assert!(matches!(
                    backend
                        .clone()
                        .start_assignment(claim.clone(), providers)
                        .await
                        .unwrap()
                        .unwrap(),
                    AssignmentProgress::RoleWorkFinished(_)
                ));
                assert_eq!(
                    tokio::fs::read(workspace.root().join("command-owned/executions"))
                        .await
                        .unwrap(),
                    b"retained edit"
                );
            } else {
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(5), running)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap(),
                    AssignmentProgress::RoleWorkFinished(_)
                ));
            }
            let (worker, call) = pending_call(&requests).unwrap();
            let key = id(&format!("command-{}-{}", worker.as_str(), call.as_str()));
            let outcome = self.store.get("command_outcome", &key).await.unwrap();
            if mode == "denied" {
                assert!(outcome.is_none());
                assert!(self.store.process(&key).await.unwrap().is_none());
                let result = result(&requests);
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&result.content).unwrap()["outcome"],
                    "approval_required"
                );
            } else {
                let outcome = outcome.unwrap();
                let process = self.store.process(&key).await.unwrap().unwrap();
                assert!(process.state.terminal());
                if mode == "unavailable" {
                    assert_eq!(
                        process.state,
                        ironloom_storage::postgres::processes::ProcessState::NotStarted
                    );
                } else {
                    assert_eq!(
                        process.state,
                        ironloom_storage::postgres::processes::ProcessState::Stopped
                    );
                    assert!(process.pid.is_some() && process.identity.is_some());
                    assert!(process.stage.is_some());
                    assert_ne!(
                        process
                            .stage
                            .as_ref()
                            .map(ironloom_core::CommandProcessIdentity::pid),
                        process.pid
                    );
                    let content: serde_json::Value =
                        serde_json::from_value(outcome.body["content"].clone())
                            .and_then(|text: String| serde_json::from_str(&text))
                            .unwrap();
                    if mode == "release-failure" {
                        assert_eq!(content["outcome"], "unavailable");
                    } else if mode == "success" {
                        assert_eq!(content["stdout"]["bytes"], "131078");
                        assert_eq!(content["stderr"]["bytes"], "131077");
                        assert_eq!(content["stdout"]["truncated"], true);
                        assert_eq!(content["stderr"]["truncated"], true);
                        assert_eq!(content["exit_code"], 0);
                    } else if matches!(mode, "replay" | "revoked") {
                        assert_eq!(content["stdout"]["text"], "protected-output");
                    } else if mode == "timeout" {
                        assert_eq!(content["timed_out"], true);
                    } else {
                        assert_eq!(content["cancelled"], true);
                    }
                }
            }
            if !matches!(mode, "success" | "replay" | "revoked") {
                assert!(!workspace.root().join("command-owned/executions").exists());
            }
            if mode != "cancel" {
                let snapshot = backend
                    .snapshot(self.session.clone(), conversation)
                    .await
                    .unwrap();
                self.submit(
                    &backend,
                    control(
                        &format!("command-{mode}-cleanup"),
                        &self.project,
                        &claim.assignment_id,
                        snapshot.revision.get(),
                        "cancel",
                    ),
                )
                .await
                .unwrap();
                backend
                    .reconcile_control_boundary(&claim)
                    .await
                    .unwrap()
                    .unwrap();
            }
        })
    }
}
fn pending_call(
    requests: &std::sync::Mutex<Vec<InferenceRequest>>,
) -> Option<(WorkerId, ToolCallId)> {
    requests
        .lock()
        .unwrap()
        .iter()
        .find(|request| {
            request.messages.iter().any(|message| {
                message
                    .text
                    .as_ref()
                    .is_some_and(|text| text.starts_with("command child"))
            })
        })
        .map(|request| {
            (
                request.worker_id.clone(),
                ToolCallId::new(format!("{}-call-0", request.worker_id.as_str())).unwrap(),
            )
        })
}
fn result(
    requests: &std::sync::Mutex<Vec<InferenceRequest>>,
) -> ironloom_models::factory::ToolResult {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| {
            request.messages.iter().any(|message| {
                message
                    .text
                    .as_ref()
                    .is_some_and(|text| text.starts_with("command child"))
            })
        })
        .flat_map(|request| request.messages.iter())
        .find_map(|message| message.tool_result.clone())
        .unwrap()
}

/// Creates only the deterministic process helper shared by public command/gate scenarios.
#[cfg(target_os = "linux")]
pub(super) async fn prepare_scripted_helper(helper: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    // This trusted fixture runs only the supplied deterministic shell snippets.
    // Production Runner still requires the real containment helper without fallback.
    tokio::fs::write(
        helper,
        br#"#!/usr/bin/python3
import json,os,sys
r=json.loads(sys.stdin.buffer.readline())['launch']
read,write=os.pipe()
pid=os.fork()
if pid==0:
    os.close(0)
    os.close(write)
    if os.read(read,1)!=b'r': os._exit(1)
    os.close(read)
    os.chdir(r['worktree'])
    os.execve(r['command'][0],r['command'],{})
os.close(read)
if 'release-failure' in r['command'][-1]:
    os.close(0)
    print(json.dumps({'child-pid':pid}),flush=True)
    os.waitpid(pid,0)
    os._exit(1)
print(json.dumps({'child-pid':pid}),flush=True)
if sys.stdin.buffer.read(1)!=b'r': os.kill(pid,9)
else: os.write(write,b'r')
os.close(write)
_,status=os.waitpid(pid,0)
os._exit(os.waitstatus_to_exitcode(status) if os.WIFEXITED(status) else 1)
"#,
    )
    .await
    .unwrap();
    tokio::fs::set_permissions(helper, std::fs::Permissions::from_mode(0o700))
        .await
        .unwrap();
}

fn platform_sandbox() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/usr/bin/bwrap")
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/usr/bin/sandbox-exec")
    }
}
