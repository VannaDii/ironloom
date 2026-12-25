use ironloom_core::*;
use ironloom_policy::live::{Authority, OpenFga, Relationship};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    authorization::LiveAuthority,
    backend::{BackendInfrastructure, FactoryBackend},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
use ironloom_test_support::{GrantHook, TestDatabase, TestOpenFga};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
struct UnavailableProjectSource {
    requests: std::sync::Mutex<Vec<ironloom_github::GitHubHttpRequest>>,
}
impl ironloom_github::GitHubTransport for UnavailableProjectSource {
    fn send(
        &self,
        request: ironloom_github::GitHubHttpRequest,
    ) -> ironloom_github::GitHubHttpResponse {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/repos/owner/repository");
        let private = request
            .headers
            .iter()
            .any(|(name, _)| name == "Authorization");
        self.requests.lock().unwrap().push(request);
        ironloom_github::GitHubHttpResponse {
            status: if private { 401 } else { 404 },
            body: "{\"message\":\"Not Found\"}".to_owned(),
        }
    }
}
struct ProjectGrantFixture {
    inner: Arc<LiveAuthority>,
    lose_next: std::sync::atomic::AtomicBool,
    calls: std::sync::atomic::AtomicUsize,
}
impl Authority for ProjectGrantFixture {
    fn check(
        &self,
        request: ironloom_policy::factory::AuthorityCheck,
    ) -> BoxFuture<'_, ironloom_policy::factory::AuthorizationOutcome> {
        self.inner.check(request)
    }
    fn write(
        &self,
        writes: Vec<Relationship>,
        deletes: Vec<Relationship>,
    ) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.write(writes, deletes).await?;
            if self
                .lose_next
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(ironloom_policy::live::AuthorizationError::Unavailable);
            }
            Ok(())
        })
    }
    fn bootstrap(
        &self,
        operator: OperatorId,
    ) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        self.inner.bootstrap(operator)
    }
}
fn id(text: &str) -> ActorId {
    ActorId::new(text).unwrap()
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
async fn authorized_catalog_paginates_past_private_projects_and_survives_missing_mounts() {
    let database = TestDatabase::create().await;
    let openfga = TestOpenFga::start(GrantHook::Installed).await;
    let store = Store::connect(&database.url()).await.unwrap();
    let installation = id(&format!("projects-{}", uuid::Uuid::new_v4()));
    store
        .initialize(&installation, b"projects-fixture-token")
        .await
        .unwrap();
    let authority = Arc::new(ProjectGrantFixture {
        inner: Arc::new(
            LiveAuthority::open(store.clone(), OpenFga::new(openfga.url(), None).unwrap())
                .await
                .unwrap(),
        ),
        lose_next: std::sync::atomic::AtomicBool::new(false),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[8; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let alice = auth
        .register(
            serde_json::from_value(
                json!({"username":"projects-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("projects-fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        alice.session.clone(),
        serde_json::from_value(json!({"token":"projects-fixture-token"})).unwrap(),
    )
    .await
    .unwrap();
    let bob = auth
        .register(
            serde_json::from_value(
                json!({"username":"projects-member","password":"fixture-password-only"}),
            )
            .unwrap(),
            Some(alice.session.clone()),
            None,
        )
        .await
        .unwrap();

    let root = tempfile::tempdir().unwrap();
    let node = NodeId::new("catalog-node").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new(installation.as_str()).unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("catalog-host").unwrap(),
                approved_by: alice.session.operator_id.clone(),
                public_key: id("fixture-public-key"),
                key_access_ref: CredentialId::new("fixture-key-reference").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let source = Arc::new(UnavailableProjectSource {
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: node.clone(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: root.path().into(),
        },
    )
    .await
    .unwrap()
    .with_project_github(source.clone());
    assert!(matches!(Arc::new(backend.clone()).create_project(alice.session.clone(), serde_json::from_value(json!({"command_id":"missing-git-identity","name":"Must not create without attribution","repository":null,"source_credential_id":null})).unwrap()).await, Err(ServiceError::Unavailable)));
    assert!(store.project_page(None, 101).await.unwrap().is_empty());
    backend.configure(alice.session.clone(), serde_json::from_value(json!({"command_id":"project-git-setup","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","git_identity":{"name":"Project Operator","email":"operator@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}}})).unwrap()).await.unwrap();
    let visible = ProjectId::new("visible").unwrap();
    let other = ProjectId::new("other-visible").unwrap();
    // Over one storage page of newer private projects must not exhaust the authorized page early.
    for text in [visible.as_str(), other.as_str()]
        .into_iter()
        .map(str::to_owned)
        .chain((0..101).map(|index| format!("private-{index:03}")))
    {
        let project = ProjectId::new(&text).unwrap();
        let owner = if text.starts_with("private") {
            &alice.session.operator_id
        } else {
            &bob.session.operator_id
        };
        let Operation::Write(mut batch) = store
            .begin(
                owner,
                &CommandId::new(format!("create-{text}")).unwrap(),
                &json!({"project":project}),
                &id(&text),
            )
            .await
            .unwrap()
        else {
            panic!("new project")
        };
        batch
            .create_project(&project, &text, Some(&id(node.as_str())))
            .await
            .unwrap();
        (*batch).commit(&json!({"created":true})).await.unwrap();
        authority
            .write(
                vec![
                    Relationship::new(
                        format!("operator:{}", owner.as_str()),
                        "owner",
                        format!("project:{text}"),
                    )
                    .unwrap(),
                ],
                vec![],
            )
            .await
            .unwrap();
    }
    let query = |after, limit| {
        ProjectQuery::new(ProjectQueryData {
            after,
            limit: Counter::new(limit),
        })
        .unwrap()
    };
    let page = backend
        .projects(bob.session.clone(), query(None, 1))
        .await
        .unwrap();
    assert_eq!(page.projects.len(), 1);
    assert_eq!(page.projects[0].project_id, other);
    assert_eq!(page.projects[0].storage, ProjectStorageState::Unavailable);
    let cursor = page.next_after.clone().unwrap();
    let page = backend
        .projects(bob.session.clone(), query(Some(cursor), 1))
        .await
        .unwrap();
    assert_eq!(page.projects[0].project_id, visible);
    assert!(page.next_after.is_none());
    // Initial administrators do not silently see the other account's private projects.
    let page = backend
        .projects(alice.session.clone(), query(None, 100))
        .await
        .unwrap();
    assert_eq!(page.projects.len(), 100);
    assert!(
        page.projects
            .iter()
            .all(|project| project.project_id.as_str().starts_with("private"))
    );
    assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    let repository = root.path().join(visible.as_str()).join("repository");
    std::fs::create_dir_all(&repository).unwrap();
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--quiet", "--initial-branch=main"])
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    let page = backend
        .projects(bob.session.clone(), query(None, 10))
        .await
        .unwrap();
    assert_eq!(
        page.projects
            .iter()
            .find(|project| project.project_id == visible)
            .unwrap()
            .storage,
        ProjectStorageState::Available
    );
    std::fs::rename(
        repository.parent().unwrap(),
        root.path().join("detached-volume"),
    )
    .unwrap();
    let page = backend
        .projects(bob.session.clone(), query(None, 10))
        .await
        .unwrap();
    assert_eq!(page.projects.len(), 2);
    assert!(
        page.projects
            .iter()
            .all(|project| project.storage == ProjectStorageState::Unavailable)
    );
    assert!(
        !root.path().join(visible.as_str()).exists(),
        "missing storage must not be recreated"
    );
    authority
        .write(
            vec![],
            vec![
                Relationship::new(
                    format!("operator:{}", bob.session.operator_id.as_str()),
                    "owner",
                    format!("project:{}", other.as_str()),
                )
                .unwrap(),
            ],
        )
        .await
        .unwrap();
    let page = backend
        .projects(bob.session.clone(), query(None, 10))
        .await
        .unwrap();
    assert_eq!(page.projects.len(), 1);
    assert_eq!(page.projects[0].project_id, visible);
    let app = axum::Router::new().nest(
        "/factory",
        ironloom_runtime::http::factory::router(
            ironloom_runtime::http::factory::FactoryTransport::new(
                Arc::new(backend.clone()),
                ironloom_runtime::http::auth::AuthTransport::new(
                    auth.clone(),
                    "http://localhost/factory/",
                )
                .unwrap(),
            ),
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/factory/api/v1/projects",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let response = client
        .get(&endpoint)
        .query(&[("limit", "10")])
        .header("cookie", format!("ironloom_session={}", bob.cookie_token()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let page: ProjectPage = response.json().await.unwrap();
    assert_eq!(page.projects.len(), 1);
    assert_eq!(page.projects[0].project_id, visible);
    assert_eq!(
        client
            .get(&endpoint)
            .query(&[("limit", "0")])
            .header("cookie", format!("ironloom_session={}", bob.cookie_token()))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        client
            .get(&endpoint)
            .query(&[("limit", "10")])
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    local_creation_http_cases(
        &database,
        (&backend, &authority, &store, &installation, &source, &auth),
        root.path(),
        (&alice, &bob),
        &endpoint,
        &client,
    )
    .await;
    server.abort();
    let _ = server.await;
    auth.logout(bob.session.clone()).await.unwrap();
    assert!(matches!(
        backend.projects(bob.session.clone(), query(None, 10)).await,
        Err(ServiceError::Authentication(_))
    ));
    store.close().await;
}

fn local_creation_http_cases<'a>(
    database: &'a TestDatabase,
    service: (
        &'a FactoryBackend,
        &'a Arc<ProjectGrantFixture>,
        &'a Store,
        &'a ActorId,
        &'a UnavailableProjectSource,
        &'a Arc<AuthenticationBackend>,
    ),
    root: &'a std::path::Path,
    accounts: (
        &'a ironloom_runtime::authentication::SessionGrant,
        &'a ironloom_runtime::authentication::SessionGrant,
    ),
    endpoint: &'a str,
    client: &'a reqwest::Client,
) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let (backend, authority, store, installation, source, authentication) = service;
        let (admin, creator) = accounts;
        let request = json!({"command_id":"actual-create-local","name":"Actual creator-owned HTTP project","repository":null,"source_credential_id":null});
        let post = |path: &str, account: &ironloom_runtime::authentication::SessionGrant| {
            client
                .post(path)
                .header(
                    "cookie",
                    format!("ironloom_session={}", account.cookie_token()),
                )
                .header("origin", "http://localhost")
                .header("x-ironloom-csrf", account.csrf_token())
        };
        assert_eq!(
            post(endpoint, creator)
                .json(&request)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "project ownership elsewhere is not installation create authority"
        );
        let installation_operator = Relationship::new(
            format!("operator:{}", creator.session.operator_id.as_str()),
            "operator",
            format!("installation:{}", installation.as_str()),
        )
        .unwrap();
        authority
            .write(vec![installation_operator.clone()], vec![])
            .await
            .unwrap();
        assert_eq!(
            client
                .post(endpoint)
                .header(
                    "cookie",
                    format!("ironloom_session={}", creator.cookie_token())
                )
                .json(&request)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "project writes retain the existing CSRF boundary"
        );
        let response = post(endpoint, creator).json(&request).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let created: ProjectSummary = response.json().await.unwrap();
        assert_eq!(created.owner, creator.session.operator_id);
        assert_eq!(created.name, request["name"].as_str().unwrap());
        assert_eq!(created.storage, ProjectStorageState::Available);
        assert!(
            created
                .permissions
                .contains(&ironloom_policy::factory::Permission::Manage)
        );
        let repository = root.join(created.project_id.as_str()).join("repository");
        assert!(repository.join(".git").is_dir());
        let git = |args: &[&str]| {
            let result = std::process::Command::new("/usr/bin/git")
                .arg("-C")
                .arg(&repository)
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success());
            result.stdout
        };
        let baseline = git(&["rev-parse", "HEAD"]);
        assert_eq!(git(&["show", "-s", "--format=%an <%ae>%n%cn <%ce>", "HEAD"]), b"Project Operator <operator@example.invalid>\nProject Operator <operator@example.invalid>\n");
        assert_eq!(git(&["rev-list", "--count", "HEAD"]), b"1\n");
        assert!(git(&["ls-tree", "-r", "HEAD"]).is_empty());
        let original_creation = store
            .get("project_creation", &id(created.project_id.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            original_creation.body["native"]["identity"]["name"],
            "Project Operator"
        );
        assert!(
            !original_creation.body["native"]["date"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        std::fs::write(
            repository.join("kept-dirty.txt"),
            b"creator work survives replay",
        )
        .unwrap();
        let replay: ProjectSummary = post(endpoint, creator)
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(replay.project_id, created.project_id);
        assert_eq!(git(&["rev-parse", "HEAD"]), baseline);
        assert_eq!(
            store
                .get("project_creation", &id(created.project_id.as_str()))
                .await
                .unwrap()
                .unwrap()
                .body,
            original_creation.body
        );
        assert_eq!(
            std::fs::read(repository.join("kept-dirty.txt")).unwrap(),
            b"creator work survives replay"
        );
        let mut changed = request.clone();
        changed["name"] = json!("Different payload for the same command");
        assert_eq!(
            post(endpoint, creator)
                .json(&changed)
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        let metadata = store
            .project_metadata(&created.project_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(metadata.owner, creator.session.operator_id);
        assert_eq!(metadata.name, created.name);
        let query = ProjectQuery::new(ProjectQueryData {
            after: None,
            limit: Counter::new(100),
        })
        .unwrap();
        assert!(
            !backend
                .projects(admin.session.clone(), query.clone())
                .await
                .unwrap()
                .projects
                .iter()
                .any(|project| project.project_id == created.project_id),
            "administrator status must not reveal another creator's private project"
        );
        let self_grant = format!("{endpoint}/{}/self-grant", created.project_id.as_str());
        assert_eq!(
            post(&self_grant, creator)
                .json("creator-cannot-self-grant-admin")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let granted: ProjectSummary = post(&self_grant, admin)
            .json("explicit-private-admin-view")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(granted.project_id, created.project_id);
        assert!(
            granted
                .permissions
                .contains(&ironloom_policy::factory::Permission::View)
        );
        assert!(
            !granted
                .permissions
                .contains(&ironloom_policy::factory::Permission::Operate)
        );
        assert!(
            !granted
                .permissions
                .contains(&ironloom_policy::factory::Permission::Approve)
        );
        assert!(
            !granted
                .permissions
                .contains(&ironloom_policy::factory::Permission::Manage)
        );
        let again: ProjectSummary = post(&self_grant, admin)
            .json("explicit-private-admin-view")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(again.project_id, created.project_id);
        assert!(
            backend
                .projects(admin.session.clone(), query.clone())
                .await
                .unwrap()
                .projects
                .iter()
                .any(|project| project.project_id == created.project_id)
        );
        grant_delta_cases::revoked_viewer_is_not_replayed(
            backend,
            authority,
            installation,
            &created.project_id,
            admin,
            creator,
        )
        .await;
        grant_delta_cases::single_connection_self_grant(
            database,
            authentication,
            authority,
            root,
            &created.project_id,
            admin,
        )
        .await;
        assert_eq!(
            backend.recover_grants().await.unwrap(),
            0,
            "successful owner and explicit viewer projections consume their durable outbox"
        );

        // Reject the admission UPDATE after durable metadata, before any transport or native effect.
        let interrupted = json!({"command_id":"create-grant-failure","name":"Original grant failure project","repository":null,"source_credential_id":null});
        grant_delta_cases::reject_admission(database, true).await;
        let calls_before = authority.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            post(endpoint, creator)
                .json(&interrupted)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        grant_delta_cases::reject_admission(database, false).await;
        assert_eq!(
            authority.calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_before,
            "rejected admission proves no grant transport was sent"
        );
        let pending = store
            .project_page(None, 101)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.name == "Original grant failure project")
            .unwrap();
        assert_eq!(pending.owner, creator.session.operator_id);
        let original_path = root.join(pending.project.as_str()).join("repository");
        assert!(
            !original_path.exists(),
            "grant failure must precede native effects"
        );
        let native_before = store
            .get("project_native", &id(pending.project.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(native_before.body["phase"], "never_started");
        assert!(native_before.body["claim"].is_null());
        let before_unrelated = backend
            .configuration(admin.session.clone(), None)
            .await
            .unwrap();
        let mut unrelated_setup =
            serde_json::to_value(before_unrelated.setup.as_ref().unwrap()).unwrap();
        unrelated_setup["publish_branch"] = json!(true);
        let after_unrelated = backend.configure(admin.session.clone(), serde_json::from_value(json!({"command_id":"project-before-native-unrelated","project_id":null,"expected_revision":before_unrelated.revision,"changes":{"setup":unrelated_setup}})).unwrap()).await.unwrap();
        assert_eq!(
            after_unrelated.git_identity_revision,
            before_unrelated.git_identity_revision
        );
        assert_eq!(backend.recover_grants().await.unwrap(), 1);
        let recovered = post(endpoint, creator)
            .json(&interrupted)
            .send()
            .await
            .unwrap();
        assert_eq!(
            recovered.status(),
            200,
            "same command must finish its positively never-started native operation"
        );
        let recovered: ProjectSummary = recovered.json().await.unwrap();
        assert_eq!(recovered.project_id, pending.project);
        assert!(original_path.join(".git").is_dir());
        let native_after = store
            .get("project_native", &id(pending.project.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(native_after.body["phase"], "observed");
        assert_eq!(
            native_after.body["identity"],
            native_before.body["identity"]
        );
        assert_eq!(native_after.body["claim"]["fence"], "1");
        let again = post(endpoint, creator)
            .json(&interrupted)
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), 200);
        let again: ProjectSummary = again.json().await.unwrap();
        assert_eq!(again.project_id, pending.project);
        assert_eq!(
            store
                .get("project_native", &id(pending.project.as_str()))
                .await
                .unwrap()
                .unwrap()
                .revision,
            native_after.revision
        );
        assert_eq!(
            store
                .project_page(None, 101)
                .await
                .unwrap()
                .iter()
                .filter(|row| row.name == "Original grant failure project")
                .count(),
            1
        );
        // A positively never-started operation cannot adopt an identity changed A→B→A.
        let turnover = json!({"command_id":"create-identity-turnover","name":"Identity-bound pending project","repository":null,"source_credential_id":null});
        grant_delta_cases::reject_admission(database, true).await;
        let calls_before = authority.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            post(endpoint, creator)
                .json(&turnover)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        grant_delta_cases::reject_admission(database, false).await;
        assert_eq!(
            authority.calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_before,
            "rejected admission proves no grant transport was sent"
        );
        let pending_identity = store
            .project_page(None, 101)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.name == "Identity-bound pending project")
            .unwrap();
        let pending_original = store
            .get("project_creation", &id(pending_identity.project.as_str()))
            .await
            .unwrap()
            .unwrap();
        let initial = backend
            .configuration(admin.session.clone(), None)
            .await
            .unwrap();
        let mut setup = serde_json::to_value(initial.setup.as_ref().unwrap()).unwrap();
        setup["publish_branch"] = json!(true);
        let unchanged = backend.configure(admin.session.clone(), serde_json::from_value(json!({"command_id":"project-unrelated-setup","project_id":null,"expected_revision":initial.revision,"changes":{"setup":setup}})).unwrap()).await.unwrap();
        assert_eq!(
            unchanged.git_identity_revision,
            initial.git_identity_revision
        );
        let mut revision = unchanged.revision;
        for (command, identity) in [
            (
                "project-identity-change",
                json!({"name":"Later Operator","email":"later@example.invalid"}),
            ),
            (
                "project-identity-restore",
                json!({"name":"Project Operator","email":"operator@example.invalid"}),
            ),
        ] {
            setup["git_identity"] = identity;
            let current = backend.configure(admin.session.clone(), serde_json::from_value(json!({"command_id":command,"project_id":null,"expected_revision":revision,"changes":{"setup":setup}})).unwrap()).await.unwrap();
            revision = current.revision;
            assert_ne!(current.git_identity_revision, initial.git_identity_revision);
            // Already-observed operations retain their original attribution/date and dirty bytes.
            assert_eq!(
                post(endpoint, creator)
                    .json(&request)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                200
            );
            assert_eq!(git(&["rev-parse", "HEAD"]), baseline);
        }
        backend.recover_grants().await.unwrap();
        assert_eq!(
            post(endpoint, creator)
                .json(&turnover)
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
        assert!(!root.join(pending_identity.project.as_str()).exists());
        assert_eq!(
            store
                .get("project_creation", &id(pending_identity.project.as_str()))
                .await
                .unwrap()
                .unwrap()
                .body,
            pending_original.body
        );
        assert_eq!(
            store
                .get("project_native", &id(pending_identity.project.as_str()))
                .await
                .unwrap()
                .unwrap()
                .body["phase"],
            "never_started"
        );
        assert_eq!(
            store
                .get("project_creation", &id(created.project_id.as_str()))
                .await
                .unwrap()
                .unwrap()
                .body,
            original_creation.body
        );
        // A later admitted attempt encountering retained partial state must never recreate it.
        let partial_request = json!({"command_id":"create-partial-admission","name":"Retained admitted partial project","repository":null,"source_credential_id":null});
        grant_delta_cases::reject_admission(database, true).await;
        let calls_before = authority.calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            post(endpoint, creator)
                .json(&partial_request)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        grant_delta_cases::reject_admission(database, false).await;
        assert_eq!(
            authority.calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_before,
            "rejected admission proves no grant transport was sent"
        );
        let partial = store
            .project_page(None, 101)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.name == "Retained admitted partial project")
            .unwrap();
        assert_eq!(backend.recover_grants().await.unwrap(), 1);
        let retained = root.join(partial.project.as_str());
        std::fs::create_dir(&retained).unwrap();
        std::fs::write(retained.join("retained"), b"partial original state").unwrap();
        assert_eq!(
            post(endpoint, creator)
                .json(&partial_request)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        let admitted = store
            .get("project_native", &id(partial.project.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted.body["phase"], "started");
        let identity: ironloom_storage::postgres::project_native::ProjectNativeIdentity =
            serde_json::from_value(admitted.body["identity"].clone()).unwrap();
        let claim: ironloom_storage::postgres::project_native::ProjectNativeClaim =
            serde_json::from_value(admitted.body["claim"].clone()).unwrap();
        let held = match store
            .begin(
                &creator.session.operator_id,
                &CommandId::new("hold-original-native-scope").unwrap(),
                &json!({"fixture":"original native Git scope"}),
                &id(&format!("project-git:{}", partial.project.as_str())),
            )
            .await
            .unwrap()
        {
            Operation::Write(batch) => batch,
            _ => panic!("fresh fixture lock"),
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.renew_project_native_claim(
                &identity,
                &claim,
                std::time::Duration::from_secs(120),
            ),
        )
        .await
        .expect("renewal must not wait for the I/O project advisory lock")
        .unwrap();
        let renewed = store.project_native_state(&identity).await.unwrap();
        assert_eq!(renewed.claim.as_ref().unwrap().attempt, claim.attempt);
        assert_eq!(renewed.claim.as_ref().unwrap().fence, claim.fence);
        assert!(renewed.claim.as_ref().unwrap().expires_at_ms > claim.expires_at_ms);
        let mut foreign = claim.clone();
        foreign.attempt = id("foreign-native-attempt");
        assert!(
            store
                .renew_project_native_claim(
                    &identity,
                    &foreign,
                    std::time::Duration::from_secs(120)
                )
                .await
                .is_err()
        );
        drop(held);
        store
            .renew_project_native_claim(&identity, &claim, std::time::Duration::from_millis(200))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(
            store
                .renew_project_native_claim(&identity, &claim, std::time::Duration::from_secs(60))
                .await
                .is_err(),
            "expired Started claims cannot be resurrected or initialize replacements"
        );
        let admitted = store
            .get("project_native", &id(partial.project.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert!(!retained.join("repository").exists());
        assert_eq!(
            post(endpoint, creator)
                .json(&partial_request)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        assert_eq!(
            std::fs::read(retained.join("retained")).unwrap(),
            b"partial original state"
        );
        assert!(
            !retained.join("repository").exists(),
            "absent repository never proves non-admission"
        );
        assert_eq!(
            store
                .get("project_native", &id(partial.project.as_str()))
                .await
                .unwrap()
                .unwrap()
                .revision,
            admitted.revision
        );
        let ids = backend
            .projects(creator.session.clone(), query.clone())
            .await
            .unwrap()
            .projects
            .iter()
            .map(|project| project.project_id.clone())
            .collect::<Vec<_>>();
        let remote = json!({"command_id":"not-an-import","name":"Must not pretend to be a GitHub checkout","repository":"owner/repository","source_credential_id":null});
        assert_eq!(
            post(endpoint, creator)
                .json(&remote)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        let mut denied = remote.clone();
        denied["source_credential_id"] = json!("private-ungranted-source");
        assert_eq!(
            post(endpoint, creator)
                .json(&denied)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let secret = backend.credential(admin.session.clone(), serde_json::from_value(json!({"command_id":"project-source-token","credential_id":null,"expected_revision":"0","operation":"create","label":"project-source","secret":{"type":"token","value":"private-project-fixture-token"},"grantee":null,"permissions":[],"revoke":false})).unwrap()).await.unwrap().unwrap();
        let shared = backend.credential(admin.session.clone(), serde_json::from_value(json!({"command_id":"project-source-share","credential_id":secret.credential_id,"expected_revision":secret.revision,"operation":"share","label":null,"secret":null,"grantee":creator.session.operator_id,"permissions":["use_credential"],"revoke":false})).unwrap()).await.unwrap().unwrap();
        let mut private = remote.clone();
        private["command_id"] = json!("explicit-private-source");
        private["source_credential_id"] = json!(secret.credential_id);
        let before = source.requests.lock().unwrap().len();
        assert_eq!(
            post(endpoint, creator)
                .json(&private)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        {
            let requests = source.requests.lock().unwrap();
            assert_eq!(
                requests.len(),
                before + 1,
                "failed explicit private auth never retries anonymously"
            );
            assert!(
                requests
                    .last()
                    .unwrap()
                    .headers
                    .iter()
                    .any(|(name, value)| name == "Authorization"
                        && value == "Bearer private-project-fixture-token")
            );
        }
        backend.credential(admin.session.clone(), serde_json::from_value(json!({"command_id":"project-source-revoke","credential_id":secret.credential_id,"expected_revision":shared.revision,"operation":"share","label":null,"secret":null,"grantee":creator.session.operator_id,"permissions":["use_credential"],"revoke":true})).unwrap()).await.unwrap();
        private["command_id"] = json!("revoked-private-source");
        assert_eq!(
            post(endpoint, creator)
                .json(&private)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            source.requests.lock().unwrap().len(),
            before + 1,
            "revoked credential must not reach the source transport"
        );
        assert_eq!(
            backend
                .projects(creator.session.clone(), query.clone())
                .await
                .unwrap()
                .projects
                .iter()
                .map(|project| project.project_id.clone())
                .collect::<Vec<_>>(),
            ids,
            "unsupported or unauthorized source inputs must create no project metadata"
        );
        assert_eq!(
            std::fs::read(repository.join("kept-dirty.txt")).unwrap(),
            b"creator work survives replay"
        );
        authority
            .write(vec![], vec![installation_operator.clone()])
            .await
            .unwrap();
        assert_eq!(
            post(endpoint, creator)
                .json(&request)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "a durable creation receipt is not current create authority"
        );
        authority
            .write(vec![installation_operator], vec![])
            .await
            .unwrap();
        let displaced = root.with_extension("fixture-unmounted");
        std::fs::rename(root, &displaced).unwrap();
        let missing = json!({"command_id":"missing-original-root","name":"Root must already exist","repository":null,"source_credential_id":null});
        let failure = post(endpoint, creator)
            .json(&missing)
            .send()
            .await
            .unwrap()
            .status();
        std::fs::rename(&displaced, root).unwrap();
        assert_eq!(failure, 503);
        assert_eq!(
            backend
                .projects(creator.session.clone(), query)
                .await
                .unwrap()
                .projects
                .iter()
                .map(|project| project.project_id.clone())
                .collect::<Vec<_>>(),
            ids,
            "a missing configured root is not recreated and creates no metadata"
        );
        grant_delta_cases::unknown_owner_blocks_new_grants(
            backend, authority, store, root, creator, admin,
        )
        .await;
    })
}

#[path = "factory_projects/grant_delta_cases.rs"]
mod grant_delta_cases;
