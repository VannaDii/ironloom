//! Public assignment source-freeze authority using a scripted response, never provider I/O.
use ironloom_core::*;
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
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{
        Operation, Store,
        mutations::MutationState,
        paths::{PathAccess, PathArea, PathOperation},
    },
    secrets::SecretCipher,
};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
fn id(text: &str) -> ActorId {
    ActorId::new(text).unwrap()
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
#[derive(Default)]
struct Grants(AtomicBool);
impl Authority for Grants {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async move {
            if self.0.load(Ordering::SeqCst) {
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
struct ScriptedResponse;
struct ScriptedRead;
impl ironloom_models::providers::Provider for ScriptedRead {
    fn stream(
        &self,
        request: ironloom_models::factory::InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            let call = json!({"tool_call_id":"frozen-read", "name":"files", "arguments":{"action":"read", "path":"inspected.txt"}});
            for (kind, text, tool_call_id) in [
                ("tool_ready", call.to_string(), Some("frozen-read")),
                ("completed", String::new(), None),
            ] {
                sender.send(decode(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":tool_call_id,"usage":null,"kind":kind,"text":text,"state":null}))).await.unwrap();
            }
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
impl ironloom_models::providers::Provider for ScriptedResponse {
    fn stream(
        &self,
        request: ironloom_models::factory::InferenceRequest,
    ) -> BoxFuture<
        '_,
        Result<
            ironloom_models::providers::InferenceStream,
            ironloom_models::providers::AdapterError,
        >,
    > {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            for (kind, text) in [
                ("text_delta", "Scripted fixture response."),
                ("completed", ""),
            ] {
                sender.send(decode(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":null,"usage":null,"kind":kind,"text":text,"state":null}))).await.unwrap();
            }
            Ok(receiver)
        })
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
#[tokio::test]
#[ignore = "requires disposable PostgreSQL; scripted public role setup, no provider I/O"]
async fn public_freeze_resume_rechecks_original_worker_session_and_dispatch_scope() {
    let options = sqlx::postgres::PgConnectOptions::from_str(
        &std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap(),
    )
    .unwrap()
    .disable_statement_logging();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let name = format!("ironloom_validation_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options.database(&name))
        .await
        .unwrap();
    let store = Store::from_pool(pool.clone());
    store
        .initialize(&id("installation"), b"fixture-token")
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
            decode(json!({"username":"validation-owner","password":"fixture-password-only"})),
            None,
            Some("fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        login.session.clone(),
        decode(json!({"token":"fixture-token"})),
    )
    .await
    .unwrap();
    let session = login.session;
    let node = NodeId::new("node").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new("installation").unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("host").unwrap(),
                approved_by: session.operator_id.clone(),
                public_key: id("fixture-key"),
                key_access_ref: CredentialId::new("key").unwrap(),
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
            auth.clone(),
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
    let credential=backend.credential(session.clone(),decode(json!({"command_id":"credential","credential_id":null,"expected_revision":"0","operation":"create","label":"fixture","secret":{"type":"token","value":"inert fixture material"},"grantee":null,"permissions":[],"revoke":false}))).await.unwrap().unwrap().credential_id.clone();
    backend.configure(session.clone(),decode(json!({"command_id":"setup","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false}}}))).await.unwrap();
    let project = ProjectId::new("project").unwrap();
    let repository = root.path().join(project.as_str()).join("repository");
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
            "test: seed validation fixture",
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
    let Operation::Write(mut setup) = store
        .begin(
            &session.operator_id,
            &CommandId::new("project").unwrap(),
            &json!({}),
            &id("project"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh project")
    };
    setup
        .create_project(&project, "Fixture", Some(&id(node.as_str())))
        .await
        .unwrap();
    setup.commit(&json!({})).await.unwrap();
    let configured=backend.configure(session.clone(),decode(json!({"command_id":"configure","project_id":project,"expected_revision":"1","changes":{
        "endpoints":[{"provider":"fixture","base":"https://provider.invalid/v1/","dialect":"responses","billing":"api_key","streaming":true,"tools":true,"stream_usage":true,"reasoning_efforts":[]}],
        "models":[{"profile_id":"fixture","provider":"fixture","model_id":"inert-model","generation_controls":{"max_output_tokens":"128","max_duration_ms":"60000","repetition_window":"16"},"credential_id":credential,"billing":"api_key","engine":null,"device_bindings":[]}],
        "roles":[{"name":"Fixture worker","role_id":"product-manager","enabled":true,"model_profile_id":"fixture","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"product-manager"}]
    }}))).await.unwrap();
    assert!(
        configured.execution_ready,
        "{:?}",
        configured.unmet_prerequisites
    );
    let conversation = backend
        .create_conversation(
            session.clone(),
            decode(json!({"command_id":"conversation","project_id":project})),
        )
        .await
        .unwrap();
    backend.command(session.clone(),decode(json!({"command_id":"input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Source freeze fixture"}}}))).await.unwrap();
    let claim = store
        .claim_next(&node, &id("instance"), Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let worker = WorkerId::new("worker").unwrap();
    backend
        .clone()
        .start_role_response(
            claim.clone(),
            worker.clone(),
            id("product-manager"),
            "Scripted worker registration".into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(ScriptedResponse) as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
        .await
        .unwrap()
        .unwrap();
    let workspace = backend.assignment_workspace(&claim, &worker).await.unwrap();
    assert!(workspace.root().is_dir());
    std::fs::write(
        workspace.root().join("inspected.txt"),
        "Frozen source remains readable.",
    )
    .unwrap();
    let Operation::Write(mut pending) = store
        .begin(
            &session.operator_id,
            &CommandId::new("pending-source-write").unwrap(),
            &json!({}),
            &id("pending-source-write"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh write admission")
    };
    let pending_id = id("pending-source-write");
    assert!(
        pending
            .prepare_mutation(
                &claim,
                &pending_id,
                &id("workspace.file"),
                &json!({"path":"inspected.txt"})
            )
            .await
            .unwrap()
    );
    pending
        .acquire_paths(
            &claim,
            &worker,
            &PathOperation::Mutation(pending_id.clone()),
            &[PathAccess::new(PathArea::Workspace, "inspected.txt".into(), false).unwrap()],
        )
        .await
        .unwrap();
    pending.commit(&json!({})).await.unwrap();
    let frozen = backend
        .freeze_assignment_source(&claim, &worker)
        .await
        .unwrap();
    assert!(frozen.frozen && !frozen.drained);
    assert!(
        backend
            .capture_assignment_validation_content(&claim, &worker, frozen.revision)
            .await
            .is_err()
    );
    assert!(
        store
            .get("validation_content", &id(claim.assignment_id.as_str()))
            .await
            .unwrap()
            .is_none(),
        "active original mutations must drain before content capture"
    );

    backend
        .clone()
        .start_role_response(
            claim.clone(),
            worker.clone(),
            id("product-manager"),
            "Scripted worker registration".into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(ScriptedRead) as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        backend
            .clone()
            .advance_role(claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .is_err(),
        "an original unresolved writer still excludes the frozen read"
    );
    assert!(
        store
            .get("file_outcome", &id("file-worker-frozen-read"))
            .await
            .unwrap()
            .is_none()
    );
    let Operation::Write(mut stopped) = store
        .begin(
            &session.operator_id,
            &CommandId::new("source-not-applied").unwrap(),
            &json!({}),
            &id("source-not-applied"),
        )
        .await
        .unwrap()
    else {
        panic!("fresh original observation")
    };
    stopped
        .observe_mutation(&claim, &pending_id, MutationState::NotApplied)
        .await
        .unwrap();
    stopped
        .release_paths(&claim, &PathOperation::Mutation(pending_id))
        .await
        .unwrap();
    stopped.commit(&json!({})).await.unwrap();
    let drained = backend
        .freeze_assignment_source(&claim, &worker)
        .await
        .unwrap();
    assert!(drained.drained && drained.revision == frozen.revision);
    backend
        .clone()
        .advance_role(claim.clone(), worker.clone(), BTreeMap::new())
        .await
        .unwrap();
    let read_key = id("file-worker-frozen-read");
    let outcome = store.get("file_outcome", &read_key).await.unwrap().unwrap();
    assert_eq!(outcome.body["status"], "succeeded");
    assert_eq!(outcome.body["content"], "Frozen source remains readable.");
    let read_mutations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ironloom.external_mutations WHERE mutation_id=$1")
            .bind(read_key.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        read_mutations, 0,
        "reads must not manufacture mutation journals"
    );
    let owners: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ironloom.file_owners WHERE assignment_id=$1")
            .bind(claim.assignment_id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        owners, 0,
        "read completion leaves no source-write ownership"
    );
    let captured = backend
        .capture_assignment_validation_content(&claim, &worker, frozen.revision)
        .await
        .unwrap();
    assert_eq!(captured.content.assignment_id, claim.assignment_id);
    assert_eq!(captured.content.mutation_fence, claim.fence);
    backend
        .require_assignment_validation_content(&claim, &worker, &captured)
        .await
        .unwrap();
    let before_content = store
        .get("validation_content", &id(claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let original = store
        .get("source_freeze", &id(claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    let mut stale = claim.clone();
    stale.fence = Counter::new(claim.fence.get() + 1);
    let mut foreign = claim.clone();
    foreign.project_id = ProjectId::new("foreign").unwrap();
    for rejected in [&stale, &foreign] {
        assert!(
            backend
                .freeze_assignment_source(rejected, &worker)
                .await
                .is_err()
        );
    }
    assert!(
        backend
            .resume_assignment_source(
                &claim,
                &WorkerId::new("foreign-worker").unwrap(),
                frozen.revision
            )
            .await
            .is_err()
    );
    grants.0.store(true, Ordering::SeqCst);
    assert!(
        backend
            .resume_assignment_source(&claim, &worker, frozen.revision)
            .await
            .is_err()
    );
    assert!(
        backend
            .require_assignment_validation_content(&claim, &worker, &captured)
            .await
            .is_err()
    );
    let denied_content = store
        .get("validation_content", &id(claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (denied_content.revision, denied_content.body),
        (before_content.revision, before_content.body)
    );
    grants.0.store(false, Ordering::SeqCst);
    let unchanged = store
        .get("source_freeze", &id(claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (unchanged.revision, unchanged.body),
        (original.revision, original.body)
    );
    // Simulate an out-of-band dirty edit. It changes inspected content without a Git commit.
    let head_before =
        ironloom_worktrees::lifecycle::Workspace::repository_revision(root.path(), &project)
            .await
            .unwrap();
    std::fs::write(
        workspace.root().join("inspected.txt"),
        "Dirty edited source.",
    )
    .unwrap();
    assert!(
        backend
            .require_assignment_validation_content(&claim, &worker, &captured)
            .await
            .is_err()
    );
    let invalid = store
        .get("validation_content", &id(claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invalid.body["valid"], false);
    std::fs::write(
        workspace.root().join("inspected.txt"),
        "Frozen source remains readable.",
    )
    .unwrap();
    assert!(
        backend
            .require_assignment_validation_content(&claim, &worker, &captured)
            .await
            .is_err(),
        "restoring bytes cannot revive an invalidated content token"
    );
    assert!(
        backend
            .capture_assignment_validation_content(&claim, &worker, frozen.revision)
            .await
            .is_err(),
        "the same frozen revision cannot adopt changed content"
    );
    assert_eq!(
        head_before,
        ironloom_worktrees::lifecycle::Workspace::repository_revision(root.path(), &project)
            .await
            .unwrap()
    );
    let resumed = backend
        .resume_assignment_source(&claim, &worker, frozen.revision)
        .await
        .unwrap();
    assert!(!resumed.frozen && resumed.revision > frozen.revision);
    assert!(
        backend
            .require_assignment_validation_content(&claim, &worker, &captured)
            .await
            .is_err()
    );
    assert!(
        backend
            .capture_assignment_validation_content(&claim, &worker, frozen.revision)
            .await
            .is_err()
    );
    std::fs::write(
        workspace.root().join("inspected.txt"),
        "Corrected source awaiting new validation.",
    )
    .unwrap();

    assert!(
        backend
            .resume_assignment_source(&claim, &worker, frozen.revision)
            .await
            .is_err()
    );
    let next = backend
        .freeze_assignment_source(&claim, &worker)
        .await
        .unwrap();
    let corrected = backend
        .capture_assignment_validation_content(&claim, &worker, next.revision)
        .await
        .unwrap();
    assert_ne!(
        corrected.content.source_digest,
        captured.content.source_digest
    );
    assert_ne!(corrected.freeze_revision, captured.freeze_revision);
    backend
        .require_assignment_validation_content(&claim, &worker, &corrected)
        .await
        .unwrap();
    let mut forged = corrected.clone();
    forged.freeze_revision = frozen.revision;
    assert!(
        backend
            .require_assignment_validation_content(&claim, &worker, &forged)
            .await
            .is_err()
    );
    auth.logout(session).await.unwrap();
    assert!(
        backend
            .require_assignment_validation_content(&claim, &worker, &corrected)
            .await
            .is_err()
    );

    assert!(
        backend
            .resume_assignment_source(&claim, &worker, next.revision)
            .await
            .is_err()
    );
    let after_logout = store
        .get("source_freeze", &id(claim.assignment_id.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_logout.revision, next.revision);
    assert_eq!(after_logout.body["frozen"], true);
    drop((backend, store, auth));
    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
