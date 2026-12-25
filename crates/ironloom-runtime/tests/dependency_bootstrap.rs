//! Real selected external actions against a disposable database and scripted HTTP, no native service launch.
use ironloom_config::infrastructure::DependencyConfiguration;
use ironloom_runtime::dependencies::{DependencyMode, DependencyServices};
use ironloom_test_support::TestDatabase;
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn fully_external_unavailable_service_gets_one_action_without_private_state_or_retry() {
    let database = TestDatabase::create().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
            let mut buffer = [0; 1024];
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0 && request.len() + count <= 4096);
            request.extend_from_slice(&buffer[..count]);
        }
        let request = String::from_utf8(request).unwrap();
        assert!(request.starts_with("GET /stores?page_size=1 HTTP/1.1\r\n"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer scripted-original-token\r\n")
        );
        socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        // Keep the listener alive to reveal a second request instead of turning it into connection refusal.
        tokio::select! {
            _ = listener.accept() => panic!("a fully external consumer must not create a readiness poller"),
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
    });
    let configuration = DependencyConfiguration {
        database_url: Some(database.url()),
        openfga_url: Some(endpoint),
        openfga_token: Some("scripted-original-token".into()),
        openfga_database_url: None,
        openfga_grant_reader_url: None,
        managed_root: None,
        state_root: None,
        postgres_bin: None,
        openfga_bin: PathBuf::from("not-executed-external-service"),
        config_key: None,
    };
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        DependencyServices::open(&configuration, DependencyMode::Serve),
    )
    .await;
    assert!(
        result.is_ok(),
        "external unavailability returns without the old30s retry loop"
    );
    assert!(result.unwrap().is_err());
    served.await.unwrap();
}
