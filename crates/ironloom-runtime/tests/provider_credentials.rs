use ironloom_config::factory::ProviderEndpoint;
use ironloom_core::*;
use ironloom_models::{
    factory::{InferenceRequest, InferenceRequestData},
    providers::{AdapterError, InferenceStream, Provider, http::Credentials},
};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome, Permission},
    live::{Authority, AuthorizationError, Relationship},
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
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

#[derive(Default)]
struct Grants {
    deny_use: AtomicBool,
    deny_human: AtomicBool,
    deny_worker: AtomicBool,
}
impl Authority for Grants {
    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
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
struct HeldProvider {
    requests: mpsc::Sender<InferenceRequest>,
    streams: Mutex<BTreeMap<InferenceId, mpsc::Sender<WorkerEvent>>>,
}
impl Provider for HeldProvider {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        Box::pin(async move {
            let (sender, receiver) = mpsc::channel(1);
            self.streams
                .lock()
                .unwrap()
                .insert(request.inference_id.clone(), sender);
            self.requests
                .send(request)
                .await
                .map_err(|_| AdapterError::Interrupted)?;
            Ok(receiver)
        })
    }
    fn cancel(&self, id: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            self.streams.lock().unwrap().remove(&id);
            Ok(())
        })
    }
}
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
struct Case {
    project: ProjectId,
    endpoint: ProviderEndpoint,
    models: serde_json::Value,
    revision: Counter,
    request: InferenceRequest,
    claim: DispatchLease,
    task: tokio::task::JoinHandle<
        Result<ironloom_supervisor::response::CompletedResponse, ServiceError>,
    >,
}
struct Fixture {
    store: Store,
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    node: NodeId,
    root: tempfile::TempDir,
    credential: CredentialId,
    provider: Arc<HeldProvider>,
    requests: mpsc::Receiver<InferenceRequest>,
}
impl Fixture {
    async fn case(&mut self, name: &str) -> Case {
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
                "endpoints":[{"provider":"fixture","base":"https://provider.invalid/v1/","dialect":"responses","billing":"api_key","streaming":true,"tools":true,"stream_usage":true,"reasoning_efforts":[]}],
                "models":[{"profile_id":"fixture-profile","provider":"fixture","model_id":"inert-model","generation_controls":{"max_output_tokens":"128","max_duration_ms":"60000","repetition_window":"16"},"credential_id":self.credential,"billing":"api_key","engine":null,"device_bindings":[]}],
                "roles":[{"role_id":"product-manager","enabled":true,"model_profile_id":"fixture-profile","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"product-manager"}]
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
        let providers: BTreeMap<ActorId, Arc<dyn Provider>> =
            BTreeMap::from([(id("fixture"), self.provider.clone() as Arc<dyn Provider>)]);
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
            endpoint: configured.endpoints[0].clone(),
            models: serde_json::to_value(&configured.models).unwrap(),
            revision: configured.revision,
            request,
            claim,
            task,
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

#[tokio::test]
#[ignore = "requires fresh PostgreSQL IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL; held scripted responses only, no provider I/O"]
async fn exact_request_credentials_recheck_current_use_session_worker_endpoint_profile_and_dispatch()
 {
    let store =
        Store::connect(&std::env::var("IRONLOOM_PROVIDER_CREDENTIALS_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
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
            auth,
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
        .unwrap(),
    );
    let credential=backend.credential(session.clone(),serde_json::from_value(json!({"command_id":"create-provider-credential","credential_id":null,"expected_revision":"0","operation":"create",
        "label":"fixture-provider","secret":"inert fixture secret; never sent to a provider","grantee":null,"permissions":[],"revoke":false})).unwrap()).await.unwrap().unwrap().credential_id.clone();
    backend.configure(session.clone(),serde_json::from_value(json!({"command_id":"global-fixture-setup","project_id":null,"expected_revision":"1","changes":{
        "setup":{"lesson_handling":"project_only","delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}
    }})).unwrap()).await.unwrap();
    let (sender, requests) = mpsc::channel(4);
    let provider = Arc::new(HeldProvider {
        requests: sender,
        streams: Mutex::new(BTreeMap::new()),
    });
    let mut fixture = Fixture {
        store: store.clone(),
        backend: backend.clone(),
        session: session.clone(),
        node,
        root,
        credential,
        provider,
        requests,
    };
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
    callback.resolve(&live.request).await.unwrap();
    store
        .revoke_session(&session.session_id, &session.operator_id)
        .await
        .unwrap();
    assert!(callback.resolve(&live.request).await.is_err());
    // Release only these held scripted responses; EOF keeps uncertain ownership rather than faking stop.
    fixture.provider.streams.lock().unwrap().clear();
    for case in [live, endpoint_case, profile_case, fence_case] {
        let _ = tokio::time::timeout(Duration::from_secs(5), case.task)
            .await
            .unwrap();
    }
}
