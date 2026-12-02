use super::*;

// A fixture-only database rejection proves the original admission never committed. A transport
// error cannot establish that fact. No production hook or generic fault framework is involved.
pub(super) async fn reject_admission(reject: bool) {
    let pool =
        sqlx::PgPool::connect(&std::env::var("IRONLOOM_PROJECTS_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
    if reject {
        sqlx::query("CREATE FUNCTION ironloom.reject_project_admission() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture rejects never-sent project admission'; END $$")
            .execute(&pool).await.unwrap();
        sqlx::query("CREATE TRIGGER reject_project_admission BEFORE UPDATE OF admitted_at ON ironloom.authorization_outbox FOR EACH ROW WHEN (NEW.body->>'resource_kind'='project_access' AND OLD.admitted_at IS NULL AND NEW.admitted_at IS NOT NULL) EXECUTE FUNCTION ironloom.reject_project_admission()")
            .execute(&pool).await.unwrap();
    } else {
        sqlx::query("DROP TRIGGER reject_project_admission ON ironloom.authorization_outbox")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP FUNCTION ironloom.reject_project_admission()")
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;
}

pub(super) async fn revoked_viewer_is_not_replayed(
    backend: &FactoryBackend,
    authority: &ProjectGrantFixture,
    installation: &ActorId,
    project: &ProjectId,
    admin: &ironloom_runtime::authentication::SessionGrant,
    creator: &ironloom_runtime::authentication::SessionGrant,
) {
    let viewer = Relationship::new(
        format!("operator:{}", admin.session.operator_id.as_str()),
        "viewer",
        format!("project:{}", project.as_str()),
    )
    .unwrap();
    let administrator = Relationship::new(
        format!("operator:{}", creator.session.operator_id.as_str()),
        "administrator",
        format!("installation:{}", installation.as_str()),
    )
    .unwrap();
    authority
        .inner
        .write(vec![administrator.clone()], vec![viewer.clone()])
        .await
        .unwrap();
    backend
        .self_grant_project(
            creator.session.clone(),
            project.clone(),
            CommandId::new("unrelated-creator-view").unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !backend
            .projects(
                admin.session.clone(),
                ProjectQuery::new(ProjectQueryData {
                    after: None,
                    limit: Counter::new(100)
                })
                .unwrap()
            )
            .await
            .unwrap()
            .projects
            .iter()
            .any(|p| p.project_id == *project),
        "another self-grant must not restore a revoked historical viewer"
    );
    assert!(
        backend
            .self_grant_project(
                admin.session.clone(),
                project.clone(),
                CommandId::new("explicit-private-admin-view").unwrap()
            )
            .await
            .is_err(),
        "applied receipt replay is no-write, so current revoked View still denies the summary"
    );
    backend
        .self_grant_project(
            admin.session.clone(),
            project.clone(),
            CommandId::new("fresh-private-admin-view").unwrap(),
        )
        .await
        .unwrap();
    authority
        .inner
        .write(vec![], vec![administrator])
        .await
        .unwrap();
}

pub(super) async fn unknown_owner_blocks_new_grants(
    backend: &FactoryBackend,
    authority: &ProjectGrantFixture,
    store: &Store,
    root: &std::path::Path,
    creator: &ironloom_runtime::authentication::SessionGrant,
    admin: &ironloom_runtime::authentication::SessionGrant,
) {
    let request: CreateProject =
        serde_json::from_value(json!({"command_id":"unknown-owner-original",
        "name":"Applied lost owner result","repository":null,"source_credential_id":null}))
        .unwrap();
    let calls_before = authority.calls.load(std::sync::atomic::Ordering::SeqCst);
    authority
        .lose_next
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        Arc::new(backend.clone())
            .create_project(creator.session.clone(), request.clone())
            .await,
        Err(ServiceError::Unavailable)
    ));
    let original = store
        .project_page(None, 101)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.name == "Applied lost owner result")
        .unwrap();
    assert!(
        backend
            .projects(
                creator.session.clone(),
                ProjectQuery::new(ProjectQueryData {
                    after: None,
                    limit: Counter::new(100)
                })
                .unwrap()
            )
            .await
            .unwrap()
            .projects
            .iter()
            .any(|p| p.project_id == original.project),
        "stock FGA applied the original owner write before its result was lost"
    );
    let native = store
        .get("project_native", &id(original.project.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(native.body["phase"], "never_started");
    assert!(!root.join(original.project.as_str()).exists());
    assert!(matches!(
        backend
            .self_grant_project(
                admin.session.clone(),
                original.project.clone(),
                CommandId::new("cannot-overtake-owner").unwrap()
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(
        Arc::new(backend.clone())
            .create_project(creator.session.clone(), request)
            .await
            .is_err()
    );
    assert!(backend.recover_grants().await.is_err());
    assert_eq!(
        authority.calls.load(std::sync::atomic::Ordering::SeqCst),
        calls_before + 1,
        "replay, maintenance and conflicting new self-grant never resend or replace the admitted original"
    );
    assert_eq!(
        store
            .get("project_native", &id(original.project.as_str()))
            .await
            .unwrap()
            .unwrap()
            .body,
        native.body
    );
    assert_eq!(
        store
            .project_page(None, 101)
            .await
            .unwrap()
            .iter()
            .filter(|p| p.project == original.project)
            .count(),
        1
    );
}

pub(super) async fn single_connection_self_grant(
    authentication: &Arc<AuthenticationBackend>,
    authority: &Arc<ProjectGrantFixture>,
    root: &std::path::Path,
    project: &ProjectId,
    admin: &ironloom_runtime::authentication::SessionGrant,
) {
    let options = std::env::var("IRONLOOM_PROJECTS_TEST_DATABASE_URL")
        .unwrap()
        .parse::<sqlx::postgres::PgConnectOptions>()
        .unwrap();
    let store = Store::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_with(options)
            .await
            .unwrap(),
    );
    let backend = FactoryBackend::new(
        store.clone(),
        authentication.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("catalog-node").unwrap(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: root.into(),
        },
    )
    .await
    .unwrap();
    let command = CommandId::new("single-slot-viewer").unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        backend.self_grant_project(admin.session.clone(), project.clone(), command.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    let (first, second) = tokio::join!(
        backend.self_grant_project(admin.session.clone(), project.clone(), command.clone()),
        backend.self_grant_project(admin.session.clone(), project.clone(), command)
    );
    assert!(
        first.is_ok() && second.is_ok(),
        "exact applied replays make progress with a single pool slot"
    );
    store.close().await;
}
