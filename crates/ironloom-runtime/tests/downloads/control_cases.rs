//! Original quiet HTTP writer cancellation/authority transitions on the actual PostgreSQL feed.
use super::*;
use ironloom_models::sources::downloads::DownloadWait;
use ironloom_runtime::source_transfers::SourceTransfer;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BOUND: Duration = Duration::from_secs(3);
const SHORT_SESSION_MS: i64 = 1_000;
const ORIGINAL_LISTENER: &str = "ironloom-state-events";

pub(super) async fn run(
    store: &Store,
    backend: &Arc<FactoryBackend>,
    auth: &AuthenticationBackend,
    grants: &Grants,
) {
    for action in [
        "cancel",
        "reconnect",
        "grant",
        "held-grant",
        "credential",
        "source",
        "deadline",
        "logout",
    ] {
        let session = auth
            .login(
                serde_json::from_value(
                    json!({"username":"download-owner","password":"fixture-password-only"}),
                )
                .unwrap(),
            )
            .await
            .unwrap()
            .session;
        if action == "deadline" {
            let pool = sqlx::PgPool::connect(
                &std::env::var("IRONLOOM_DOWNLOAD_TEST_DATABASE_URL").unwrap(),
            )
            .await
            .unwrap();
            let affected = sqlx::query("UPDATE ironloom.sessions SET expires_at=clock_timestamp()+$3*interval '1 millisecond' WHERE session_id=$1 AND operator_id=$2")
                .bind(session.session_id.as_str()).bind(session.operator_id.as_str()).bind(SHORT_SESSION_MS).execute(&pool).await.unwrap().rows_affected();
            assert_eq!(affected, 1);
            pool.close().await;
        }
        let root = tempfile::tempdir().unwrap();
        let credential = if action == "credential" {
            let created = backend.credential(session.clone(), serde_json::from_value(json!({"command_id":"quiet-credential-create","credential_id":null,"expected_revision":"0","operation":"create","label":"quiet-source","secret":{"type":"token","value":"inert-local-fixture-token"},"grantee":null,"permissions":[],"revoke":false})).unwrap()).await.unwrap().unwrap();
            let config = backend.configuration(session.clone(), None).await.unwrap();
            backend.configure(session.clone(), serde_json::from_value(json!({"command_id":"quiet-select-credential","project_id":null,"expected_revision":config.revision,"changes":{"source_accounts":[{"host":"huggingface","access":{"type":"credential","credential_id":created.credential_id}}]}})).unwrap()).await.unwrap();
            Some(created)
        } else {
            None
        };
        let attempt = DownloadAttempt::new(DownloadAttemptData {
            download_id: id(&format!("quiet-{action}")),
            inventory_id: id(&format!("quiet-inventory-{action}")),
            repository_id: id("huggingface:publisher/model"),
            source: source(),
            node_id: NodeId::new("download-node").unwrap(),
            model_root: root.path().into(),
            writer_generation: id(&format!("quiet-writer-{action}")),
            source_binding: backend
                .source_access(&session, None, &source().host)
                .await
                .unwrap()
                .binding,
            project: None,
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let (started, ready) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n")
                .await
                .unwrap();
            started.send(()).unwrap();
            assert_eq!(
                socket.read(&mut request).await.unwrap(),
                0,
                "original quiet HTTP read actually ends"
            );
        });
        let catalog = Arc::new(FixtureCatalog {
            source: attempt.source.clone(),
            file: DownloadFile {
                format: DownloadFormat::File,
                path: "quiet.bin".into(),
                url: url.parse().unwrap(),
                bytes: Some(8),
                sha256: None,
            },
        });
        let transfer = Arc::new(
            SourceTransfer::new(
                store.clone(),
                backend.clone(),
                session.clone(),
                attempt.clone(),
                root.path().into(),
                catalog.clone(),
                DownloadLimits {
                    per_file_bytes: 16,
                    transfer_bytes: 16,
                },
            )
            .unwrap(),
        );
        let model: ModelCard =
            serde_json::from_value(inventory(&attempt)["model"].clone()).unwrap();
        let owner = transfer.clone();
        let writer = tokio::spawn(async move { owner.start_fresh(model).await });
        tokio::time::timeout(BOUND, ready).await.unwrap().unwrap();
        let current = observer(store, backend, &session, &attempt);
        match action {
            "cancel" | "reconnect" => {
                if action == "reconnect" {
                    // This fixture owns a fresh isolated database. Disconnect only its one
                    // original Store listener, not the database or any other fixture session.
                    let pool = sqlx::PgPool::connect(
                        &std::env::var("IRONLOOM_DOWNLOAD_TEST_DATABASE_URL").unwrap(),
                    )
                    .await
                    .unwrap();
                    let disconnected: Vec<bool> = sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name=$1")
                        .bind(ORIGINAL_LISTENER).fetch_all(&pool).await.unwrap();
                    assert_eq!(disconnected, vec![true]);
                    pool.close().await;
                }
                // Independent adapter has no local Active/finished signal; it consumes the same
                // original attempt's durable cancellation and post-release completion facts.
                let other = FileDownloads::new(
                    root.path().into(),
                    catalog,
                    Arc::new(observer(store, backend, &session, &attempt)),
                    DownloadLimits {
                        per_file_bytes: 16,
                        transfer_bytes: 16,
                    },
                )
                .unwrap();
                let result = tokio::time::timeout(BOUND, other.cancel(attempt.download_id.clone()))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(result.cancel_requested && result.terminated);
            }
            "grant" => {
                grants.0.send_replace(false);
            }
            "held-grant" | "deadline" => {
                // An actual pushed change starts one old read and holds its grant result.
                // A later committed invalidation must supersede that read without waiting for it.
                grants.1.next.store(true, Ordering::SeqCst);
                grants.0.send_replace(true);
                tokio::time::timeout(BOUND, grants.1.entered.notified())
                    .await
                    .unwrap();
                if action == "held-grant" {
                    grants.0.send_replace(false);
                }
                // Deadline case leaves this old authority read held: the already-captured
                // original session expiry itself must stop the quiet physical HTTP owner.
            }
            "credential" => {
                let selected = credential.as_ref().unwrap();
                backend.credential(session.clone(), serde_json::from_value(json!({"command_id":"quiet-credential-replace","credential_id":selected.credential_id,"expected_revision":selected.revision,"operation":"replace","label":null,"secret":{"type":"token","value":"replacement-inert-fixture-token"},"grantee":null,"permissions":[],"revoke":false})).unwrap()).await.unwrap();
            }
            "source" => {
                let config = backend.configuration(session.clone(), None).await.unwrap();
                backend.configure(session.clone(), serde_json::from_value(json!({"command_id":"quiet-source-change","project_id":null,"expected_revision":config.revision,"changes":{"source_accounts":[{"host":"huggingface","access":{"type":"anonymous"}},{"host":"kaggle","access":{"type":"anonymous"}}]}})).unwrap()).await.unwrap();
            }
            "logout" => {
                store
                    .revoke_session(&session.session_id, &session.operator_id)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let result = tokio::time::timeout(BOUND, writer).await.unwrap().unwrap();
        if action == "cancel" || action == "reconnect" {
            assert!(result.unwrap().terminated);
            assert!(
                current
                    .wait(attempt.download_id.clone(), DownloadWait::Termination)
                    .await
                    .unwrap()
                    .terminated
            );
        } else {
            assert!(
                result.is_err(),
                "authority loss cannot publish an invented terminal fact"
            );
            assert!(!state(store, &attempt).await.progress.terminated);
        }
        tokio::time::timeout(BOUND, server).await.unwrap().unwrap();
        assert!(
            store
                .get("inventory_files", &attempt.inventory_id)
                .await
                .unwrap()
                .is_none()
        );
        if action == "grant" || action == "held-grant" {
            grants.0.send_replace(true);
        }
    }
}

pub(super) async fn generation_fence_after_physical_release(
    store: &Store,
    backend: &Arc<FactoryBackend>,
    session: &AuthenticatedSession,
) {
    let root = tempfile::tempdir().unwrap();
    let attempt = DownloadAttempt::new(DownloadAttemptData {
        download_id: id("release-generation"),
        inventory_id: id("release-generation-inventory"),
        repository_id: id("huggingface:publisher/model"),
        source: source(),
        node_id: NodeId::new("download-node").unwrap(),
        model_root: root.path().into(),
        writer_generation: id("original-release-generation"),
        project: None,
        source_binding: backend
            .source_access(session, None, &source().host)
            .await
            .unwrap()
            .binding,
    })
    .unwrap();
    let model: ModelCard = serde_json::from_value(inventory(&attempt)["model"].clone()).unwrap();
    let initial = backend
        .admit_download(session, attempt.clone(), model.clone())
        .await
        .unwrap();
    let directory = root.path().join(installation_key(&attempt.source));
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("weights.bin"), b"abcd").unwrap();
    let (entered, paused) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let sink = Arc::new(StopAfterVerification {
        inner: Arc::new(observer(store, backend, session, &attempt)),
        root: root.path().into(),
        archive_checkpoints: Arc::default(),
        before_verified: std::sync::Mutex::new(Some((entered, resume))),
    });
    let files = FileDownloads::new(
        root.path().into(),
        Arc::new(FixtureCatalog {
            source: attempt.source.clone(),
            file: DownloadFile {
                format: DownloadFormat::File,
                path: "weights.bin".into(),
                url: "http://127.0.0.1:1/not-requested".parse().unwrap(),
                bytes: Some(4),
                sha256: Some(hex::encode(Sha256::digest(b"abcd"))),
            },
        }),
        sink,
        DownloadLimits {
            per_file_bytes: 16,
            transfer_bytes: 16,
        },
    )
    .unwrap();
    let transfer = tokio::spawn(async move { files.transfer(initial.progress.clone()).await });
    tokio::time::timeout(BOUND, paused).await.unwrap().unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            root.path()
                .join(format!(".{}.lock", installation_key(&attempt.source))),
        )
        .unwrap();
    lock.try_lock()
        .expect("independent adapter acquires after original physical release");
    let replacement = DownloadAttempt::new(DownloadAttemptData {
        writer_generation: id("newer-generation"),
        ..(*attempt).clone()
    })
    .unwrap();
    // The real fresh-admission path does not replace an existing generation merely because a
    // lock is free. Separately exercise the existing current-record fence at this exact cutoff.
    assert!(
        backend
            .admit_download(session, replacement.clone(), model)
            .await
            .is_err()
    );
    let current = state(store, &attempt).await;
    let next = DownloadState::new(DownloadStateData {
        attempt: replacement.clone(),
        ..(*current).clone()
    })
    .unwrap();
    put(
        store,
        session,
        DOWNLOAD_KIND,
        &attempt.download_id,
        &serde_json::to_value(next).unwrap(),
    )
    .await;
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(BOUND, transfer)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let saved = state(store, &attempt).await;
    assert_eq!(saved.attempt, replacement);
    assert!(!saved.progress.terminated && saved.verified_manifest.is_none());
    assert!(
        store
            .get("inventory_files", &attempt.inventory_id)
            .await
            .unwrap()
            .is_none()
    );
}
