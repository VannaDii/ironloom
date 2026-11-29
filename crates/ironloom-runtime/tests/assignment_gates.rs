//! Public required-gate lifecycle with actual PostgreSQL and scripted child processes, never model I/O.
use ironloom_core::*;
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorizationError, Relationship},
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
fn id(text: &str) -> ActorId {
    ActorId::new(text).unwrap()
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
#[derive(Default)]
struct Grants(AtomicBool);
impl Authority for Grants {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
            if self.0.load(Ordering::SeqCst) {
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
    store: Store,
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
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("scripted-gate-helper");
        std::fs::write(
            &helper,
            br#"#!/usr/bin/python3
import json,os,sys
r=json.loads(sys.stdin.buffer.readline())['launch']
assert r['paths']['write_files']==[] and r['paths']['write_directories']==[]
assert r['paths']['artifact_area'].startswith('validation/gate-')
with open(sys.argv[0]+'.launches','a') as f: f.write(json.dumps(r)+'\n')
read,write=os.pipe()
pid=os.fork()
if pid==0:
    os.close(0); os.close(write)
    if os.read(read,1)!=b'r': os._exit(1)
    os.close(read); os.chdir(r['worktree'])
    os.execve(r['command'][0],r['command'],{})
os.close(read)
print(json.dumps({'child-pid':pid}),flush=True)
if sys.stdin.buffer.read(1)!=b'r': os.kill(pid,9)
else:
    os.write(write,b'r')
    with open(sys.argv[0]+'.released','a') as f: f.write('released\n')
os.close(write)
_,status=os.waitpid(pid,0)
os._exit(os.waitstatus_to_exitcode(status) if os.WIFEXITED(status) else 1)
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let backend = Arc::new(
            FactoryBackend::new(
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
            .unwrap()
            .with_command_runner(Arc::new(
                ironloom_workers::sandbox::Runner::new(helper.clone(), "/usr/bin/bwrap".into())
                    .unwrap(),
            )),
        );
        let credential=backend.credential(session.clone(),decode(json!({"command_id":"credential","credential_id":null,"expected_revision":"0","operation":"create","label":"fixture","secret":{"type":"token","value":"inert fixture material"},"grantee":null,"permissions":[],"revoke":false}))).await.unwrap().unwrap().credential_id.clone();
        backend.configure(session.clone(),decode(json!({"command_id":"setup","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}}}))).await.unwrap();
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
        "roles":[{"role_id":"product-manager","enabled":true,"model_profile_id":"fixture","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"product-manager"}]
    }}))).await.unwrap();
        assert!(
            configured.execution_ready,
            "{:?}",
            configured.unmet_prerequisites
        );

        Self {
            backend,
            store,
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
        self.backend.publish_plan(&claim,decode(json!({"plan_id":format!("plan-{name}"),"revision":"1","project_id":self.project,"scope":"Check the exact inspected source","assumptions":[],"acceptance_criteria":["Only confirmed current checks are eligible"],"content_hash":"untrusted","model_assignments":["fixture"],"allowed_permissions":[]}))).await.unwrap();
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
    async fn released(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let found = std::fs::read_to_string(self.helper.with_extension("released"))
                    .map(|s| s.lines().count())
                    .unwrap_or(0);
                if found >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the original staged child must actually receive its one-shot release");
    }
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
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted process only, no host containment qualification"]
async fn original_gate_processes_drain_and_recheck_exact_policy_content_and_claim() {
    Box::pin(exercise()).await;
}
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
        .renew_claim(&held.claim, Duration::from_secs(30))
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
    fixture.grants.0.store(true, Ordering::SeqCst);
    assert!(running.await.unwrap().is_err());
    let (key, observed) = fixture.observation(&revoked).await;
    assert_eq!(observed.body["outcome"]["cancelled"], true);
    assert_eq!(observed.body["outcome"]["result"]["status"], "failed");
    assert_eq!(
        fixture.store.process(&key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Stopped
    );
    fixture.grants.0.store(false, Ordering::SeqCst);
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
    assert!(
        fixture
            .backend
            .clone()
            .run_assignment_gates(
                expired.claim.clone(),
                expired.worker.clone(),
                expired.content.clone()
            )
            .await
            .is_err()
    );
    let (_, observed) = fixture.observation(&expired).await;
    assert_eq!(observed.body["outcome"]["cancelled"], true);
    assert_eq!(observed.body["outcome"]["result"]["status"], "failed");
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

    let uncertain = Box::pin(fixture.case(
        "uncertain",
        "sleep 3 & exit 0",
        10_000,
        Duration::from_secs(30),
    ))
    .await;
    assert!(
        fixture
            .backend
            .clone()
            .run_assignment_gates(
                uncertain.claim.clone(),
                uncertain.worker.clone(),
                uncertain.content.clone()
            )
            .await
            .is_err()
    );
    let rows = fixture
        .store
        .assignment_records("gate_execution", &uncertain.claim.assignment_id, None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let (key, record) = &rows[0];
    assert!(
        record.body["outcome"].is_null(),
        "EOF with unresolved descendant output cannot publish a passing or failed confirmed result"
    );
    assert_eq!(
        fixture.store.process(key).await.unwrap().unwrap().state,
        ironloom_storage::postgres::processes::ProcessState::Uncertain
    );
    assert!(
        fixture
            .backend
            .clone()
            .run_assignment_gates(
                uncertain.claim.clone(),
                uncertain.worker.clone(),
                uncertain.content.clone()
            )
            .await
            .is_err()
    );
    assert_eq!(fixture.launches(), 7);
    // The scripted background sleeper performs no further work; let it exit before fixture cleanup.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    fixture.close().await;
}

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
