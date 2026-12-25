use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ironloom_policy::live::AuthorizationError;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[derive(Default)]
struct Grants {
    hold_next_use: std::sync::atomic::AtomicBool,
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl Authority for Grants {
    fn check(&self, check: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
            if check.permission == Permission::UseCredential
                && self
                    .hold_next_use
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.reached.notify_one();
                self.release.notified().await;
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
fn id(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}
fn jwt(value: Value) -> String {
    format!(
        "header.{}.signature",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value).unwrap())
    )
}
fn login() -> Value {
    serde_json::json!({"auth_mode":"chatgpt","tokens":{
        "id_token":jwt(serde_json::json!({"https://api.openai.com/auth":{"chatgpt_account_id":"selected-account","chatgpt_user_id":"original-user","chatgpt_account_is_fedramp":false}})),
        "access_token":jwt(serde_json::json!({"exp":4_000_000_000u64})),"refresh_token":"original-refresh",
        "oauth_provenance":{"issuer":"https://auth.openai.com","client_id":"supported-client"},"login_owner_id":"original-login-owner","account_id":"selected-account"
    },"last_refresh":"2026-11-28T12:00:00Z"})
}
async fn saved(
    database: &TestDatabase,
    backend: &FactoryBackend,
    credential: &CredentialId,
) -> (CredentialState, credential_material::AccountMaterial) {
    use sqlx::Row;
    // One MVCC statement observes the atomic metadata/material commit, even during caller loss.
    let pool = sqlx::PgPool::connect(&database.url()).await.unwrap();
    let row=sqlx::query("SELECT r.body,r.revision::text AS metadata_revision,c.revision::text AS secret_revision,c.protected_secret FROM ironloom.records r JOIN ironloom.credentials c ON c.credential_id=r.record_id WHERE r.kind=$1 AND r.record_id=$2")
        .bind(KIND).bind(credential.as_str()).fetch_one(&pool).await.unwrap();
    let state: CredentialState = serde_json::from_value(row.get("body")).unwrap();
    assert_eq!(
        row.get::<String, _>("metadata_revision"),
        row.get::<String, _>("secret_revision")
    );
    assert_eq!(
        state.revision.get().to_string(),
        row.get::<String, _>("secret_revision")
    );
    let ciphertext: Vec<u8> = row.get("protected_secret");
    pool.close().await;
    let bytes = backend
        .authentication
        .open_credential(&state.owner, credential, &ciphertext)
        .unwrap();
    let credential_material::Material::ChatgptOauth { account } =
        serde_json::from_slice(&bytes).unwrap()
    else {
        panic!("typed account")
    };
    (state, account)
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn durable_rotation_survives_caller_loss_and_uncertain_refresh_requires_replacement() {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    let installation = id("account-refresh-fixture");
    store
        .initialize(&installation, b"fixture-bootstrap")
        .await
        .unwrap();
    let grants = Arc::new(Grants::default());
    let authentication = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            grants.clone(),
            SecretCipher::new(&[7; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let session = authentication
        .register(
            serde_json::from_value(
                serde_json::json!({"username":"refresh-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("fixture-bootstrap"),
        )
        .await
        .unwrap()
        .session;
    authentication
        .bootstrap(
            session.clone(),
            serde_json::from_value(serde_json::json!({"token":"fixture-bootstrap"})).unwrap(),
        )
        .await
        .unwrap();
    let node = NodeId::new("refresh-node").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new(installation.as_str()).unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("fixture-host").unwrap(),
                approved_by: session.operator_id.clone(),
                public_key: id("fixture-key"),
                key_access_ref: CredentialId::new("fixture-key-reference").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        authentication,
        grants.clone(),
        BackendInfrastructure {
            node_id: node.clone(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: PathBuf::from("/unused-fixture-projects"),
        },
    )
    .await
    .unwrap();
    for scenario in [
        "caller-deadline",
        "caller-loss",
        "response-lost",
        "process-loss",
        "identity-change",
        "changed-access-user",
        "conflicting-access-users",
        "expired-response",
        "omitted-fields",
        "lease-expires-after-refresh-grant",
        "cancel-during-refresh",
        "unauthorized",
        "rate-limited",
    ] {
        let project = ProjectId::new(scenario).unwrap();
        let conversation = ConversationId::new(scenario).unwrap();
        let assignment = AssignmentId::new(scenario).unwrap();
        let worker = WorkerId::new(scenario).unwrap();
        let inference = InferenceId::new(scenario).unwrap();
        let summary=Box::pin(backend.credential(session.clone(),serde_json::from_value(serde_json::json!({"command_id":format!("credential-{scenario}"),"credential_id":null,"expected_revision":"0","operation":"create","label":scenario,"secret":{"type":"chatgpt_oauth","completed_login":login().to_string(),"inference_consent":true},"grantee":null,"permissions":[],"revoke":false})).unwrap())).await.unwrap().unwrap();
        let credential = summary.credential_id.clone();
        let Operation::Write(mut batch) = store
            .begin(
                &session.operator_id,
                &CommandId::new(format!("queue-{scenario}")).unwrap(),
                &Value::Null,
                &id(scenario),
            )
            .await
            .unwrap()
        else {
            panic!("fresh queue")
        };
        batch
            .create_project(&project, scenario, Some(&id(node.as_str())))
            .await
            .unwrap();
        batch
            .create_conversation(&conversation, &project)
            .await
            .unwrap();
        batch
            .enqueue_dispatch(
                &assignment,
                &project,
                &node,
                &serde_json::json!({"fixture":"rotation"}),
            )
            .await
            .unwrap();
        (*batch).commit(&serde_json::json!({})).await.unwrap();
        let claim = store
            .claim_next(&node, &id(scenario), Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        let Operation::Write(mut batch) = store
            .begin(
                &session.operator_id,
                &CommandId::new(format!("request-{scenario}")).unwrap(),
                &Value::Null,
                &id(scenario),
            )
            .await
            .unwrap()
        else {
            panic!("fresh request")
        };
        batch.prepare_inference(&claim,&worker,&inference,&serde_json::json!({"assignment_id":assignment,"worker_id":worker,"inference_id":inference})).await.unwrap();
        batch
            .observe_inference(
                &claim,
                &inference,
                ironloom_storage::postgres::requests::InferenceState::Running,
                None,
            )
            .await
            .unwrap();
        (*batch).commit(&serde_json::json!({})).await.unwrap();
        let (state, account) = saved(&database, &backend, &credential).await;
        let guard = store
            .inference_credentials(
                &session.operator_id,
                &session.session_id,
                &inference,
                &conversation,
            )
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/oauth/token", listener.local_addr().unwrap());
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(split) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..split]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= split + 4 + length {
                        let body: Value =
                            serde_json::from_slice(&bytes[split + 4..split + 4 + length]).unwrap();
                        assert_eq!(
                            body,
                            serde_json::json!({"grant_type":"refresh_token","client_id":"supported-client","refresh_token":"original-refresh","refresh_reason":"proactive_expiry"})
                        );
                        break;
                    }
                }
            }
            seen_tx.send(()).unwrap();
            release_rx.await.unwrap();
            if scenario == "response-lost" {
                return;
            }
            let body=match scenario {
                "identity-change"=>serde_json::json!({"access_token":jwt(serde_json::json!({"exp":4_100_000_000u64})),"id_token":jwt(serde_json::json!({"https://api.openai.com/auth":{"chatgpt_account_id":"other-account","chatgpt_user_id":"original-user"}})),"refresh_token":"rotated-refresh"}),
                "changed-access-user"=>serde_json::json!({"access_token":jwt(serde_json::json!({"exp":4_100_000_000u64,"https://api.openai.com/auth":{"user_id":"other-user"}})),"refresh_token":"rotated-refresh"}),
                "conflicting-access-users"=>serde_json::json!({"access_token":jwt(serde_json::json!({"exp":4_100_000_000u64,"https://api.openai.com/auth":{"chatgpt_user_id":"original-user","user_id":"other-user"}})),"refresh_token":"rotated-refresh"}),
                "expired-response"=>serde_json::json!({"access_token":jwt(serde_json::json!({"exp":1})),"refresh_token":"rotated-refresh"}),
                "omitted-fields"=>serde_json::json!({}),
                _=>serde_json::json!({"access_token":jwt(serde_json::json!({"exp":4_100_000_000u64})),"refresh_token":"rotated-refresh"}),
            }.to_string();
            let status = match scenario {
                "unauthorized" => "401 Unauthorized",
                "rate-limited" => "429 Too Many Requests",
                _ => "200 OK",
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let copy = backend.clone();
        let session_copy = session.clone();
        let project_copy = project.clone();
        let conversation_copy = conversation.clone();
        let job = tokio::spawn(async move {
            copy.refresh_inference_account(
                AccountRefresh {
                    guard,
                    state,
                    account,
                    session: session_copy,
                    project: project_copy,
                    conversation: conversation_copy,
                },
                &endpoint,
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), seen_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            store.renew_claim(&claim, Duration::from_secs(30)),
        )
        .await
        .expect("heartbeat stays live while refresh HTTP is held")
        .unwrap();
        if scenario == "cancel-during-refresh" {
            tokio::time::timeout(Duration::from_secs(2), async {
                let Operation::Write(mut control) = store
                    .begin(
                        &session.operator_id,
                        &CommandId::new(format!("cancel-{scenario}")).unwrap(),
                        &Value::Null,
                        &id(&format!("conversation:{scenario}")),
                    )
                    .await
                    .unwrap()
                else {
                    panic!("fresh control")
                };
                control
                    .set_dispatch_control(&assignment, &project, false, true)
                    .await
                    .unwrap();
                (*control).commit(&serde_json::json!({})).await.unwrap();
            })
            .await
            .expect("committed control stays live while refresh HTTP is held");
        }
        let (intent, pending) = saved(&database, &backend, &credential).await;
        assert_eq!(intent.revision.get(), 2);
        assert!(pending.refresh_pending, "intent committed before send");
        if scenario == "lease-expires-after-refresh-grant" {
            store
                .renew_claim(&claim, Duration::from_secs(1))
                .await
                .unwrap();
            grants
                .hold_next_use
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if matches!(scenario, "caller-deadline" | "caller-loss") {
            // Deadline/caller loss drops only the wait, never its already owned rotation task.
            if scenario == "caller-deadline" {
                assert!(
                    tokio::time::timeout(Duration::from_millis(5), job)
                        .await
                        .is_err()
                );
            } else {
                let waiter = tokio::spawn(job);
                waiter.abort();
                let _ = waiter.await;
            }
            release_tx.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if saved(&database, &backend, &credential)
                        .await
                        .0
                        .revision
                        .get()
                        == 3
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        } else if scenario == "process-loss" {
            // A process death has no surviving task; its previously committed intent is not replayable.
            job.abort();
            assert!(job.await.unwrap_err().is_cancelled());
            release_tx.send(()).unwrap();
        } else {
            release_tx.send(()).unwrap();
            if scenario == "lease-expires-after-refresh-grant" {
                tokio::time::timeout(Duration::from_secs(5), grants.reached.notified())
                    .await
                    .unwrap();
                // The rotated observation is durable before the delayed final grant returns.
                assert_eq!(
                    saved(&database, &backend, &credential)
                        .await
                        .0
                        .revision
                        .get(),
                    3
                );
                let pool = sqlx::PgPool::connect(&database.url()).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let expired: bool = sqlx::query_scalar("SELECT lease_expires_at <= clock_timestamp() FROM ironloom.dispatch WHERE assignment_id=$1")
                            .bind(assignment.as_str()).fetch_one(&pool).await.unwrap();
                        if expired { break; }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.unwrap();
                pool.close().await;
                grants.release.notify_one();
            }
            let result = job.await.unwrap();
            if scenario == "lease-expires-after-refresh-grant" {
                assert!(matches!(result, Err(ServiceError::Conflict)));
            } else if matches!(
                scenario,
                "response-lost"
                    | "identity-change"
                    | "changed-access-user"
                    | "conflicting-access-users"
                    | "expired-response"
                    | "cancel-during-refresh"
                    | "unauthorized"
                    | "rate-limited"
            ) {
                assert!(result.is_err());
            } else {
                assert!(result.is_ok());
            }
        }
        server.await.unwrap();
        let (state, account) = saved(&database, &backend, &credential).await;
        if matches!(
            scenario,
            "response-lost"
                | "identity-change"
                | "changed-access-user"
                | "conflicting-access-users"
                | "process-loss"
                | "unauthorized"
                | "rate-limited"
        ) {
            assert!(account.refresh_pending);
            assert_eq!(state.revision.get(), 2);
            let guard = store
                .inference_credentials(
                    &session.operator_id,
                    &session.session_id,
                    &inference,
                    &conversation,
                )
                .await
                .unwrap();
            assert!(
                matches!(
                    backend
                        .inference_credential_material(
                            guard,
                            &session,
                            &credential,
                            ironloom_observability::factory::BillingMode::Account,
                            &project,
                            &conversation
                        )
                        .await,
                    Err(ServiceError::Validation(_))
                ),
                "reconstruction requires explicit replacement, never a second request"
            );
        } else {
            assert_eq!(state.revision.get(), 3);
            assert!(!account.refresh_pending);
            assert_eq!(account.login_owner_id.as_str(), "original-login-owner");
            assert_eq!(account.account_id.as_str(), "selected-account");
            assert_eq!(
                account.refresh_token.expose(),
                if scenario == "omitted-fields" {
                    "original-refresh"
                } else {
                    "rotated-refresh"
                }
            );
        }
        // The fixture retains claims: a refresh observation is not remote or role completion.
    }
}
