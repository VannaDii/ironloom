use ironloom_core::*;
use ironloom_policy::factory::{AuthorityCheck, AuthorizationOutcome};
use ironloom_policy::live::{Authority, AuthorizationError, OpenFga, Relationship};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    authorization::LiveAuthority,
    backend::{BackendInfrastructure, FactoryBackend},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{
        Store,
        changes::{CHANGE_PAGE_LIMIT, ChangeCursor, ChangeScope},
    },
    secrets::SecretCipher,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct InterruptedGrants {
    inner: Arc<LiveAuthority>,
    fail: AtomicBool,
}
impl Authority for InterruptedGrants {
    fn check(&self, request: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        self.inner.check(request)
    }
    fn write(
        &self,
        writes: Vec<Relationship>,
        deletes: Vec<Relationship>,
    ) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async move {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(AuthorizationError::Unavailable);
            }
            self.inner.write(writes, deletes).await
        })
    }
    fn bootstrap(&self, operator: OperatorId) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        self.inner.bootstrap(operator)
    }
}
fn request(
    command: &str,
    id: Option<&CredentialId>,
    revision: u64,
    operation: &str,
    extra: serde_json::Value,
) -> CredentialCommand {
    let mut value = json!({"command_id":command,"credential_id":id,"expected_revision":revision.to_string(),"operation":operation,"label":null,"secret":null,"grantee":null,"permissions":[],"revoke":false});
    value
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}
#[tokio::test]
#[ignore = "requires fresh IRONLOOM_CREDENTIALS_TEST_DATABASE_URL and PostgreSQL-backed IRONLOOM_TEST_OPENFGA_URL"]
async fn private_credentials_recover_grants_and_keep_use_replace_share_delete_distinct() {
    let store = Store::connect(&std::env::var("IRONLOOM_CREDENTIALS_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let installation = ActorId::new(format!("credentials-{}", uuid::Uuid::new_v4())).unwrap();
    store
        .initialize(&installation, b"fixture-token")
        .await
        .unwrap();
    let live = Arc::new(
        LiveAuthority::open(
            store.clone(),
            OpenFga::new(std::env::var("IRONLOOM_TEST_OPENFGA_URL").unwrap(), None).unwrap(),
        )
        .await
        .unwrap(),
    );
    let authority = Arc::new(InterruptedGrants {
        inner: live,
        fail: AtomicBool::new(false),
    });
    let cipher = SecretCipher::new(&[9; 32]);
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            cipher.clone(),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let alice = auth
        .register(
            serde_json::from_value(
                json!({"username":"credential-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        alice.session.clone(),
        serde_json::from_value(json!({"token":"fixture-token"})).unwrap(),
    )
    .await
    .unwrap();
    let bob = auth
        .register(
            serde_json::from_value(
                json!({"username":"credential-member","password":"fixture-password-only"}),
            )
            .unwrap(),
            Some(alice.session.clone()),
            None,
        )
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let infrastructure = BackendInfrastructure {
        node_id: NodeId::new("credential-node").unwrap(),
        providers: BTreeSet::new(),
        engines: vec![],
        devices: vec![],
        sandbox_available: false,
        projects_root: root.path().into(),
    };
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        infrastructure.clone(),
    )
    .await
    .unwrap();
    let scope = ChangeScope::Installation(InstallationId::new(installation.as_str()).unwrap());
    let cursor = ChangeCursor { scope, sequence: 0 };
    let initial_changes = store
        .changes(&cursor, CHANGE_PAGE_LIMIT)
        .await
        .unwrap()
        .len();
    let create = request(
        "create-private",
        None,
        0,
        "create",
        json!({"label":"private-source","secret":{"type":"token","value":"private-fixture-secret"}}),
    );
    // PostgreSQL commits before an interrupted external grant write. Retrying recovers that exact ID.
    authority.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        backend
            .credential(alice.session.clone(), create.clone())
            .await,
        Err(ServiceError::Unavailable)
    ));
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        initial_changes + 1,
        "credential metadata and its event commit even if external grant projection fails"
    );
    assert!(
        backend
            .credentials(bob.session.clone())
            .await
            .unwrap()
            .is_empty()
    );
    let restarted = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        infrastructure,
    )
    .await
    .unwrap();
    assert_eq!(restarted.recover_grants().await.unwrap(), 1);
    let current = restarted
        .credential(alice.session.clone(), create.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        initial_changes + 1,
        "exact command replay does not publish another credential change"
    );
    let id = current.credential_id.clone();
    assert_eq!(current.revision.get(), 1);
    assert_eq!(current.owner, alice.session.operator_id);
    assert_eq!(current.permissions.len(), 5);
    assert_eq!(
        restarted
            .credentials(alice.session.clone())
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        restarted
            .credentials(bob.session.clone())
            .await
            .unwrap()
            .is_empty()
    );
    restarted
        .configure(
            alice.session.clone(),
            serde_json::from_value(json!({
                "command_id":"bind-source-account","project_id":null,"expected_revision":"1",
                "changes":{"source_accounts":[
                    {"host":"huggingface","access":{"type":"credential","credential_id":id}},
                    {"host":"modelscope","access":{"type":"anonymous"}},
            {"host":"kaggle","access":{"type":"anonymous"}}
                ]}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let host = ActorId::new("huggingface").unwrap();
    let source = restarted
        .source_access(&alice.session, None, &host)
        .await
        .unwrap();
    let source_request = reqwest::Client::new()
        .get("https://huggingface.co/api/models/fixture/model")
        .header("x-fixture-header", "preserved");
    let authorized = source
        .credentials
        .authorize(source.hub, source_request)
        .await
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        authorized.headers()[reqwest::header::AUTHORIZATION],
        "Bearer private-fixture-secret"
    );
    assert_eq!(authorized.headers()["x-fixture-header"], "preserved");
    for target in [
        "https://unapproved.example.test/",
        "http://huggingface.co/",
        "https://huggingface.co:444/",
    ] {
        assert!(
            source
                .credentials
                .authorize(source.hub, reqwest::Client::new().get(target))
                .await
                .is_err()
        );
    }
    assert!(
        source
            .credentials
            .authorize(
                ironloom_models::sources::hubs::Hub::ModelScope,
                reqwest::Client::new().get("https://modelscope.cn/")
            )
            .await
            .is_err()
    );
    let anonymous = restarted
        .source_access(&alice.session, None, &ActorId::new("modelscope").unwrap())
        .await
        .unwrap();
    assert!(
        !anonymous
            .credentials
            .authorize(
                anonymous.hub,
                reqwest::Client::new().get("https://modelscope.cn/api/v1/models")
            )
            .await
            .unwrap()
            .build()
            .unwrap()
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION)
    );
    let kaggle = restarted
        .source_access(&alice.session, None, &ActorId::new("kaggle").unwrap())
        .await
        .unwrap();
    let catalog =
        ironloom_models::sources::hubs::HubHttp::official(kaggle.hub, kaggle.credentials).unwrap();
    let pinned: ironloom_models::factory::ModelSource = serde_json::from_value(json!({
        "publisher":"owner","host":"kaggle","repository_url":"https://www.kaggle.com/models/owner/model/framework/variation/3",
        "revision":"3","checksum":null,"access":"accessible","license":null
    })).unwrap();
    let files = ironloom_models::sources::downloads::FileCatalog::files(&catalog, &pinned)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(
        files[0].url.as_str(),
        "https://www.kaggle.com/api/v1/models/owner/model/framework/variation/3/download"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let transport = ironloom_runtime::http::auth::AuthTransport::new(auth.clone(), &base).unwrap();
    let routes = ironloom_runtime::http::factory::router(
        ironloom_runtime::http::factory::FactoryTransport::new(
            Arc::new(restarted.clone()),
            transport,
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = reqwest::Client::new();
    let endpoint = format!("{base}/api/v1/credentials");
    assert_eq!(
        client.get(&endpoint).send().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let cookie = format!("ironloom_session={}", alice.cookie_token());
    assert_eq!(
        client
            .post(&endpoint)
            .header("cookie", &cookie)
            .header("origin", &base)
            .json(&create)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    let response = client
        .post(&endpoint)
        .header("cookie", &cookie)
        .header("origin", &base)
        .header("x-ironloom-csrf", alice.csrf_token())
        .json(&create)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let response: CredentialSummary = response
        .json::<Option<CredentialSummary>>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.credential_id, id);
    let listed: Vec<CredentialSummary> = client
        .get(&endpoint)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    server.abort();
    let _ = server.await;
    let protected = store.credential_ciphertext(&id).await.unwrap().unwrap();
    assert_eq!(
        cipher
            .open(
                &format!("credential:{}:{}", current.owner.as_str(), id.as_str()),
                &protected.ciphertext
            )
            .unwrap(),
        br#"{"type":"token","value":"private-fixture-secret"}"#
    );
    assert!(
        cipher
            .open(
                &format!(
                    "credential:{}:{}",
                    bob.session.operator_id.as_str(),
                    id.as_str()
                ),
                &protected.ciphertext
            )
            .is_err()
    );
    let record = store
        .get("credential", &ActorId::new(id.as_str()).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(!record.body.to_string().contains("private-fixture-secret"));
    let use_share = request(
        "share-use",
        Some(&id),
        1,
        "share",
        json!({"grantee":bob.session.operator_id,"permissions":["use_credential"]}),
    );
    restarted
        .credential(alice.session.clone(), use_share)
        .await
        .unwrap();
    let selected = restarted.credentials(bob.session.clone()).await.unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(
        selected[0].permissions,
        vec![ironloom_policy::factory::Permission::UseCredential]
    );
    let before_denial = store
        .changes(&cursor, CHANGE_PAGE_LIMIT)
        .await
        .unwrap()
        .len();
    assert!(matches!(
        restarted
            .credential(
                bob.session.clone(),
                request(
                    "forbidden-replace",
                    Some(&id),
                    2,
                    "replace",
                    json!({"secret":{"type":"token","value":"forbidden-fixture-secret"}})
                )
            )
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        before_denial,
        "denied replacement has no committed metadata event"
    );
    let manager = request(
        "share-replace",
        Some(&id),
        2,
        "share",
        json!({"grantee":bob.session.operator_id,"permissions":["view","replace_credential"]}),
    );
    restarted
        .credential(alice.session.clone(), manager)
        .await
        .unwrap();
    // Concurrent replacements cannot both consume the same management revision.
    let left = request(
        "replace-left",
        Some(&id),
        3,
        "replace",
        json!({"secret":{"type":"token","value":"replacement-left"}}),
    );
    let right = request(
        "replace-right",
        Some(&id),
        3,
        "replace",
        json!({"secret":{"type":"token","value":"replacement-right"}}),
    );
    let before_race = store
        .changes(&cursor, CHANGE_PAGE_LIMIT)
        .await
        .unwrap()
        .len();
    let (left, right) = tokio::join!(
        restarted.credential(bob.session.clone(), left),
        restarted.credential(bob.session.clone(), right)
    );
    assert_ne!(left.is_ok(), right.is_ok());
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        before_race + 1,
        "only the one accepted replacement emits an event"
    );
    assert!(matches!(
        left.as_ref().err().or(right.as_ref().err()),
        Some(ServiceError::Conflict)
    ));
    assert!(matches!(
        source
            .credentials
            .authorize(
                source.hub,
                reqwest::Client::new().get("https://huggingface.co/api/models/fixture/model")
            )
            .await,
        Err(ironloom_models::providers::AdapterError::Interrupted)
    ));
    let current_source = restarted
        .source_access(&alice.session, None, &host)
        .await
        .unwrap();
    assert_ne!(source.binding, current_source.binding);
    let revoked = request(
        "revoke-member",
        Some(&id),
        4,
        "share",
        json!({"grantee":bob.session.operator_id,"permissions":["view","use_credential","replace_credential"],"revoke":true}),
    );
    authority.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        restarted
            .credential(alice.session.clone(), revoked.clone())
            .await,
        Err(ServiceError::Unavailable)
    ));
    restarted.recover_grants().await.unwrap();
    restarted
        .credential(alice.session.clone(), revoked)
        .await
        .unwrap();
    assert!(
        restarted
            .credentials(bob.session.clone())
            .await
            .unwrap()
            .is_empty()
    );
    // Replaying the original create uses current metadata; it cannot restore the revoked share.
    assert_eq!(
        restarted
            .credential(alice.session.clone(), create)
            .await
            .unwrap()
            .unwrap()
            .revision
            .get(),
        5
    );
    assert!(
        restarted
            .credentials(bob.session.clone())
            .await
            .unwrap()
            .is_empty()
    );
    let before_delete = store
        .changes(&cursor, CHANGE_PAGE_LIMIT)
        .await
        .unwrap()
        .len();
    let deletion = request("delete-private", Some(&id), 5, "delete", json!({}));
    assert!(
        restarted
            .credential(alice.session.clone(), deletion.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        before_delete + 1
    );
    assert!(
        restarted
            .credential(alice.session.clone(), deletion)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .changes(&cursor, CHANGE_PAGE_LIMIT)
            .await
            .unwrap()
            .len(),
        before_delete + 1,
        "deletion replay retains its original single notification"
    );
    assert!(
        restarted
            .credentials(alice.session.clone())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!store.credential_exists(&id).await.unwrap());
    assert!(store.credential_ciphertext(&id).await.unwrap().is_none());
    let tombstone = store
        .get("credential", &ActorId::new(id.as_str()).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tombstone.body["deleted"], true);
    assert_eq!(tombstone.revision, 6);
    assert!(matches!(
        restarted
            .credential(
                alice.session.clone(),
                request(
                    "cannot-revive",
                    Some(&id),
                    6,
                    "replace",
                    json!({"secret":{"type":"token","value":"resurrection-rejected"}})
                )
            )
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert!(
        current_source
            .credentials
            .authorize(
                current_source.hub,
                reqwest::Client::new().get("https://huggingface.co/api/models/fixture/model")
            )
            .await
            .is_err()
    );
    auth.logout(alice.session.clone()).await.unwrap();
    assert!(matches!(
        restarted.credentials(alice.session).await,
        Err(ServiceError::Authentication(
            AuthenticationError::Unauthenticated
        ))
    ));
    assert!(
        anonymous
            .credentials
            .authorize(
                anonymous.hub,
                reqwest::Client::new().get("https://modelscope.cn/api/v1/models")
            )
            .await
            .is_err()
    );
    store.close().await;
}
