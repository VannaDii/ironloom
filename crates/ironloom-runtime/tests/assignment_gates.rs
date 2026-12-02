//! Public required-gate lifecycle with actual PostgreSQL and scripted child processes, never model I/O.
use ironloom_core::*;
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorityInvalidation, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend, SourceValidationContent},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
#[cfg(target_os = "linux")]
const CONFIRMED_OWNER_TTL: Duration = Duration::from_secs(90);
#[cfg(target_os = "linux")]
const LOST_OWNER_TTL: Duration = Duration::from_millis(20);
#[cfg(target_os = "linux")]
const SHORT_OWNER_TTL: Duration = Duration::from_secs(12);

fn id(text: &str) -> ActorId {
    ActorId::new(text).unwrap()
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
struct CommitGate {
    store: Store,
    assignment: AssignmentId,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
struct Grants(
    AtomicBool,
    std::sync::Mutex<Option<Arc<CommitGate>>>,
    std::sync::Mutex<Option<Arc<IntegrationIntentGate>>>,
    tokio::sync::watch::Sender<u64>,
    std::sync::Mutex<Option<Arc<PendingControlCheck>>>,
    std::sync::Mutex<Option<ActualAssignmentAuthority>>,
    std::sync::Mutex<Option<Arc<PendingCommandChunk>>>,
    std::sync::Mutex<Option<Arc<PendingFileMutation>>>,
);
#[derive(Clone)]
struct ActualAssignmentAuthority {
    client: ironloom_policy::live::OpenFga,
    store: String,
    model: String,
    assignment: AssignmentId,
}
struct PendingControlCheck {
    assignment: AssignmentId,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
struct PendingCommandChunk {
    store: Store,
    key: ActorId,
    armed: AtomicBool,
    held: AtomicBool,
    observed: tokio::sync::Notify,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
struct PendingFileMutation {
    store: Store,
    key: ActorId,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl Default for Grants {
    fn default() -> Self {
        Self(
            AtomicBool::new(false),
            std::sync::Mutex::new(None),
            std::sync::Mutex::new(None),
            tokio::sync::watch::channel(0).0,
            std::sync::Mutex::new(None),
            std::sync::Mutex::new(None),
            std::sync::Mutex::new(None),
            std::sync::Mutex::new(None),
        )
    }
}
impl Grants {
    fn set(&self, denied: bool) {
        self.0.store(denied, Ordering::SeqCst);
        self.3.send_modify(|revision| *revision += 1);
    }
}
struct GrantInvalidation(tokio::sync::watch::Receiver<u64>);
impl AuthorityInvalidation for GrantInvalidation {
    fn next(&mut self) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async move {
            self.0
                .changed()
                .await
                .map_err(|_| AuthorizationError::Unavailable)
        })
    }
}
struct IntegrationIntentGate {
    store: Store,
    assignment: AssignmentId,
    worker: WorkerId,
    kind: &'static str,
    worker_only: bool,
    admitted_only: bool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl Authority for Grants {
    fn subscribe_invalidation(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn AuthorityInvalidation>, AuthorizationError>> {
        Box::pin(async move {
            Ok(Box::new(GrantInvalidation(self.3.subscribe())) as Box<dyn AuthorityInvalidation>)
        })
    }

    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
            let file = self.7.lock().unwrap().clone();
            if let Some(file) = file
                && request.resource.kind == ironloom_policy::factory::ResourceKind::File
                && file.store.mutation(&file.key).await.unwrap().is_some()
                && self.7.lock().unwrap().take().is_some()
            {
                file.entered.notify_one();
                file.release.notified().await;
            }
            let chunk = self.6.lock().unwrap().clone();
            if let Some(chunk) = chunk
                && request.resource.kind == ironloom_policy::factory::ResourceKind::File
                && chunk
                    .store
                    .process(&chunk.key)
                    .await
                    .unwrap()
                    .is_some_and(|record| {
                        record.state == ironloom_storage::postgres::processes::ProcessState::Running
                            && record.release == ironloom_storage::postgres::processes::ProcessRelease::Acknowledged
                    })
            {
                if chunk.armed.load(Ordering::SeqCst) {
                    if !chunk.held.swap(true, Ordering::SeqCst) {
                        chunk.entered.notify_one();
                        chunk.release.notified().await;
                    }
                } else if request.resource.id.as_str().ends_with("/inspected.txt") {
                    // The monitor checks directories before files. Wait for its final scoped
                    // path, so arming cannot accidentally hold an earlier pure observation.
                    chunk.observed.notify_one();
                }
            }
            let pending = self.4.lock().unwrap().clone();
            if let Some(pending) = pending
                && request.assignment_id.as_ref() == Some(&pending.assignment)
                && self.4.lock().unwrap().take().is_some()
            {
                pending.entered.notify_one();
                pending.release.notified().await;
            }
            let integration = self.2.lock().unwrap().clone();
            if let Some(gate) = integration
                && request.assignment_id.as_ref() == Some(&gate.assignment)
                && (!gate.worker_only || request.worker_id.as_ref() == Some(&gate.worker))
                && (!gate.admitted_only
                    || gate
                        .store
                        .assignment_records("assignment_integration", &gate.assignment, None, 10)
                        .await
                        .unwrap()
                        .iter()
                        .any(|(_, record)| {
                            if gate.kind == "integrate_source" {
                                record.body["materialized"].is_null()
                            } else {
                                !record.body["finalization_request"].is_null()
                                    && record.body["result"].is_null()
                            }
                        }))
                && gate
                    .store
                    .assignment_records("role_call", &gate.assignment, None, 100)
                    .await
                    .unwrap()
                    .iter()
                    .any(|(_, row)| {
                        row.body["worker"] == json!(gate.worker)
                            && row.body["effect"]["kind"] == gate.kind
                    })
                && self.2.lock().unwrap().take().is_some()
            {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            let gate = self.1.lock().unwrap().clone();
            if let Some(gate) = gate
                && request.assignment_id.as_ref() == Some(&gate.assignment)
                && request.resource.kind == ironloom_policy::factory::ResourceKind::File
                && request.permission == ironloom_policy::factory::Permission::Operate
                && gate
                    .store
                    .assignment_records("assignment_source_commit", &gate.assignment, None, 10)
                    .await
                    .unwrap()
                    .iter()
                    .any(|(_, row)| !row.body["staged"].is_null() && row.body["result"].is_null())
                && self.1.lock().unwrap().take().is_some()
            {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            if self.0.load(Ordering::SeqCst) {
                return AuthorizationOutcome::Denied;
            }
            let actual = self.5.lock().unwrap().clone();
            if let Some(actual) = actual
                && request.resource.kind == ironloom_policy::factory::ResourceKind::Assignment
                && request.resource.id.as_str() == actual.assignment.as_str()
            {
                return actual
                    .client
                    .authorize(&actual.store, &actual.model, &request)
                    .await;
            }
            AuthorizationOutcome::Allowed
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
struct ScriptedResponse;
impl ironloom_models::providers::Provider for ScriptedResponse {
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
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            for (kind, text) in [
                ("text_delta", "Scripted fixture response."),
                ("completed", ""),
            ] {
                sender.send(decode(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":null,"usage":null,"kind":kind,"text":text,"state":null}))).await.unwrap();
            }
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}

struct Fixture {
    backend: Arc<FactoryBackend>,
    #[cfg(target_os = "linux")]
    auth: Arc<AuthenticationBackend>,
    store: Store,
    #[cfg(target_os = "linux")]
    pool: sqlx::PgPool,
    grants: Arc<Grants>,
    session: AuthenticatedSession,
    node: NodeId,
    project: ProjectId,
    root: tempfile::TempDir,
    helper: std::path::PathBuf,
    admin: sqlx::PgPool,
    name: String,
}
struct Case {
    claim: ironloom_storage::postgres::dispatch::DispatchLease,
    worker: WorkerId,
    content: SourceValidationContent,
    source: std::path::PathBuf,
}
impl Fixture {
    async fn open() -> Self {
        let options = sqlx::postgres::PgConnectOptions::from_str(
            &std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap(),
        )
        .unwrap()
        .disable_statement_logging();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let name = format!("ironloom_validation_{}", uuid::Uuid::new_v4().simple());
        eprintln!("owned validation fixture: {name}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        let store = Store::from_pool(pool.clone());
        store
            .initialize(&id("installation"), b"fixture-token")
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
                decode(json!({"username":"validation-owner","password":"fixture-password-only"})),
                None,
                Some("fixture-token"),
            )
            .await
            .unwrap();
        auth.bootstrap(
            login.session.clone(),
            decode(json!({"token":"fixture-token"})),
        )
        .await
        .unwrap();
        let session = login.session;
        let node = NodeId::new("node").unwrap();
        store
            .enroll_node(
                NodeEnrollment::new(NodeEnrollmentData {
                    installation_id: InstallationId::new("installation").unwrap(),
                    node_id: node.clone(),
                    host_id: HostId::new("host").unwrap(),
                    approved_by: session.operator_id.clone(),
                    public_key: id("fixture-key"),
                    key_access_ref: CredentialId::new("key").unwrap(),
                    protocol_revision: Counter::new(1),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        // Source observation rejects aliased ancestors; macOS TMPDIR may start at /var.
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let helper = root.path().join("scripted-gate-helper");
        #[cfg(target_os = "linux")]
        {
            // Count original launches without consuming any trusted control bytes/FDs.
            std::fs::write(&helper,format!(
                "#!/usr/bin/python3\nimport os,sys\nwith open(sys.argv[0]+'.launches','a') as f: f.write('launch\\n')\nos.execv({binary:?},[{binary:?}]+sys.argv[1:])\n",
                binary=env!("CARGO_BIN_EXE_ironloom"),
            )).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let backend = FactoryBackend::new(
            store.clone(),
            auth.clone(),
            grants.clone(),
            BackendInfrastructure {
                node_id: node.clone(),
                providers: BTreeSet::from([id("fixture")]),
                engines: vec![],
                devices: vec![],
                sandbox_available: true,
                projects_root: root.path().into(),
            },
        )
        .await
        .unwrap();
        #[cfg(target_os = "linux")]
        let backend = backend.with_command_runner(Arc::new(
            ironloom_workers::sandbox::Runner::new(helper.clone(), "/usr/bin/bwrap".into())
                .unwrap(),
        ));
        #[cfg(target_os = "macos")]
        let backend = backend
            .with_qualified_command_runner(Arc::new(
                ironloom_workers::sandbox::Runner::new(
                    std::path::PathBuf::from(env!("CARGO_BIN_EXE_ironloom")),
                    "/usr/bin/sandbox-exec".into(),
                )
                .unwrap(),
            ))
            .await;
        let backend = Arc::new(backend);
        let credential=backend.credential(session.clone(),decode(json!({"command_id":"credential","credential_id":null,"expected_revision":"0","operation":"create","label":"fixture","secret":{"type":"token","value":"inert fixture material"},"grantee":null,"permissions":[],"revoke":false}))).await.unwrap().unwrap().credential_id.clone();
        backend.configure(session.clone(),decode(json!({"command_id":"setup","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}}}))).await.unwrap();
        let project = ProjectId::new("project").unwrap();
        let repository = root.path().join(project.as_str()).join("repository");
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
                "test: seed validation fixture",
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
        let Operation::Write(mut setup) = store
            .begin(
                &session.operator_id,
                &CommandId::new("project").unwrap(),
                &json!({}),
                &id("project"),
            )
            .await
            .unwrap()
        else {
            panic!("fresh project")
        };
        setup
            .create_project(&project, "Fixture", Some(&id(node.as_str())))
            .await
            .unwrap();
        setup.commit(&json!({})).await.unwrap();
        let configured=backend.configure(session.clone(),decode(json!({"command_id":"configure","project_id":project,"expected_revision":"1","changes":{
        "endpoints":[{"provider":"fixture","base":"https://provider.invalid/v1/","dialect":"responses","billing":"api_key","streaming":true,"tools":true,"stream_usage":true,"reasoning_efforts":[]}],
        "models":[{"profile_id":"fixture","provider":"fixture","model_id":"inert-model","generation_controls":{"max_output_tokens":"128","max_duration_ms":"60000","repetition_window":"16"},"credential_id":credential,"billing":"api_key","engine":null,"device_bindings":[]}],
        "roles":[{"name":"Fixture worker","role_id":"product-manager","enabled":true,"model_profile_id":"fixture","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"product-manager"}]
    }}))).await.unwrap();
        assert!(
            configured.execution_ready,
            "{:?}",
            configured.unmet_prerequisites
        );

        Self {
            backend,
            #[cfg(target_os = "linux")]
            auth,
            store,
            #[cfg(target_os = "linux")]
            pool,
            grants,
            session,
            node,
            project,
            root,
            helper,
            admin,
            name,
        }
    }
    async fn case(&self, name: &str, script: &str, timeout: u64, lease: Duration) -> Case {
        self.case_with_gates(name, &[script], timeout, lease).await
    }
    async fn case_with_gates(
        &self,
        name: &str,
        scripts: &[&str],
        timeout: u64,
        lease: Duration,
    ) -> Case {
        Box::pin(self.case_with_tasks(name, scripts, timeout, lease, vec![])).await
    }
    async fn case_with_tasks(
        &self,
        name: &str,
        scripts: &[&str],
        timeout: u64,
        lease: Duration,
        tasks: Vec<ironloom_process_graph::factory::PlanTask>,
    ) -> Case {
        Box::pin(self.case_with_order(name, scripts, timeout, lease, tasks, vec![])).await
    }
    async fn case_with_order(
        &self,
        name: &str,
        scripts: &[&str],
        timeout: u64,
        lease: Duration,
        tasks: Vec<ironloom_process_graph::factory::PlanTask>,
        integration_order: Vec<ironloom_process_graph::factory::PlanIntegration>,
    ) -> Case {
        let required_gates: Vec<_> = scripts.iter().enumerate().map(|(index, script)| {
            json!({"gate_id":format!("required-{index}"),"argv":["/bin/sh","-c",script],"timeout_ms":timeout.to_string()})
        }).collect();
        let current = self
            .backend
            .configuration(self.session.clone(), Some(self.project.clone()))
            .await
            .unwrap();
        self.backend.configure(self.session.clone(),decode(json!({"command_id":format!("policy-{name}"),"project_id":self.project,"expected_revision":current.revision,"changes":{"validation":{"reviewer_role_id":"product-manager","required_gates":required_gates}}}))).await.unwrap();
        let conversation = self
            .backend
            .create_conversation(
                self.session.clone(),
                decode(
                    json!({"command_id":format!("conversation-{name}"),"project_id":self.project}),
                ),
            )
            .await
            .unwrap();
        self.backend.command(self.session.clone(),decode(json!({"command_id":format!("input-{name}"),"project_id":self.project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Run the exact configured check on frozen dirty source"}}}))).await.unwrap();
        let claim = self
            .store
            .claim_next(
                &self.node,
                &id(&format!("planning-{name}")),
                Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        self.backend.publish_plan(&claim,decode(json!({"plan_id":format!("plan-{name}"),"revision":"1","project_id":self.project,"scope":"Check the exact inspected source","assumptions":[],"tasks":tasks,"integration_order":integration_order,"acceptance_criteria":["Only confirmed current checks are eligible"],"content_hash":"untrusted","model_assignments":["fixture"],"allowed_permissions":if tasks.is_empty() {json!([])} else {json!(["workspace.write"])}}))).await.unwrap();
        let snapshot = self
            .backend
            .snapshot(
                self.session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        let plan = snapshot.plan.as_ref().unwrap();
        self.backend.command(self.session.clone(),decode(json!({"command_id":format!("approve-{name}"),"project_id":self.project,"expected_revision":snapshot.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":self.session.operator_id}}}}))).await.unwrap();
        let claim = self
            .store
            .claim_next(&self.node, &id(&format!("gate-instance-{name}")), lease)
            .await
            .unwrap()
            .unwrap();
        let worker = WorkerId::new(format!("gate-worker-{name}")).unwrap();
        self.backend
            .clone()
            .start_role_response(
                claim.clone(),
                worker.clone(),
                id("product-manager"),
                "Register the actual original worker".into(),
                BTreeMap::from([(
                    id("fixture"),
                    Arc::new(ScriptedResponse) as Arc<dyn ironloom_models::providers::Provider>,
                )]),
            )
            .await
            .unwrap()
            .unwrap();
        let workspace = self
            .backend
            .assignment_workspace(&claim, &worker)
            .await
            .unwrap();
        let source = workspace.root().join("inspected.txt");
        std::fs::write(&source, b"exact dirty content").unwrap();
        let freeze = self
            .backend
            .freeze_assignment_source(&claim, &worker)
            .await
            .unwrap();
        assert!(freeze.drained);
        let content = self
            .backend
            .capture_assignment_validation_content(&claim, &worker, freeze.revision)
            .await
            .unwrap();
        Case {
            claim,
            worker,
            content,
            source,
        }
    }
    fn launches(&self) -> usize {
        std::fs::read_to_string(self.helper.with_extension("launches"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
    #[cfg(target_os = "linux")]
    async fn released(&self, count: usize) {
        use ironloom_storage::postgres::changes::ChangeScope;
        let mut events = self
            .store
            .subscribe_current_changes(ChangeScope::Node(self.node.clone()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10),async {
            loop {
                let acknowledged:i64=sqlx::query_scalar("SELECT COUNT(*) FROM ironloom.processes WHERE node_id=$1 AND body->>'release'='acknowledged'")
                    .bind(self.node.as_str()).fetch_one(&self.pool).await.unwrap();
                if acknowledged>=count as i64 {break;}
                events.wait_for_wake().await.unwrap();
            }
        }).await.expect("the original staged child must actually acknowledge its one-shot release");
    }
    #[cfg(target_os = "linux")]
    async fn observation(&self, case: &Case) -> (ActorId, ironloom_storage::postgres::Record) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let rows = self
                    .store
                    .assignment_records("gate_execution", &case.claim.assignment_id, None, 10)
                    .await
                    .unwrap();
                if let Some((key, record)) = rows
                    .into_iter()
                    .find(|(_, record)| !record.body["outcome"].is_null())
                {
                    break (key, record);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("physical completion must persist independently of its waiting viewer")
    }
    async fn close(self) {
        drop(self.backend);
        self.store.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {}", self.name)))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
        drop(self.root);
    }
}
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL and approved GNU namespace fixture; no model execution"]
async fn original_gate_processes_drain_and_recheck_exact_policy_content_and_claim() {
    Box::pin(exercise()).await;
}
#[cfg(target_os = "linux")]
async fn exercise() {
    let fixture = Box::pin(Fixture::open()).await;
    let success = Box::pin(fixture.case(
        "success",
        "printf gate-ok; printf gate-error >&2",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    let mut foreign = success.claim.clone();
    foreign.fence = Counter::new(foreign.fence.get() + 1);
    assert!(
        fixture
            .backend
            .clone()
            .run_assignment_gates(foreign, success.worker.clone(), success.content.clone())
            .await
            .is_err()
    );
    assert!(
        fixture
            .store
            .assignment_records("gate_execution", &success.claim.assignment_id, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(fixture.launches(), 0);
    let result = fixture
        .backend
        .clone()
        .run_assignment_gates(
            success.claim.clone(),
            success.worker.clone(),
            success.content.clone(),
        )
        .await
        .unwrap();
    assert!(result.passed());
    assert_eq!(result.gates()[0].result().stdout, "gate-ok");
    assert_eq!(result.gates()[0].result().stderr, "gate-error");
    assert_eq!(fixture.launches(), 1);
    fixture
        .backend
        .require_assignment_gate_results(&success.claim, &success.worker, &result)
        .await
        .unwrap();
    // Model the exact durable boundary after final process facts but before outcome publication.
    let (original_key, _) = fixture.observation(&success).await;
    let changed=sqlx::query("UPDATE ironloom.records SET body=jsonb_set(body,'{outcome}','null'::jsonb) WHERE kind='gate_execution' AND record_id=$1 AND assignment_id=$2")
        .bind(original_key.as_str()).bind(success.claim.assignment_id.as_str()).execute(&fixture.pool).await.unwrap();
    assert_eq!(changed.rows_affected(), 1);
    let original_process = fixture.store.process(&original_key).await.unwrap().unwrap();
    assert!(original_process.settled());
    assert!(matches!(
        original_process.facts.closure,
        Some(CommandCleanupReceipt::LinuxNamespaceGone { .. })
    ));
    let replay = fixture
        .backend
        .clone()
        .run_assignment_gates(
            success.claim.clone(),
            success.worker.clone(),
            success.content.clone(),
        )
        .await
        .unwrap();
    assert_eq!(replay.gates()[0].result(), result.gates()[0].result());
    assert_eq!(fixture.launches(), 1);
    std::fs::write(&success.source, b"drift").unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_gate_results(&success.claim, &success.worker, &result)
            .await
            .is_err()
    );
    std::fs::write(&success.source, b"exact dirty content").unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_gate_results(&success.claim, &success.worker, &result)
            .await
            .is_err()
    );
    assert_eq!(fixture.launches(), 1);

    let failed = Box::pin(fixture.case(
        "failed",
        "printf failed; exit 7",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    let result = fixture
        .backend
        .clone()
        .run_assignment_gates(
            failed.claim.clone(),
            failed.worker.clone(),
            failed.content.clone(),
        )
        .await
        .unwrap();
    assert!(!result.passed());
    assert_eq!(result.gates()[0].result().exit_code, 7);
    let (key, _) = fixture.observation(&failed).await;
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );

    let held = Box::pin(fixture.case(
        "held",
        "printf started; sleep 4; printf drained",
        15_000,
        Duration::from_secs(3),
    ))
    .await;
    let caller = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = held.claim.clone();
        let worker = held.worker.clone();
        let content = held.content.clone();
        async move { backend.run_assignment_gates(claim, worker, content).await }
    });
    fixture.released(3).await;
    fixture
        .store
        .renew_claim(&held.claim, CONFIRMED_OWNER_TTL)
        .await
        .unwrap();
    caller.abort();
    let _ = caller.await;
    assert!(
        fixture
            .backend
            .clone()
            .run_assignment_gates(
                held.claim.clone(),
                held.worker.clone(),
                held.content.clone()
            )
            .await
            .is_err(),
        "a live original is not relaunched by a retry"
    );
    let (key, observed) = fixture.observation(&held).await;
    assert_eq!(
        observed.body["outcome"]["result"]["stdout"],
        "starteddrained"
    );
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    let now: String =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::text")
            .fetch_one(&fixture.admin)
            .await
            .unwrap();
    assert!(
        now.parse::<u64>().unwrap() > held.claim.expires_at_ms.get(),
        "the unchanged caller snapshot deadline actually elapsed while the DB owner was legitimately renewed"
    );
    let result = fixture
        .backend
        .clone()
        .run_assignment_gates(
            held.claim.clone(),
            held.worker.clone(),
            held.content.clone(),
        )
        .await
        .unwrap();
    assert!(
        result.passed(),
        "original immutable admission remains valid after legitimate current DB renewal"
    );
    assert_eq!(fixture.launches(), 3);

    let revoked = Box::pin(fixture.case(
        "revoked",
        "printf held; sleep 30",
        40_000,
        Duration::from_secs(30),
    ))
    .await;
    let running = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = revoked.claim.clone();
        let worker = revoked.worker.clone();
        let content = revoked.content.clone();
        async move { backend.run_assignment_gates(claim, worker, content).await }
    });
    fixture.released(4).await;
    fixture.grants.set(true);
    assert!(running.await.unwrap().is_err());
    let (key, observed) = fixture.observation(&revoked).await;
    assert_eq!(observed.body["outcome"]["cancelled"], true);
    assert_eq!(observed.body["outcome"]["result"]["status"], "failed");
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    fixture.grants.set(false);
    assert!(
        !fixture
            .backend
            .clone()
            .run_assignment_gates(
                revoked.claim.clone(),
                revoked.worker.clone(),
                revoked.content.clone()
            )
            .await
            .unwrap()
            .passed()
    );
    assert_eq!(fixture.launches(), 4);

    let expired = Box::pin(fixture.case(
        "expired",
        "printf held; sleep 30",
        40_000,
        Duration::from_secs(3),
    ))
    .await;
    let running = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = expired.claim.clone();
        let worker = expired.worker.clone();
        let content = expired.content.clone();
        async move { backend.run_assignment_gates(claim, worker, content).await }
    });
    fixture.released(5).await;
    let confirmed = fixture.store.observe_claim(&expired.claim).await.unwrap();
    assert!(confirmed.claim.expires_at_ms.get() > expired.claim.expires_at_ms.get());
    // Lose the real running owner's confirmed deadline, after release. A short setup claim
    // alone is no longer an expiry scenario: admission first renews it to the canonical TTL.
    fixture
        .store
        .renew_claim(&confirmed.claim, LOST_OWNER_TTL)
        .await
        .unwrap();
    assert!(running.await.unwrap().is_err());
    let (key, observed) = fixture.observation(&expired).await;
    assert_eq!(observed.body["outcome"]["cancelled"], true);
    assert_eq!(observed.body["outcome"]["result"]["status"], "failed");
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    assert_eq!(fixture.launches(), 5);
    let drifted = Box::pin(fixture.case(
        "active-drift",
        "printf held; sleep 30",
        40_000,
        Duration::from_secs(30),
    ))
    .await;
    let running = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = drifted.claim.clone();
        let worker = drifted.worker.clone();
        let content = drifted.content.clone();
        async move { backend.run_assignment_gates(claim, worker, content).await }
    });
    fixture.released(6).await;
    std::fs::write(&drifted.source, b"changed during validation").unwrap();
    assert!(running.await.unwrap().is_err());
    let (key, observed) = fixture.observation(&drifted).await;
    assert_eq!(observed.body["outcome"]["cancelled"], true);
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    std::fs::write(&drifted.source, b"exact dirty content").unwrap();
    assert!(
        fixture
            .backend
            .clone()
            .run_assignment_gates(
                drifted.claim.clone(),
                drifted.worker.clone(),
                drifted.content.clone()
            )
            .await
            .is_err()
    );
    assert_eq!(fixture.launches(), 6);

    let background = Box::pin(fixture.case(
        "background-child",
        "sleep 3 & exit 0",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    let result = fixture
        .backend
        .clone()
        .run_assignment_gates(
            background.claim.clone(),
            background.worker.clone(),
            background.content.clone(),
        )
        .await
        .unwrap();
    assert!(
        result.passed(),
        "ordinary background children are closed by the same namespace owner, not a generic uncertain terminal"
    );
    let (key, _) = fixture.observation(&background).await;
    let process = fixture.store.process(&key).await.unwrap().unwrap();
    assert_eq!(
        process.state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    assert!(process.settled());
    assert_eq!(
        process.facts.payload,
        Some(CommandPayloadExit::Code { code: 0 })
    );
    assert!(matches!(
        process.facts.closure,
        Some(CommandCleanupReceipt::LinuxNamespaceGone { .. })
    ));
    assert_eq!(process.facts.stdout.state, CommandStreamState::Complete);
    assert_eq!(process.facts.stderr.state, CommandStreamState::Complete);
    let replay = fixture
        .backend
        .clone()
        .run_assignment_gates(
            background.claim.clone(),
            background.worker.clone(),
            background.content.clone(),
        )
        .await
        .unwrap();
    assert_eq!(replay.gates(), result.gates());
    assert_eq!(fixture.launches(), 7);
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; no physical child execution"]
async fn frozen_content_changes_notify_only_the_original_assignment_and_committed_writes() {
    use ironloom_storage::postgres::changes::{Change, ChangeCursor, ChangeScope};
    let fixture = Box::pin(Fixture::open()).await;
    let case = Box::pin(fixture.case(
        "source-events",
        "printf unused",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    let cursor = ChangeCursor {
        scope: ChangeScope::Assignment(case.claim.assignment_id.clone()),
        sequence: 0,
    };
    let initial = fixture.store.changes(&cursor, 100).await.unwrap().len();
    let frozen = fixture
        .backend
        .freeze_assignment_source(&case.claim, &case.worker)
        .await
        .unwrap();
    assert_eq!(frozen.revision, case.content.freeze_revision);
    fixture
        .backend
        .require_assignment_validation_content(&case.claim, &case.worker, &case.content)
        .await
        .unwrap();
    assert_eq!(
        fixture.store.changes(&cursor, 100).await.unwrap().len(),
        initial,
        "read-only validation and repeated freeze do not generate wake churn"
    );
    fixture
        .backend
        .capture_assignment_validation_content(&case.claim, &case.worker, frozen.revision)
        .await
        .unwrap();
    assert_eq!(
        fixture.store.changes(&cursor, 100).await.unwrap().len(),
        initial + 1,
        "the accepted persisted capture revision has one atomic event"
    );
    std::fs::write(&case.source, b"actual content drift").unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_validation_content(&case.claim, &case.worker, &case.content)
            .await
            .is_err()
    );
    let changes = fixture.store.changes(&cursor, 100).await.unwrap();
    assert_eq!(changes.len(), initial + 2);
    assert_eq!(changes.last().unwrap().change, Change::StateChanged {});
    std::fs::write(&case.source, b"exact dirty content").unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_validation_content(&case.claim, &case.worker, &case.content)
            .await
            .is_err()
    );
    assert_eq!(
        fixture.store.changes(&cursor, 100).await.unwrap().len(),
        initial + 2,
        "historically invalid content stays invalid without duplicate writes"
    );
    let resumed = fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, frozen.revision)
        .await
        .unwrap();
    assert!(!resumed.frozen);
    assert_eq!(
        fixture.store.changes(&cursor, 100).await.unwrap().len(),
        initial + 3
    );
    let fresh = fixture
        .backend
        .freeze_assignment_source(&case.claim, &case.worker)
        .await
        .unwrap();
    assert_eq!(
        fixture.store.changes(&cursor, 100).await.unwrap().len(),
        initial + 4
    );
    fixture.grants.set(true);
    assert!(
        fixture
            .backend
            .resume_assignment_source(&case.claim, &case.worker, fresh.revision)
            .await
            .is_err()
    );
    fixture.grants.set(false);
    let mut foreign = case.claim.clone();
    foreign.fence = Counter::new(foreign.fence.get() + 1);
    assert!(
        fixture
            .backend
            .freeze_assignment_source(&foreign, &case.worker)
            .await
            .is_err()
    );
    assert_eq!(
        fixture.store.changes(&cursor, 100).await.unwrap().len(),
        initial + 4,
        "denied or stale producers emit no committed change"
    );
    assert_eq!(fixture.launches(), 0);
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and explicit fixture OpenFGA; no child or model execution"]
async fn source_append_rechecks_actual_human_and_worker_grants_before_atomic_commit() {
    use ironloom_storage::postgres::changes::ChangeScope;
    use sqlx::Connection;
    let fixture = Box::pin(Fixture::open()).await;
    let endpoint = std::env::var("IRONLOOM_TEST_OPENFGA_URL").unwrap();
    let client = ironloom_policy::live::OpenFga::new(endpoint.clone(), None).unwrap();
    let store = client
        .create_store(&format!("ironloom-source-append-{}", uuid::Uuid::new_v4()))
        .await
        .unwrap();
    let model = client
        .create_model(
            &store,
            &serde_json::from_str(include_str!(
                "../../ironloom-policy/authorization-model.json"
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let options = sqlx::postgres::PgConnectOptions::from_str(
        &std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap(),
    )
    .unwrap()
    .database(&fixture.name)
    .disable_statement_logging();
    let mut connection = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let mut checks = vec![];
    for revoke_worker in [false, true] {
        let case = Box::pin(fixture.case(
            if revoke_worker {
                "source-worker-revoke"
            } else {
                "source-human-revoke"
            },
            "printf unused",
            10_000,
            Duration::from_secs(30),
        ))
        .await;
        let owner = Relationship::new(
            format!("operator:{}", fixture.session.operator_id.as_str()),
            "owner",
            format!("project:{}", fixture.project.as_str()),
        )
        .unwrap();
        let delegation = Relationship::new(
            format!("worker:{}", case.worker.as_str()),
            "delegated",
            format!("assignment:{}", case.claim.assignment_id.as_str()),
        )
        .unwrap();
        let parent = Relationship::new(
            format!("project:{}", fixture.project.as_str()),
            "project",
            format!("assignment:{}", case.claim.assignment_id.as_str()),
        )
        .unwrap();
        client
            .write(
                &store,
                &model,
                &[owner.clone(), delegation.clone(), parent],
                &[],
            )
            .await
            .unwrap();
        *fixture.grants.5.lock().unwrap() = Some(ActualAssignmentAuthority {
            client: client.clone(),
            store: store.clone(),
            model: model.clone(),
            assignment: case.claim.assignment_id.clone(),
        });
        fixture
            .backend
            .freeze_assignment_source(&case.claim, &case.worker)
            .await
            .unwrap();
        // Fresh known short snapshot, immediately superseded by a still-live DB owner.
        // Its one-shot deadline lets the real action reach the held append without status loops.
        let short = fixture
            .store
            .renew_claim(&case.claim, Duration::from_secs(3))
            .await
            .unwrap();
        fixture
            .store
            .renew_claim(&case.claim, Duration::from_secs(90))
            .await
            .unwrap();
        let scope = ChangeScope::Assignment(case.claim.assignment_id.clone());
        let id = id(case.claim.assignment_id.as_str());
        let before = fixture
            .store
            .get_with_change_cursor("source_freeze", &id, &scope)
            .await
            .unwrap();
        let mut held = connection.begin().await.unwrap();
        sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(serde_json::to_string(&scope).unwrap())
            .fetch_one(&mut *held)
            .await
            .unwrap();
        let action = fixture.backend.resume_assignment_source(
            &case.claim,
            &case.worker,
            case.content.freeze_revision,
        );
        let release = async {
            // One known original deadline, never a recurring status/readiness query. Current
            // ownership was confirmed above; its original snapshot can expire during the wait.
            sqlx::query("SELECT pg_sleep(GREATEST(($1::numeric/1000)-EXTRACT(EPOCH FROM clock_timestamp()),0)::double precision)").bind(short.expires_at_ms.get().to_string()).execute(&mut *held).await.unwrap();
            let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%ironloom.change_heads%')").bind(blocker).fetch_one(&mut *held).await.unwrap();
            assert!(
                blocked,
                "the real source action must be held at its owning event append"
            );
            client
                .write(
                    &store,
                    &model,
                    &[],
                    &[if revoke_worker {
                        delegation.clone()
                    } else {
                        owner.clone()
                    }],
                )
                .await
                .unwrap();
            held.commit().await.unwrap();
        };
        let (result, ()) = tokio::join!(Box::pin(action), release);
        let after = fixture
            .store
            .get_with_change_cursor("source_freeze", &id, &scope)
            .await
            .unwrap();
        checks.push(
            result.is_err()
                && before.1 == after.1
                && before.0.as_ref().map(|r| (&r.body, r.revision))
                    == after.0.as_ref().map(|r| (&r.body, r.revision)),
        );
        client
            .write(&store, &model, &[owner, delegation], &[])
            .await
            .unwrap();
        if result.is_err() {
            let resumed = fixture
                .backend
                .resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision)
                .await
                .unwrap();
            assert!(resumed.revision > case.content.freeze_revision);
            let current = fixture
                .store
                .get_with_change_cursor("source_freeze", &id, &scope)
                .await
                .unwrap();
            assert_eq!(
                current.1.sequence,
                before.1.sequence + 1,
                "restored current authority permits exactly one real revision event"
            );
        }
        *fixture.grants.5.lock().unwrap() = None;
    }
    connection.close().await.unwrap();
    let removed = reqwest::Client::new()
        .delete(format!("{}/stores/{store}", endpoint.trim_end_matches('/')))
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success());
    fixture.close().await;
    assert!(
        checks.into_iter().all(|valid| valid),
        "revoked current human or worker authority must roll back source state and its exact scope cursor"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; ordinary scripted process only"]
async fn source_stop_drains_the_original_gate_while_a_control_guard_is_pending() {
    let fixture = Box::pin(Fixture::open()).await;
    let case = Box::pin(fixture.case(
        "pending-control",
        "printf held; sleep 30",
        40_000,
        Duration::from_secs(12),
    ))
    .await;
    let running = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = case.claim.clone();
        let worker = case.worker.clone();
        let content = case.content.clone();
        async move { backend.run_assignment_gates(claim, worker, content).await }
    });
    fixture.released(1).await;
    let pending = Arc::new(PendingControlCheck {
        assignment: case.claim.assignment_id.clone(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *fixture.grants.4.lock().unwrap() = Some(pending.clone());
    // This is an actual authority invalidation, not a timer or an invented successful guard.
    fixture.grants.set(false);
    tokio::time::timeout(Duration::from_secs(5), pending.entered.notified())
        .await
        .expect("actual current-authority guard entered");
    let observed = fixture.store.observe_claim(&case.claim).await.unwrap();
    let remaining = case
        .claim
        .expires_at_ms
        .get()
        .saturating_sub(observed.database_now_ms.get());
    tokio::time::sleep(Duration::from_millis(remaining + 100)).await;
    let renewed = fixture
        .store
        .observe_claim(&case.claim)
        .await
        .expect("renewal must advance beside the pending authority future");
    assert_eq!(renewed.claim.fence, case.claim.fence);
    assert!(renewed.database_now_ms.get() > case.claim.expires_at_ms.get());
    assert!(renewed.claim.expires_at_ms > case.claim.expires_at_ms);
    std::fs::write(
        &case.source,
        b"ordinary source drift while authority lookup is held",
    )
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("native stop and original drain must progress without releasing the held lookup")
        .unwrap();
    assert!(result.is_err());
    let (key, record) = fixture.observation(&case).await;
    assert_eq!(record.body["outcome"]["cancelled"], true);
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    assert_eq!(fixture.launches(), 1);
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; real session revocation and scripted physical process"]
async fn quiet_session_revocation_supersedes_only_the_held_gate_observation() {
    let fixture = Box::pin(Fixture::open()).await;
    let case = Box::pin(fixture.case(
        "quiet-session-revoke",
        "printf held; sleep 30",
        40_000,
        Duration::from_secs(30),
    ))
    .await;
    let source = std::fs::read(&case.source).unwrap();
    let mut running = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = case.claim.clone();
        let worker = case.worker.clone();
        let content = case.content.clone();
        async move { backend.run_assignment_gates(claim, worker, content).await }
    });
    fixture.released(1).await;
    let pending = Arc::new(PendingControlCheck {
        assignment: case.claim.assignment_id.clone(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *fixture.grants.4.lock().unwrap() = Some(pending.clone());
    fixture.grants.set(false);
    tokio::time::timeout(Duration::from_secs(5), pending.entered.notified())
        .await
        .expect("actual old permission read must be held");
    fixture
        .store
        .revoke_session(&fixture.session.session_id, &fixture.session.operator_id)
        .await
        .unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), &mut running).await;
    let stopped_without_old_read = stopped.is_ok();
    // Also drain the old implementation in the negative control before asserting its failure.
    pending.release.notify_one();
    let result = match stopped {
        Ok(result) => result.unwrap(),
        Err(_) => tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap(),
    };
    assert!(result.is_err());
    let (key, record) = fixture.observation(&case).await;
    assert_eq!(record.body["outcome"]["cancelled"], true);
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    assert_eq!(
        std::fs::read(&case.source).unwrap(),
        source,
        "quiet logout must not depend on source drift"
    );
    assert_eq!(fixture.launches(), 1);
    fixture.close().await;
    assert!(
        stopped_without_old_read,
        "committed original-session revocation must stop/drain without releasing the old permission read"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted processes only"]
async fn individually_short_required_gates_renew_the_same_claim_across_the_set() {
    let fixture = Box::pin(Fixture::open()).await;
    let case = Box::pin(fixture.case_with_gates(
        "aggregate-renewal",
        &["sleep 7; printf first", "sleep 7; printf second"],
        15_000,
        Duration::from_secs(12),
    ))
    .await;
    let results = fixture
        .backend
        .clone()
        .run_assignment_gates(
            case.claim.clone(),
            case.worker.clone(),
            case.content.clone(),
        )
        .await;
    // Clean the disposable database even when running the unchanged regression against old code.
    let checked = async {
        let results = results
            .expect("the gate set must renew its original claim without an external renewer");
        assert!(results.passed());
        assert_eq!(results.gates().len(), 2);
        assert_eq!(results.gates()[0].result().stdout, "first");
        assert_eq!(results.gates()[1].result().stdout, "second");
        assert_eq!(fixture.launches(), 2);
        let now: String =
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::text")
                .fetch_one(&fixture.admin)
                .await
                .unwrap();
        assert!(
            now.parse::<u64>().unwrap() > case.claim.expires_at_ms.get(),
            "aggregate execution must actually pass the original caller deadline"
        );
        fixture
            .backend
            .require_assignment_gate_results(&case.claim, &case.worker, &results)
            .await
            .unwrap();
    };
    use futures_util::FutureExt;
    let checked = std::panic::AssertUnwindSafe(checked).catch_unwind().await;
    fixture.close().await;
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(target_os = "linux")]
struct WorkflowResponse {
    name: &'static str,
    arguments: Value,
}
#[cfg(target_os = "linux")]
impl ironloom_models::providers::Provider for WorkflowResponse {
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
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            let call_id = format!("review-call-{}", request.inference_id.as_str());
            let call = json!({"tool_call_id":call_id,"name":self.name,"arguments":self.arguments});
            for (kind, text, tool_call_id) in [
                ("tool_ready", call.to_string(), Some(call_id)),
                ("completed", String::new(), None),
            ] {
                sender.send(decode(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":tool_call_id,"usage":null,"kind":kind,"text":text,"state":null}))).await.unwrap();
            }
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
#[cfg(target_os = "linux")]
fn workflow_provider(
    action: Value,
) -> BTreeMap<ActorId, Arc<dyn ironloom_models::providers::Provider>> {
    BTreeMap::from([(
        id("fixture"),
        Arc::new(WorkflowResponse {
            name: "workflow",
            arguments: action,
        }) as Arc<dyn ironloom_models::providers::Provider>,
    )])
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted review decisions only"]
async fn configured_independent_review_uses_real_role_decisions_and_exact_frozen_target() {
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
    async {
    let fixture = Box::pin(Fixture::open()).await;
    let (case, root, gates, target) =
        Box::pin(prepared_review_case(&fixture, "independent-review")).await;
    assert_ne!(target.worker(), &root);
    assert_ne!(target.worker(), &case.worker);
    assert_eq!(target.role().as_str(), "product-manager");
    assert_eq!(target.content(), case.content);
    let again = fixture
        .backend
        .prepare_assignment_review(&case.claim, &root, &gates)
        .await
        .unwrap();
    assert_eq!(
        again, target,
        "same target preparation must reuse the real reviewer and dialog"
    );
    let scope = fixture
        .store
        .get("role_scope", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scope.body["paths"]["write_files"], json!([]));
    assert_eq!(scope.body["paths"]["write_directories"], json!([]));
    assert_eq!(
        fixture
            .store
            .assignment_records("assignment_review", &case.claim.assignment_id, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    let before = fixture
        .store
        .assignment_records("assignment_review", &case.claim.assignment_id, None, 10)
        .await
        .unwrap();
    let mut foreign = case.claim.clone();
    foreign.fence = Counter::new(foreign.fence.get() + 1);
    assert!(
        fixture
            .backend
            .prepare_assignment_review(&foreign, &root, &gates)
            .await
            .is_err()
    );
    fixture.grants.set(true);
    assert!(
        fixture
            .backend
            .prepare_assignment_review(&case.claim, &root, &gates)
            .await
            .is_err()
    );
    assert!(fixture.backend.clone().advance_role(case.claim.clone(), target.worker().clone(), workflow_provider(json!({"action":"review","decision":"approve","summary":"Revoked access cannot start review"}))).await.is_err());
    fixture.grants.set(false);
    let after = fixture
        .store
        .assignment_records("assignment_review", &case.claim.assignment_id, None, 10)
        .await
        .unwrap();
    assert_eq!(before.len(), after.len());
    for ((before_id, before), (after_id, after)) in before.iter().zip(&after) {
        assert_eq!(before_id, after_id);
        assert_eq!(before.revision, after.revision);
        assert_eq!(before.body, after.body);
    }
    let files = |arguments| {
        BTreeMap::from([(
            id("fixture"),
            Arc::new(WorkflowResponse {
                name: "files",
                arguments,
            }) as Arc<dyn ironloom_models::providers::Provider>,
        )])
    };
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(
                case.claim.clone(),
                target.worker().clone(),
                files(json!({"action":"read","path":"inspected.txt"}))
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    fixture
        .backend
        .clone()
        .advance_role(case.claim.clone(), target.worker().clone(), BTreeMap::new())
        .await
        .unwrap();
    let read = fixture
        .store
        .get("role_dialog", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    let read = read.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(read["tool_result"]["status"], "succeeded");
    assert!(
        read["tool_result"]["content"]
            .as_str()
            .unwrap()
            .contains("exact dirty content")
    );
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(), target.worker().clone(), files(json!({"action":"write","path":"inspected.txt","contents":"reviewer must not edit"}))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
    fixture
        .backend
        .clone()
        .advance_role(case.claim.clone(), target.worker().clone(), BTreeMap::new())
        .await
        .unwrap();
    let denied = fixture
        .store
        .get("role_dialog", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        denied.body["messages"].as_array().unwrap().last().unwrap()["tool_result"]["status"],
        "failed"
    );
    assert_eq!(std::fs::read(&case.source).unwrap(), b"exact dirty content");
    let response = fixture.backend.clone().advance_role(case.claim.clone(), target.worker().clone(), workflow_provider(json!({"action":"review","decision":"approve","summary":"The exact frozen target meets the approved criteria"}))).await.unwrap();
    assert!(matches!(
        response,
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let applied = fixture
        .backend
        .clone()
        .advance_role(case.claim.clone(), target.worker().clone(), BTreeMap::new())
        .await
        .unwrap();
    assert!(matches!(
        applied,
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let dialog = fixture
        .store
        .get("role_dialog", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    let message = dialog.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message["tool_result"]["status"], "succeeded");
    let observed: Value =
        serde_json::from_str(message["tool_result"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(observed["eligibility"], "current");
    let verdict: ironloom_runtime::backend::AssignmentReviewResult =
        serde_json::from_value(observed["result"].clone()).unwrap();
    assert_eq!(
        verdict.decision(),
        ironloom_gates::factory::ReviewDecision::Approve
    );
    fixture
        .backend
        .require_assignment_review_result(&case.claim, &root, &verdict)
        .await
        .unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&case.claim, &case.worker, &verdict)
            .await
            .is_err()
    );
    let before = fixture
        .store
        .assignment_records("assignment_review", &case.claim.assignment_id, None, 10)
        .await
        .unwrap();
    let response = fixture.backend.clone().advance_role(case.claim.clone(), case.worker.clone(), workflow_provider(json!({"action":"review","decision":"approve","summary":"A source worker cannot supply independent review authority"}))).await.unwrap();
    assert!(matches!(
        response,
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    assert!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), case.worker.clone(), BTreeMap::new())
            .await
            .is_err()
    );
    let after = fixture
        .store
        .assignment_records("assignment_review", &case.claim.assignment_id, None, 10)
        .await
        .unwrap();
    assert_eq!(before.len(), after.len());
    for ((before_id, before), (after_id, after)) in before.iter().zip(&after) {
        assert_eq!(before_id, after_id);
        assert_eq!(before.revision, after.revision);
        assert_eq!(before.body, after.body);
    }
    std::fs::write(
        &case.source,
        b"a later edit invalidates the original opinion",
    )
    .unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&case.claim, &root, &verdict)
            .await
            .is_err()
    );
    std::fs::write(&case.source, b"exact dirty content").unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&case.claim, &root, &verdict)
            .await
            .is_err()
    );
    fixture.close().await;
    }.with_subscriber(telemetry.dispatch()).await;
    logger.force_flush().unwrap();
    let logs = logs.get_emitted_logs().unwrap();
    for operation in ["gate", "review"] {
        let records: Vec<_> = logs
            .iter()
            .filter(|log| {
                log.record.attributes_iter().any(|(key, value)| {
                    key.as_str() == "operation"
                        && value == &opentelemetry::logs::AnyValue::from(operation)
                })
            })
            .collect();
        assert!(
            !records.is_empty(),
            "actual configured {operation} must emit an outcome even without sampled traces"
        );
        for record in records {
            for field in [
                "ironloom.project.id",
                "ironloom.project.name",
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
                    "{operation} omits {field}"
                );
            }
        }
    }
    assert!(!format!("{logs:?}").contains("Independently inspect this exact frozen source"));
    telemetry.shutdown();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted review decisions only"]
async fn policy_drift_after_actual_review_response_records_obsolete_then_requires_new_target() {
    let fixture = Box::pin(Fixture::open()).await;
    let (case, root, gates, target) =
        Box::pin(prepared_review_case(&fixture, "obsolete-review")).await;
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(), target.worker().clone(), workflow_provider(json!({"action":"review","decision":"approve","summary":"Original target opinion"}))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
    // This is the actual persisted reviewer response, before its Review intent/effect is admitted.
    let current = fixture
        .backend
        .configuration(fixture.session.clone(), Some(fixture.project.clone()))
        .await
        .unwrap();
    fixture.backend.configure(fixture.session.clone(), decode(json!({"command_id":"change-review-policy","project_id":fixture.project,"expected_revision":current.revision,"changes":{"validation":{"reviewer_role_id":"product-manager","required_gates":[{"gate_id":"required-0","argv":["/bin/sh","-c","printf inspected-check"],"timeout_ms":"10001"}]}}}))).await.unwrap();
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), target.worker().clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let saved = fixture
        .store
        .get("role_dialog", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    let actual_result = &saved.body["messages"].as_array().unwrap().last().unwrap()["tool_result"];
    assert_eq!(actual_result["status"], "failed");
    let observed: Value = serde_json::from_str(actual_result["content"].as_str().unwrap()).unwrap();
    assert_eq!(observed["eligibility"], "obsolete");
    let original: ironloom_runtime::backend::AssignmentReviewResult =
        serde_json::from_value(observed["result"].clone()).unwrap();
    assert_eq!(original.target(), &target);
    assert_eq!(original.summary(), "Original target opinion");
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&case.claim, &root, &original)
            .await
            .is_err()
    );
    let current = fixture
        .backend
        .configuration(fixture.session.clone(), Some(fixture.project.clone()))
        .await
        .unwrap();
    fixture.backend.configure(fixture.session.clone(), decode(json!({"command_id":"restore-review-policy","project_id":fixture.project,"expected_revision":current.revision,"changes":{"validation":gates.plan().validation}}))).await.unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&case.claim, &root, &original)
            .await
            .is_err(),
        "restoring old policy bytes must not revive the old epoch/opinion"
    );
    assert!(
        fixture
            .backend
            .prepare_assignment_review(&case.claim, &root, &gates)
            .await
            .is_err()
    );

    // An explicit public new plan/approval/reclaim and fresh frozen content creates a new target.
    let mut draft = (**gates.plan()).clone();
    draft.revision = Counter::new(draft.revision.get() + 1);
    fixture
        .backend
        .publish_plan(
            &case.claim,
            ironloom_process_graph::factory::PlanRevision::new(draft).unwrap(),
        )
        .await
        .unwrap();
    let assignment = fixture
        .store
        .get("assignment", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let conversation =
        ConversationId::new(assignment.body["conversation_id"].as_str().unwrap()).unwrap();
    let snapshot = fixture
        .backend
        .snapshot(fixture.session.clone(), conversation)
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    assert_ne!(plan.validation_revision, gates.plan().validation_revision);
    fixture.backend.command(fixture.session.clone(), decode(json!({"command_id":"approve-fresh-review-plan","project_id":fixture.project,"expected_revision":snapshot.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":fixture.session.operator_id}}}}))).await.unwrap();
    let claim = fixture
        .store
        .claim_next(
            &fixture.node,
            &id("fresh-review-owner"),
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.assignment_id, case.claim.assignment_id);
    assert_ne!(claim.fence, case.claim.fence);
    let frozen = fixture
        .backend
        .freeze_assignment_source(&claim, &root)
        .await
        .unwrap();
    assert!(frozen.drained);
    assert_ne!(frozen.revision, case.content.freeze_revision);
    let content = fixture
        .backend
        .capture_assignment_validation_content(&claim, &root, frozen.revision)
        .await
        .unwrap();
    let gates = fixture
        .backend
        .clone()
        .run_assignment_gates(claim.clone(), root.clone(), content)
        .await
        .unwrap();
    let fresh = fixture
        .backend
        .prepare_assignment_review(&claim, &root, &gates)
        .await
        .unwrap();
    assert_ne!(fresh.worker(), target.worker());
    assert_ne!(fresh, target);
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&claim, &root, &original)
            .await
            .is_err()
    );
    assert!(matches!(fixture.backend.clone().advance_role(claim.clone(), fresh.worker().clone(), workflow_provider(json!({"action":"review","decision":"changes_requested","summary":"Fresh independent decision on the new exact target"}))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
    fixture
        .backend
        .clone()
        .advance_role(claim.clone(), fresh.worker().clone(), BTreeMap::new())
        .await
        .unwrap();
    let saved = fixture
        .store
        .get("role_dialog", &id(fresh.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    let result = &saved.body["messages"].as_array().unwrap().last().unwrap()["tool_result"];
    assert_eq!(result["status"], "succeeded");
    let observed: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    let fresh_result: ironloom_runtime::backend::AssignmentReviewResult =
        serde_json::from_value(observed["result"].clone()).unwrap();
    assert_eq!(
        fresh_result.decision(),
        ironloom_gates::factory::ReviewDecision::ChangesRequested
    );
    fixture
        .backend
        .require_assignment_review_result(&claim, &root, &fresh_result)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .store
            .assignment_records("assignment_review", &claim.assignment_id, None, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    fixture.close().await;
}

#[cfg(target_os = "linux")]
async fn prepared_review_case(
    fixture: &Fixture,
    name: &str,
) -> (
    Case,
    WorkerId,
    ironloom_runtime::backend::AssignmentGateResults,
    ironloom_runtime::backend::AssignmentReview,
) {
    let case = Box::pin(fixture.case(
        name,
        "printf inspected-check",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    let finished = fixture.backend.clone().start_assignment(case.claim.clone(), workflow_provider(json!({"action":"complete","summary":"Implementation task report, not review approval"}))).await.unwrap().unwrap();
    assert!(matches!(
        finished,
        ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(_)
    ));
    let root = fixture
        .store
        .get("assignment_root", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new(root.body["worker"].as_str().unwrap()).unwrap();
    let gates = fixture
        .backend
        .clone()
        .run_assignment_gates(case.claim.clone(), root.clone(), case.content.clone())
        .await
        .unwrap();
    let target = fixture
        .backend
        .prepare_assignment_review(&case.claim, &root, &gates)
        .await
        .unwrap();
    (case, root, gates, target)
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted review decisions only"]
async fn source_drift_after_actual_review_response_cannot_retarget_or_revive_its_opinion() {
    let fixture = Box::pin(Fixture::open()).await;
    let (case, root, gates, target) =
        Box::pin(prepared_review_case(&fixture, "source-review-drift")).await;
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(), target.worker().clone(), workflow_provider(json!({"action":"review","decision":"approve","summary":"Opinion on original exact bytes"}))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
    std::fs::write(
        &case.source,
        b"changed while the actual opinion awaited admission",
    )
    .unwrap();
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), target.worker().clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let saved = fixture
        .store
        .get("role_dialog", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    let actual = &saved.body["messages"].as_array().unwrap().last().unwrap()["tool_result"];
    assert_eq!(actual["status"], "failed");
    let observed: Value = serde_json::from_str(actual["content"].as_str().unwrap()).unwrap();
    assert_eq!(observed["eligibility"], "obsolete");
    let result: ironloom_runtime::backend::AssignmentReviewResult =
        serde_json::from_value(observed["result"].clone()).unwrap();
    assert_eq!(result.target(), &target);
    assert_eq!(result.summary(), "Opinion on original exact bytes");
    std::fs::write(&case.source, b"exact dirty content").unwrap();
    assert!(
        fixture
            .backend
            .require_assignment_review_result(&case.claim, &root, &result)
            .await
            .is_err()
    );
    assert!(
        fixture
            .backend
            .prepare_assignment_review(&case.claim, &root, &gates)
            .await
            .is_err()
    );
    let rows = fixture
        .store
        .assignment_records("assignment_review", &case.claim.assignment_id, None, 10)
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "drift must not manufacture a fresh review worker or target"
    );
    assert_eq!(rows[0].1.body["result"]["eligibility"], "obsolete");
    fixture.close().await;
}

#[cfg(target_os = "linux")]
async fn commit_git(root: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let result = tokio::process::Command::new("/usr/bin/git")
        .env_clear()
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(root)
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}
#[cfg(target_os = "linux")]
async fn prepared_commit_case(
    fixture: &Fixture,
    name: &str,
) -> (
    Case,
    WorkerId,
    ironloom_runtime::backend::AssignmentReviewResult,
) {
    Box::pin(prepared_commit_case_with_order(
        fixture,
        name,
        vec![],
        false,
    ))
    .await
}
#[cfg(target_os = "linux")]
async fn prepared_commit_case_with_order(
    fixture: &Fixture,
    name: &str,
    integration_order: Vec<ironloom_process_graph::factory::PlanIntegration>,
    empty_destination: bool,
) -> (
    Case,
    WorkerId,
    ironloom_runtime::backend::AssignmentReviewResult,
) {
    Box::pin(prepared_commit_case_with_extra_tasks(
        fixture,
        name,
        integration_order,
        empty_destination,
        vec![],
    ))
    .await
}
#[cfg(target_os = "linux")]
async fn prepared_commit_case_with_extra_tasks(
    fixture: &Fixture,
    name: &str,
    integration_order: Vec<ironloom_process_graph::factory::PlanIntegration>,
    empty_destination: bool,
    extra_tasks: Vec<ironloom_process_graph::factory::PlanTask>,
) -> (
    Case,
    WorkerId,
    ironloom_runtime::backend::AssignmentReviewResult,
) {
    let task = decode(
        json!({"task_id":"local-commit","role_id":"product-manager","brief":"Inspect and commit only the approved local path","write_files":["inspected.txt"],"write_directories":[],"depends_on":[]}),
    );
    let mut tasks = vec![task];
    tasks.extend(extra_tasks);
    let mut case = Box::pin(fixture.case_with_order(
        name,
        &["printf inspected-check"],
        10000,
        Duration::from_secs(30),
        tasks,
        integration_order,
    ))
    .await;
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(
                case.claim.clone(),
                case.worker.clone(),
                workflow_provider(json!({"action":"delegate_task","task_id":"local-commit"}))
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let ironloom_runtime::backend::RoleStep::Delegated(worker) = fixture
        .backend
        .clone()
        .advance_role(case.claim.clone(), case.worker.clone(), BTreeMap::new())
        .await
        .unwrap()
    else {
        panic!("actual approved task worker required")
    };
    // This real task dialog stays active. There is no Complete outcome or invented Commit call.
    assert!(
        fixture
            .store
            .get("role_outcome", &id(worker.as_str()))
            .await
            .unwrap()
            .is_none()
    );
    fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision)
        .await
        .unwrap();
    let source_root = case.source.parent().unwrap();
    if empty_destination {
        std::fs::remove_file(&case.source).unwrap();
    }
    std::fs::write(source_root.join("unrelated.txt"), "other dirty source").unwrap();
    std::fs::write(source_root.join(".gitignore"), "private.bin\n").unwrap();
    std::fs::write(
        source_root.join("private.bin"),
        "ignored source stays local",
    )
    .unwrap();
    commit_git(source_root, &["config", "user.name", "Fixture Author"]).await;
    commit_git(
        source_root,
        &["config", "user.email", "fixture@example.invalid"],
    )
    .await;
    let frozen = fixture
        .backend
        .freeze_assignment_source(&case.claim, &case.worker)
        .await
        .unwrap();
    assert!(frozen.drained);
    case.content = fixture
        .backend
        .capture_assignment_validation_content(&case.claim, &case.worker, frozen.revision)
        .await
        .unwrap();
    assert!(matches!(fixture.backend.clone().start_assignment(case.claim.clone(),workflow_provider(json!({"action":"complete","summary":"Original root hands off exact validation; this is not review or publication"}))).await.unwrap().unwrap(),ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(_)));
    let root = fixture
        .store
        .get("assignment_root", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new(root.body["worker"].as_str().unwrap()).unwrap();
    let gates = fixture
        .backend
        .clone()
        .run_assignment_gates(case.claim.clone(), root.clone(), case.content.clone())
        .await
        .unwrap();
    let target = fixture
        .backend
        .prepare_assignment_review(&case.claim, &root, &gates)
        .await
        .unwrap();
    assert_ne!(target.worker(), &worker);
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(),target.worker().clone(),workflow_provider(json!({"action":"review","decision":"approve","summary":"Independent approval of the exact frozen commit target"}))).await.unwrap(),ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), target.worker().clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let dialog = fixture
        .store
        .get("role_dialog", &id(target.worker().as_str()))
        .await
        .unwrap()
        .unwrap();
    let result = dialog.body["messages"].as_array().unwrap().last().unwrap()["tool_result"].clone();
    assert_eq!(result["status"], "succeeded");
    let recorded: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    let review = serde_json::from_value(recorded["result"].clone()).unwrap();
    (case, worker, review)
}
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; fixed local Git effects and scripted gate/review only"]
async fn approved_frozen_source_commit_preserves_dirty_source_and_replays_only_observation() {
    let fixture = Fixture::open().await;
    let (case, worker, review) = Box::pin(prepared_commit_case(&fixture, "local-commit")).await;
    let root = case.source.parent().unwrap();
    let before = commit_git(root, &["rev-parse", "HEAD"]).await;
    let unchanged = fixture
        .store
        .assignment_records(
            "assignment_source_commit",
            &case.claim.assignment_id,
            None,
            10,
        )
        .await
        .unwrap();
    assert!(unchanged.is_empty());
    assert!(
        fixture
            .backend
            .clone()
            .commit_assignment_source(
                case.claim.clone(),
                worker.clone(),
                review.clone(),
                vec!["unrelated.txt".into()],
                "feat: wrong scope".into()
            )
            .await
            .is_err()
    );
    assert!(
        fixture
            .store
            .assignment_records(
                "assignment_source_commit",
                &case.claim.assignment_id,
                None,
                10
            )
            .await
            .unwrap()
            .is_empty()
    );
    let result = fixture
        .backend
        .clone()
        .commit_assignment_source(
            case.claim.clone(),
            worker.clone(),
            review.clone(),
            vec!["inspected.txt".into()],
            "feat: exact reviewed source".into(),
        )
        .await
        .unwrap();
    assert_ne!(commit_git(root, &["rev-parse", "HEAD"]).await, before);
    assert_eq!(
        commit_git(root, &["show", "HEAD:inspected.txt"]).await,
        b"exact dirty content"
    );
    assert_eq!(
        commit_git(root, &["ls-tree", "--name-only", "HEAD"]).await,
        b"inspected.txt\n"
    );
    assert_eq!(
        std::fs::read(root.join("unrelated.txt")).unwrap(),
        b"other dirty source"
    );
    assert_eq!(
        std::fs::read(root.join("private.bin")).unwrap(),
        b"ignored source stays local"
    );
    assert_eq!(
        result.commit().source_digest(),
        &case.content.content.source_digest
    );
    let head = commit_git(root, &["rev-parse", "HEAD"]).await;
    let replay = fixture
        .backend
        .clone()
        .commit_assignment_source(
            case.claim.clone(),
            worker.clone(),
            review,
            vec!["inspected.txt".into()],
            "feat: exact reviewed source".into(),
        )
        .await
        .unwrap();
    assert_eq!(result, replay);
    assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
    fixture
        .backend
        .require_assignment_source_commit(&case.claim, &worker, &result)
        .await
        .unwrap();
    let mut foreign = case.claim.clone();
    foreign.fence = Counter::new(foreign.fence.get() + 1);
    assert!(
        fixture
            .backend
            .require_assignment_source_commit(&foreign, &worker, &result)
            .await
            .is_err()
    );
    fixture.grants.set(true);
    assert!(
        fixture
            .backend
            .require_assignment_source_commit(&case.claim, &worker, &result)
            .await
            .is_err()
    );
    fixture.grants.set(false);
    fixture.close().await;
}
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; preserve actual unrelated staged ownership"]
async fn frozen_commit_denies_unrelated_staged_state_without_record_or_index_change() {
    let fixture = Fixture::open().await;
    for gitlink in [false, true] {
        let (case, worker, review) = Box::pin(prepared_commit_case(
            &fixture,
            if gitlink {
                "hidden-gitlink"
            } else {
                "staged-commit"
            },
        ))
        .await;
        let root = case.source.parent().unwrap();
        if gitlink {
            commit_git(root, &["config", "diff.ignoreSubmodules", "all"]).await;
            let parent = commit_git(root, &["rev-parse", "HEAD"]).await;
            let parent = std::str::from_utf8(&parent).unwrap().trim();
            commit_git(
                root,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{parent},unrelated-module"),
                ],
            )
            .await;
        } else {
            commit_git(root, &["add", "--", "unrelated.txt"]).await;
        }
        let digest = fixture
            .backend
            .assignment_workspace(&case.claim, &case.worker)
            .await
            .unwrap()
            .source_digest()
            .await
            .unwrap();
        let before = commit_git(root, &["ls-files", "--stage", "-z"]).await;
        let head = commit_git(root, &["rev-parse", "HEAD"]).await;
        assert!(
            fixture
                .backend
                .clone()
                .commit_assignment_source(
                    case.claim.clone(),
                    worker,
                    review,
                    vec!["inspected.txt".into()],
                    "feat: keep existing index".into()
                )
                .await
                .is_err()
        );
        assert_eq!(
            commit_git(root, &["ls-files", "--stage", "-z"]).await,
            before
        );
        assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
        assert!(
            fixture
                .store
                .assignment_records(
                    "assignment_source_commit",
                    &case.claim.assignment_id,
                    None,
                    10
                )
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fixture
                .backend
                .assignment_workspace(&case.claim, &case.worker)
                .await
                .unwrap()
                .source_digest()
                .await
                .unwrap(),
            digest
        );
    }
    fixture.close().await;
}
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; owned fixed commit continues after caller loss"]
async fn owned_commit_caller_loss_records_completion_but_revocation_retains_staged_ownership() {
    let fixture = Fixture::open().await;
    let mut owned_confirmations = vec![];
    for revoke in [false, true] {
        let (case, worker, review) = Box::pin(prepared_commit_case(
            &fixture,
            if revoke {
                "revoked-commit"
            } else {
                "detached-commit"
            },
        ))
        .await;
        let root = case.source.parent().unwrap();
        let head = commit_git(root, &["rev-parse", "HEAD"]).await;
        let gate = Arc::new(CommitGate {
            store: fixture.store.clone(),
            assignment: case.claim.assignment_id.clone(),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *fixture.grants.1.lock().unwrap() = Some(gate.clone());
        let before = fixture.store.observe_claim(&case.claim).await.unwrap();
        let short = fixture
            .store
            .renew_claim(&case.claim, SHORT_OWNER_TTL)
            .await
            .unwrap();
        let task = tokio::spawn({
            let backend = fixture.backend.clone();
            let claim = case.claim.clone();
            let worker = worker.clone();
            let review = review.clone();
            async move {
                backend
                    .commit_assignment_source(
                        claim,
                        worker,
                        review,
                        vec!["inspected.txt".into()],
                        "feat: owned exact commit".into(),
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("commit did not reach its actually staged authority boundary");
        // The standalone native task must confirm its own participation before staging.
        // This read does not need the dispatch row held by the real staged authority barrier.
        let changes = fixture.store.changes(&before.cursor, 100).await.unwrap();
        owned_confirmations.push(changes.iter().any(|event|matches!(&event.change,ironloom_storage::postgres::changes::Change::LeaseChanged {claim,transition:ironloom_storage::postgres::changes::LeaseTransition::Renewed} if claim.fence==short.fence && claim.instance==short.instance && claim.expires_at_ms.get()>short.expires_at_ms.get()+60_000)));
        task.abort();
        assert!(matches!(task.await,Err(error) if error.is_cancelled()));
        fixture.grants.set(revoke);
        gate.release.notify_one();
        let record = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let rows = fixture
                    .store
                    .assignment_records(
                        "assignment_source_commit",
                        &case.claim.assignment_id,
                        None,
                        10,
                    )
                    .await
                    .unwrap();
                assert_eq!(rows.len(), 1);
                let (id, row) = rows.into_iter().next().unwrap();
                let state = fixture.store.mutation(&id).await.unwrap().unwrap().state;
                if state != ironloom_storage::postgres::mutations::MutationState::Pending {
                    break (id, row, state);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("owned commit did not persist original physical observation");
        fixture.grants.set(false);
        if revoke {
            assert_eq!(
                record.2,
                ironloom_storage::postgres::mutations::MutationState::Uncertain
            );
            assert!(record.1.body["result"].is_null());
            assert!(!record.1.body["staged"].is_null());
            assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
            assert!(
                fixture
                    .backend
                    .reconcile_assignment_source_commit(
                        &case.claim,
                        &worker,
                        &review,
                        &["inspected.txt".into()],
                        "feat: owned exact commit"
                    )
                    .await
                    .is_err(),
                "staged-only state is not an observed completed commit"
            );
            assert_eq!(
                fixture
                    .store
                    .mutation(&record.0)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ironloom_storage::postgres::mutations::MutationState::Uncertain
            );
            let index = commit_git(root, &["ls-files", "--stage", "-z"]).await;
            assert!(
                fixture
                    .backend
                    .clone()
                    .commit_assignment_source(
                        case.claim.clone(),
                        worker,
                        review,
                        vec!["inspected.txt".into()],
                        "feat: owned exact commit".into()
                    )
                    .await
                    .is_err()
            );
            assert_eq!(
                commit_git(root, &["ls-files", "--stage", "-z"]).await,
                index
            );
            assert!(
                fixture
                    .backend
                    .resume_assignment_source(
                        &case.claim,
                        &case.worker,
                        case.content.freeze_revision
                    )
                    .await
                    .is_err()
            );
        } else {
            assert_eq!(
                record.2,
                ironloom_storage::postgres::mutations::MutationState::Applied
            );
            let result = serde_json::from_value(record.1.body["result"].clone()).unwrap();
            fixture
                .backend
                .require_assignment_source_commit(&case.claim, &worker, &result)
                .await
                .unwrap();
            assert_ne!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
        }
    }
    fixture.close().await;
    assert!(
        owned_confirmations.into_iter().all(|confirmed| confirmed),
        "each fresh standalone native continuation must confirm and retain its original owner, even after caller loss"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; exact native observation after failed persistence"]
async fn source_commit_recovery_observes_original_result_after_expiry_without_reexecution() {
    use ironloom_storage::postgres::changes::{Change, ChangeDelivery, ChangeScope};
    let fixture = Fixture::open().await;
    let (case, worker, review) = Box::pin(prepared_commit_case(&fixture, "recovered-commit")).await;
    let root = case.source.parent().unwrap();
    let initial = commit_git(root, &["rev-parse", "HEAD"]).await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(
            (*fixture.admin.connect_options())
                .clone()
                .database(&fixture.name),
        )
        .await
        .unwrap();
    // Fail only the database persistence AFTER the original native commit/ref effect. The staged
    // record and immutable journal already exist; no positive native outcome is fabricated.
    sqlx::raw_sql("CREATE FUNCTION ironloom.reject_commit_result() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='assignment_source_commit' AND NEW.body->'result' <> 'null'::jsonb THEN RAISE EXCEPTION 'fixture interrupted commit persistence'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_commit_result BEFORE UPDATE ON ironloom.records FOR EACH ROW EXECUTE FUNCTION ironloom.reject_commit_result();")
        .execute(&pool).await.unwrap();
    assert!(
        fixture
            .backend
            .clone()
            .commit_assignment_source(
                case.claim.clone(),
                worker.clone(),
                review.clone(),
                vec!["inspected.txt".into()],
                "feat: observed original commit".into()
            )
            .await
            .is_err()
    );
    let head = commit_git(root, &["rev-parse", "HEAD"]).await;
    assert_ne!(
        head, initial,
        "the original native commit actually completed before persistence failed"
    );
    let mut records = fixture
        .store
        .assignment_records(
            "assignment_source_commit",
            &case.claim.assignment_id,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    let (key, record) = records.pop().unwrap();
    assert!(record.body["result"].is_null());
    assert!(!record.body["staged"].is_null());
    assert_eq!(
        fixture.store.mutation(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::mutations::MutationState::Uncertain
    );
    sqlx::raw_sql("DROP TRIGGER reject_commit_result ON ironloom.records; DROP FUNCTION ironloom.reject_commit_result();")
        .execute(&pool).await.unwrap();
    let expired = fixture
        .store
        .renew_claim(&case.claim, Duration::from_millis(20))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let now: String = sqlx::query_scalar(
                "SELECT floor(extract(epoch from clock_timestamp())*1000)::text",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if now.parse::<u64>().unwrap() > expired.expires_at_ms.get() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture.grants.set(true);
    let mut forged = case.claim.clone();
    forged.fence = Counter::new(forged.fence.get() + 1);
    assert!(
        fixture
            .backend
            .reconcile_assignment_source_commit(
                &forged,
                &worker,
                &review,
                &["inspected.txt".into()],
                "feat: observed original commit"
            )
            .await
            .is_err()
    );
    let scope = ChangeScope::Assignment(case.claim.assignment_id.clone());
    let mut completions = fixture
        .store
        .subscribe_current_changes(scope.clone())
        .await
        .unwrap();
    let mut node_completions = fixture
        .store
        .subscribe_current_changes(ChangeScope::Node(case.claim.node_id.clone()))
        .await
        .unwrap();
    fixture
        .backend
        .reconcile_assignment_source_commit(
            &case.claim,
            &worker,
            &review,
            &["inspected.txt".into()],
            "feat: observed original commit",
        )
        .await
        .unwrap();
    for subscription in [&mut completions, &mut node_completions] {
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(2), subscription.next()).await.unwrap().unwrap(), ChangeDelivery::Change(event) if matches!(event.change, Change::StateChanged {}))
        );
    }
    let recovered = fixture
        .store
        .get("assignment_source_commit", &key)
        .await
        .unwrap()
        .unwrap();
    let result = serde_json::from_value(recovered.body["result"].clone()).unwrap();
    assert_eq!(
        fixture.store.mutation(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::mutations::MutationState::Applied
    );
    assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
    assert!(
        fixture
            .backend
            .require_assignment_source_commit(&case.claim, &worker, &result)
            .await
            .is_err(),
        "physical recovery must not restore current delivery authority"
    );
    let (_, before_replay) = fixture
        .store
        .get_with_change_cursor("assignment_source_commit", &key, &scope)
        .await
        .unwrap();
    fixture
        .backend
        .reconcile_assignment_source_commit(
            &case.claim,
            &worker,
            &review,
            &["inspected.txt".into()],
            "feat: observed original commit",
        )
        .await
        .unwrap();
    let (replayed, after_replay) = fixture
        .store
        .get_with_change_cursor("assignment_source_commit", &key, &scope)
        .await
        .unwrap();
    assert_eq!(
        before_replay, after_replay,
        "identical original native observation emits no completion hint"
    );
    assert_eq!(
        replayed.unwrap().revision,
        recovered.revision,
        "identical recovery must not manufacture another result revision"
    );
    assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
    let deadline:String=sqlx::query_scalar("SELECT floor(extract(epoch from lease_expires_at)*1000)::text FROM ironloom.dispatch WHERE assignment_id=$1").bind(case.claim.assignment_id.as_str()).fetch_one(&pool).await.unwrap();
    assert_eq!(
        deadline,
        expired.expires_at_ms.get().to_string(),
        "observation after expiry must not acquire or renew the old owner"
    );
    drop(completions);
    drop(node_completions);
    pool.close().await;
    fixture.close().await;
}

#[cfg(target_os = "linux")]
async fn complete_commit_task(fixture: &Fixture, case: &Case, worker: &WorkerId) {
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(),
        workflow_provider(json!({"action":"complete", "summary":"Implementation is ready for its explicit reviewed commit decision"}))).await.unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Completed(_)
    ));
}
#[cfg(target_os = "linux")]
async fn last_task_result(fixture: &Fixture, worker: &WorkerId) -> Value {
    let dialog = fixture
        .store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    dialog.body["messages"].as_array().unwrap().last().unwrap()["tool_result"].clone()
}
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; real scoped file mutation and actual owner cutoff"]
async fn detached_file_owner_survives_caller_loss_and_denies_opening_after_cutoff() {
    use ironloom_storage::postgres::changes::{
        Change, ChangeDelivery, ChangeScope, LeaseTransition,
    };
    const WAIT: Duration = Duration::from_secs(5);
    const CUTOFF_MARGIN_MS: u64 = 30_000;
    const TIMER_BUDGET_MS: u64 = 50;
    for lost in [false, true] {
        let fixture = Box::pin(Fixture::open()).await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(
                (*fixture.admin.connect_options())
                    .clone()
                    .database(&fixture.name),
            )
            .await
            .unwrap();
        let (case, worker, _) = Box::pin(prepared_commit_case(
            &fixture,
            if lost {
                "file-cutoff"
            } else {
                "file-caller-loss"
            },
        ))
        .await;
        fixture
            .backend
            .resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision)
            .await
            .unwrap();
        let before = std::fs::read(&case.source).unwrap();
        let files = BTreeMap::from([(
            id("fixture"),
            Arc::new(WorkflowResponse {
                name: "files",
                arguments: json!({"action":"write","path":"inspected.txt","contents":"Only the original owned file task may write this"}),
            }) as Arc<dyn ironloom_models::providers::Provider>,
        )]);
        assert!(matches!(
            fixture
                .backend
                .clone()
                .advance_role(case.claim.clone(), worker.clone(), files)
                .await
                .unwrap(),
            ironloom_runtime::backend::RoleStep::Response(_)
        ));
        let dialog = fixture
            .store
            .get("role_dialog", &id(worker.as_str()))
            .await
            .unwrap()
            .unwrap();
        let call = dialog.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
            .last()
            .unwrap()["tool_call_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let key = id(&format!("file-{}-{call}", worker.as_str()));
        let held = Arc::new(PendingFileMutation {
            store: fixture.store.clone(),
            key: key.clone(),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *fixture.grants.7.lock().unwrap() = Some(held.clone());
        let run = fixture
            .store
            .get("assignment", &id(case.claim.assignment_id.as_str()))
            .await
            .unwrap()
            .unwrap();
        let conversation =
            ConversationId::new(run.body["conversation_id"].as_str().unwrap()).unwrap();
        let mut completed = fixture
            .store
            .subscribe_conversation(&conversation)
            .await
            .unwrap();
        let mut ownership = fixture
            .store
            .subscribe_current_changes(ChangeScope::Assignment(case.claim.assignment_id.clone()))
            .await
            .unwrap();
        let backend = fixture.backend.clone();
        let claim = case.claim.clone();
        let actual_worker = worker.clone();
        let delivery = tokio::spawn(async move {
            backend
                .advance_role(claim, actual_worker, BTreeMap::new())
                .await
        });
        tokio::time::timeout(WAIT, held.entered.notified())
            .await
            .expect("actual prepared file mutation did not reach its held permission read");
        let confirmed = tokio::time::timeout(WAIT, async {
            loop {
                if let ChangeDelivery::Change(event) = ownership.next().await.unwrap()
                    && let Change::LeaseChanged {
                        claim,
                        transition: LeaseTransition::Renewed,
                    } = event.change
                {
                    break claim;
                }
            }
        })
        .await
        .expect("the standalone original file task did not acquire shared renewal participation");
        assert_eq!(confirmed.instance, case.claim.instance);
        assert_eq!(confirmed.fence, case.claim.fence);
        if lost {
            let now: i64 = sqlx::query_scalar(
                "SELECT ceil(extract(epoch from clock_timestamp())*1000)::bigint",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(
                confirmed
                    .expires_at_ms
                    .get()
                    .saturating_sub(now as u64)
                    .saturating_sub(CUTOFF_MARGIN_MS)
                    + TIMER_BUDGET_MS,
            ))
            .await;
            assert!(
                fixture.store.observe_claim(&case.claim).await.is_ok(),
                "held original dispatch row is still DB-live; manager cutoff alone must deny opening"
            );
        } else {
            // This is delivery loss, not aborting the detached actual file owner.
            delivery.abort();
        }
        held.release.notify_one();
        if lost {
            assert!(matches!(
                delivery.await.unwrap(),
                Err(error) if matches!(error.source_error(),ServiceError::Conflict)
            ));
        } else {
            assert!(matches!(delivery.await, Err(error) if error.is_cancelled()));
        }
        if !lost {
            tokio::time::timeout(WAIT, async {
                loop {
                    let dialog = fixture
                        .store
                        .get("role_dialog", &id(worker.as_str()))
                        .await
                        .unwrap()
                        .unwrap();
                    if dialog.body["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|message| message["tool_result"]["tool_call_id"] == call)
                    {
                        break;
                    }
                    completed.next().await.unwrap();
                }
            })
            .await
            .expect("the original detached file task did not persist its correlated result");
        }
        let observation = fixture
            .store
            .get("file_outcome", &key)
            .await
            .unwrap()
            .unwrap();
        let mutation = fixture.store.mutation(&key).await.unwrap().unwrap();
        tokio::time::timeout(WAIT, async {
            loop {
                if let ChangeDelivery::Change(event) = ownership.next().await.unwrap()
                    && matches!(event.change, Change::StateChanged {})
                {
                    break;
                }
            }
        })
        .await
        .expect("actual file outcome/path release must publish its committed completion");
        if lost {
            assert_eq!(std::fs::read(&case.source).unwrap(), before);
            assert_eq!(observation.body["status"], "failed");
            assert_eq!(
                mutation.state,
                ironloom_storage::postgres::mutations::MutationState::NotApplied
            );
        } else {
            assert_eq!(
                std::fs::read_to_string(&case.source).unwrap(),
                "Only the original owned file task may write this"
            );
            assert_eq!(observation.body["status"], "succeeded");
            assert_eq!(
                mutation.state,
                ironloom_storage::postgres::mutations::MutationState::Applied
            );
        }
        let remaining: i64 =
            sqlx::query_scalar("SELECT count(*) FROM ironloom.file_owners WHERE assignment_id=$1")
                .bind(case.claim.assignment_id.as_str())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            remaining, 0,
            "known no-start and confirmed mutation must both release their exact paths"
        );
        drop(completed);
        drop(ownership);
        drop(held);
        pool.close().await;
        fixture.close().await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; genuine scripted same-worker commit decision only"]
async fn completed_task_round_uses_genuine_source_read_commit_and_preserves_original_history() {
    let fixture = Fixture::open().await;
    let (case, worker, review) =
        Box::pin(prepared_commit_case(&fixture, "actual-commit-round")).await;
    complete_commit_task(&fixture, &case, &worker).await;
    let prior = fixture
        .store
        .get("role_outcome", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    let round = fixture
        .backend
        .prepare_assignment_commit_round(&case.claim, &worker, &review)
        .await
        .unwrap();
    assert_eq!(round.number().get(), 1);
    assert_eq!(round.worker(), &worker);
    assert_eq!(round.review(), &review);
    assert_eq!(
        fixture
            .backend
            .prepare_assignment_commit_round(&case.claim, &worker, &review)
            .await
            .unwrap(),
        round
    );
    assert_eq!(
        fixture
            .store
            .get("role_outcome", &id(worker.as_str()))
            .await
            .unwrap()
            .unwrap()
            .body,
        prior.body
    );
    let read = BTreeMap::from([(
        id("fixture"),
        Arc::new(WorkflowResponse {
            name: "files",
            arguments: json!({"action":"read","path":"inspected.txt"}),
        }) as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), read)
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let read = last_task_result(&fixture, &worker).await;
    assert_eq!(read["status"], "succeeded");
    assert!(
        read["content"]
            .as_str()
            .unwrap()
            .contains("exact dirty content")
    );
    let head = commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(),worker.clone(),workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: genuinely reviewed commit"}))).await.unwrap(),ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let result = last_task_result(&fixture, &worker).await;
    assert_eq!(result["status"], "succeeded");
    let result = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    fixture
        .backend
        .require_assignment_source_commit(&case.claim, &worker, &result)
        .await
        .unwrap();
    let committed = commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
    assert_ne!(committed, head);
    assert_eq!(
        fixture
            .store
            .assignment_records(
                "assignment_source_commit",
                &case.claim.assignment_id,
                None,
                10
            )
            .await
            .unwrap()
            .len(),
        1
    );
    let dialog = fixture
        .store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert!(
        dialog.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["tool_result"]["tool_call_id"].as_str()
                == Some(round.prior_complete().as_str())),
        "original Complete call/result must remain in actual history"
    );
    assert_eq!(
        fixture
            .store
            .get("role_outcome", &id(worker.as_str()))
            .await
            .unwrap()
            .unwrap()
            .body,
        prior.body
    );
    // An actual configured worker question still follows the existing durable human path.
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(),worker.clone(),workflow_provider(json!({"action":"ask","text":"Should this local commit be published?","choices":["later","no"],"allow_multiple":false,"allow_text":false}))).await.unwrap(),ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Waiting
    ));
    assert_eq!(
        commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await,
        committed
    );
    assert_eq!(
        fixture
            .store
            .assignment_records("question", &case.claim.assignment_id, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; exact setup attribution and immutable native journals"]
async fn setup_identity_turnover_invalidates_approval_without_rewriting_original_commit() {
    let fixture = Fixture::open().await;
    let (case, worker, review) = Box::pin(prepared_commit_case(&fixture, "git-identity")).await;
    complete_commit_task(&fixture, &case, &worker).await;
    let round = fixture
        .backend
        .prepare_assignment_commit_round(&case.claim, &worker, &review)
        .await
        .unwrap();
    fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(), workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: selected setup identity"}))).await.unwrap();
    fixture
        .backend
        .clone()
        .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
        .await
        .unwrap();
    let tool = last_task_result(&fixture, &worker).await;
    assert_eq!(tool["status"], "succeeded");
    let result = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
    let original = fixture
        .store
        .assignment_records(
            "assignment_source_commit",
            &case.claim.assignment_id,
            None,
            10,
        )
        .await
        .unwrap();
    assert_eq!(original.len(), 1);
    let head = commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
    assert_eq!(
        commit_git(
            case.source.parent().unwrap(),
            &["show", "-s", "--format=%an <%ae>%n%cn <%ce>", "HEAD"]
        )
        .await,
        b"Fixture Author <fixture@example.invalid>\nFixture Author <fixture@example.invalid>\n"
    );
    let initial = fixture
        .backend
        .configuration(fixture.session.clone(), None)
        .await
        .unwrap();
    assert_eq!(
        round.review().target().plan().git_identity_revision,
        initial.git_identity_revision
    );
    let selected = initial.setup.as_ref().unwrap().git_identity.clone();
    let mut setup = serde_json::to_value(initial.setup.as_ref().unwrap()).unwrap();
    setup["publish_branch"] = json!(true);
    let unchanged = fixture.backend.configure(fixture.session.clone(), decode(json!({"command_id":"identity-unrelated","project_id":null,"expected_revision":initial.revision,"changes":{"setup":setup}}))).await.unwrap();
    assert_eq!(
        unchanged.git_identity_revision,
        initial.git_identity_revision
    );
    fixture
        .backend
        .require_assignment_source_commit(&case.claim, &worker, &result)
        .await
        .unwrap();
    let mut revision = unchanged.revision;
    for (command, identity) in [
        (
            "identity-change",
            json!({"name":"Other Selected","email":"other@example.invalid"}),
        ),
        ("identity-restore", json!(selected)),
    ] {
        setup["git_identity"] = identity;
        let current = fixture.backend.configure(fixture.session.clone(), decode(json!({"command_id":command,"project_id":null,"expected_revision":revision,"changes":{"setup":setup}}))).await.unwrap();
        revision = current.revision;
        assert_ne!(current.git_identity_revision, initial.git_identity_revision);
        assert!(matches!(
            fixture
                .backend
                .require_assignment_source_commit(&case.claim, &worker, &result)
                .await,
            Err(ServiceError::ApprovalRequired)
        ));
    }
    assert_eq!(
        fixture
            .store
            .assignment_records(
                "assignment_source_commit",
                &case.claim.assignment_id,
                None,
                10
            )
            .await
            .unwrap()[0]
            .1
            .body,
        original[0].1.body
    );
    assert_eq!(
        commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await,
        head
    );
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; original reviewed response never retargets new content"]
async fn commit_round_old_response_cannot_retarget_new_review_under_same_plan() {
    let fixture = Fixture::open().await;
    let (mut case, worker, review_a) =
        Box::pin(prepared_commit_case(&fixture, "commit-target-race")).await;
    complete_commit_task(&fixture, &case, &worker).await;
    let round_a = fixture
        .backend
        .prepare_assignment_commit_round(&case.claim, &worker, &review_a)
        .await
        .unwrap();
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(),worker.clone(),workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: decision on original A"}))).await.unwrap(),ironloom_runtime::backend::RoleStep::Response(_)));
    let original_dialog = fixture
        .store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision)
        .await
        .unwrap();
    std::fs::write(
        &case.source,
        "new B content requires its own actual decision",
    )
    .unwrap();
    let frozen = fixture
        .backend
        .freeze_assignment_source(&case.claim, &case.worker)
        .await
        .unwrap();
    case.content = fixture
        .backend
        .capture_assignment_validation_content(&case.claim, &case.worker, frozen.revision)
        .await
        .unwrap();
    let root = fixture
        .store
        .get("assignment_root", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new(root.body["worker"].as_str().unwrap()).unwrap();
    let gates = fixture
        .backend
        .clone()
        .run_assignment_gates(case.claim.clone(), root.clone(), case.content.clone())
        .await
        .unwrap();
    let target_b = fixture
        .backend
        .prepare_assignment_review(&case.claim, &root, &gates)
        .await
        .unwrap();
    assert_ne!(target_b.worker(), review_a.target().worker());
    assert_eq!(
        target_b.plan(),
        review_a.target().plan(),
        "this is a same-plan reviewed-content interleave"
    );
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(),target_b.worker().clone(),workflow_provider(json!({"action":"review","decision":"approve","summary":"Inspect exact new source B"}))).await.unwrap(),ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(
                case.claim.clone(),
                target_b.worker().clone(),
                BTreeMap::new()
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let observed = last_task_result(&fixture, target_b.worker()).await;
    let observed: Value = serde_json::from_str(observed["content"].as_str().unwrap()).unwrap();
    let review_b = serde_json::from_value(observed["result"].clone()).unwrap();
    assert!(
        fixture
            .backend
            .prepare_assignment_commit_round(&case.claim, &worker, &review_b)
            .await
            .is_err(),
        "pending original A call cannot be skipped"
    );
    let head = commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let denied = last_task_result(&fixture, &worker).await;
    assert_eq!(denied["status"], "failed");
    assert!(denied["content"].as_str().unwrap().contains("obsolete"));
    assert_eq!(
        commit_git(case.source.parent().unwrap(), &["rev-parse", "HEAD"]).await,
        head
    );
    assert!(
        fixture
            .store
            .assignment_records(
                "assignment_source_commit",
                &case.claim.assignment_id,
                None,
                10
            )
            .await
            .unwrap()
            .is_empty()
    );
    let dialog = fixture
        .store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        dialog.body["call_contexts"], original_dialog.body["call_contexts"],
        "original response context must not be retargeted"
    );
    let round_b = fixture
        .backend
        .prepare_assignment_commit_round(&case.claim, &worker, &review_b)
        .await
        .unwrap();
    assert_eq!(round_b.number().get(), round_a.number().get() + 1);
    assert_eq!(round_b.worker(), &worker);
    assert_eq!(round_b.review(), &review_b);
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(),worker.clone(),workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: explicit fresh B decision"}))).await.unwrap(),ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    assert_eq!(
        last_task_result(&fixture, &worker).await["status"],
        "succeeded"
    );
    assert_eq!(
        commit_git(
            case.source.parent().unwrap(),
            &["show", "HEAD:inspected.txt"]
        )
        .await,
        b"new B content requires its own actual decision"
    );
    fixture.close().await;
}

#[cfg(target_os = "linux")]
async fn recapture_combined_review(
    fixture: &Fixture,
    case: &mut Case,
) -> ironloom_runtime::backend::AssignmentReviewResult {
    let saved = fixture
        .store
        .get("assignment_root", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new(saved.body["worker"].as_str().unwrap()).unwrap();
    let root = &root;
    let frozen = fixture
        .backend
        .freeze_assignment_source(&case.claim, root)
        .await
        .unwrap();
    assert!(frozen.drained);
    case.content = fixture
        .backend
        .capture_assignment_validation_content(&case.claim, root, frozen.revision)
        .await
        .unwrap();
    let gates = fixture
        .backend
        .clone()
        .run_assignment_gates(case.claim.clone(), root.clone(), case.content.clone())
        .await
        .unwrap();
    let reviewer = fixture
        .backend
        .prepare_assignment_review(&case.claim, root, &gates)
        .await
        .unwrap();
    assert!(matches!(fixture.backend.clone().advance_role(case.claim.clone(), reviewer.worker().clone(), workflow_provider(json!({"action":"review","decision":"approve","summary":"Independent decision on this exact newly combined target"}))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
    assert!(matches!(
        fixture
            .backend
            .clone()
            .advance_role(
                case.claim.clone(),
                reviewer.worker().clone(),
                BTreeMap::new()
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let result = last_task_result(fixture, reviewer.worker()).await;
    assert_eq!(result["status"], "succeeded");
    let recorded: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    serde_json::from_value(recorded["result"].clone()).unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual local Git and scripted gates/review, no engine"]
async fn ordered_integration_selects_recorded_source_head_and_requires_fresh_combined_validation() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        let (mut source, source_worker, review_a) = Box::pin(prepared_commit_case(&fixture, "ordered-source")).await;
        let first = fixture.backend.clone().commit_assignment_source(source.claim.clone(), source_worker.clone(), review_a.clone(), vec!["inspected.txt".into()], "feat: first exact source change".into()).await.unwrap();
        fixture.backend.resume_assignment_source(&source.claim, &source.worker, source.content.freeze_revision).await.unwrap();
        std::fs::write(&source.source, "second reviewed source commit").unwrap();
        let review_b = Box::pin(recapture_combined_review(&fixture, &mut source)).await;
        let second = fixture.backend.clone().commit_assignment_source(source.claim.clone(), source_worker.clone(), review_b.clone(), vec!["inspected.txt".into()], "feat: second exact source change".into()).await.unwrap();
        assert_ne!(first.commit().commit(), second.commit().commit());
        assert_eq!(fixture.store.assignment_records("assignment_source_commit", &source.claim.assignment_id, None, 10).await.unwrap().len(), 2);
        let binding = fixture.store.get("assignment_workspace", &id(source.claim.assignment_id.as_str())).await.unwrap().unwrap();
        let binding: ironloom_worktrees::factory::AssignmentWorkspace = serde_json::from_value(binding.body).unwrap();
        let source_plan = review_b.target().plan();
        let order = decode(json!({"source_assignment":source.claim.assignment_id,"source_start_revision":binding.base_revision,
            "source_plan_id":source_plan.plan_id,"source_plan_revision":source_plan.revision,"source_plan_hash":source_plan.content_hash,"task_id":"local-commit"}));
        let (mut destination, implementor, original_review) = Box::pin(prepared_commit_case_with_order(&fixture, "ordered-destination", vec![order], true)).await;
        let original_head = String::from_utf8(commit_git(destination.source.parent().unwrap(), &["rev-parse","HEAD"]).await).unwrap().trim().to_owned();
        let before = destination.content.content.source_digest.clone();
        let target = fixture.backend.prepare_assignment_integration_target(&destination.claim, &implementor, &original_review).await.unwrap();
        assert_eq!(target.position().get(), 1);
        assert_eq!(target.source_assignment(), &source.claim.assignment_id);
        assert_eq!(target.worker(), &implementor);
        assert_eq!(target.review(), &original_review);
        assert!(!destination.source.exists());
        assert_eq!(fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().len(), 0);
        // Later dirty source is not a replacement for the exact immutable committed source object.
        fixture.backend.resume_assignment_source(&source.claim, &source.worker, source.content.freeze_revision).await.unwrap();
        std::fs::write(&source.source, "later source work is not selected or copied").unwrap();
        fixture.store.uncertain_claim(&source.claim).await.unwrap();
        assert!(fixture.store.uncertain_claims(&fixture.node, None).await.unwrap().iter().any(|claim| claim.assignment_id == source.claim.assignment_id));
        fixture.backend.require_assignment_integration_target(&destination.claim, &implementor, &target).await.unwrap();
        let materialized = fixture.backend.clone().materialize_assignment_integration(destination.claim.clone(), implementor.clone(), target.clone(), "Merge the exact approved recorded source".into()).await.unwrap();
        assert!(materialized.conflicts().is_empty());
        assert_eq!(std::fs::read(&destination.source).unwrap(), b"second reviewed source commit");
        assert_eq!(String::from_utf8(commit_git(destination.source.parent().unwrap(), &["rev-parse","HEAD"]).await).unwrap().trim(), original_head);
        assert_eq!(std::fs::read(destination.source.parent().unwrap().join("unrelated.txt")).unwrap(), b"other dirty source");
        assert!(fixture.backend.clone().finalize_assignment_integration(destination.claim.clone(), implementor.clone(), materialized.clone(), original_review.clone(), vec!["inspected.txt".into()], "Do not reuse pre-merge review".into()).await.is_err());
        assert!(fixture.backend.prepare_assignment_integration_target(&destination.claim, &implementor, &original_review).await.is_err());
        let combined = Box::pin(recapture_combined_review(&fixture, &mut destination)).await;
        assert_ne!(combined.target().content().content.source_digest, before);
        let digest = destination.content.content.source_digest.clone();
        let result = fixture.backend.clone().finalize_assignment_integration(destination.claim.clone(), implementor.clone(), materialized.clone(), combined.clone(), vec!["inspected.txt".into()], "Merge independently reviewed combined content".into()).await.unwrap();
        assert_eq!(result.commit().source(), second.commit().commit());
        assert_eq!(result.commit().destination().as_str(), original_head);
        assert_eq!(result.commit().source_digest(), &digest);
        assert_eq!(String::from_utf8(commit_git(destination.source.parent().unwrap(), &["show","-s","--format=%P","HEAD"]).await).unwrap().trim(), format!("{} {}", original_head, second.commit().commit().as_str()));
        assert_eq!(commit_git(destination.source.parent().unwrap(), &["show","HEAD:inspected.txt"]).await, b"second reviewed source commit");
        assert_eq!(std::fs::read(destination.source.parent().unwrap().join("private.bin")).unwrap(), b"ignored source stays local");
        fixture.backend.require_assignment_integration_result(&destination.claim, &implementor, &result).await.unwrap();
        assert_eq!(fixture.backend.clone().finalize_assignment_integration(destination.claim.clone(), implementor.clone(), materialized, combined, vec!["inspected.txt".into()], "Merge independently reviewed combined content".into()).await.unwrap(), result);
        assert_eq!(fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().len(), 1);
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual unrecorded Git HEAD drift, no engine"]
async fn ordered_integration_rejects_source_head_drift_without_retarget_or_destination_effect() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        let (source, worker, review) = Box::pin(prepared_commit_case(&fixture, "drifting-source")).await;
        let committed = fixture.backend.clone().commit_assignment_source(source.claim.clone(), worker, review.clone(), vec!["inspected.txt".into()], "feat: exact recorded source".into()).await.unwrap();
        let binding = fixture.store.get("assignment_workspace", &id(source.claim.assignment_id.as_str())).await.unwrap().unwrap();
        let binding: ironloom_worktrees::factory::AssignmentWorkspace = serde_json::from_value(binding.body).unwrap();
        let plan = review.target().plan();
        let order = decode(json!({"source_assignment":source.claim.assignment_id,"source_start_revision":binding.base_revision,
            "source_plan_id":plan.plan_id,"source_plan_revision":plan.revision,"source_plan_hash":plan.content_hash,"task_id":"local-commit"}));
        let (destination, implementor, review) = Box::pin(prepared_commit_case_with_order(&fixture, "drift-destination", vec![order], true)).await;
        let target = fixture.backend.prepare_assignment_integration_target(&destination.claim, &implementor, &review).await.unwrap();
        Box::pin(complete_commit_task(&fixture, &destination, &implementor)).await;
        fixture.backend.prepare_assignment_integration_round(&destination.claim, &implementor, &target).await.unwrap();
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), implementor.clone(), workflow_provider(json!({"action":"integrate_source","message":"This actual response belongs only to the original source head"})))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        let before = commit_git(destination.source.parent().unwrap(), &["rev-parse","HEAD"]).await;
        let index = commit_git(destination.source.parent().unwrap(), &["ls-files","--stage","-z"]).await;
        // An external unrecorded source ref edit changes HEAD without changing inspected bytes.
        commit_git(source.source.parent().unwrap(), &["-c","commit.gpgsign=false","commit","--no-gpg-sign","--allow-empty","-m","test: external unrecorded source head"]).await;
        assert_ne!(String::from_utf8(commit_git(source.source.parent().unwrap(), &["rev-parse","HEAD"]).await).unwrap().trim(), committed.commit().commit().as_str());
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), implementor.clone(), BTreeMap::new())).await.unwrap(), ironloom_runtime::backend::RoleStep::Progress));
        assert_eq!(last_task_result(&fixture, &implementor).await["status"], "failed", "an actual old response must resolve against its original target without creating a new integration intent");
        assert!(fixture.backend.require_assignment_integration_target(&destination.claim, &implementor, &target).await.is_err());
        assert!(fixture.backend.prepare_assignment_integration_target(&destination.claim, &implementor, &review).await.is_err());
        assert!(fixture.backend.clone().materialize_assignment_integration(destination.claim.clone(), implementor, target, "Never retarget original source".into()).await.is_err());
        assert_eq!(commit_git(destination.source.parent().unwrap(), &["rev-parse","HEAD"]).await, before);
        assert_eq!(commit_git(destination.source.parent().unwrap(), &["ls-files","--stage","-z"]).await, index);
        assert!(!destination.source.exists());
        assert!(fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().is_empty());
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual saved intent interrupted before Git admission"]
async fn ordered_integration_saved_intent_rejects_drift_before_materialize_and_finalize_admission()
{
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        for finalize in [false, true] {
            let (source, source_worker, source_review) = Box::pin(prepared_commit_case(&fixture, if finalize { "saved-final-source" } else { "saved-merge-source" })).await;
            fixture.backend.clone().commit_assignment_source(source.claim.clone(), source_worker, source_review.clone(), vec!["inspected.txt".into()], "feat: original source for saved intent".into()).await.unwrap();
            let order = order_for_source(&fixture, &source, &source_review).await;
            let (mut destination, worker, review) = Box::pin(prepared_commit_case_with_order(&fixture, if finalize { "saved-final-destination" } else { "saved-merge-destination" }, vec![order], true)).await;
            Box::pin(complete_commit_task(&fixture, &destination, &worker)).await;
            let target = fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &review).await.unwrap();
            fixture.backend.prepare_assignment_integration_round(&destination.claim, &worker, &target).await.unwrap();
            if finalize {
                let materialized: ironloom_runtime::backend::AssignmentIntegrationMaterialization = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"integrate_source","message":"Materialize before the final saved intent"}))).await;
                let combined = Box::pin(recapture_combined_review(&fixture, &mut destination)).await;
                fixture.backend.prepare_assignment_integration_finalization_round(&destination.claim, &worker, &materialized, &combined).await.unwrap();
            }
            let kind = if finalize { "finalize_integration" } else { "integrate_source" };
            let arguments = if finalize { json!({"action":kind,"paths":["inspected.txt"],"message":"Finalize only the original reviewed merge"}) } else { json!({"action":kind,"message":"Merge only the original source"}) };
            assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), worker.clone(), workflow_provider(arguments))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
            let original_records: Vec<_> = fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().into_iter().map(|(key, record)| (key, record.body)).collect();
            let gate = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: destination.claim.assignment_id.clone(), worker: worker.clone(), kind, worker_only: false, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
            *fixture.grants.2.lock().unwrap() = Some(gate.clone());
            let caller = tokio::spawn({ let backend = fixture.backend.clone(); let claim = destination.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
            tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await.expect("the original actual CallIntent must commit before the admission barrier");
            assert!(fixture.store.assignment_records("role_call", &destination.claim.assignment_id, None, 100).await.unwrap().iter().any(|(_, record)| record.body["worker"] == json!(worker) && record.body["effect"]["kind"] == kind));
            let root = destination.source.parent().unwrap();
            let head = commit_git(root, &["rev-parse", "HEAD"]).await;
            let index = commit_git(root, &["ls-files", "--stage", "-z"]).await;
            let contents = std::fs::read(&destination.source).ok();
            caller.abort();
            assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
            commit_git(source.source.parent().unwrap(), &["-c","commit.gpgsign=false","commit","--no-gpg-sign","--allow-empty","-m","test: source changed after original saved intent"]).await;
            gate.release.notify_one();
            assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), worker.clone(), BTreeMap::new())).await.unwrap(), ironloom_runtime::backend::RoleStep::Progress));
            assert_eq!(last_task_result(&fixture, &worker).await["status"], "failed", "saved {kind} must resolve its original call without admitting changed source");
            assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
            assert_eq!(commit_git(root, &["ls-files", "--stage", "-z"]).await, index);
            assert_eq!(std::fs::read(&destination.source).ok(), contents);
            let records: Vec<_> = fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().into_iter().map(|(key, record)| (key, record.body)).collect();
            assert_eq!(records, original_records, "no new admission or finalization journal may accompany rejection");
        }
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; admitted pending and uncertain native operations never become rejected calls"]
async fn ordered_integration_pending_then_uncertain_admission_prevents_a_stale_failed_result() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        for finalize in [false, true] {
            let (source, source_worker, source_review) = Box::pin(prepared_commit_case(&fixture, if finalize { "saved-final-source" } else { "saved-merge-source" })).await;
            fixture.backend.clone().commit_assignment_source(source.claim.clone(), source_worker, source_review.clone(), vec!["inspected.txt".into()], "feat: original source for saved intent".into()).await.unwrap();
            let order = order_for_source(&fixture, &source, &source_review).await;
            let (mut destination, worker, review) = Box::pin(prepared_commit_case_with_order(&fixture, if finalize { "saved-final-destination" } else { "saved-merge-destination" }, vec![order], true)).await;
            Box::pin(complete_commit_task(&fixture, &destination, &worker)).await;
            let target = fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &review).await.unwrap();
            fixture.backend.prepare_assignment_integration_round(&destination.claim, &worker, &target).await.unwrap();
            if finalize {
                let materialized: ironloom_runtime::backend::AssignmentIntegrationMaterialization = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"integrate_source","message":"Materialize before the final saved intent"}))).await;
                let combined = Box::pin(recapture_combined_review(&fixture, &mut destination)).await;
                fixture.backend.prepare_assignment_integration_finalization_round(&destination.claim, &worker, &materialized, &combined).await.unwrap();
            }
            let kind = if finalize { "finalize_integration" } else { "integrate_source" };
            let arguments = if finalize { json!({"action":kind,"paths":["inspected.txt"],"message":"Finalize only the original reviewed merge"}) } else { json!({"action":kind,"message":"Merge only the original source"}) };
            assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), worker.clone(), workflow_provider(arguments))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
            let gate = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: destination.claim.assignment_id.clone(), worker: worker.clone(), kind, worker_only: false, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
            *fixture.grants.2.lock().unwrap() = Some(gate.clone());
            let caller = tokio::spawn({ let backend = fixture.backend.clone(); let claim = destination.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
            tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await.expect("the original actual CallIntent must commit before the admission barrier");
            assert!(fixture.store.assignment_records("role_call", &destination.claim.assignment_id, None, 100).await.unwrap().iter().any(|(_, record)| record.body["worker"] == json!(worker) && record.body["effect"]["kind"] == kind));
            let root = destination.source.parent().unwrap();
            let head = commit_git(root, &["rev-parse", "HEAD"]).await;
            let index = commit_git(root, &["ls-files", "--stage", "-z"]).await;
            let contents = std::fs::read(&destination.source).ok();
            let call = fixture.store.assignment_records("role_call", &destination.claim.assignment_id, None, 100).await.unwrap().into_iter().find(|(_, row)| row.body["worker"] == json!(worker) && row.body["effect"]["kind"] == kind).unwrap().1.body["invocation"]["tool_call_id"].as_str().unwrap().to_owned();
            // Hold only the existing result command lock. This uncommitted fixture transaction
            // is rolled back; it creates no invocation, outcome or authority record.
            let result_command = CommandId::new(format!("role-result-{}-{call}", worker.as_str())).unwrap();
            let result_lock = fixture.store.begin(&fixture.session.operator_id, &result_command, &json!({"fixture_lock_only":true}), &id("fixture-result-barrier")).await.unwrap();
            assert!(matches!(&result_lock, Operation::Write(_)));
            let original_source_head = commit_git(source.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
            commit_git(source.source.parent().unwrap(), &["-c","commit.gpgsign=false","commit","--no-gpg-sign","--allow-empty","-m","test: temporarily reject first original consumer"]).await;
            let changed_source_head = commit_git(source.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
            gate.release.notify_one();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=$1 AND wait_event='advisory')").bind(&fixture.name).fetch_one(&fixture.admin).await.unwrap();
                    if waiting { break; }
                    tokio::task::yield_now().await;
                }
            }).await.expect("first original consumer must wait on its actual result command");
            commit_git(source.source.parent().unwrap(), &["update-ref", "HEAD", std::str::from_utf8(&original_source_head).unwrap().trim(), std::str::from_utf8(&changed_source_head).unwrap().trim()]).await;
            let admitted = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: destination.claim.assignment_id.clone(), worker: worker.clone(), kind, worker_only: false, admitted_only: true, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
            *fixture.grants.2.lock().unwrap() = Some(admitted.clone());
            let second = tokio::spawn({ let backend = fixture.backend.clone(); let claim = destination.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
            tokio::time::timeout(Duration::from_secs(10), admitted.entered.notified()).await.expect("second actual consumer must own a committed original native admission");
            let journal = PgPoolOptions::new().max_connections(1).connect_with(sqlx::postgres::PgConnectOptions::from_str(&std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap()).unwrap().database(&fixture.name).disable_statement_logging()).await.unwrap();
            let states: Vec<String> = sqlx::query_scalar("SELECT state FROM ironloom.external_mutations WHERE assignment_id=$1 AND state IN ('pending','uncertain')").bind(destination.claim.assignment_id.as_str()).fetch_all(&journal).await.unwrap();
            assert_eq!(states, ["pending"]);
            // The next original boundary observes real source drift after admission, retaining
            // uncertainty. The older rejected attempt must not overwrite that physical state.
            commit_git(source.source.parent().unwrap(), &["-c","commit.gpgsign=false","commit","--no-gpg-sign","--allow-empty","-m","test: source drift after actual native admission"]).await;
            drop(result_lock);
            admitted.release.notify_one();
            assert!(caller.await.unwrap().is_err());
            assert!(second.await.unwrap().is_err());
            let states: Vec<String> = sqlx::query_scalar("SELECT state FROM ironloom.external_mutations WHERE assignment_id=$1 AND state IN ('pending','uncertain')").bind(destination.claim.assignment_id.as_str()).fetch_all(&journal).await.unwrap();
            assert_eq!(states, ["uncertain"]);
            journal.close().await;
            let dialog = fixture.store.get("role_dialog", &id(worker.as_str())).await.unwrap().unwrap().body;
            assert!(!dialog["messages"].as_array().unwrap().iter().any(|message| message["tool_result"]["tool_call_id"] == call), "an admitted uncertain call must remain unresolved, never Failed");
            assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
            assert_eq!(commit_git(root, &["ls-files", "--stage", "-z"]).await, index);
            assert_eq!(std::fs::read(&destination.source).ok(), contents);
            let records: Vec<_> = fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().into_iter().map(|(key, record)| (key, record.body)).collect();
            assert_eq!(records.len(), 1);
            if finalize { assert!(!records[0].1["finalization_request"].is_null()); assert!(records[0].1["result"].is_null()); } else { assert!(records[0].1["materialized"].is_null()); }
        }
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; two real consumers of one saved integration intent"]
async fn ordered_integration_resolved_call_blocks_an_already_started_original_consumer() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        for finalize in [false, true] {
            let (source, source_worker, source_review) = Box::pin(prepared_commit_case(&fixture, if finalize { "saved-final-source" } else { "saved-merge-source" })).await;
            fixture.backend.clone().commit_assignment_source(source.claim.clone(), source_worker, source_review.clone(), vec!["inspected.txt".into()], "feat: original source for saved intent".into()).await.unwrap();
            let order = order_for_source(&fixture, &source, &source_review).await;
            let (mut destination, worker, review) = Box::pin(prepared_commit_case_with_order(&fixture, if finalize { "saved-final-destination" } else { "saved-merge-destination" }, vec![order], true)).await;
            Box::pin(complete_commit_task(&fixture, &destination, &worker)).await;
            let target = fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &review).await.unwrap();
            fixture.backend.prepare_assignment_integration_round(&destination.claim, &worker, &target).await.unwrap();
            if finalize {
                let materialized: ironloom_runtime::backend::AssignmentIntegrationMaterialization = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"integrate_source","message":"Materialize before the final saved intent"}))).await;
                let combined = Box::pin(recapture_combined_review(&fixture, &mut destination)).await;
                fixture.backend.prepare_assignment_integration_finalization_round(&destination.claim, &worker, &materialized, &combined).await.unwrap();
            }
            let kind = if finalize { "finalize_integration" } else { "integrate_source" };
            let arguments = if finalize { json!({"action":kind,"paths":["inspected.txt"],"message":"Finalize only the original reviewed merge"}) } else { json!({"action":kind,"message":"Merge only the original source"}) };
            assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), worker.clone(), workflow_provider(arguments))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
            let original_records: Vec<_> = fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().into_iter().map(|(key, record)| (key, record.body)).collect();
            let gate = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: destination.claim.assignment_id.clone(), worker: worker.clone(), kind, worker_only: false, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
            *fixture.grants.2.lock().unwrap() = Some(gate.clone());
            let caller = tokio::spawn({ let backend = fixture.backend.clone(); let claim = destination.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
            tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await.expect("the original actual CallIntent must commit before the admission barrier");
            assert!(fixture.store.assignment_records("role_call", &destination.claim.assignment_id, None, 100).await.unwrap().iter().any(|(_, record)| record.body["worker"] == json!(worker) && record.body["effect"]["kind"] == kind));
            let root = destination.source.parent().unwrap();
            let head = commit_git(root, &["rev-parse", "HEAD"]).await;
            let index = commit_git(root, &["ls-files", "--stage", "-z"]).await;
            let contents = std::fs::read(&destination.source).ok();
            // B has already loaded the same unresolved dialog/call, then waits at the actual
            // worker check before replaying its existing immutable intent. No second response.
            let second_gate = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: destination.claim.assignment_id.clone(), worker: worker.clone(), kind, worker_only: true, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
            *fixture.grants.2.lock().unwrap() = Some(second_gate.clone());
            let second = tokio::spawn({ let backend = fixture.backend.clone(); let claim = destination.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
            tokio::time::timeout(Duration::from_secs(10), second_gate.entered.notified()).await.expect("second consumer must hold its already loaded original pending call");
            let original_source_head = commit_git(source.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
            commit_git(source.source.parent().unwrap(), &["-c","commit.gpgsign=false","commit","--no-gpg-sign","--allow-empty","-m","test: source changed while two original consumers wait"]).await;
            let changed_source_head = commit_git(source.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
            gate.release.notify_one();
            assert!(matches!(caller.await.unwrap().unwrap(), ironloom_runtime::backend::RoleStep::Progress));
            assert_eq!(last_task_result(&fixture, &worker).await["status"], "failed");
            // Restoring only the original ref makes the old target native-eligible again. B must
            // nevertheless observe A's durable Failed, not admit that resolved original call.
            commit_git(source.source.parent().unwrap(), &["update-ref", "HEAD", std::str::from_utf8(&original_source_head).unwrap().trim(), std::str::from_utf8(&changed_source_head).unwrap().trim()]).await;
            second_gate.release.notify_one();
            let second_result = second.await.unwrap();
            assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
            assert_eq!(commit_git(root, &["ls-files", "--stage", "-z"]).await, index);
            assert_eq!(std::fs::read(&destination.source).ok(), contents);
            let records: Vec<_> = fixture.store.assignment_records("assignment_integration", &destination.claim.assignment_id, None, 10).await.unwrap().into_iter().map(|(key, record)| (key, record.body)).collect();
            assert_eq!(records, original_records, "a second original consumer must not admit after the call is durably Failed");
            assert!(matches!(second_result.unwrap(), ironloom_runtime::backend::RoleStep::Progress));
            assert_eq!(last_task_result(&fixture, &worker).await["status"], "failed");
        }
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
async fn perform_order_action<T: serde::de::DeserializeOwned>(
    fixture: &Fixture,
    case: &Case,
    worker: &WorkerId,
    action: Value,
) -> T {
    let response = Box::pin(fixture.backend.clone().advance_role(
        case.claim.clone(),
        worker.clone(),
        workflow_provider(action),
    ))
    .await
    .unwrap();
    assert!(matches!(
        response,
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let effect = Box::pin(fixture.backend.clone().advance_role(
        case.claim.clone(),
        worker.clone(),
        BTreeMap::new(),
    ))
    .await
    .unwrap();
    assert!(matches!(
        effect,
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let result = last_task_result(fixture, worker).await;
    assert_eq!(result["status"], "succeeded", "{result}");
    serde_json::from_str(result["content"].as_str().unwrap()).unwrap()
}
#[cfg(target_os = "linux")]
async fn order_for_source(
    fixture: &Fixture,
    source: &Case,
    review: &ironloom_runtime::backend::AssignmentReviewResult,
) -> ironloom_process_graph::factory::PlanIntegration {
    let saved = fixture
        .store
        .get(
            "assignment_workspace",
            &id(source.claim.assignment_id.as_str()),
        )
        .await
        .unwrap()
        .unwrap();
    let binding: ironloom_worktrees::factory::AssignmentWorkspace =
        serde_json::from_value(saved.body).unwrap();
    let plan = review.target().plan();
    decode(
        json!({"source_assignment":source.claim.assignment_id,"source_start_revision":binding.base_revision,
        "source_plan_id":plan.plan_id,"source_plan_revision":plan.revision,"source_plan_hash":plan.content_hash,"task_id":"local-commit"}),
    )
}
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; real Git and genuine scripted integration/repair decisions"]
async fn ordered_integration_actual_rounds_preserve_order_and_require_explicit_conflict_repair() {
    tokio::spawn(async {
        let fixture = Box::pin(Fixture::open()).await;
        let (source_a, worker_a, review_a) = Box::pin(prepared_commit_case(&fixture, "tool-source-a")).await;
        let commit_a = fixture.backend.clone().commit_assignment_source(source_a.claim.clone(), worker_a, review_a.clone(), vec!["inspected.txt".into()], "feat: first ordered source".into()).await.unwrap();
        let (mut source_b, worker_b, _) = Box::pin(prepared_commit_case(&fixture, "tool-source-b")).await;
        fixture.backend.resume_assignment_source(&source_b.claim, &source_b.worker, source_b.content.freeze_revision).await.unwrap();
        std::fs::write(&source_b.source, "second source requires a real repair decision").unwrap();
        let review_b = Box::pin(recapture_combined_review(&fixture, &mut source_b)).await;
        let commit_b = fixture.backend.clone().commit_assignment_source(source_b.claim.clone(), worker_b, review_b.clone(), vec!["inspected.txt".into()], "feat: conflicting ordered source".into()).await.unwrap();
        let order = vec![order_for_source(&fixture, &source_a, &review_a).await, order_for_source(&fixture, &source_b, &review_b).await];
        let (mut destination, worker, review) = Box::pin(prepared_commit_case_with_extra_tasks(&fixture, "actual-order", order, true, vec![decode(json!({"task_id":"after-repair","role_id":"product-manager","brief":"Inspect only after the actual implementor completes its current repair","write_files":[],"write_directories":[],"depends_on":["local-commit"]}))])).await;
        Box::pin(complete_commit_task(&fixture, &destination, &worker)).await;
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), destination.worker.clone(), BTreeMap::new())).await.unwrap(), ironloom_runtime::backend::RoleStep::Progress), "resolve the actual original delegation from its child's genuine completion before a new delegator decision");
        let initial = commit_git(destination.source.parent().unwrap(), &["rev-parse", "HEAD"]).await;
        let target = fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &review).await.unwrap();
        assert_eq!(target.position().get(), 1);
        let round = fixture.backend.prepare_assignment_integration_round(&destination.claim, &worker, &target).await.unwrap();
        assert_eq!(fixture.backend.prepare_assignment_integration_round(&destination.claim, &worker, &target).await.unwrap(), round);
        let first: ironloom_runtime::backend::AssignmentIntegrationMaterialization = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"integrate_source","message":"Materialize only the exact first ordered source"}))).await;
        assert!(first.conflicts().is_empty());
        assert_eq!(commit_git(destination.source.parent().unwrap(), &["rev-parse", "HEAD"]).await, initial);
        assert!(fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &review).await.is_err(), "materialization must not unlock the next source");

        let combined_a = Box::pin(recapture_combined_review(&fixture, &mut destination)).await;
        fixture.backend.prepare_assignment_integration_finalization_round(&destination.claim, &worker, &first, &combined_a).await.unwrap();
        let merged_a: ironloom_runtime::backend::AssignmentIntegrationResult = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"finalize_integration","paths":["inspected.txt"],"message":"Merge the freshly reviewed first combined source"}))).await;
        assert_eq!(merged_a.commit().source(), commit_a.commit().commit());
        Box::pin(complete_commit_task(&fixture, &destination, &worker)).await;
        let target_b = fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &combined_a).await.unwrap();
        assert_eq!(target_b.position().get(), 2);
        fixture.backend.prepare_assignment_integration_round(&destination.claim, &worker, &target_b).await.unwrap();
        let conflict: ironloom_runtime::backend::AssignmentIntegrationMaterialization = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"integrate_source","message":"Materialize the exact second source without pretending conflicts are complete"}))).await;
        assert_eq!(conflict.conflicts(), &["inspected.txt"]);
        assert_eq!(String::from_utf8(commit_git(destination.source.parent().unwrap(), &["rev-parse", "HEAD"]).await).unwrap().trim(), merged_a.commit().commit().as_str());

        let repair = fixture.backend.prepare_assignment_integration_repair_round(&destination.claim, &worker, &conflict).await.unwrap();
        assert_eq!(fixture.backend.prepare_assignment_integration_repair_round(&destination.claim, &worker, &conflict).await.unwrap(), repair);
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), destination.worker.clone(), workflow_provider(json!({"action":"delegate_task","task_id":"after-repair"})))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), destination.worker.clone(), BTreeMap::new())).await.unwrap(), ironloom_runtime::backend::RoleStep::Progress));
        assert_eq!(last_task_result(&fixture, &destination.worker).await["status"], "failed", "old Complete cannot satisfy a currently active repair dependency");
        let files = BTreeMap::from([(id("fixture"), Arc::new(WorkflowResponse { name: "files", arguments: json!({"action":"write","path":"inspected.txt","contents":"Explicit implementor resolution combining both approved sources"}) }) as Arc<dyn ironloom_models::providers::Provider>)]);
        assert!(matches!(fixture.backend.clone().advance_role(destination.claim.clone(), worker.clone(), files).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        assert!(matches!(fixture.backend.clone().advance_role(destination.claim.clone(), worker.clone(), BTreeMap::new()).await.unwrap(), ironloom_runtime::backend::RoleStep::Progress));
        assert_eq!(last_task_result(&fixture, &worker).await["status"], "succeeded");
        let combined_b = Box::pin(recapture_combined_review(&fixture, &mut destination)).await;
        assert!(fixture.backend.prepare_assignment_integration_finalization_round(&destination.claim, &worker, &conflict, &combined_b).await.is_err(), "resolved edits are not the repair worker's actual new Complete");
        Box::pin(complete_commit_task(&fixture, &destination, &worker)).await;
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), destination.worker.clone(), workflow_provider(json!({"action":"delegate_task","task_id":"after-repair"})))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(destination.claim.clone(), destination.worker.clone(), BTreeMap::new())).await.unwrap(), ironloom_runtime::backend::RoleStep::Delegated(_)), "genuine new repair Complete restores ordinary dependency eligibility");
        fixture.backend.prepare_assignment_integration_finalization_round(&destination.claim, &worker, &conflict, &combined_b).await.unwrap();
        let merged_b: ironloom_runtime::backend::AssignmentIntegrationResult = Box::pin(perform_order_action(&fixture, &destination, &worker, json!({"action":"finalize_integration","paths":["inspected.txt"],"message":"Merge explicitly repaired independently reviewed combined source"}))).await;
        assert_eq!(merged_b.commit().destination(), merged_a.commit().commit());
        assert_eq!(merged_b.commit().source(), commit_b.commit().commit());
        assert_eq!(commit_git(destination.source.parent().unwrap(), &["show", "HEAD:inspected.txt"]).await, b"Explicit implementor resolution combining both approved sources");
        assert_eq!(std::fs::read(destination.source.parent().unwrap().join("unrelated.txt")).unwrap(), b"other dirty source");
        assert_eq!(std::fs::read(destination.source.parent().unwrap().join("private.bin")).unwrap(), b"ignored source stays local");
        fixture.backend.require_assignment_integration_result(&destination.claim, &worker, &merged_b).await.unwrap();
        assert!(fixture.backend.prepare_assignment_integration_target(&destination.claim, &worker, &combined_b).await.is_err(), "the approved finite order has no implicit extra source");
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; saved source commit intent interrupted before admission"]
async fn source_commit_saved_intent_rejects_frozen_drift_before_native_admission() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        let (mut case, worker, review) = Box::pin(prepared_commit_case(&fixture, "saved-commit-source")).await;
        Box::pin(complete_commit_task(&fixture, &case, &worker)).await;
        let original = fixture.backend.prepare_assignment_commit_round(&case.claim, &worker, &review).await.unwrap();
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(), workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: original saved source intent"})))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        let gate = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: case.claim.assignment_id.clone(), worker: worker.clone(), kind: "commit_source", worker_only: false, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
        *fixture.grants.2.lock().unwrap() = Some(gate.clone());
        let caller = tokio::spawn({ let backend = fixture.backend.clone(); let claim = case.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await.expect("actual saved commit intent must precede native admission");
        let intents: Vec<_> = fixture.store.assignment_records("role_call", &case.claim.assignment_id, None, 100).await.unwrap().into_iter().filter(|(_, row)| row.body["worker"] == json!(worker) && row.body["effect"]["kind"] == "commit_source").map(|(id, row)| (id, row.body)).collect();
        assert_eq!(intents.len(), 1);
        let root = case.source.parent().unwrap();
        let head = commit_git(root, &["rev-parse", "HEAD"]).await;
        let index = commit_git(root, &["ls-files", "--stage", "-z"]).await;
        caller.abort();
        assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
        std::fs::write(&case.source, b"external frozen drift needs fresh inspection").unwrap();
        gate.release.notify_one();
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())).await.unwrap(), ironloom_runtime::backend::RoleStep::Progress));
        assert_eq!(last_task_result(&fixture, &worker).await["status"], "failed");
        assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
        assert_eq!(commit_git(root, &["ls-files", "--stage", "-z"]).await, index);
        assert_eq!(std::fs::read(&case.source).unwrap(), b"external frozen drift needs fresh inspection");
        assert!(fixture.store.assignment_records("assignment_source_commit", &case.claim.assignment_id, None, 10).await.unwrap().is_empty());
        let saved: Vec<_> = fixture.store.assignment_records("role_call", &case.claim.assignment_id, None, 100).await.unwrap().into_iter().filter(|(_, row)| row.body["worker"] == json!(worker) && row.body["effect"]["kind"] == "commit_source").map(|(id, row)| (id, row.body)).collect();
        assert_eq!(saved, intents, "saved original intent is immutable after rejection");
        fixture.backend.resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision).await.unwrap();
        let fresh = Box::pin(recapture_combined_review(&fixture, &mut case)).await;
        let round = fixture.backend.prepare_assignment_commit_round(&case.claim, &worker, &fresh).await.unwrap();
        assert_eq!(round.number().get(), original.number().get() + 1);
        let result: ironloom_runtime::backend::AssignmentSourceCommit = Box::pin(perform_order_action(&fixture, &case, &worker, json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: fresh exact reviewed source"}))).await;
        fixture.backend.require_assignment_source_commit(&case.claim, &worker, &result).await.unwrap();
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; two consumers retain one original source commit call"]
async fn source_commit_failed_call_blocks_an_already_started_original_consumer() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        let (case, worker, review) = Box::pin(prepared_commit_case(&fixture, "concurrent-commit-call")).await;
        Box::pin(complete_commit_task(&fixture, &case, &worker)).await;
        fixture.backend.prepare_assignment_commit_round(&case.claim, &worker, &review).await.unwrap();
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(), workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: one original concurrent source call"})))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        let first = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: case.claim.assignment_id.clone(), worker: worker.clone(), kind: "commit_source", worker_only: false, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
        *fixture.grants.2.lock().unwrap() = Some(first.clone());
        let caller = tokio::spawn({ let backend = fixture.backend.clone(); let claim = case.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
        tokio::time::timeout(Duration::from_secs(10), first.entered.notified()).await.unwrap();
        let second_gate = Arc::new(IntegrationIntentGate { store: fixture.store.clone(), assignment: case.claim.assignment_id.clone(), worker: worker.clone(), kind: "commit_source", worker_only: true, admitted_only: false, entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
        *fixture.grants.2.lock().unwrap() = Some(second_gate.clone());
        let second = tokio::spawn({ let backend = fixture.backend.clone(); let claim = case.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
        tokio::time::timeout(Duration::from_secs(10), second_gate.entered.notified()).await.unwrap();
        let root = case.source.parent().unwrap();
        let original = std::fs::read(&case.source).unwrap();
        let head = commit_git(root, &["rev-parse", "HEAD"]).await;
        let index = commit_git(root, &["ls-files", "--stage", "-z"]).await;
        commit_git(root, &["add", "--", "unrelated.txt"]).await;
        first.release.notify_one();
        assert!(matches!(caller.await.unwrap().unwrap(), ironloom_runtime::backend::RoleStep::Progress));
        assert_eq!(last_task_result(&fixture, &worker).await["status"], "failed");
        commit_git(root, &["update-index", "--force-remove", "--", "unrelated.txt"]).await;
        second_gate.release.notify_one();
        assert!(matches!(second.await.unwrap().unwrap(), ironloom_runtime::backend::RoleStep::Progress));
        assert_eq!(last_task_result(&fixture, &worker).await["status"], "failed");
        assert_eq!(commit_git(root, &["rev-parse", "HEAD"]).await, head);
        assert_eq!(commit_git(root, &["ls-files", "--stage", "-z"]).await, index);
        assert_eq!(std::fs::read(&case.source).unwrap(), original);
        assert!(fixture.store.assignment_records("assignment_source_commit", &case.claim.assignment_id, None, 10).await.unwrap().is_empty(), "resolved original call must not admit after bytes are restored");
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; original admitted source commit remains uncertain not rejected"]
async fn source_commit_admitted_uncertain_effect_never_becomes_failed_tool_result() {
    tokio::spawn(async {
        let fixture = Fixture::open().await;
        let (case, worker, review) = Box::pin(prepared_commit_case(&fixture, "admitted-commit-call")).await;
        Box::pin(complete_commit_task(&fixture, &case, &worker)).await;
        fixture.backend.prepare_assignment_commit_round(&case.claim, &worker, &review).await.unwrap();
        assert!(matches!(Box::pin(fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(), workflow_provider(json!({"action":"commit_source","paths":["inspected.txt"],"message":"feat: actual admitted source call"})))).await.unwrap(), ironloom_runtime::backend::RoleStep::Response(_)));
        let gate = Arc::new(CommitGate { store: fixture.store.clone(), assignment: case.claim.assignment_id.clone(), entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
        *fixture.grants.1.lock().unwrap() = Some(gate.clone());
        let caller = tokio::spawn({ let backend = fixture.backend.clone(); let claim = case.claim.clone(); let worker = worker.clone(); async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await } });
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await.expect("original source commit must be staged and admitted");
        let records = fixture.store.assignment_records("assignment_source_commit", &case.claim.assignment_id, None, 10).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(fixture.store.mutation(&records[0].0).await.unwrap().unwrap().state, ironloom_storage::postgres::mutations::MutationState::Pending);
        let intent = fixture.store.assignment_records("role_call", &case.claim.assignment_id, None, 100).await.unwrap().into_iter().find(|(_, row)| row.body["effect"]["kind"] == "commit_source").unwrap().1.body;
        let call = intent["invocation"]["tool_call_id"].clone();
        std::fs::write(&case.source, b"drift after real stage must retain uncertainty").unwrap();
        gate.release.notify_one();
        assert!(caller.await.unwrap().is_err());
        assert_eq!(fixture.store.mutation(&records[0].0).await.unwrap().unwrap().state, ironloom_storage::postgres::mutations::MutationState::Uncertain);
        assert!(Box::pin(fixture.backend.clone().advance_role(case.claim.clone(), worker.clone(), BTreeMap::new())).await.is_err());
        let dialog = fixture.store.get("role_dialog", &id(worker.as_str())).await.unwrap().unwrap().body;
        assert!(!dialog["messages"].as_array().unwrap().iter().any(|message| message["tool_result"]["tool_call_id"] == call), "admitted uncertain original call must remain unresolved");
        assert!(fixture.backend.resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision).await.is_err());
        fixture.close().await;
    }).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; real logout and ordinary owned command only"]
async fn quiet_logout_stops_command_behind_its_held_output_permission_read() {
    let fixture = Box::pin(Fixture::open()).await;
    let task = decode(
        json!({"task_id":"quiet-command","role_id":"product-manager","brief":"Run only the scoped command","write_files":["inspected.txt"],"write_directories":["command-owned"],"depends_on":[]}),
    );
    let mut case = Box::pin(fixture.case_with_tasks(
        "quiet-command",
        &["printf gate"],
        10000,
        CONFIRMED_OWNER_TTL,
        vec![task],
    ))
    .await;
    fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision)
        .await
        .unwrap();
    let run = fixture
        .store
        .get("assignment", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let conversation = ConversationId::new(run.body["conversation_id"].as_str().unwrap()).unwrap();
    let snapshot = fixture
        .backend
        .snapshot(fixture.session.clone(), conversation.clone())
        .await
        .unwrap();
    let conversation = snapshot.session.conversation_id.clone();
    let mut proposal = serde_json::to_value(snapshot.plan.as_ref().unwrap()).unwrap();
    proposal["revision"] = json!("2");
    proposal["allowed_permissions"] = json!(["workspace.write", "command.execute"]);
    fixture
        .backend
        .publish_plan(&case.claim, decode(proposal))
        .await
        .unwrap();
    let snapshot = fixture
        .backend
        .snapshot(fixture.session.clone(), conversation.clone())
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    fixture.backend.command(fixture.session.clone(), decode(json!({"command_id":"approve-command-permission","project_id":fixture.project,"expected_revision":snapshot.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":fixture.session.operator_id}}}}))).await.unwrap();
    case.claim = fixture
        .store
        .claim_next(
            &fixture.node,
            &id("quiet-command-approved-owner"),
            CONFIRMED_OWNER_TTL,
        )
        .await
        .unwrap()
        .unwrap();
    let refreshed = fixture
        .backend
        .freeze_assignment_source(&case.claim, &case.worker)
        .await
        .unwrap();
    fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, refreshed.revision)
        .await
        .unwrap();
    assert!(matches!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            case.worker.clone(),
            workflow_provider(json!({"action":"delegate_task","task_id":"quiet-command"}))
        ))
        .await
        .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let ironloom_runtime::backend::RoleStep::Delegated(worker) =
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            case.worker.clone(),
            BTreeMap::new(),
        ))
        .await
        .unwrap()
    else {
        panic!("genuine approved child required");
    };
    let workspace = fixture
        .backend
        .assignment_workspace(&case.claim, &worker)
        .await
        .unwrap();
    std::fs::create_dir(workspace.root().join("command-owned")).unwrap();
    let fifo = workspace.root().join("command-owned/release");
    // Pre-existing special inodes are deliberately rejected by the production grant scan.
    // Observe the payload creating its FIFO after launch, before opening the host writer.
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
    let created = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK).unwrap();
    created
        .add_watch(fifo.parent().unwrap(), AddWatchFlags::IN_CREATE)
        .unwrap();
    // Preserve the exact launch counter while delegating all request/control/status behavior
    // to the existing production binary. Exec retains this actual original Child identity.
    let helper = format!(
        "#!/usr/bin/python3\nimport os,sys\nwith open(sys.argv[0]+'.launches','a') as f: f.write('launch\\n')\nhelper={}\nos.execv(helper,[helper]+sys.argv[1:])\n",
        serde_json::to_string(env!("CARGO_BIN_EXE_ironloom")).unwrap(),
    );
    std::fs::write(&fixture.helper, helper).unwrap();
    let providers = BTreeMap::from([(
        id("fixture"),
        Arc::new(WorkflowResponse {
            name: "command",
            arguments: json!({"argv":["/bin/sh","-c","/usr/bin/mkfifo command-owned/release; read release < command-owned/release; printf held-output; sleep 30"],"timeout_ms":"40000"}),
        }) as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    assert!(matches!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            worker.clone(),
            providers
        ))
        .await
        .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let dialog = fixture
        .store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    let call = dialog.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
        .next_back()
        .unwrap()["tool_call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let key = id(&format!("command-{}-{call}", worker.as_str()));
    let pending = Arc::new(PendingCommandChunk {
        store: fixture.store.clone(),
        key: key.clone(),
        armed: AtomicBool::new(false),
        held: AtomicBool::new(false),
        observed: tokio::sync::Notify::new(),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *fixture.grants.6.lock().unwrap() = Some(pending.clone());
    let mut running = tokio::spawn({
        let backend = fixture.backend.clone();
        let claim = case.claim.clone();
        async move { Box::pin(backend.advance_role(claim, worker, BTreeMap::new())).await }
    });
    tokio::time::timeout(Duration::from_secs(5), pending.observed.notified())
        .await
        .expect(
            "initial unlocked control observation must complete while the child waits on its FIFO",
        );
    tokio::task::spawn_blocking(move || {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use std::os::fd::AsFd;
        const FIFO_EVENT_WAIT_MS: u16 = 5_000;
        let mut ready = [PollFd::new(created.as_fd(), PollFlags::POLLIN)];
        assert_eq!(
            poll(&mut ready, PollTimeout::from(FIFO_EVENT_WAIT_MS)).unwrap(),
            1,
            "the actual released payload must create its FIFO"
        );
        assert!(
            created
                .read_events()
                .unwrap()
                .iter()
                .any(|event| { event.name.as_deref() == Some(std::ffi::OsStr::new("release")) })
        );
    })
    .await
    .unwrap();
    use std::os::unix::fs::FileTypeExt;
    assert!(
        std::fs::symlink_metadata(&fifo)
            .unwrap()
            .file_type()
            .is_fifo()
    );
    pending.armed.store(true, Ordering::SeqCst);
    let mut release = tokio::process::Command::new("/bin/sh")
        .args(["-c", "printf 'release\n' > \"$1\"", "fixture-release"])
        .arg(&fifo)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), release.wait())
            .await
            .expect("the released original payload must read its FIFO")
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(5), pending.entered.notified())
        .await
        .expect("real stdout receipt must hold its permission read");
    let pool = sqlx::PgPool::connect(
        &std::env::var("IRONLOOM_TEST_DATABASE_URL")
            .map(|base| {
                let mut url = url::Url::parse(&base).unwrap();
                url.set_path(&fixture.name);
                url.to_string()
            })
            .unwrap(),
    )
    .await
    .unwrap();
    let mut probe = pool.begin().await.unwrap();
    let acquired: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("conversation:{}", conversation.as_str()))
            .fetch_one(&mut *probe)
            .await
            .unwrap();
    assert!(
        !acquired,
        "the held real output check must own the conversation scope"
    );
    probe.rollback().await.unwrap();
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Running
    );
    assert!(
        !fixture
            .store
            .events(&conversation, 0, 100)
            .await
            .unwrap()
            .iter()
            .any(|event| event["event"]["kind"] == "stdout"),
        "the held original output receipt must not already be durable"
    );
    fixture.auth.logout(fixture.session.clone()).await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), &mut running).await;
    let prompt = stopped.is_ok();
    pending.release.notify_one();
    let result = match stopped {
        Ok(result) => result.unwrap(),
        Err(_) => tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap(),
    };
    assert!(
        matches!(result, Ok(ironloom_runtime::backend::RoleStep::Progress)),
        "the original command must receive its correlated denied result"
    );
    let original = fixture.store.process(&key).await.unwrap().unwrap();
    assert_eq!(
        original.state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    assert_eq!(original.instance, case.claim.instance);
    assert_eq!(original.fence, case.claim.fence);
    let saved = fixture
        .store
        .get("command_outcome", &key)
        .await
        .unwrap()
        .unwrap();
    let content: Value = serde_json::from_str(saved.body["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["cancelled"], true);
    assert_eq!(fixture.launches(), 1);
    pool.close().await;
    *fixture.grants.6.lock().unwrap() = None;
    drop(pending);
    fixture.close().await;
    assert!(
        prompt,
        "quiet logout must stop/reap the original command without releasing its old output permission read"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual native command helper, never model I/O"]
async fn native_gate_uses_original_payload_status_and_observational_cleanup_receipt() {
    let fixture = Box::pin(Fixture::open()).await;
    let case = Box::pin(fixture.case(
        "native-observed",
        "(printf child-ok)& wait; printf gate-ok; printf gate-error >&2",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    let result = fixture
        .backend
        .clone()
        .run_assignment_gates(
            case.claim.clone(),
            case.worker.clone(),
            case.content.clone(),
        )
        .await;
    if result.is_err() {
        for (key, _) in fixture
            .store
            .assignment_records("gate_execution", &case.claim.assignment_id, None, 10)
            .await
            .unwrap()
        {
            let process = fixture.store.process(&key).await.unwrap();
            eprintln!(
                "native gate failure process: {:?}",
                process.as_ref().map(|value| (
                    &value.state,
                    &value.identity,
                    &value.stage,
                    &value.cleanup
                ))
            );
        }
    }
    let result = result.unwrap();
    assert!(
        result.passed(),
        "payload success must not become the anchor's cleanup SIGKILL status"
    );
    assert_eq!(result.gates()[0].result().stdout, "child-okgate-ok");
    assert_eq!(result.gates()[0].result().stderr, "gate-error");
    let records = fixture
        .store
        .assignment_records("gate_execution", &case.claim.assignment_id, None, 10)
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    let process = fixture.store.process(&records[0].0).await.unwrap().unwrap();
    assert!(matches!(
        process.identity.as_ref(),
        Some(CommandProcessIdentity::Mac { .. })
    ));
    assert!(matches!(
        process.stage.as_ref(),
        Some(CommandProcessIdentity::Mac { .. })
    ));
    assert_ne!(
        process.pid,
        process.stage.as_ref().map(CommandProcessIdentity::pid)
    );
    assert_eq!(
        process.cleanup,
        Some(CommandCleanupReceipt::MacBestEffortObserved)
    );
    assert_eq!(
        process.state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    fixture
        .backend
        .require_assignment_gate_results(&case.claim, &case.worker, &result)
        .await
        .unwrap();
    let replay = fixture
        .backend
        .clone()
        .run_assignment_gates(
            case.claim.clone(),
            case.worker.clone(),
            case.content.clone(),
        )
        .await
        .unwrap();
    assert!(replay.passed());
    let saved = fixture.store.process(&records[0].0).await.unwrap().unwrap();
    assert_eq!(saved.identity, process.identity);
    assert_eq!(saved.stage, process.stage);
    assert_eq!(saved.cleanup, process.cleanup);
    assert!(
        fixture
            .store
            .assignment_records("gate_execution", &case.claim.assignment_id, None, 10)
            .await
            .unwrap()
            .len()
            == 1
    );
    Box::pin(fixture.close()).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual startup failure leaves admin/config usable"]
async fn failed_native_qualification_disables_execution_without_disabling_configuration() {
    let fixture = Box::pin(Fixture::open()).await;
    let unavailable = fixture
        .backend
        .as_ref()
        .clone()
        .with_qualified_command_runner(Arc::new(
            ironloom_workers::sandbox::Runner::new(
                std::path::PathBuf::from(env!("CARGO_BIN_EXE_ironloom")),
                fixture.root.path().join("missing-sandbox-exec"),
            )
            .unwrap(),
        ))
        .await;
    let configuration = unavailable
        .configuration(fixture.session.clone(), Some(fixture.project.clone()))
        .await
        .unwrap();
    assert!(!configuration.execution_ready);
    assert!(!configuration.unmet_prerequisites.is_empty());
    let conversation = unavailable
        .create_conversation(
            fixture.session.clone(),
            decode(json!({
                "command_id":"qualification-failed-admin", "project_id":fixture.project
            })),
        )
        .await
        .unwrap();
    assert_eq!(&conversation.session.project_id, &fixture.project);
    Box::pin(fixture.close()).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual native commands retain paths after owner loss"]
async fn native_gate_owner_loss_never_commits_observational_cleanup_or_releases_paths() {
    let fixture = Box::pin(Fixture::open()).await;
    for expired in [false, true] {
        let name = if expired {
            "native-expired"
        } else {
            "native-lost"
        };
        let case = Box::pin(fixture.case(
            name,
            if expired {
                "printf running; sleep 0.5"
            } else {
                "printf running; sleep 30"
            },
            60_000,
            Duration::from_secs(90),
        ))
        .await;
        let backend = fixture.backend.clone();
        let claim = case.claim.clone();
        let worker = case.worker.clone();
        let content = case.content.clone();
        let running =
            tokio::spawn(async move { backend.run_assignment_gates(claim, worker, content).await });
        let key = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let records = fixture
                    .store
                    .assignment_records("gate_execution", &case.claim.assignment_id, None, 10)
                    .await
                    .unwrap();
                if let Some((key, _)) = records.first()
                    && fixture
                        .store
                        .process(key)
                        .await
                        .unwrap()
                        .is_some_and(|process| {
                            process.state
                                == ironloom_storage::postgres::processes::ProcessState::Running
                                && process.stage.is_some()
                        })
                {
                    break key.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("native gate never reached original durable running identity");
        if expired {
            let owned = PgPoolOptions::new()
                .max_connections(1)
                .connect_with(
                    fixture
                        .admin
                        .connect_options()
                        .as_ref()
                        .clone()
                        .database(&fixture.name),
                )
                .await
                .unwrap();
            sqlx::query("UPDATE ironloom.dispatch SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE assignment_id=$1")
                .bind(case.claim.assignment_id.as_str()).execute(&owned).await.unwrap();
            owned.close().await;
        } else {
            fixture.store.uncertain_claim(&case.claim).await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(10), running)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        let process = fixture.store.process(&key).await.unwrap().unwrap();
        assert_eq!(
            process.state,
            ironloom_storage::postgres::processes::ProcessState::Uncertain
        );
        assert_eq!(process.cleanup, None);
        assert!(process.identity.is_some() && process.stage.is_some());
        assert!(
            fixture
                .backend
                .clone()
                .run_assignment_gates(
                    case.claim.clone(),
                    case.worker.clone(),
                    case.content.clone()
                )
                .await
                .is_err()
        );
        assert!(
            fixture
                .store
                .claim_next(&fixture.node, &id(name), Duration::from_secs(30))
                .await
                .unwrap()
                .is_none()
        );
    }
    Box::pin(fixture.close()).await;
}

// Uses existing plan approval/delegation ports and the actual production helper. The wrapper
// counts execs only; it does not implement or replace the private launch/control protocol.
#[cfg(target_os = "linux")]
async fn prepared_command_recovery_case(fixture: &Fixture) -> (Case, WorkerId, ActorId) {
    let task = decode(
        json!({"task_id":"quiet-command","role_id":"product-manager","brief":"Run only the scoped command","write_files":["inspected.txt"],"write_directories":["command-owned"],"depends_on":[]}),
    );
    let mut case = Box::pin(fixture.case_with_tasks(
        "quiet-command",
        &["printf gate"],
        10000,
        CONFIRMED_OWNER_TTL,
        vec![task],
    ))
    .await;
    fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, case.content.freeze_revision)
        .await
        .unwrap();
    let run = fixture
        .store
        .get("assignment", &id(case.claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let conversation = ConversationId::new(run.body["conversation_id"].as_str().unwrap()).unwrap();
    let snapshot = fixture
        .backend
        .snapshot(fixture.session.clone(), conversation.clone())
        .await
        .unwrap();
    let conversation = snapshot.session.conversation_id.clone();
    let mut proposal = serde_json::to_value(snapshot.plan.as_ref().unwrap()).unwrap();
    proposal["revision"] = json!("2");
    proposal["allowed_permissions"] = json!(["workspace.write", "command.execute"]);
    fixture
        .backend
        .publish_plan(&case.claim, decode(proposal))
        .await
        .unwrap();
    let snapshot = fixture
        .backend
        .snapshot(fixture.session.clone(), conversation.clone())
        .await
        .unwrap();
    let plan = snapshot.plan.as_ref().unwrap();
    fixture.backend.command(fixture.session.clone(), decode(json!({"command_id":"approve-command-permission","project_id":fixture.project,"expected_revision":snapshot.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":fixture.session.operator_id}}}}))).await.unwrap();
    case.claim = fixture
        .store
        .claim_next(
            &fixture.node,
            &id("quiet-command-approved-owner"),
            CONFIRMED_OWNER_TTL,
        )
        .await
        .unwrap()
        .unwrap();
    let refreshed = fixture
        .backend
        .freeze_assignment_source(&case.claim, &case.worker)
        .await
        .unwrap();
    fixture
        .backend
        .resume_assignment_source(&case.claim, &case.worker, refreshed.revision)
        .await
        .unwrap();
    assert!(matches!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            case.worker.clone(),
            workflow_provider(json!({"action":"delegate_task","task_id":"quiet-command"}))
        ))
        .await
        .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let ironloom_runtime::backend::RoleStep::Delegated(worker) =
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            case.worker.clone(),
            BTreeMap::new(),
        ))
        .await
        .unwrap()
    else {
        panic!("genuine approved child required");
    };
    let workspace = fixture
        .backend
        .assignment_workspace(&case.claim, &worker)
        .await
        .unwrap();
    std::fs::create_dir(workspace.root().join("command-owned")).unwrap();
    // Preserve the exact launch counter while delegating all request/control/status behavior
    // to the existing production binary. Exec retains this actual original Child identity.
    let helper = format!(
        "#!/usr/bin/python3\nimport os,sys\nwith open(sys.argv[0]+'.launches','a') as f: f.write('launch\\n')\nhelper={}\nos.execv(helper,[helper]+sys.argv[1:])\n",
        serde_json::to_string(env!("CARGO_BIN_EXE_ironloom")).unwrap(),
    );
    std::fs::write(&fixture.helper, helper).unwrap();
    let providers = BTreeMap::from([(
        id("fixture"),
        Arc::new(WorkflowResponse {
            name: "command",
            arguments: json!({"argv":["/bin/sh","-c","printf cached-result; printf once >> command-owned/invocations"],"timeout_ms":"40000"}),
        }) as Arc<dyn ironloom_models::providers::Provider>,
    )]);
    assert!(matches!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            worker.clone(),
            providers
        ))
        .await
        .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    let dialog = fixture
        .store
        .get("role_dialog", &id(worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    let call = dialog.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
        .next_back()
        .unwrap()["tool_call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let key = id(&format!("command-{}-{call}", worker.as_str()));
    (case, worker, key)
}

#[cfg(target_os = "linux")]
async fn command_fixture_pool(fixture: &Fixture) -> sqlx::PgPool {
    let mut url = url::Url::parse(&std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap()).unwrap();
    url.set_path(&fixture.name);
    sqlx::PgPool::connect(url.as_str()).await.unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL and approved actual Linux command containment"]
async fn settled_original_command_reconstructs_result_after_cache_write_failure_without_relaunch() {
    let fixture = Box::pin(Fixture::open()).await;
    let (case, worker, key) = Box::pin(prepared_command_recovery_case(&fixture)).await;
    let pool = command_fixture_pool(&fixture).await;
    sqlx::raw_sql("CREATE FUNCTION ironloom.reject_command_cache_fixture() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture command cache write rejected'; END $$; CREATE TRIGGER reject_command_cache_fixture BEFORE INSERT OR UPDATE ON ironloom.records FOR EACH ROW WHEN (NEW.kind = 'command_outcome') EXECUTE FUNCTION ironloom.reject_command_cache_fixture()")
        .execute(&pool).await.unwrap();
    assert!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            worker.clone(),
            BTreeMap::new()
        ))
        .await
        .is_err()
    );
    let original = fixture.store.process(&key).await.unwrap().unwrap();
    assert!(original.settled());
    assert_eq!(
        original.facts.payload,
        Some(ironloom_core::CommandPayloadExit::Code { code: 0 })
    );
    assert!(
        fixture
            .store
            .get("command_outcome", &key)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.launches(), 1);
    sqlx::raw_sql("DROP TRIGGER reject_command_cache_fixture ON ironloom.records; DROP FUNCTION ironloom.reject_command_cache_fixture()")
        .execute(&pool).await.unwrap();
    assert!(matches!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            worker.clone(),
            BTreeMap::new()
        ))
        .await
        .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    let retained = fixture.store.process(&key).await.unwrap().unwrap();
    assert_eq!(retained.identity, original.identity);
    assert_eq!(retained.stage, original.stage);
    assert_eq!(retained.facts, original.facts);
    // The optional cache may remain absent: the exact result must reach actual durable dialog history.
    let delivered = last_task_result(&fixture, &worker).await;
    let content: Value = serde_json::from_str(delivered["content"].as_str().unwrap()).unwrap();
    assert_eq!(delivered["status"], "succeeded");
    assert_eq!(
        delivered["tool_call_id"],
        key.as_str()
            .strip_prefix(&format!("command-{}-", worker.as_str()))
            .unwrap()
    );
    assert_eq!(content["exit_code"], 0);
    assert_eq!(content["stdout"]["text"], "cached-result");
    assert_eq!(
        fixture.launches(),
        1,
        "result replay must not start a second helper"
    );
    assert_eq!(
        std::fs::read_to_string(
            case.source
                .parent()
                .unwrap()
                .join("command-owned/invocations")
        )
        .unwrap(),
        "once"
    );
    pool.close().await;
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual deferred commit failure with no child"]
async fn failed_initial_command_commit_retains_no_spawn_and_replays_without_launch() {
    let fixture = Box::pin(Fixture::open()).await;
    let (case, worker, key) = Box::pin(prepared_command_recovery_case(&fixture)).await;
    let pool = command_fixture_pool(&fixture).await;
    // Existing deferred-trigger fixture technique fails the actual COMMIT after intent/path
    // writes. This proves rollback recovery; it does not pretend to inject a lost response.
    sqlx::raw_sql("CREATE FUNCTION ironloom.reject_command_intent_fixture() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture command intent commit rejected'; END $$; CREATE CONSTRAINT TRIGGER reject_command_intent_fixture AFTER INSERT ON ironloom.processes DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION ironloom.reject_command_intent_fixture()")
        .execute(&pool).await.unwrap();
    assert!(
        Box::pin(fixture.backend.clone().advance_role(
            case.claim.clone(),
            worker.clone(),
            BTreeMap::new()
        ))
        .await
        .is_err()
    );
    assert!(fixture.store.process(&key).await.unwrap().is_none());
    let saved = fixture
        .store
        .get("command_outcome", &key)
        .await
        .unwrap()
        .unwrap();
    let content: Value = serde_json::from_str(saved.body["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["not_started"], true);
    assert!(content["payload"].is_null());
    assert_eq!(fixture.launches(), 0);
    let owned: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ironloom.file_owners WHERE operation_id=$1")
            .bind(key.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owned, 0);
    sqlx::raw_sql("DROP TRIGGER reject_command_intent_fixture ON ironloom.processes; DROP FUNCTION ironloom.reject_command_intent_fixture()")
        .execute(&pool).await.unwrap();
    assert!(matches!(
        Box::pin(
            fixture
                .backend
                .clone()
                .advance_role(case.claim.clone(), worker, BTreeMap::new())
        )
        .await
        .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    assert_eq!(
        fixture.launches(),
        0,
        "confirmed no-spawn replay must not launch a replacement"
    );
    pool.close().await;
    fixture.close().await;
}
