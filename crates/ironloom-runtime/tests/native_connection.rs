use ironloom_core::*;
use ironloom_native::enrollment::{EnrollmentError, Registration};
use ironloom_policy::{
    factory::{AuthorityCheck, AuthorizationOutcome},
    live::{Authority, AuthorizationError, Relationship},
};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    backend::{BackendInfrastructure, FactoryBackend},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    postgres::{Store, native::scope},
    secrets::SecretCipher,
};
use ironloom_test_support::TestDatabase;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

struct ScriptedAuthority;
impl Authority for ScriptedAuthority {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async { AuthorizationOutcome::Allowed })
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
fn command(id: &str, generation: u64, operation: &str, extra: Value) -> NativeConnectionCommand {
    let mut value = json!({"command_id":id,"node_id":"native-node","expected_generation":generation.to_string(),"operation":operation,"protected_registration":null,"enabled":null});
    value
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}
fn import() -> String {
    json!({"auth_mode":"chatgpt","OPENAI_API_KEY":null,"tokens":{"id_token":"fixture-id-token","access_token":"fixture-account-access","refresh_token":"fixture-account-refresh","account_id":"external-account","oauth_provenance":{"issuer":"https://auth.openai.com","client_id":"issued-client"}},"last_refresh":"2026-11-28T00:00:00Z"}).to_string()
}
fn registration(server: &str, expiry: &str) -> Registration {
    Registration {
        server: ServerId::new(server).unwrap(),
        environment: EnvironmentId::new("environment").unwrap(),
        token: "fixture-control-token".into(),
        expires_at: expiry.into(),
    }
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn native_import_refresh_commit_and_callbacks_obey_current_identity_generation_and_session() {
    let database = TestDatabase::create().await;
    let store = Store::connect(&database.url()).await.unwrap();
    store
        .initialize(
            &ActorId::new("fixture-installation").unwrap(),
            b"fixture-setup",
        )
        .await
        .unwrap();
    let authority = Arc::new(ScriptedAuthority);
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[7; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let user = auth
        .register(
            serde_json::from_value(
                json!({"username":"native-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("fixture-setup"),
        )
        .await
        .unwrap();
    let node = NodeId::new("native-node").unwrap();
    let root = tempfile::tempdir().unwrap();
    let infrastructure = BackendInfrastructure {
        node_id: node.clone(),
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
    let session = user.session;
    let initial = backend.native_connection(session.clone()).await.unwrap();
    assert_eq!(initial.generation.get(), 0);
    let wrong = command(
        "wrong-import",
        0,
        "import",
        json!({"protected_registration":"{}"}),
    );
    assert!(matches!(
        backend.configure_native(session.clone(), wrong).await,
        Err(ServiceError::Validation(_))
    ));
    assert_eq!(
        backend
            .native_connection(session.clone())
            .await
            .unwrap()
            .generation
            .get(),
        0
    );
    let request = command(
        "import",
        0,
        "import",
        json!({"protected_registration":import()}),
    );
    let state = backend
        .configure_native(session.clone(), request.clone())
        .await
        .unwrap();
    assert_eq!(state.generation.get(), 1);
    assert_eq!(state.status, NativeConnectionStatus::Connecting);
    let id = scope(&session.operator_id, &node).unwrap();
    let current = store.get("native_connection", &id).await.unwrap().unwrap();
    let reference: CredentialId =
        serde_json::from_value(current.body["registration_id"].clone()).unwrap();
    // Only the original durable admission permits the initial enrollment effect.
    assert!(
        backend
            .native_registration_commit(
                reference.clone(),
                Counter::new(1),
                registration("server", "2099-01-01T00:00:00Z")
            )
            .await
            .is_err()
    );
    let (first, second) = tokio::join!(
        backend.admit_native_enrollment(reference.clone(), Counter::new(1)),
        backend.admit_native_enrollment(reference.clone(), Counter::new(1)),
    );
    assert_eq!(
        usize::from(first.is_ok()) + usize::from(second.is_ok()),
        1,
        "concurrent original starters must admit exactly one enrollment"
    );
    assert!(
        backend
            .admit_native_enrollment(reference.clone(), Counter::new(1))
            .await
            .is_err()
    );
    // A competing starter and a restart cannot adopt the admitted original or replace its account.
    let competing = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        infrastructure.clone(),
    )
    .await
    .unwrap();
    assert!(
        competing
            .admit_native_enrollment(reference.clone(), Counter::new(1))
            .await
            .is_err()
    );
    assert!(matches!(
        competing
            .configure_native(
                session.clone(),
                command(
                    "replace-unknown",
                    1,
                    "import",
                    json!({"protected_registration":import()}),
                )
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    let original = store
        .get(
            "native_registration",
            &ActorId::new(reference.as_str()).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        original.body["admission"],
        json!({"state":"admitted","generation":"1"})
    );
    let private = store.get("native_private", &id).await.unwrap().unwrap();
    let bytes = private.body.to_string();
    assert!(!bytes.contains("fixture-account") && !bytes.contains("fixture-id-token"));
    let client = reqwest::Client::new();
    let target = "https://chatgpt.com/backend-api/wham/remote/control/server/enroll";
    let authorized = backend
        .native_account_request(
            reference.clone(),
            Counter::new(1),
            client.post(target),
            false,
        )
        .await
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        authorized.headers()["authorization"],
        "Bearer fixture-account-access"
    );
    assert_eq!(
        authorized.headers()["ChatGPT-Account-ID"],
        "external-account"
    );
    assert!(matches!(
        backend
            .native_account_request(
                reference.clone(),
                Counter::new(1),
                client.post("https://other.example/enroll"),
                false
            )
            .await,
        Err(EnrollmentError::Authentication)
    ));
    for expiry in ["invalid", "2000-01-01T00:00:00Z"] {
        assert!(matches!(
            backend
                .native_registration_commit(
                    reference.clone(),
                    Counter::new(1),
                    registration("server", expiry)
                )
                .await,
            Err(EnrollmentError::Protocol)
        ));
    }
    assert!(matches!(
        backend
            .native_account_request(
                reference.clone(),
                Counter::new(1),
                client
                    .post(target)
                    .header("authorization", "Bearer different-account"),
                false
            )
            .await,
        Err(EnrollmentError::Authentication)
    ));
    let enrollment = backend
        .native_registration_commit(
            reference.clone(),
            Counter::new(1),
            registration("server", "2099-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let restarted = FactoryBackend::new(store.clone(), auth, authority, infrastructure)
        .await
        .unwrap();
    assert_eq!(
        restarted
            .native_connection(session.clone())
            .await
            .unwrap()
            .enrollment
            .as_ref(),
        Some(&enrollment)
    );
    let headers = restarted
        .native_control_headers(enrollment.clone())
        .await
        .unwrap();
    assert_eq!(headers["authorization"], "Bearer fixture-control-token");
    assert!(matches!(
        restarted
            .native_registration_commit(
                reference.clone(),
                Counter::new(1),
                registration("replacement-server", "2099-01-01T00:00:00Z")
            )
            .await,
        Err(EnrollmentError::Protocol)
    ));
    let mut wrong_scope = store
        .native_state(&session.operator_id, &NodeId::new("other-node").unwrap())
        .await
        .unwrap();
    assert!(
        restarted
            .validate_native(&mut wrong_scope, &enrollment, &session)
            .await
            .is_err()
    );
    drop(wrong_scope);
    let mut tx = store
        .native_state(&session.operator_id, &node)
        .await
        .unwrap();
    restarted
        .validate_native(&mut tx, &enrollment, &session)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let disabled = restarted
        .configure_native(
            session.clone(),
            command("disable", 1, "set_enabled", json!({"enabled":false})),
        )
        .await
        .unwrap();
    assert_eq!(disabled.generation.get(), 2);
    assert!(!disabled.enrollment.as_ref().unwrap().enabled);
    assert!(
        restarted
            .native_control_headers(enrollment.clone())
            .await
            .is_err()
    );
    assert!(
        restarted
            .native_registration_commit(
                reference.clone(),
                Counter::new(1),
                registration("server", "2099-01-01T00:00:00Z")
            )
            .await
            .is_err()
    );
    // Replaying the old import never replaces the current preference/generation.
    let replay = restarted
        .configure_native(session.clone(), request)
        .await
        .unwrap();
    assert_eq!(replay.generation.get(), 2);
    assert!(!replay.enrollment.as_ref().unwrap().enabled);
    let enabled = restarted
        .configure_native(
            session.clone(),
            command("enable", 2, "set_enabled", json!({"enabled":true})),
        )
        .await
        .unwrap();
    let enabled = enabled.enrollment.clone().unwrap();
    assert_eq!(enabled.authentication_generation.get(), 3);
    assert!(
        restarted
            .native_control_headers(enabled.clone())
            .await
            .is_ok()
    );
    let deleted = restarted
        .configure_native(session.clone(), command("delete", 3, "delete", json!({})))
        .await
        .unwrap();
    assert_eq!(deleted.generation.get(), 4);
    assert_eq!(deleted.status, NativeConnectionStatus::Disconnected);
    assert!(restarted.native_control_headers(enabled).await.is_err());
    assert!(
        restarted
            .native_account_request(
                reference.clone(),
                Counter::new(4),
                client.post(target),
                false
            )
            .await
            .is_err()
    );
    // Confirmed deletion permits an explicit new import, but an old response cannot confirm it.
    restarted
        .configure_native(
            session.clone(),
            command(
                "new-import",
                4,
                "import",
                json!({"protected_registration":import()}),
            ),
        )
        .await
        .unwrap();
    assert!(
        restarted
            .native_registration_commit(
                reference.clone(),
                Counter::new(1),
                registration("server", "2099-01-01T00:00:00Z")
            )
            .await
            .is_err()
    );
    let current = store.get("native_connection", &id).await.unwrap().unwrap();
    let next_reference: CredentialId =
        serde_json::from_value(current.body["registration_id"].clone()).unwrap();
    assert_ne!(next_reference, reference);
    restarted
        .admit_native_enrollment(next_reference.clone(), Counter::new(5))
        .await
        .unwrap();
    // Lost-response uncertainty survives Delete and rejects reimport. Delete is not remote proof.
    restarted
        .configure_native(
            session.clone(),
            command("delete-unknown", 5, "delete", json!({})),
        )
        .await
        .unwrap();
    assert!(matches!(
        restarted
            .configure_native(
                session.clone(),
                command(
                    "reimport-unknown",
                    6,
                    "import",
                    json!({"protected_registration":import()}),
                )
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(
        restarted
            .native_registration_commit(
                next_reference.clone(),
                Counter::new(5),
                registration("late-server", "2099-01-01T00:00:00Z")
            )
            .await
            .is_err()
    );
    let retained = store
        .get(
            "native_registration",
            &ActorId::new(next_reference.as_str()).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        retained.body["admission"],
        json!({"state":"admitted","generation":"5"})
    );
    assert_eq!(
        restarted
            .native_connection(session.clone())
            .await
            .unwrap()
            .status,
        NativeConnectionStatus::Disconnected
    );
    store
        .revoke_session(&session.session_id, &session.operator_id)
        .await
        .unwrap();
    assert!(restarted.native_connection(session).await.is_err());
    store.close().await;
}
