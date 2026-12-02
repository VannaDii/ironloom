use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ironloom_config::factory::ProviderEndpoint;
use ironloom_core::*;
use ironloom_models::{
    factory::{InferenceRequest, InferenceRequestData},
    providers::{AdapterError, InferenceStream, Provider, http::Credentials},
};
use ironloom_observability::factory::BillingMode;
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome, Permission, ResourceKind},
    live::{Authority, AuthorityInvalidation, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    provider_credentials::ProviderCredentials,
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{Operation, Store, dispatch::DispatchLease},
    secrets::SecretCipher,
};
use ironloom_workers::factory::WorkerEvent;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc};

struct ControlGate {
    assignment: AssignmentId,
    checks: AtomicUsize,
    entered: Notify,
    release: Notify,
}
#[derive(Default)]
struct OpeningGate {
    entered: Notify,
    release: Notify,
    checks: AtomicUsize,
    resolved: AtomicBool,
}
struct OpeningContext {
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    endpoint: ProviderEndpoint,
    grants: Arc<Grants>,
    gate: Arc<OpeningGate>,
    before_resolve: bool,
}
struct Grants {
    control_gate: Mutex<Option<Arc<ControlGate>>>,
    opening_gate: Mutex<Option<Arc<OpeningGate>>>,
    deny_use: AtomicBool,
    deny_human: AtomicBool,
    deny_worker: AtomicBool,
    invalidations: tokio::sync::watch::Sender<u64>,
}
impl Default for Grants {
    fn default() -> Self {
        Self {
            control_gate: Mutex::new(None),
            opening_gate: Mutex::new(None),
            deny_use: AtomicBool::new(false),
            deny_human: AtomicBool::new(false),
            deny_worker: AtomicBool::new(false),
            invalidations: tokio::sync::watch::channel(0).0,
        }
    }
}
struct GrantChange(tokio::sync::watch::Receiver<u64>);
impl AuthorityInvalidation for GrantChange {
    fn next(&mut self) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async move {
            self.0
                .changed()
                .await
                .map_err(|_| AuthorizationError::Unavailable)
        })
    }
}
impl Authority for Grants {
    fn subscribe_invalidation(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn AuthorityInvalidation>, AuthorizationError>> {
        Box::pin(async move {
            Ok(Box::new(GrantChange(self.invalidations.subscribe()))
                as Box<dyn AuthorityInvalidation>)
        })
    }

    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        let gate = self.control_gate.lock().unwrap().clone();
        let opening = self.opening_gate.lock().unwrap().clone();
        Box::pin(async move {
            if request.permission == Permission::UseCredential
                && let Some(opening) = opening
                && opening.checks.fetch_add(1, Ordering::SeqCst) == 0
            {
                // This check is inside the real callback's conversation/dispatch/session guard.
                opening.entered.notify_one();
                opening.release.notified().await;
            }

            if let Some(gate) = gate
                && request.worker_id.is_none()
                && request.permission == Permission::Operate
                && request.resource.kind == ResourceKind::Assignment
                && request.resource.id.as_str() == gate.assignment.as_str()
                && gate.checks.fetch_add(1, Ordering::SeqCst) == 1
            {
                // The owning control path has its conversation and assignment UPDATE locks now.
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            if request.permission == Permission::UseCredential
                && self.deny_use.load(Ordering::SeqCst)
                || request.permission == Permission::Operate
                    && request.worker_id.is_none()
                    && self.deny_human.load(Ordering::SeqCst)
                || request.worker_id.is_some() && self.deny_worker.load(Ordering::SeqCst)
            {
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
struct HeldStream {
    request: InferenceRequest,
    sender: mpsc::Sender<WorkerEvent>,
}
struct HeldProvider {
    requests: mpsc::Sender<InferenceRequest>,
    streams: Mutex<BTreeMap<InferenceId, HeldStream>>,
    terminal_on_cancel: AtomicBool,
    cancelled: Notify,
    terminal_sent: Notify,
    opening: Mutex<Option<OpeningContext>>,
}
impl Provider for HeldProvider {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        let context = self.opening.lock().unwrap().take();
        Box::pin(async move {
            self.requests
                .send(request.clone())
                .await
                .map_err(|_| AdapterError::Interrupted)?;
            if let Some(context) = context {
                if context.before_resolve {
                    context.gate.entered.notify_one();
                    context.gate.release.notified().await;
                } else {
                    *context.grants.opening_gate.lock().unwrap() = Some(context.gate.clone());
                }
                let callback = ProviderCredentials::new(
                    context.backend,
                    context.session,
                    context.endpoint,
                    request.clone(),
                )?;
                callback.resolve(&request).await?;
                context.gate.resolved.store(true, Ordering::SeqCst);
                *context.grants.opening_gate.lock().unwrap() = None;
            }
            let (sender, receiver) = mpsc::channel(1);
            self.streams
                .lock()
                .unwrap()
                .insert(request.inference_id.clone(), HeldStream { request, sender });
            Ok(receiver)
        })
    }
    fn cancel(&self, id: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            let stream = self.streams.lock().unwrap().remove(&id);
            self.cancelled.notify_one();
            if let Some(stream) = stream
                && self.terminal_on_cancel.load(Ordering::SeqCst)
            {
                stream
                    .sender
                    .send(response_event(&stream.request, "termination_confirmed", ""))
                    .await
                    .map_err(|_| AdapterError::Interrupted)?;
                self.terminal_sent.notify_one();
            }
            Ok(())
        })
    }
}
fn response_event(request: &InferenceRequest, kind: &str, text: &str) -> WorkerEvent {
    serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,
        "item_id":request.item_id,"usage":null,"assignment_id":request.assignment_id,
        "inference_id":request.inference_id,"tool_call_id":null,"kind":kind,"text":text,"state":if kind=="termination_confirmed" {json!("terminated")} else {json!(null)}})).unwrap()
}
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
struct Case {
    project: ProjectId,
    conversation: ConversationId,
    endpoint: ProviderEndpoint,
    models: serde_json::Value,
    revision: Counter,
    request: InferenceRequest,
    opening: Option<Arc<OpeningGate>>,
    claim: DispatchLease,
    task: tokio::task::JoinHandle<
        Result<ironloom_supervisor::response::CompletedResponse, ServiceError>,
    >,
}
struct RemoteOpening {
    provider: Arc<dyn Provider>,
    requests: mpsc::Sender<InferenceRequest>,
    release: Arc<Notify>,
}
impl Provider for RemoteOpening {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        Box::pin(async move {
            self.requests
                .send(request.clone())
                .await
                .map_err(|_| AdapterError::Interrupted)?;
            self.release.notified().await;
            self.provider.stream(request).await
        })
    }
    fn cancel(&self, request: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        self.provider.cancel(request)
    }
}
struct PreparedCase {
    project: ProjectId,
    configured: ConfigurationSnapshot,
    snapshot: ConversationSnapshot,
    claim: DispatchLease,
}
struct Fixture {
    store: Store,
    auth: Arc<AuthenticationBackend>,
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    grants: Arc<Grants>,
    node: NodeId,
    root: tempfile::TempDir,
    credential: CredentialId,
    provider: Arc<HeldProvider>,
    requests: mpsc::Receiver<InferenceRequest>,
}
impl Fixture {
    async fn open(store: Store) -> Self {
        let installation = id("provider-credentials-fixture");
        store
            .initialize(&installation, b"fixture-token")
            .await
            .unwrap();
        let grants = Arc::new(Grants::default());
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
        let login = auth
            .register(
                serde_json::from_value(
                    json!({"username":"provider-owner","password":"fixture-password-only"}),
                )
                .unwrap(),
                None,
                Some("fixture-token"),
            )
            .await
            .unwrap();
        auth.bootstrap(
            login.session.clone(),
            serde_json::from_value(json!({"token":"fixture-token"})).unwrap(),
        )
        .await
        .unwrap();
        let session = login.session;
        let node = NodeId::new("provider-node").unwrap();
        store
            .enroll_node(
                NodeEnrollment::new(NodeEnrollmentData {
                    installation_id: InstallationId::new(installation.as_str()).unwrap(),
                    node_id: node.clone(),
                    host_id: HostId::new("fixture-host").unwrap(),
                    approved_by: session.operator_id.clone(),
                    public_key: id("fixture-public-key"),
                    key_access_ref: CredentialId::new("fixture-key-reference").unwrap(),
                    protocol_revision: Counter::new(1),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let backend = Arc::new(
            FactoryBackend::new(
                store.clone(),
                auth.clone(),
                grants.clone(),
                BackendInfrastructure {
                    node_id: node.clone(),
                    providers: BTreeSet::new(),
                    engines: vec![],
                    devices: vec![],
                    sandbox_available: true,
                    projects_root: root.path().into(),
                },
            )
            .await
            .unwrap()
            .with_remote_http(),
        );
        let credential=backend.credential(session.clone(),serde_json::from_value(json!({"command_id":"create-provider-credential","credential_id":null,"expected_revision":"0","operation":"create",
        "label":"fixture-provider","secret":{"type":"token","value":"inert fixture secret; never sent to a provider"},"grantee":null,"permissions":[],"revoke":false})).unwrap()).await.unwrap().unwrap().credential_id.clone();
        backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"global-fixture-setup","project_id":null,"expected_revision":"1","changes":{
        "setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}
    }})).unwrap()).await.unwrap();
        let (sender, requests) = mpsc::channel(4);
        let provider = Arc::new(HeldProvider {
            requests: sender,
            streams: Mutex::new(BTreeMap::new()),
            terminal_on_cancel: AtomicBool::new(false),
            cancelled: Notify::new(),
            terminal_sent: Notify::new(),
            opening: Mutex::new(None),
        });
        Self {
            store: store.clone(),
            auth,
            backend: backend.clone(),
            session: session.clone(),
            grants: grants.clone(),
            node,
            root,
            credential,
            provider,
            requests,
        }
    }

    async fn case(&mut self, name: &str) -> Case {
        self.case_with(name, self.credential.clone(), BillingMode::ApiKey)
            .await
    }
    async fn case_with(
        &mut self,
        name: &str,
        credential: CredentialId,
        billing: BillingMode,
    ) -> Case {
        self.case_with_remote(name, credential, billing, None).await
    }
    async fn case_with_remote(
        &mut self,
        name: &str,
        credential: CredentialId,
        billing: BillingMode,
        remote: Option<(String, Arc<Notify>)>,
    ) -> Case {
        let PreparedCase {
            project,
            configured,
            snapshot,
            claim,
        } = self
            .prepare_case(
                name,
                credential,
                billing,
                remote.as_ref().map(|(base, _)| base.as_str()),
            )
            .await;
        let providers: BTreeMap<ActorId, Arc<dyn Provider>> = if let Some((_, release)) = remote {
            let mut captured = claim.clone();
            if name == "remote-foreign-fence" {
                captured.fence = Counter::new(claim.fence.get() + 1);
            }
            self.backend
                .assignment_remote_providers(&captured)
                .await
                .unwrap()
                .into_iter()
                .map(|(id, provider)| {
                    (
                        id,
                        Arc::new(RemoteOpening {
                            provider,
                            requests: self.provider.requests.clone(),
                            release: release.clone(),
                        }) as Arc<dyn Provider>,
                    )
                })
                .collect()
        } else {
            BTreeMap::from([(id("fixture"), self.provider.clone() as Arc<dyn Provider>)])
        };
        let opening = name
            .starts_with("opening-")
            .then(|| Arc::new(OpeningGate::default()));
        if let Some(gate) = &opening {
            *self.provider.opening.lock().unwrap() = Some(OpeningContext {
                backend: self.backend.clone(),
                session: self.session.clone(),
                endpoint: configured.endpoints[0].clone(),
                grants: self.grants.clone(),
                gate: gate.clone(),
                before_resolve: name == "opening-cancel",
            });
        }
        let task = self.backend.clone().start_role_response(
            claim.clone(),
            WorkerId::new(format!("worker-{name}")).unwrap(),
            id("product-manager"),
            "Only this inert fixture brief".into(),
            providers,
        );
        let request = tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.assignment_id, claim.assignment_id);
        Case {
            project,
            conversation: snapshot.session.conversation_id.clone(),
            endpoint: configured.endpoints[0].clone(),
            models: serde_json::to_value(&configured.models).unwrap(),
            revision: configured.revision,
            request,
            opening,
            claim,
            task,
        }
    }
    async fn prepare_case(
        &mut self,
        name: &str,
        credential: CredentialId,
        billing: BillingMode,
        endpoint_base: Option<&str>,
    ) -> PreparedCase {
        let base = if billing == BillingMode::Account {
            "https://chatgpt.com/backend-api/codex/"
        } else {
            "https://provider.invalid/v1/"
        };
        let base = endpoint_base.unwrap_or(base);
        let project = ProjectId::new(name).unwrap();
        let repository = self.root.path().join(name).join("repository");
        std::fs::create_dir_all(&repository).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "test: seed credential fixture",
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
        let command = CommandId::new(format!("project-{name}")).unwrap();
        let Operation::Write(mut batch) = self
            .store
            .begin(
                &self.session.operator_id,
                &command,
                &json!({}),
                &id(command.as_str()),
            )
            .await
            .unwrap()
        else {
            panic!("fresh project fixture")
        };
        batch
            .create_project(&project, name, Some(&id(self.node.as_str())))
            .await
            .unwrap();
        batch.commit(&json!({})).await.unwrap();
        let configured=self.backend.configure(self.session.clone(),serde_json::from_value(json!({
            "command_id":format!("configure-{name}"),"project_id":project,"expected_revision":"1","changes":{
                "endpoints":[{"provider":"fixture","base":base,"dialect":"responses","billing":billing,"streaming":true,"tools":true,"stream_usage":true,"reasoning_efforts":[]}],
                "models":[{"profile_id":"fixture-profile","provider":"fixture","model_id":"inert-model","generation_controls":{"max_output_tokens":"128","max_duration_ms":if name=="opening-timeout" {"1000"} else {"60000"},"repetition_window":if name=="repetition-wide" {"64"} else {"16"}},"credential_id":credential,"billing":billing,"engine":null,"device_bindings":[]}],
                "roles":[{"name":"Fixture worker","role_id":"product-manager","enabled":true,"model_profile_id":"fixture-profile","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"product-manager"}]
            }
        })).unwrap()).await.unwrap();
        assert!(
            configured.execution_ready,
            "{:?}",
            configured.unmet_prerequisites
        );
        let conversation = self
            .backend
            .create_conversation(
                self.session.clone(),
                CreateConversation::new(CreateConversationData {
                    command_id: CommandId::new(format!("conversation-{name}")).unwrap(),
                    project_id: project.clone(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        self.backend.command(self.session.clone(),serde_json::from_value(json!({"command_id":format!("input-{name}"),"project_id":project,"expected_revision":"1",
            "action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Inert credential-admission fixture"}}})).unwrap()).await.unwrap();
        let snapshot = self
            .backend
            .snapshot(
                self.session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        let claim = self
            .store
            .claim_next(
                &self.node,
                &id(&format!("instance-{name}")),
                Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            Some(&claim.assignment_id),
            snapshot.active_assignment_id.as_ref()
        );
        PreparedCase {
            project,
            configured,
            snapshot,
            claim,
        }
    }
    fn callback(&self, case: &Case) -> ProviderCredentials {
        ProviderCredentials::new(
            self.backend.clone(),
            self.session.clone(),
            case.endpoint.clone(),
            case.request.clone(),
        )
        .unwrap()
    }
}

async fn configured_scheduler_case(fixture: &mut Fixture) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/", listener.local_addr().unwrap());
    let prepared = fixture
        .prepare_case(
            "configured-scheduler",
            fixture.credential.clone(),
            BillingMode::ApiKey,
            Some(&base),
        )
        .await;
    let executing = fixture
        .backend
        .clone()
        .start_configured_assignment(prepared.claim.clone());
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut buffer = [0; 4096];
        loop {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0);
            received.extend_from_slice(&buffer[..count]);
            if let Some(position) = received.windows(4).position(|value| value == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&received[..position]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                if received.len() >= position + 4 + length {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    let position = received
        .windows(4)
        .position(|value| value == b"\r\n\r\n")
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&received[position + 4..]).unwrap();
    assert_eq!(payload["model"], "inert-model");
    let arguments = json!({"action":"complete","summary":"fixture role report only"}).to_string();
    let frames = [
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"complete-item","call_id":"complete-call","name":"workflow"}}),
        json!({"type":"response.function_call_arguments.done","item_id":"complete-item","arguments":arguments}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), executing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(summary) if summary == "fixture role report only")
    );
    let snapshot = fixture
        .backend
        .snapshot(
            fixture.session.clone(),
            prepared.snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot.active_assignment_id,
        Some(prepared.claim.assignment_id.clone()),
        "role report cannot finalize an assignment"
    );
    assert!(
        fixture
            .store
            .renew_claim(&prepared.claim, Duration::from_secs(30))
            .await
            .is_ok()
    );
    // Replaying the existing root outcome must not reopen HTTP or regenerate the response.
    assert!(matches!(
        fixture
            .backend
            .clone()
            .start_configured_assignment(prepared.claim)
            .await
            .unwrap()
            .unwrap(),
        ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(_)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}

async fn remote_composition_cases(fixture: &mut Fixture) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for name in [
        "remote-live",
        "remote-denied",
        "remote-changed",
        "remote-missing-endpoint",
        "remote-missing-credential",
        "remote-deleted-credential",
        "remote-expired",
        "remote-foreign-fence",
        "remote-revoked-session",
        "remote-expired-session",
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1/", listener.local_addr().unwrap());
        let release = Arc::new(Notify::new());
        let original_session = fixture.session.clone();
        if matches!(name, "remote-revoked-session" | "remote-expired-session") {
            fixture.session = fixture
                .auth
                .login(
                    serde_json::from_value(json!({
                        "username":"provider-owner","password":"fixture-password-only"
                    }))
                    .unwrap(),
                )
                .await
                .unwrap()
                .session;
        }
        let credential = if name == "remote-deleted-credential" {
            fixture.backend.credential(fixture.session.clone(), serde_json::from_value(json!({
                "command_id":"remote-create-deleted-credential","credential_id":null,"expected_revision":"0","operation":"create",
                "label":"remote-deleted-key","secret":{"type":"token","value":"inert remote key"},"grantee":null,"permissions":[],"revoke":false
            })).unwrap()).await.unwrap().unwrap().credential_id.clone()
        } else {
            fixture.credential.clone()
        };
        let case = fixture
            .case_with_remote(
                name,
                credential.clone(),
                BillingMode::ApiKey,
                Some((base, release.clone())),
            )
            .await;
        match name {
            "remote-denied" => fixture.grants.deny_use.store(true, Ordering::SeqCst),
            "remote-deleted-credential" => {
                fixture.backend.credential(fixture.session.clone(), serde_json::from_value(json!({
                    "command_id":"remote-delete-credential","credential_id":credential,"expected_revision":"1","operation":"delete",
                    "label":null,"secret":null,"grantee":null,"permissions":[],"revoke":false
                })).unwrap()).await.unwrap();
            }
            "remote-revoked-session" => {
                fixture
                    .store
                    .revoke_session(&fixture.session.session_id, &fixture.session.operator_id)
                    .await
                    .unwrap();
            }
            "remote-expired-session" => {
                let pool = sqlx::PgPool::connect(
                    &std::env::var("IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL").unwrap(),
                )
                .await
                .unwrap();
                sqlx::query("UPDATE ironloom.sessions SET expires_at=clock_timestamp()-interval '1 second' WHERE session_id=$1")
                    .bind(fixture.session.session_id.as_str()).execute(&pool).await.unwrap();
                pool.close().await;
            }
            "remote-changed" => {
                let mut endpoint = serde_json::to_value(&case.endpoint).unwrap();
                endpoint["base"] = json!("https://changed.invalid/v1/");
                fixture
                    .backend
                    .configure(
                        fixture.session.clone(),
                        serde_json::from_value(json!({
                            "command_id":"remote-change-endpoint", "project_id":case.project,
                            "expected_revision":case.revision,"changes":{"endpoints":[endpoint]}
                        }))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
            "remote-missing-endpoint" | "remote-missing-credential" => {
                let changes = if name == "remote-missing-endpoint" {
                    json!({"endpoints":[]})
                } else {
                    let mut models = case.models.clone();
                    models[0]["credential_id"] = serde_json::Value::Null;
                    json!({"models":models})
                };
                let updated = fixture
                    .backend
                    .configure(
                        fixture.session.clone(),
                        serde_json::from_value(json!({
                            "command_id":format!("change-{name}"),"project_id":case.project,
                            "expected_revision":case.revision,"changes":changes
                        }))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                assert!(
                    !updated.execution_ready,
                    "installed HTTP adapter cannot supply missing explicit configuration"
                );
            }
            "remote-expired" => {
                // The admitted request retains the original fence; only its real DB deadline expires.
                let lease = fixture
                    .store
                    .renew_claim(&case.claim, Duration::from_millis(1))
                    .await
                    .unwrap();
                let pool = sqlx::PgPool::connect(
                    &std::env::var("IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL").unwrap(),
                )
                .await
                .unwrap();
                loop {
                    let now: String = sqlx::query_scalar(
                        "SELECT floor(extract(epoch from clock_timestamp())*1000)::text",
                    )
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    if now.parse::<u64>().unwrap() > lease.expires_at_ms.get() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                pool.close().await;
            }
            _ => {}
        }
        release.notify_one();
        if name == "remote-live" {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = socket.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(position) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..position]).to_ascii_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if bytes.len() >= position + 4 + length {
                        break;
                    }
                }
            }
            let request = String::from_utf8(bytes).unwrap();
            assert!(request.starts_with("POST /v1/responses "));
            assert!(request.contains("Bearer inert fixture secret; never sent to a provider"));
            let body = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"fixture remote output\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(5), case.task)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_ok()
            );
        } else {
            assert!(
                tokio::time::timeout(Duration::from_secs(5), case.task)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err(),
                "{name}"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "{name} connected before current authorization"
            );
        }
        fixture.grants.deny_use.store(false, Ordering::SeqCst);
        fixture.session = original_session;
    }
}

#[tokio::test]
#[ignore = "requires fresh PostgreSQL IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL; scripted responses and loopback HTTP only"]
async fn exact_request_credentials_recheck_current_use_session_worker_endpoint_profile_and_dispatch()
 {
    let store =
        Store::connect(&std::env::var("IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
    let mut fixture = Fixture::open(store.clone()).await;
    let backend = fixture.backend.clone();
    let session = fixture.session.clone();
    let grants = fixture.grants.clone();
    configured_scheduler_case(&mut fixture).await;
    remote_composition_cases(&mut fixture).await;
    let timeout = fixture.case("opening-timeout").await;
    let gate = timeout.opening.as_ref().unwrap().clone();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), timeout.task)
        .await
        .expect("deadline must drop the actual credential guard before recording cancellation")
        .unwrap();
    assert!(matches!(result, Err(ServiceError::Unavailable)));
    assert!(!gate.resolved.load(Ordering::SeqCst));
    *grants.opening_gate.lock().unwrap() = None;
    assert!(
        store
            .uncertain_claims(&fixture.node, None)
            .await
            .unwrap()
            .iter()
            .any(|claim| claim.assignment_id == timeout.claim.assignment_id)
    );
    let observation = sqlx::PgPool::connect(
        &std::env::var("IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL").unwrap(),
    )
    .await
    .unwrap();
    let heartbeat = fixture.case("opening-heartbeat").await;
    let gate = heartbeat.opening.as_ref().unwrap().clone();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    // Observe the real heartbeat waiting on the opening guard's dispatch row; releasing the
    // asynchronous authority fixture must still allow the opening future to make progress.
    tokio::time::timeout(Duration::from_secs(15),async {
        loop {
            let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid() AND query LIKE 'UPDATE ironloom.dispatch SET lease_expires_at=%' AND wait_event_type='Lock')").fetch_one(&observation).await.unwrap();
            if blocked {break;}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("actual heartbeat reached the credential guard's dispatch lock");
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.resolved.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("opening remains polled while heartbeat waits");
    fixture
        .provider
        .streams
        .lock()
        .unwrap()
        .remove(&heartbeat.request.inference_id);
    let _ = tokio::time::timeout(Duration::from_secs(5), heartbeat.task)
        .await
        .unwrap();
    observation.close().await;
    let cancelled = fixture.case("opening-cancel").await;
    let gate = cancelled.opening.as_ref().unwrap().clone();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let snapshot = backend
        .snapshot(session.clone(), cancelled.conversation.clone())
        .await
        .unwrap();
    backend.command(session.clone(),serde_json::from_value(json!({"command_id":"cancel-opening","project_id":cancelled.project,"expected_revision":snapshot.revision,
        "action":{"type":"control","data":{"assignment_id":cancelled.request.assignment_id,"action":"cancel"}}})).unwrap()).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), cancelled.task)
        .await
        .expect("committed cancellation must end a still-opening response")
        .unwrap();
    assert!(matches!(result, Err(ServiceError::Unavailable)));
    assert!(!gate.resolved.load(Ordering::SeqCst));
    // The supported completed-login record is inert fixture material, never a real account.
    let jwt = |claims: serde_json::Value| {
        format!(
            "{}.{}.signature",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        )
    };
    let completed_login = json!({"auth_mode":"chatgpt","tokens":{
        "id_token":jwt(json!({"https://api.openai.com/auth":{
            "chatgpt_account_id":"selected-account","chatgpt_user_id":"original-user","chatgpt_account_is_fedramp":false}})),
        "access_token":jwt(json!({"exp":4_000_000_000u64})),
        "refresh_token":"inert-refresh-never-sent", "oauth_provenance":{"issuer":"https://auth.openai.com","client_id":"supported-client"},
        "login_owner_id":"original-login-owner","account_id":"selected-account"
    },"last_refresh":"2026-11-28T12:00:00Z"});
    let account = backend.credential(session.clone(), serde_json::from_value(json!({
        "command_id":"create-inference-account","credential_id":null,"expected_revision":"0","operation":"create",
        "label":"selected-account-material","secret":{"type":"chatgpt_oauth","completed_login":completed_login.to_string(),"inference_consent":true},
        "grantee":null,"permissions":[],"revoke":false
    })).unwrap()).await.unwrap().unwrap();
    assert_eq!(account.material_kind, CredentialMaterialKind::ChatgptOauth);
    let account_case = fixture
        .case_with(
            "account-purpose",
            account.credential_id.clone(),
            BillingMode::Account,
        )
        .await;
    let account_callback = fixture.callback(&account_case);
    let secret = account_callback
        .resolve(&account_case.request)
        .await
        .unwrap();
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    backend.configure(session.clone(), serde_json::from_value(json!({
        "command_id":"account-is-not-source-token","project_id":account_case.project,
        "expected_revision":account_case.revision,
        "changes":{"source_accounts":[{"host":"huggingface","access":{"type":"credential","credential_id":account.credential_id}}]}
    })).unwrap()).await.unwrap();
    assert!(
        backend
            .source_access(&session, Some(&account_case.project), &id("huggingface"))
            .await
            .is_err()
    );
    let token = backend.credential(session.clone(),serde_json::from_value(json!({
        "command_id":"create-purpose-token","credential_id":null,"expected_revision":"0","operation":"create",
        "label":"purpose-token","secret":{"type":"token","value":"inert-purpose-token"},"grantee":null,"permissions":[],"revoke":false
    })).unwrap()).await.unwrap().unwrap();
    let token_case = fixture
        .case_with(
            "token-purpose",
            token.credential_id.clone(),
            BillingMode::ApiKey,
        )
        .await;
    let token_callback = fixture.callback(&token_case);
    token_callback.resolve(&token_case.request).await.unwrap();
    // Both responses were genuinely admitted with their correct purpose. Current replacement
    // must invalidate their captured authority without fabricating an otherwise inadmissible request.
    backend.credential(session.clone(),serde_json::from_value(json!({
        "command_id":"replace-account-with-token","credential_id":account.credential_id,"expected_revision":account.revision,"operation":"replace",
        "secret":{"type":"token","value":"inert-replacement-token"},"grantee":null,"permissions":[],"revoke":false
    })).unwrap()).await.unwrap();
    backend.credential(session.clone(),serde_json::from_value(json!({
        "command_id":"replace-token-with-account","credential_id":token.credential_id,"expected_revision":token.revision,"operation":"replace",
        "secret":{"type":"chatgpt_oauth","completed_login":completed_login.to_string(),"inference_consent":true},"grantee":null,"permissions":[],"revoke":false
    })).unwrap()).await.unwrap();
    assert!(
        account_callback
            .resolve(&account_case.request)
            .await
            .is_err()
    );
    assert!(token_callback.resolve(&token_case.request).await.is_err());
    for project in [&account_case.project, &token_case.project] {
        assert!(
            !backend
                .configuration(session.clone(), Some(project.clone()))
                .await
                .unwrap()
                .execution_ready
        );
    }
    let purpose_cases = [account_case, token_case];
    let live = fixture.case("live-grants").await;
    let endpoint_case = fixture.case("changed-endpoint").await;
    let profile_case = fixture.case("changed-profile").await;
    let fence_case = fixture.case("uncertain-dispatch").await;
    let callback = fixture.callback(&live);
    callback.resolve(&live.request).await.unwrap();
    let unknown = InferenceRequest::new(InferenceRequestData {
        inference_id: InferenceId::new("unknown-request").unwrap(),
        ..(*live.request).clone()
    })
    .unwrap();
    assert!(callback.resolve(&unknown).await.is_err());
    let unknown_callback = ProviderCredentials::new(
        backend.clone(),
        session.clone(),
        live.endpoint.clone(),
        unknown.clone(),
    )
    .unwrap();
    assert!(unknown_callback.resolve(&unknown).await.is_err());
    assert!(
        store
            .inference_record(&unknown.inference_id)
            .await
            .unwrap()
            .is_none()
    );
    for flag in [&grants.deny_use, &grants.deny_human, &grants.deny_worker] {
        flag.store(true, Ordering::SeqCst);
        assert!(callback.resolve(&live.request).await.is_err());
        flag.store(false, Ordering::SeqCst);
        callback.resolve(&live.request).await.unwrap();
    }
    let endpoint_callback = fixture.callback(&endpoint_case);
    endpoint_callback
        .resolve(&endpoint_case.request)
        .await
        .unwrap();
    let mut changed = serde_json::to_value(&endpoint_case.endpoint).unwrap();
    changed["base"] = json!("https://changed.invalid/v1/");
    backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"change-endpoint-destination","project_id":endpoint_case.project,
        "expected_revision":endpoint_case.revision.get().to_string(),"changes":{"endpoints":[changed]}})).unwrap()).await.unwrap();
    assert!(
        endpoint_callback
            .resolve(&endpoint_case.request)
            .await
            .is_err()
    );
    let profile_callback = fixture.callback(&profile_case);
    profile_callback
        .resolve(&profile_case.request)
        .await
        .unwrap();
    let mut models = profile_case.models.clone();
    models[0]["model_id"] = json!("another-model");
    backend
        .configure(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"change-profile-model","project_id":profile_case.project,
        "expected_revision":profile_case.revision.get().to_string(),"changes":{"models":models}}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        profile_callback
            .resolve(&profile_case.request)
            .await
            .is_err()
    );
    let fenced = fixture.callback(&fence_case);
    fenced.resolve(&fence_case.request).await.unwrap();
    store.uncertain_claim(&fence_case.claim).await.unwrap();
    assert!(fenced.resolve(&fence_case.request).await.is_err());
    // Coordinate real pause/cancel against a callback waiting behind owning record locks.
    // PostgreSQL's lock observation confirms the interleaving instead of relying on a sleep.
    let observation = sqlx::PgPool::connect(
        &std::env::var("IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL").unwrap(),
    )
    .await
    .unwrap();
    let mut controlled_cases = Vec::new();
    for action in ["pause", "cancel"] {
        let case = fixture.case(&format!("concurrent-{action}")).await;
        let snapshot = backend
            .snapshot(session.clone(), case.conversation.clone())
            .await
            .unwrap();
        let gate = Arc::new(ControlGate {
            assignment: case.request.assignment_id.clone(),
            checks: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Notify::new(),
        });
        *grants.control_gate.lock().unwrap() = Some(gate.clone());
        let control: Command = serde_json::from_value(json!({
            "command_id":format!("concurrent-{action}"),"project_id":case.project,
            "expected_revision":snapshot.revision,
            "action":{"type":"control","data":{"assignment_id":case.request.assignment_id,"action":action}}
        })).unwrap();
        let controlling_backend = backend.clone();
        let controlling_session = session.clone();
        let control_task = tokio::spawn(async move {
            controlling_backend
                .command(controlling_session, control)
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .unwrap();
        let resolving_callback = fixture.callback(&case);
        let resolving_request = case.request.clone();
        let resolution =
            tokio::spawn(async move { resolving_callback.resolve(&resolving_request).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid() AND wait_event_type='Lock')")
                    .fetch_one(&observation).await.unwrap();
                if blocked { break; }
                tokio::task::yield_now().await;
            }
        }).await.expect("credential callback reached its real database lock wait");
        assert!(!resolution.is_finished());
        gate.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), control_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(5), resolution)
                    .await
                    .unwrap()
                    .unwrap(),
                Err(AdapterError::Interrupted)
            ),
            "committed control must deny key release through current state, not a database/deadlock failure"
        );
        *grants.control_gate.lock().unwrap() = None;
        controlled_cases.push(case);
    }
    observation.close().await;
    callback.resolve(&live.request).await.unwrap();
    store
        .revoke_session(&session.session_id, &session.operator_id)
        .await
        .unwrap();
    assert!(callback.resolve(&live.request).await.is_err());
    // Release only these held scripted responses; EOF keeps uncertain ownership rather than faking stop.
    fixture.provider.streams.lock().unwrap().clear();
    for case in [live, endpoint_case, profile_case, fence_case]
        .into_iter()
        .chain(controlled_cases)
        .chain(purpose_cases)
    {
        let _ = tokio::time::timeout(Duration::from_secs(5), case.task)
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; deterministic quiet provider only, no model I/O"]
async fn pushed_response_controls_stop_quiet_work_without_a_status_timer() {
    use tracing::instrument::WithSubscriber;
    let logs = opentelemetry_sdk::logs::InMemoryLogExporter::default();
    let logger = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_simple_exporter(logs.clone())
        .build();
    let telemetry = ironloom_observability::telemetry::Telemetry::new(
        opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOff)
            .build(),
        logger.clone(),
        opentelemetry_sdk::metrics::SdkMeterProvider::builder().build(),
    );
    let mut expected_inferences = Vec::new();
    async {
    let base = std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap();
    let admin = sqlx::PgPool::connect(&base).await.unwrap();
    let name = format!(
        "ironloom_response_control_{}",
        uuid::Uuid::new_v4().simple()
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut uri = url::Url::parse(&base).unwrap();
    uri.set_path(&name);
    let store = Store::connect(uri.as_str()).await.unwrap();
    let mut fixture = Box::pin(Fixture::open(store.clone())).await;
    let observations = sqlx::PgPool::connect(uri.as_str()).await.unwrap();
    let mut checks = vec![];
    for action in ["grant", "pause", "cancel", "configuration", "logout"] {
        let mut case = Box::pin(fixture.case(&format!("pushed-{action}"))).await;
        expected_inferences.push(case.request.inference_id.clone());
        let mut updates = store
            .subscribe_conversation(&case.conversation)
            .await
            .unwrap();
        let stream = fixture
            .provider
            .streams
            .lock()
            .unwrap()
            .get(&case.request.inference_id)
            .map(|stream| stream.sender.clone());
        assert!(
            stream.is_some(),
            "{action}: provider must still be open before the control action"
        );
        stream
            .unwrap()
            .send(response_event(&case.request, "started", ""))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let events = store.events(&case.conversation, 0, 1000).await.unwrap();
                if events.iter().any(|row| {
                    row["event"]["inference_id"] == json!(case.request.inference_id)
                        && row["event"]["kind"] == "started"
                }) {
                    break;
                }
                updates.next().await.unwrap();
            }
        })
        .await
        .expect("genuine started observation must be durable before control");
        assert!(
            !case.task.is_finished(),
            "quiet response must still be active before control"
        );
        match action {
            "grant" => {
                fixture.grants.deny_human.store(true, Ordering::SeqCst);
                fixture
                    .grants
                    .invalidations
                    .send_modify(|revision| *revision += 1);
            }
            "pause" | "cancel" => {
                let snapshot = fixture
                    .backend
                    .snapshot(fixture.session.clone(), case.conversation.clone())
                    .await
                    .unwrap();
                fixture.backend.command(fixture.session.clone(),serde_json::from_value(json!({
                    "command_id":format!("pushed-{action}-control"),"project_id":case.project,
                    "expected_revision":snapshot.revision,"action":{"type":"control","data":{"assignment_id":case.claim.assignment_id,"action":action}}
                })).unwrap()).await.unwrap();
            }
            "configuration" => {
                let mut models = case.models.clone();
                models[0]["model_id"] = json!("different-fixture-model");
                fixture
                    .backend
                    .configure(
                        fixture.session.clone(),
                        serde_json::from_value(json!({
                            "command_id":"pushed-configuration-change","project_id":case.project,
                            "expected_revision":case.revision,"changes":{"models":models}
                        }))
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
            "logout" => {
                store
                    .revoke_session(&fixture.session.session_id, &fixture.session.operator_id)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let stopped = tokio::time::timeout(Duration::from_secs(5), &mut case.task).await;
        let prompt = stopped.is_ok();
        // The same old-production control can finish cleanup without weakening the prompt assertion.
        fixture
            .provider
            .streams
            .lock()
            .unwrap()
            .remove(&case.request.inference_id);
        let result = match stopped {
            Ok(result) => result.unwrap(),
            Err(_) => tokio::time::timeout(Duration::from_secs(5), case.task)
                .await
                .unwrap()
                .unwrap(),
        };
        let original = store
            .inference_record(&case.request.inference_id)
            .await
            .unwrap()
            .unwrap();
        let unexpected = if original.state
            != ironloom_storage::postgres::requests::InferenceState::Uncertain
        {
            let run = store
                .get("assignment", &id(case.claim.assignment_id.as_str()))
                .await
                .unwrap()
                .unwrap();
            let claimed = store.observe_claim(&case.claim).await;
            let receipts:Vec<(String,Option<serde_json::Value>)>=sqlx::query_as("SELECT command_id,receipt FROM ironloom.commands WHERE command_id LIKE $1 ORDER BY command_id")
                .bind(format!("inference-{}-%",case.request.inference_id.as_str())).fetch_all(&observations).await.unwrap();
            format!(
                "request_outcome={:?}; run_state={:?}, pause={:?}; claim_live={}; writer_result={:?}; receipts={receipts:?}",
                original.outcome,
                run.body["state"],
                run.body["pause_requested"],
                claimed.is_ok(),
                result.as_ref().err()
            )
        } else {
            String::new()
        };
        let detail = format!(
            "prompt={prompt}, error={}, state={:?}, fence={}, instance={}; {unexpected}",
            result.is_err(),
            original.state,
            original.fence == case.claim.fence,
            original.instance == case.claim.instance
        );
        checks.push((
            action,
            prompt
                && result.is_err()
                && original.state
                    == ironloom_storage::postgres::requests::InferenceState::Uncertain
                && original.fence == case.claim.fence
                && original.instance == case.claim.instance,
            detail,
        ));
        fixture.grants.deny_human.store(false, Ordering::SeqCst);
        fixture
            .grants
            .invalidations
            .send_modify(|revision| *revision += 1);
    }
    observations.close().await;
    store.close().await;
    drop(fixture);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    for (action, valid, detail) in checks {
        assert!(
            valid,
            "{action}: actual pushed control must stop the quiet original response promptly; EOF stays uncertain ({detail})"
        );
    }
    }.with_subscriber(telemetry.dispatch()).await;
    logger.force_flush().unwrap();
    let logs = logs.get_emitted_logs().unwrap();
    let records: Vec<_> = logs
        .iter()
        .filter(|log| {
            log.record.attributes_iter().any(|(key, value)| {
                key.as_str() == "operation"
                    && value == &opentelemetry::logs::AnyValue::from("inference.cancel")
            })
        })
        .collect();
    // Existing monitor and collector can independently request the same idempotent cancellation.
    // These are attempt records, not a fabricated count of uniquely canceled requests or stop proof.
    assert_eq!(expected_inferences.len(), 5);
    for inference in &expected_inferences {
        assert!(
            records.iter().any(|record| record
                .record
                .attributes_iter()
                .any(|(key, value)| key.as_str() == "ironloom.inference.id"
                    && value
                        == &opentelemetry::logs::AnyValue::from(inference.as_str().to_owned()))),
            "actual control lacks its original cancellation context"
        );
    }
    assert!(
        records
            .iter()
            .all(|record| expected_inferences.iter().any(|inference| record
                .record
                .attributes_iter()
                .any(|(key, value)| key.as_str() == "ironloom.inference.id"
                    && value
                        == &opentelemetry::logs::AnyValue::from(inference.as_str().to_owned()))))
    );
    for record in records {
        for field in [
            "ironloom.assignment.id",
            "ironloom.run.id",
            "ironloom.worker.id",
            "ironloom.worker.role",
            "ironloom.worker.name",
        ] {
            assert!(
                record
                    .record
                    .attributes_iter()
                    .any(|(key, _)| key.as_str() == field),
                "operation omits {field}"
            );
        }
    }
    telemetry.shutdown();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual receipt barrier and bounded deterministic stream"]
async fn response_terminal_drains_while_its_original_receipt_is_held() {
    let base = std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap();
    let admin = sqlx::PgPool::connect(&base).await.unwrap();
    // Identifier contains only a fixed prefix and a locally generated hexadecimal UUID.
    let name = format!("ironloom_response_drain_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut uri = url::Url::parse(&base).unwrap();
    uri.set_path(&name);
    let store = Store::connect(uri.as_str()).await.unwrap();
    let mut fixture = Box::pin(Fixture::open(store.clone())).await;
    let case = Box::pin(fixture.case("held-response-receipt")).await;
    fixture
        .provider
        .terminal_on_cancel
        .store(true, Ordering::SeqCst);
    let pool = sqlx::PgPool::connect(uri.as_str()).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION ironloom.hold_response_receipt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.command_id LIKE 'inference-%-0' THEN PERFORM pg_advisory_xact_lock(77124); END IF; RETURN NEW; END $$; CREATE TRIGGER hold_response_receipt BEFORE UPDATE OF receipt ON ironloom.commands FOR EACH ROW EXECUTE FUNCTION ironloom.hold_response_receipt()")
        .execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(77124)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let sender = fixture
        .provider
        .streams
        .lock()
        .unwrap()
        .get(&case.request.inference_id)
        .unwrap()
        .sender
        .clone();
    sender
        .send(response_event(&case.request, "started", ""))
        .await
        .unwrap();
    // Existing owning-receipt fixture pattern: one bounded scheduling opportunity, then
    // one actual lock assertion. Never shorten the live owner's approved lease for a test delay.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='advisory' AND query LIKE 'UPDATE ironloom.commands SET receipt%')").fetch_one(&pool).await.unwrap();
    assert!(
        blocked,
        "the original response receipt must genuinely be held"
    );
    let (send_started, at_send) = tokio::sync::oneshot::channel();
    let pending_sender = sender.clone();
    let pending_request = case.request.clone();
    let queued = tokio::spawn(async move {
        let _ = send_started.send(());
        pending_sender
            .send(response_event(
                &pending_request,
                "text_delta",
                "held-output",
            ))
            .await
    });
    at_send.await.unwrap();
    fixture.grants.deny_human.store(true, Ordering::SeqCst);
    fixture
        .grants
        .invalidations
        .send_modify(|revision| *revision += 1);
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.provider.cancelled.notified(),
    )
    .await
    .expect("actual cancellation must remain independent from the receipt");
    let drained = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.provider.terminal_sent.notified(),
    )
    .await
    .is_ok();
    blocker.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), queued)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(sender);
    let result = tokio::time::timeout(Duration::from_secs(10), case.task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        result.is_err(),
        "a confirmed cancellation is not successful model completion"
    );
    let original = store
        .inference_record(&case.request.inference_id)
        .await
        .unwrap()
        .unwrap();
    let events = store.events(&case.conversation, 0, 1000).await.unwrap();
    let kinds = events
        .iter()
        .filter_map(|row| {
            let event = &row["event"];
            (event["inference_id"] == json!(case.request.inference_id))
                .then(|| event["kind"].as_str().unwrap().to_owned())
        })
        .collect::<Vec<_>>();
    pool.close().await;
    store.close().await;
    drop(fixture);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    assert_eq!(
        original.state,
        ironloom_storage::postgres::requests::InferenceState::TerminationConfirmed
    );
    assert_eq!(kinds, ["started", "text_delta", "termination_confirmed"]);
    assert!(
        drained,
        "the actual bounded stream terminal must drain before releasing original receipt persistence"
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual preparation lock and original owner cutoff"]
async fn lost_owner_after_preparation_never_opens_provider() {
    let base = std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap();
    let admin = sqlx::PgPool::connect(&base).await.unwrap();
    let name = format!("ironloom_response_cutoff_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut uri = url::Url::parse(&base).unwrap();
    uri.set_path(&name);
    let store = Store::connect(uri.as_str()).await.unwrap();
    let mut fixture = Box::pin(Fixture::open(store.clone())).await;
    let prepared = fixture
        .prepare_case(
            "held-prepare-cutoff",
            fixture.credential.clone(),
            BillingMode::ApiKey,
            None,
        )
        .await;
    let pool = sqlx::PgPool::connect(uri.as_str()).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION ironloom.hold_response_prepare() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(77125); RETURN NEW; END $$; CREATE TRIGGER hold_response_prepare BEFORE INSERT ON ironloom.inference_requests FOR EACH ROW EXECUTE FUNCTION ironloom.hold_response_prepare()")
        .execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(77125)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let task = fixture.backend.clone().start_role_response(
        prepared.claim.clone(),
        WorkerId::new("worker-held-prepare-cutoff").unwrap(),
        id("product-manager"),
        "Only this inert fixture brief".into(),
        BTreeMap::from([(id("fixture"), fixture.provider.clone() as Arc<dyn Provider>)]),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let held:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='advisory' AND query LIKE 'INSERT INTO ironloom.inference_requests%')")
                .fetch_one(&pool).await.unwrap();
            if held { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("actual request preparation must hold the original dispatch lock");
    assert!(fixture.requests.try_recv().is_err());
    let owner = store.observe_claim(&prepared.claim).await.unwrap();
    let remaining = owner.claim.expires_at_ms.get() - owner.database_now_ms.get();
    assert!(
        remaining > 60_000,
        "initial owner must confirm the genuine90s lease"
    );
    // Exactly one deadline-derived wait crosses this owner's cutoff, without shortening or
    // reviving its claim. The blocked preparation prevents its renewal write from completing.
    tokio::time::sleep(Duration::from_millis(remaining - 30_000 + 1_000)).await;
    let still_live = store.observe_claim(&prepared.claim).await.unwrap();
    assert_eq!(still_live.claim.fence, owner.claim.fence);
    assert_eq!(still_live.claim.expires_at_ms, owner.claim.expires_at_ms);
    assert!(!task.is_finished());
    blocker.rollback().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), task).await;
    assert!(result.is_ok(), "prepared owner cleanup must finish");
    assert!(result.unwrap().unwrap().is_err());
    let admitted = fixture.requests.try_recv().ok();
    let records: Vec<(String, String)> =
        sqlx::query_as("SELECT inference_id,state FROM ironloom.inference_requests")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        records.len(),
        1,
        "the original prepared request is retained"
    );
    assert_eq!(
        records[0].1, "uncertain",
        "no provider proof may be fabricated"
    );
    assert!(
        admitted.is_none(),
        "a Lost owner must never poll provider admission after preparation"
    );
    pool.close().await;
    drop(fixture);
    store.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; deterministic provider only"]
async fn configured_repetition_cancels_only_the_matching_stream_and_retains_output() {
    let base = std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap();
    let admin = sqlx::PgPool::connect(&base).await.unwrap();
    let name = format!("ironloom_repetition_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut uri = url::Url::parse(&base).unwrap();
    uri.set_path(&name);
    let store = Store::connect(uri.as_str()).await.unwrap();
    let mut fixture = Box::pin(Fixture::open(store.clone())).await;
    fixture
        .provider
        .terminal_on_cancel
        .store(true, Ordering::SeqCst);
    let text = "abcdefghijklmnop".repeat(2);
    for (label, cancelled) in [("repetition-narrow", true), ("repetition-wide", false)] {
        let mut case = Box::pin(fixture.case(label)).await;
        let sender = fixture
            .provider
            .streams
            .lock()
            .unwrap()
            .get(&case.request.inference_id)
            .unwrap()
            .sender
            .clone();
        sender
            .send(response_event(&case.request, "started", ""))
            .await
            .unwrap();
        // Build the normalized usage event directly: unknown values remain unknown.
        let counters = json!({"inference_id":case.request.inference_id,"input_tokens":"10","output_tokens":"32","cached_tokens":null,"basis":"reported","billing":case.request.selection.billing,"cost_micros":null,"currency":null,"calculation_basis":null});
        let mut event =
            serde_json::to_value(response_event(&case.request, "progress", "")).unwrap();
        event["kind"] = json!("usage");
        event["usage"] = counters;
        sender
            .send(serde_json::from_value(event).unwrap())
            .await
            .unwrap();
        for chunk in ["abcdefghijklmnop", "abcdefghijklmnop"] {
            sender
                .send(response_event(&case.request, "text_delta", chunk))
                .await
                .unwrap();
        }
        if !cancelled {
            sender
                .send(response_event(&case.request, "completed", ""))
                .await
                .unwrap();
        }
        let result = tokio::time::timeout(Duration::from_secs(5), &mut case.task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.is_err(), cancelled);
        if let Ok(response) = result {
            assert_eq!(response.text.as_deref(), Some(text.as_str()));
            assert_eq!(response.usage.unwrap().output_tokens.unwrap().get(), 32);
        }
        let record = store
            .inference_record(&case.request.inference_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.state,
            if cancelled {
                ironloom_storage::postgres::requests::InferenceState::TerminationConfirmed
            } else {
                ironloom_storage::postgres::requests::InferenceState::Completed
            }
        );
        let events = store.events(&case.conversation, 0, 1000).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|row| row["event"]["text"] == "repetition_window_exceeded")
                .count(),
            usize::from(cancelled)
        );
        let output: String = events
            .iter()
            .filter(|row| row["event"]["kind"] == "text_delta")
            .map(|row| row["event"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(output, text);
        assert!(
            events
                .iter()
                .any(|row| row["event"]["usage"]["output_tokens"] == "32")
        );
        fixture
            .provider
            .streams
            .lock()
            .unwrap()
            .remove(&case.request.inference_id);
    }
    store.close().await;
    drop(fixture);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[derive(Debug)]
struct UnavailableTraceExporter {
    attempts: Arc<AtomicUsize>,
    observed: Arc<Mutex<Vec<opentelemetry_sdk::trace::SpanData>>>,
}
impl opentelemetry_sdk::trace::SpanExporter for UnavailableTraceExporter {
    async fn export(
        &self,
        batch: Vec<opentelemetry_sdk::trace::SpanData>,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        self.observed.lock().unwrap().extend(batch);
        Err(opentelemetry_sdk::error::OTelSdkError::InternalFailure(
            "collector unavailable".into(),
        ))
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; deterministic provider and exporter only"]
async fn telemetry_export_failure_preserves_actual_durable_response_usage() {
    use tracing::instrument::WithSubscriber;
    let base = std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap();
    let admin = sqlx::PgPool::connect(&base).await.unwrap();
    let name = format!("ironloom_telemetry_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut uri = url::Url::parse(&base).unwrap();
    uri.set_path(&name);
    let store = Store::connect(uri.as_str()).await.unwrap();
    let exports = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let traces = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(UnavailableTraceExporter {
            attempts: exports.clone(),
            observed: observed.clone(),
        })
        .build();
    let logs = opentelemetry_sdk::logs::InMemoryLogExporter::default();
    let logger = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_simple_exporter(logs.clone())
        .build();
    let telemetry = ironloom_observability::telemetry::Telemetry::new(
        traces.clone(),
        logger.clone(),
        opentelemetry_sdk::metrics::SdkMeterProvider::builder().build(),
    );
    async {
        let mut fixture = Box::pin(Fixture::open(store.clone())).await;
        let mut case = Box::pin(fixture.case("telemetry-response")).await;
        let sender = fixture.provider.streams.lock().unwrap().get(&case.request.inference_id).unwrap().sender.clone();
        sender.send(response_event(&case.request, "started", "")).await.unwrap();
        sender.send(response_event(&case.request, "text_delta", "private provider output")).await.unwrap();
        let mut event = serde_json::to_value(response_event(&case.request, "progress", "")).unwrap();
        event["kind"] = json!("usage");
        event["usage"] = json!({"inference_id":case.request.inference_id,"input_tokens":"10","output_tokens":"4","cached_tokens":null,"basis":"reported","billing":case.request.selection.billing,"cost_micros":null,"currency":null,"calculation_basis":null});
        sender.send(serde_json::from_value(event).unwrap()).await.unwrap();
        sender.send(response_event(&case.request, "completed", "")).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), &mut case.task).await.unwrap().unwrap().unwrap();
        assert_eq!(result.usage.unwrap().output_tokens.unwrap().get(), 4);
        assert_eq!(store.inference_record(&case.request.inference_id).await.unwrap().unwrap().state, ironloom_storage::postgres::requests::InferenceState::Completed);
        let events = store.events(&case.conversation, 0, 1000).await.unwrap();
        assert!(events.iter().any(|row| row["event"]["usage"]["output_tokens"] == "4"));
        let original_run = store.get("assignment", &id(case.claim.assignment_id.as_str())).await.unwrap().unwrap();
        assert!(original_run.body["run_id"].as_str().is_some());
        fixture.backend.command(fixture.session.clone(), serde_json::from_value(json!({"command_id":"input-telemetry-response","project_id":case.project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":case.conversation,"text":"Inert credential-admission fixture"}}})).unwrap()).await.unwrap();
        assert_eq!(store.get("assignment", &id(case.claim.assignment_id.as_str())).await.unwrap().unwrap().body["run_id"], original_run.body["run_id"], "exact Input replay keeps its original run");
        let next = fixture.case("telemetry-second-run").await;
        let next_run = store.get("assignment", &id(next.claim.assignment_id.as_str())).await.unwrap().unwrap();
        assert_ne!(original_run.body["run_id"], next_run.body["run_id"], "a genuine new Input gets a distinct logical run");
        // Stop this second real request through its original fixture provider; no dropped live work.
        let next_sender = fixture.provider.streams.lock().unwrap().get(&next.request.inference_id).unwrap().sender.clone();
        next_sender.send(response_event(&next.request, "text_delta", "second original response")).await.unwrap();
        next_sender.send(response_event(&next.request, "completed", "")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), next.task).await.unwrap().unwrap().unwrap();
        let mut stale = case.claim.clone();
        stale.fence = Counter::new(stale.fence.get() + 1);
        let response = fixture.backend.clone().start_response(stale.clone(), id("product-manager"), case.request.clone(), BTreeMap::new());
        assert!(tokio::time::timeout(Duration::from_secs(5), response).await.unwrap().unwrap().is_err());
        let scheduler = fixture.backend.clone().start_assignment(stale, BTreeMap::new());
        assert!(tokio::time::timeout(Duration::from_secs(5), scheduler).await.unwrap().unwrap().is_err());
        assert!(fixture.requests.try_recv().is_err(), "failed ownership cannot open another provider request");
        fixture.provider.streams.lock().unwrap().remove(&case.request.inference_id);
        drop(fixture);
    }.with_subscriber(telemetry.dispatch()).await;
    let _ = traces.force_flush();
    logger.force_flush().unwrap();
    assert!(exports.load(Ordering::SeqCst) > 0);
    assert!(observed.lock().unwrap().iter().any(|span| {
        span.attributes.iter().any(|attribute| {
            attribute.key.as_str() == "ironloom.worker.name"
                && attribute.value.as_str() == "Fixture worker"
        })
    }));
    let logs = logs.get_emitted_logs().unwrap();
    assert!(logs.iter().any(|log| log.record.trace_context().is_some()));
    for operation in ["assignment", "inference"] {
        let failed = logs
            .iter()
            .filter(|log| {
                let attrs = log
                    .record
                    .attributes_iter()
                    .map(|(key, value)| (key.as_str(), value))
                    .collect::<BTreeMap<_, _>>();
                attrs.get("operation").copied()
                    == Some(&opentelemetry::logs::AnyValue::from(operation))
                    && attrs.get("outcome").copied()
                        == Some(&opentelemetry::logs::AnyValue::from("error"))
            })
            .count();
        assert_eq!(
            failed, 1,
            "each rejected original owner emits exactly one error operation for {operation}"
        );
    }
    assert!(!format!("{logs:?}").contains("private provider output"));
    telemetry.shutdown();
    store.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
