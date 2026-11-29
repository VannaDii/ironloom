use axum::{Router, routing::get};
use ironloom_runtime::http::operator_assets;
use reqwest::{Client, StatusCode};
use std::path::Path;

async fn fixture(root: &Path) {
    tokio::fs::create_dir_all(root.join("assets"))
        .await
        .unwrap();
    tokio::fs::write(
        root.join("index.html"),
        "<!doctype html><html><head><base href=\"/\"></head><body>operator</body></html>",
    )
    .await
    .unwrap();
    tokio::fs::write(root.join("assets/main.js"), "console.log('operator');")
        .await
        .unwrap();
}
async fn serve(root: &Path, prefix: &str) -> (String, tokio::task::JoinHandle<()>) {
    let assets = operator_assets::router(root.into(), prefix).await.unwrap();
    let routes = Router::new()
        .route("/api/v1/fixture", get(|| async { "api-response" }))
        .merge(assets);
    let app = if prefix.is_empty() {
        routes
    } else {
        Router::new().nest_service(prefix, routes)
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}{prefix}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, task)
}
#[tokio::test]
async fn root_and_prefixed_operator_assets_preserve_api_routes_and_navigation_base() {
    let directory = tempfile::tempdir().unwrap();
    fixture(directory.path()).await;
    let client = Client::new();
    for prefix in ["", "/ironloom"] {
        let (base, server) = serve(directory.path(), prefix).await;
        for path in ["", "/", "/index.html", "/sessions/conversation"] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{prefix}{path}");
            assert_eq!(response.headers()["cache-control"], "no-cache");
            assert!(
                response.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .contains("text/html")
            );
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains(&format!("<base href=\"{prefix}/\">"))
            );
        }
        let response = client
            .get(format!("{base}/assets/main.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .contains("javascript")
        );
        assert_eq!(response.text().await.unwrap(), "console.log('operator');");
        let head = client
            .head(format!("{base}/assets/main.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(head.bytes().await.unwrap().is_empty());
        let range = client
            .get(format!("{base}/assets/main.js"))
            .header("range", "bytes=0-6")
            .send()
            .await
            .unwrap();
        assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(range.text().await.unwrap(), "console");
        assert_eq!(
            client
                .get(format!("{base}/api/v1/fixture"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "api-response"
        );
        for path in [
            "/api",
            "/api/v1/missing",
            "/%61pi/v1/missing",
            "/missing.js",
        ] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert!(!response.text().await.unwrap().contains("<html"));
        }
        assert_eq!(
            client
                .post(format!("{base}/sessions/conversation"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        server.abort();
        let _ = server.await;
    }
}
#[tokio::test]
async fn configured_assets_fail_closed_without_creating_missing_directories_or_index() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing");
    assert!(operator_assets::router(missing.clone(), "").await.is_err());
    assert!(!missing.exists());
    assert!(
        operator_assets::router(directory.path().into(), "")
            .await
            .is_err()
    );
    assert!(!directory.path().join("index.html").exists());
    assert!(
        operator_assets::router("relative".into(), "")
            .await
            .is_err()
    );
    fixture(directory.path()).await;
    for prefix in ["relative", "/prefix?query=yes"] {
        assert!(
            operator_assets::router(directory.path().into(), prefix)
                .await
                .is_err()
        );
    }
    tokio::fs::write(
        directory.path().join("index.html"),
        "<html>missing base element</html>",
    )
    .await
    .unwrap();
    assert!(
        operator_assets::router(directory.path().into(), "")
            .await
            .is_err()
    );
}
#[cfg(unix)]
#[tokio::test]
async fn encoded_parent_paths_and_symlinks_do_not_escape_the_configured_asset_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("operator");
    fixture(&root).await;
    let private = directory.path().join("private.js");
    tokio::fs::write(&private, "private-fixture-value")
        .await
        .unwrap();
    std::os::unix::fs::symlink(&private, root.join("linked.js")).unwrap();
    let (base, server) = serve(&root, "").await;
    let client = Client::new();
    for path in [
        "/%2e%2e%2fprivate.js",
        "/linked.js",
        "/%2fprivate.js",
        "/assets%5cprivate.js",
    ] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert!(
            !response
                .text()
                .await
                .unwrap()
                .contains("private-fixture-value")
        );
    }
    server.abort();
    let _ = server.await;
}
