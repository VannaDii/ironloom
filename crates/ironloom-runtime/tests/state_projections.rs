//! Actual HTTP/scoped PostgreSQL delivery with deterministic authority notifications; no transfer.
use ironloom_core::*;
use ironloom_models::{factory::*, sources::downloads::DownloadObserver};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorityInvalidation, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
    downloads::{DownloadAttempt, DownloadAttemptData, DownloadRuntime},
    http::{auth::AuthTransport, factory::FactoryTransport},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{
        Operation, Store,
        changes::{Change, ChangeInput, ChangeScope},
    },
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;

const EVENT_DEADLINE: Duration = Duration::from_secs(3);

struct Grants(watch::Sender<bool>);
struct Invalidations(watch::Receiver<bool>);
impl AuthorityInvalidation for Invalidations {
    fn next(&mut self) -> BoxFuture<'_, Result<(), AuthorizationError>> {
        Box::pin(async {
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
        Box::pin(async {
            Ok(Box::new(Invalidations(self.0.subscribe())) as Box<dyn AuthorityInvalidation>)
        })
    }
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async {
            if *self.0.borrow() {
                AuthorizationOutcome::Allowed
            } else {
                AuthorizationOutcome::Denied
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
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
struct Events {
    response: reqwest::Response,
    buffered: String,
}
impl Events {
    async fn next(&mut self) -> (String, Value) {
        tokio::time::timeout(EVENT_DEADLINE, async {
            loop {
                if let Some(end) = self.buffered.find("\n\n") {
                    let frame = self.buffered[..end].to_owned();
                    self.buffered.drain(..end + 2);
                    if let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: ")) {
                        return (
                            frame
                                .lines()
                                .find_map(|line| line.strip_prefix("id: "))
                                .unwrap_or_default()
                                .to_owned(),
                            serde_json::from_str(data).unwrap(),
                        );
                    }
                }
                let bytes = self
                    .response
                    .chunk()
                    .await
                    .unwrap()
                    .expect("original SSE remains open until its event");
                self.buffered.push_str(std::str::from_utf8(&bytes).unwrap());
            }
        })
        .await
        .expect("pushed event, without any status request")
    }
}
async fn open(
    client: &reqwest::Client,
    endpoint: &str,
    cookie: &str,
    after: Option<&str>,
) -> Events {
    let mut request = client.get(endpoint).header("cookie", cookie);
    if let Some(after) = after {
        request = request.header("Last-Event-ID", after);
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    Events {
        response,
        buffered: String::new(),
    }
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn payload_watermarks_reconnect_coalesce_and_quiet_revocation_without_status_reads() {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(&id("projection-fixture"), b"fixture-token")
        .await
        .unwrap();
    let grants = Arc::new(Grants(watch::channel(true).0));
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
                json!({"username":"projection-owner","password":"fixture-password-only"}),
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
    let backend = Arc::new(
        FactoryBackend::new(
            store.clone(),
            auth.clone(),
            grants.clone(),
            BackendInfrastructure {
                node_id: NodeId::new("projection-node").unwrap(),
                providers: BTreeSet::new(),
                engines: vec![],
                devices: vec![],
                sandbox_available: false,
                projects_root: "/fixture/projects".into(),
            },
        )
        .await
        .unwrap(),
    );
    backend.configure(login.session.clone(), serde_json::from_value(json!({"command_id":"projection-source","project_id":null,"expected_revision":"1","changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}}]}})).unwrap()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let source: ModelSource = serde_json::from_value(json!({"publisher":"publisher","host":"huggingface","repository_url":"https://huggingface.co/publisher/model","revision":"exact","access":"accessible"})).unwrap();
    let attempt = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("projection-download"),
        repository_id: id("huggingface:publisher/model"),
        source: source.clone(),
        node_id: NodeId::new("projection-node").unwrap(),
        model_root: root.path().to_path_buf(),
        writer_generation: id("original-writer"),
        source_binding: backend
            .source_access(&login.session, None, &source.host)
            .await
            .unwrap()
            .binding,
        project: None,
        inventory_id: id("projection-inventory"),
    })
    .unwrap();
    let model: ModelCard = serde_json::from_value(
        json!({"repository_id":attempt.repository_id,"model_id":"model","source":source}),
    )
    .unwrap();
    let admitted = backend
        .admit_download(&login.session, attempt.clone(), model)
        .await
        .unwrap();
    let observer = DownloadRuntime::new(
        store.clone(),
        backend.clone(),
        login.session.clone(),
        attempt.clone(),
        root.path().to_path_buf(),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let routes = ironloom_runtime::http::factory::router(FactoryTransport::new(
        backend.clone(),
        AuthTransport::new(auth, &base).unwrap(),
    ));
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let endpoint = format!(
        "{base}/api/v1/models/downloads/{}/events",
        attempt.download_id.as_str()
    );
    let client = reqwest::Client::new();
    let cookie = format!("ironloom_session={}", login.cookie_token());
    assert_eq!(
        client.get(&endpoint).send().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let mut events = open(&client, &endpoint, &cookie, None).await;
    let (first_cursor, first) = events.next().await;
    assert_eq!(first_cursor, "1");
    assert_eq!(first["watermark"], first_cursor);
    assert_eq!(first["progress"]["received_bytes"], "0");
    let mut progress = (*admitted.progress).clone();
    progress.received_bytes = Counter::new(5);
    observer
        .progress(DownloadProgress::new(progress.clone()).unwrap())
        .await
        .unwrap();
    let (cursor, next) = events.next().await;
    assert_eq!(cursor, "2");
    assert_eq!(next["progress"]["received_bytes"], "5");
    observer
        .progress(DownloadProgress::new(progress.clone()).unwrap())
        .await
        .unwrap();
    let (_, unchanged) = store
        .get_with_change_cursor(
            "download",
            &attempt.download_id,
            &ChangeScope::Download(attempt.download_id.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        unchanged.sequence, 2,
        "same progress never fabricates another change"
    );
    drop(events);
    progress.received_bytes = Counter::new(9);
    observer
        .progress(DownloadProgress::new(progress).unwrap())
        .await
        .unwrap();
    let mut resumed = open(&client, &endpoint, &cookie, Some(&first_cursor)).await;
    let (current, coalesced) = resumed.next().await;
    assert_eq!(current, "3");
    assert_eq!(coalesced["watermark"], "3");
    assert_eq!(
        coalesced["progress"]["received_bytes"], "9",
        "current bytes never carry old event cursor"
    );
    grants.0.send_replace(false);
    let (_, denied) = resumed.next().await;
    assert_eq!(
        denied,
        json!({"authentication":"forbidden"}),
        "quiet stream rechecks on authority push"
    );
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    grants.0.send_replace(true);
    assert_eq!(
        client
            .get(&endpoint)
            .header("cookie", &cookie)
            .header("Last-Event-ID", "999")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    // Persisted assignment metadata fixture only: the HTTP viewer starts no worker or inference.
    let assignment = AssignmentId::new("empty-projection-assignment").unwrap();
    let project = ProjectId::new("projection-project").unwrap();
    let Operation::Write(mut seed) = store
        .begin(
            &login.session.operator_id,
            &CommandId::new("assignment-projection-fixture").unwrap(),
            &json!({}),
            &id("assignment-projection-fixture"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh fixture")
    };
    seed.create_project(&project, "Projection fixture", None)
        .await
        .unwrap();
    seed.put("assignment", &id(assignment.as_str()), Some(&project), Some(&id(assignment.as_str())), None, &json!({
        "assignment_id": assignment, "run_id":"fixture-run", "project_id": project, "conversation_id":"fixture-conversation", "turn_id":"fixture-turn", "operator_id":login.session.operator_id, "origin_session":login.session,
        "owner_node":"projection-node", "revision":"1", "state":"running", "pause_requested":false, "control_command":null, "control_operator":null, "next_roles":[], "roles":[], "models":[],
        "setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}
    })).await.unwrap();
    seed.commit(&json!({})).await.unwrap();
    let copies_endpoint = format!(
        "{base}/api/v1/assignments/{}/instructions/events",
        assignment.as_str()
    );
    let mut copy_stream = open(&client, &copies_endpoint, &cookie, None).await;
    let (zero, empty) = copy_stream.next().await;
    assert_eq!(zero, "0");
    assert_eq!(
        empty["copies"],
        json!([]),
        "authorized empty current list must be emitted"
    );
    let Operation::Write(mut batch) = store
        .begin(
            &login.session.operator_id,
            &CommandId::new("copy-projection-fixture").unwrap(),
            &json!({}),
            &id("copy-projection-fixture"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh fixture")
    };
    batch.put("instruction_copy", &id("copy"), Some(&project), Some(&id(assignment.as_str())), None, &json!({"instruction_id":"role","assignment_id":assignment,"revision":"1","acknowledged_revision":"0","content":"current copied text"})).await.unwrap();
    batch
        .append_changes(&[ChangeInput {
            scope: ChangeScope::Assignment(assignment.clone()),
            change: Change::StateChanged {},
        }])
        .await
        .unwrap();
    batch.commit(&json!({})).await.unwrap();
    let (one, copies) = copy_stream.next().await;
    assert_eq!(one, "1");
    assert_eq!(copies["copies"][0]["content"], "current copied text");
    let (rows, current) = store
        .assignment_records_with_change_cursor("instruction_copy", &assignment)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(current.sequence, 1);
    grants.0.send_replace(false);
    assert_eq!(
        copy_stream.next().await.1,
        json!({"authentication":"forbidden"})
    );
    grants.0.send_replace(true);
    let mut session_stream = open(&client, &endpoint, &cookie, Some("3")).await;
    assert_eq!(
        session_stream.next().await.0,
        "3",
        "reconnect can return equal-watermark current state"
    );
    store
        .revoke_session(&login.session.session_id, &login.session.operator_id)
        .await
        .unwrap();
    assert_eq!(
        session_stream.next().await.1,
        json!({"authentication":"unauthenticated"})
    );
    server.abort();
    store.close().await;
}
