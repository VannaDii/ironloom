use super::*;
use crate::{
    authentication::AuthenticationBackend,
    authorization::LiveAuthority,
    http::{auth::AuthTransport, factory::FactoryTransport},
    source_downloads::{OfficialSourceCatalogs, SourceDownloads},
};
use futures_util::{SinkExt, StreamExt};
use ironloom_models::sources::downloads::DownloadLimits;
use ironloom_policy::live::OpenFga;
use ironloom_storage::{postgres::Store, secrets::SecretCipher};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::tungstenite::Message;

const TEST_BOUND: Duration = Duration::from_secs(10);

#[tokio::test]
async fn dropping_shutdown_caller_keeps_the_original_coordinator_and_work_owned() {
    let (stop, mut stopped) = watch::channel(false);
    let (entered, entering) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let (settled, settlement) = oneshot::channel();
    let task = tokio::spawn(async move {
        stopped.changed().await.unwrap();
        assert!(*stopped.borrow());
        entered.send(()).unwrap();
        released.await.unwrap();
        settled.send(()).unwrap();
        Ok(())
    });
    let original = NativeConnections {
        stop,
        task: Some(task),
    };
    let caller = tokio::spawn(original.finish());
    entering.await.unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    tokio::time::timeout(TEST_BOUND, settlement)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
#[ignore = "requires fresh IRONLOOM_NATIVE_RELAY_DATABASE_URL and stock IRONLOOM_TEST_OPENFGA_URL; local relay only"]
async fn public_configuration_runs_the_retained_real_relay_and_joins_registration_changes() {
    let store = Store::connect(&std::env::var("IRONLOOM_NATIVE_RELAY_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let installation = ActorId::new(format!("native-relay-{}", uuid::Uuid::new_v4())).unwrap();
    store
        .initialize(&installation, b"relay-setup")
        .await
        .unwrap();
    let authority = Arc::new(
        LiveAuthority::open(
            store.clone(),
            OpenFga::new(std::env::var("IRONLOOM_TEST_OPENFGA_URL").unwrap(), None).unwrap(),
        )
        .await
        .unwrap(),
    );
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[9; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let root = tempfile::tempdir().unwrap();
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_address = relay.local_addr().unwrap();
    let control_base = format!("http://{relay_address}");
    let target = RelayTarget::new(RelayTargetData {
        websocket_url: format!("ws://{relay_address}/relay"),
        enroll_url: format!("{control_base}/enroll"),
        refresh_url: format!("{control_base}/refresh"),
        pair_url: format!("{control_base}/pair"),
        pair_status_url: format!("{control_base}/pair/status"),
    })
    .unwrap();
    let (ready, mut readiness) = mpsc::channel(2);
    let (closed, mut closures) = mpsc::channel(2);
    let relay_task = tokio::spawn(async move {
        // Exactly one enrollment. Reenable must reconnect the confirmed identity, not enroll again.
        let (mut http, _) = relay.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            let size = http.read(&mut bytes).await.unwrap();
            assert_ne!(size, 0);
            request.extend_from_slice(&bytes[..size]);
            if let Some(end) = request.windows(4).position(|v| v == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&request[..end]).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(str::to_owned)
                    })
                    .unwrap()
                    .parse()
                    .unwrap();
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let text = String::from_utf8(request).unwrap();
        assert!(text.starts_with("POST /enroll HTTP/1.1"));
        assert!(text.contains("Bearer fixture-account-access"));
        assert!(text.contains("external-account"));
        let body = json!({"server_id":"relay-server","environment_id":"relay-environment",
            "remote_control_token":"fixture-relay-control","expires_at":"2099-01-01T00:00:00Z"})
        .to_string();
        http.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        http.shutdown().await.unwrap();
        for round in 0..2 {
            let (tcp, _) = relay.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(tcp, RelayHeaders)
                .await
                .unwrap();
            for (sequence, method, params) in [
                (1, "initialize", json!({"clientInfo":{"name":"fixture"}})),
                (2, "thread/list", json!({"limit":10})),
            ] {
                // New stream on reconnect avoids fabricating durable replay acknowledgements.
                socket
                    .send(Message::Text(
                        json!({"type":"client_message","client_id":"viewer",
                    "stream_id":format!("stream-{round}"),"seq_id":sequence,
                    "message":{"id":sequence,"method":method,"params":params}})
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    match frame {
                        Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await.unwrap(),
                        Message::Text(text) => {
                            let response: Value = serde_json::from_str(&text).unwrap();
                            if response["type"] != "server_message"
                                || response["stream_id"] != format!("stream-{round}")
                                || response["message"]["id"] != sequence
                            {
                                continue;
                            }
                            assert!(response["message"]["error"].is_null(), "{response}");
                            if method == "thread/list" {
                                assert_eq!(response["message"]["result"]["data"], json!([]));
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            ready.send(round).await.unwrap();
            while let Some(frame) = socket.next().await {
                match frame.unwrap() {
                    Message::Close(_) => {
                        let _ = socket.flush().await;
                        break;
                    }
                    Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await.unwrap(),
                    _ => {}
                }
            }
            closed.send(round).await.unwrap();
        }
    });
    let mut backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("native-node").unwrap(),
            providers: Default::default(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: root.path().into(),
        },
    )
    .await
    .unwrap();
    backend.native_test_target = Some(target);
    let backend = Arc::new(backend);
    let downloads = Arc::new(
        SourceDownloads::new(
            store.clone(),
            backend.clone(),
            root.path().into(),
            DownloadLimits {
                per_file_bytes: 1024,
                transfer_bytes: 1024,
            },
            Arc::new(OfficialSourceCatalogs),
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let transport = AuthTransport::new(auth, &base).unwrap();
    let routes = crate::http::auth::router(transport.clone()).merge(crate::http::factory::router(
        FactoryTransport::new(backend.clone(), transport).with_downloads(downloads.clone()),
    ));
    let (server_stop, stopping) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, routes)
            .with_graceful_shutdown(async {
                let _ = stopping.await;
            })
            .await
            .unwrap();
    });
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/auth/register"))
        .header("x-ironloom-setup-token", "relay-setup")
        .json(&json!({"username":"relay-owner","password":"fixture-password-only"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let cookies = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    let csrf = response.headers()["x-ironloom-csrf"]
        .to_str()
        .unwrap()
        .to_owned();
    let post = |path: &str, body: Value| {
        client
            .post(format!("{base}{path}"))
            .header("cookie", &cookies)
            .header("x-ironloom-csrf", &csrf)
            .json(&body)
    };
    assert_eq!(
        post("/api/v1/auth/bootstrap", json!({"token":"relay-setup"}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(post("/api/v1/nodes",json!({"command_id":"enroll-local-node","node_id":"native-node",
        "host_id":"relay-host","public_key":"provisioned-node-key","key_access_ref":"wrapped-node-key",
        "protocol_revision":"1"})).send().await.unwrap().status(), reqwest::StatusCode::OK);
    // Coordinator subscribes first; the following HTTP write is its only start signal.
    let native = backend
        .clone()
        .start_native_connections(Some(root.path().into()), downloads)
        .await
        .unwrap();
    let imported = json!({"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{
        "id_token":"fixture-id-token","access_token":"fixture-account-access","refresh_token":"fixture-account-refresh",
        "account_id":"external-account","oauth_provenance":{"issuer":"https://auth.openai.com","client_id":"issued-client"}},
        "last_refresh":"2026-11-28T00:00:00Z"}).to_string();
    assert_eq!(post("/api/v1/native/connections",json!({"command_id":"import-native","node_id":"native-node",
        "expected_generation":"0","operation":"import","protected_registration":imported,"enabled":null}))
        .send().await.unwrap().status(), reqwest::StatusCode::OK);
    assert_eq!(
        tokio::time::timeout(TEST_BOUND, readiness.recv())
            .await
            .unwrap(),
        Some(0)
    );
    assert_eq!(post("/api/v1/native/connections",json!({"command_id":"disable-native","node_id":"native-node",
        "expected_generation":"1","operation":"set_enabled","protected_registration":null,"enabled":false}))
        .send().await.unwrap().status(), reqwest::StatusCode::OK);
    assert_eq!(
        tokio::time::timeout(TEST_BOUND, closures.recv())
            .await
            .unwrap(),
        Some(0)
    );
    assert_eq!(post("/api/v1/native/connections",json!({"command_id":"enable-native","node_id":"native-node",
        "expected_generation":"2","operation":"set_enabled","protected_registration":null,"enabled":true}))
        .send().await.unwrap().status(), reqwest::StatusCode::OK);
    assert_eq!(
        tokio::time::timeout(TEST_BOUND, readiness.recv())
            .await
            .unwrap(),
        Some(1)
    );
    tokio::time::timeout(TEST_BOUND, native.finish())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tokio::time::timeout(TEST_BOUND, closures.recv())
            .await
            .unwrap(),
        Some(1)
    );
    tokio::time::timeout(TEST_BOUND, relay_task)
        .await
        .unwrap()
        .unwrap();
    server_stop.send(()).unwrap();
    server.await.unwrap();
    authority.close_grant_reader().await;
    store.close().await;
}

struct RelayHeaders;
impl tokio_tungstenite::tungstenite::handshake::server::Callback for RelayHeaders {
    fn on_request(
        self,
        request: &tokio_tungstenite::tungstenite::handshake::server::Request,
        response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        assert_eq!(request.uri().path(), "/relay");
        assert_eq!(
            request.headers()["authorization"],
            "Bearer fixture-relay-control"
        );
        assert_eq!(request.headers()["x-codex-server-id"], "relay-server");
        Ok(response)
    }
}
