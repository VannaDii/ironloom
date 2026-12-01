use super::*;
use ironloom_policy::factory::{AuthorityCheck, Permission, ResourceKind};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

pub(super) struct HeldCheck {
    operator: OperatorId,
    lesson: LessonId,
    armed: AtomicBool,
    pub(super) entered: Notify,
    pub(super) release: Notify,
}
impl HeldCheck {
    pub(super) fn matches(&self, request: &AuthorityCheck) -> bool {
        request.operator_id == self.operator
            && request.permission == Permission::View
            && request.resource.kind == ResourceKind::Lesson
            && request.resource.id.as_str() == self.lesson.as_str()
            && self.armed.swap(false, Ordering::SeqCst)
    }
}
pub(super) struct HeldWrite {
    pub(super) tuple: Relationship,
    pub(super) armed: AtomicBool,
    pub(super) entered: Notify,
    pub(super) release: Notify,
}
pub(super) async fn reject_admission(reject: bool) {
    let pool = sqlx::PgPool::connect(&std::env::var("IRONLOOM_LESSONS_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    if reject {
        sqlx::query("CREATE FUNCTION ironloom.reject_lesson_admission() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture rejects never-sent lesson admission'; END $$").execute(&pool).await.unwrap();
        sqlx::query("CREATE TRIGGER reject_lesson_admission BEFORE UPDATE OF admitted_at ON ironloom.authorization_outbox FOR EACH ROW WHEN (NEW.body->>'resource_kind'='lesson' AND OLD.admitted_at IS NULL AND NEW.admitted_at IS NOT NULL) EXECUTE FUNCTION ironloom.reject_lesson_admission()").execute(&pool).await.unwrap();
    } else {
        sqlx::query("DROP TRIGGER reject_lesson_admission ON ironloom.authorization_outbox")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP FUNCTION ironloom.reject_lesson_admission()")
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;
}
fn command(
    name: &str,
    lesson: &LessonId,
    project: &ProjectId,
    revision: u64,
    operation: &str,
    scope: Option<&str>,
    content: Option<&str>,
) -> Command {
    let mut value =
        serde_json::to_value(mutate(name, project, revision, operation, scope, content)).unwrap();
    value["action"]["data"]["lesson_id"] = json!(lesson);
    serde_json::from_value(value).unwrap()
}
fn query(project: &ProjectId) -> LessonQuery {
    LessonQuery::new(LessonQueryData {
        project_id: project.clone(),
        assignment_id: None,
        scope: None,
        after: None,
        limit: Counter::new(100),
    })
    .unwrap()
}
async fn seed(
    store: &Store,
    projection: &Projection,
    origin: &ProjectId,
    owner: &OperatorId,
    name: &str,
) -> LessonId {
    let lesson = LessonId::new(name).unwrap();
    store
        .save_lesson(
            Lesson::new(LessonData {
                lesson_id: lesson.clone(),
                revision: Counter::new(1),
                origin_project: origin.clone(),
                origin_assignment: AssignmentId::new("private-assignment").unwrap(),
                source: id("fixture-source"),
                scope: RecordScope::Project,
                content: "Original project content".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let object = format!("lesson:{}", lesson.as_str());
    projection
        .inner
        .write(
            vec![
                tuple(
                    format!("project:{}", origin.as_str()),
                    "project",
                    object.clone(),
                ),
                tuple(
                    format!("operator:{}", owner.as_str()),
                    "manager",
                    object.clone(),
                ),
                tuple(format!("operator:{}", owner.as_str()), "sharer", object),
            ],
            vec![],
        )
        .await
        .unwrap();
    assert!(
        store
            .lesson_publication_current(&[(lesson.clone(), Counter::new(1))])
            .await
            .unwrap()
    );
    lesson
}
pub(super) async fn run(
    backend: &Arc<FactoryBackend>,
    projection: &Arc<Projection>,
    store: &Store,
    auth: &Arc<AuthenticationBackend>,
    origin: &ProjectId,
    alice: &ironloom_runtime::authentication::SessionGrant,
    bob: &ironloom_runtime::authentication::SessionGrant,
) {
    projection
        .inner
        .write(
            vec![tuple(
                format!("operator:{}", bob.session.operator_id.as_str()),
                "viewer",
                format!("project:{}", origin.as_str()),
            )],
            vec![],
        )
        .await
        .unwrap();
    let revoked = seed(
        store,
        projection,
        origin,
        &alice.session.operator_id,
        "z-revoked",
    )
    .await;
    let promote = command(
        "promote-exact",
        &revoked,
        origin,
        1,
        "set_scope",
        Some("installation"),
        None,
    );
    backend
        .lesson_command(alice.session.clone(), promote.clone())
        .await
        .unwrap();
    projection
        .inner
        .write(
            vec![],
            vec![
                tuple(
                    "operator:*".into(),
                    "viewer",
                    format!("lesson:{}", revoked.as_str()),
                ),
                tuple(
                    format!("project:{}", origin.as_str()),
                    "project",
                    format!("lesson:{}", revoked.as_str()),
                ),
            ],
        )
        .await
        .unwrap();
    let calls = projection.calls.load(Ordering::SeqCst);
    backend
        .lesson_command(
            alice.session.clone(),
            command(
                "edit-without-regrant",
                &revoked,
                origin,
                2,
                "edit",
                None,
                Some("Current content"),
            ),
        )
        .await
        .unwrap();
    backend
        .lesson_command(alice.session.clone(), promote)
        .await
        .unwrap();
    assert_eq!(
        projection.calls.load(Ordering::SeqCst),
        calls,
        "content-only edit/applied scope replay sends no permission writes"
    );
    assert!(
        !backend
            .lessons(bob.session.clone(), query(origin))
            .await
            .unwrap()
            .lessons
            .iter()
            .any(|l| l.lesson_id == revoked),
        "revoked wildcard and parent remain revoked"
    );
    single_connection(backend, projection, auth, origin, &revoked, alice).await;

    let narrowed = seed(
        store,
        projection,
        origin,
        &alice.session.operator_id,
        "z-window",
    )
    .await;
    let held = Arc::new(HeldWrite {
        tuple: tuple(
            format!("project:{}", origin.as_str()),
            "project",
            format!("lesson:{}", narrowed.as_str()),
        ),
        armed: AtomicBool::new(true),
        entered: Notify::new(),
        release: Notify::new(),
    });
    *projection.held_write.lock().unwrap() = Some(held.clone());
    let writer = {
        let backend = backend.clone();
        let session = alice.session.clone();
        let cmd = command(
            "held-narrow",
            &narrowed,
            origin,
            1,
            "set_scope",
            Some("assignment"),
            None,
        );
        tokio::spawn(async move { backend.lesson_command(session, cmd).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), held.entered.notified())
        .await
        .unwrap();
    assert!(
        !store
            .lesson_publication_current(&[(narrowed.clone(), Counter::new(2))])
            .await
            .unwrap()
    );
    assert!(
        matches!(
            backend.lessons(bob.session.clone(), query(origin)).await,
            Err(ServiceError::Unavailable)
        ),
        "unsettled narrower visibility publishes no body despite old project FGA access"
    );
    assert!(matches!(
        backend
            .lesson_command(
                alice.session.clone(),
                command(
                    "blocked-content",
                    &narrowed,
                    origin,
                    2,
                    "edit",
                    None,
                    Some("Not published")
                )
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    held.release.notify_one();
    writer.await.unwrap().unwrap();
    *projection.held_write.lock().unwrap() = None;
    assert!(
        !backend
            .lessons(bob.session.clone(), query(origin))
            .await
            .unwrap()
            .lessons
            .iter()
            .any(|l| l.lesson_id == narrowed)
    );

    let stale = seed(
        store,
        projection,
        origin,
        &alice.session.operator_id,
        "z-stale",
    )
    .await;
    let held = Arc::new(HeldCheck {
        operator: bob.session.operator_id.clone(),
        lesson: stale.clone(),
        armed: AtomicBool::new(true),
        entered: Notify::new(),
        release: Notify::new(),
    });
    *projection.held_check.lock().unwrap() = Some(held.clone());
    let reader = {
        let backend = backend.clone();
        let session = bob.session.clone();
        let query = query(origin);
        tokio::spawn(async move { backend.lessons(session, query).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), held.entered.notified())
        .await
        .unwrap();
    backend
        .lesson_command(
            alice.session.clone(),
            command(
                "settle-narrow",
                &stale,
                origin,
                1,
                "set_scope",
                Some("assignment"),
                None,
            ),
        )
        .await
        .unwrap();
    backend
        .lesson_command(
            alice.session.clone(),
            command(
                "new-private-content",
                &stale,
                origin,
                2,
                "edit",
                None,
                Some("New private body"),
            ),
        )
        .await
        .unwrap();
    held.release.notify_one();
    assert!(
        matches!(reader.await.unwrap(), Err(ServiceError::Unavailable)),
        "a held old Allowed cannot publish a revision superseded by settled restriction/content"
    );
    *projection.held_check.lock().unwrap() = None;
    assert!(
        backend
            .lessons(alice.session.clone(), query(origin))
            .await
            .unwrap()
            .lessons
            .iter()
            .any(|l| l.lesson_id == stale && l.content == "New private body"),
        "current FGA manager retains settled authorized content access"
    );

    let first = seed(
        store,
        projection,
        origin,
        &alice.session.operator_id,
        "z-page-first",
    )
    .await;
    let later = seed(
        store,
        projection,
        origin,
        &alice.session.operator_id,
        "z-page-later",
    )
    .await;
    let held = Arc::new(HeldCheck {
        operator: bob.session.operator_id.clone(),
        lesson: later,
        armed: AtomicBool::new(true),
        entered: Notify::new(),
        release: Notify::new(),
    });
    *projection.held_check.lock().unwrap() = Some(held.clone());
    let reader = {
        let backend = backend.clone();
        let session = bob.session.clone();
        let query = query(origin);
        tokio::spawn(async move { backend.lessons(session, query).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), held.entered.notified())
        .await
        .unwrap();
    backend
        .lesson_command(
            alice.session.clone(),
            command(
                "page-first-narrow",
                &first,
                origin,
                1,
                "set_scope",
                Some("assignment"),
                None,
            ),
        )
        .await
        .unwrap();
    backend
        .lesson_command(
            alice.session.clone(),
            command(
                "page-first-private",
                &first,
                origin,
                2,
                "edit",
                None,
                Some("Page-private body"),
            ),
        )
        .await
        .unwrap();
    held.release.notify_one();
    assert!(
        matches!(reader.await.unwrap(), Err(ServiceError::Unavailable)),
        "an earlier allowed row cannot escape final page validation while a later authority check is held"
    );
    *projection.held_check.lock().unwrap() = None;

    let unknown = seed(
        store,
        projection,
        origin,
        &alice.session.operator_id,
        "z-unknown",
    )
    .await;
    projection.lose.store(true, Ordering::SeqCst);
    let promote = command(
        "unknown-broadening",
        &unknown,
        origin,
        1,
        "set_scope",
        Some("installation"),
        None,
    );
    let calls = projection.calls.load(Ordering::SeqCst);
    assert!(matches!(
        backend
            .lesson_command(alice.session.clone(), promote.clone())
            .await,
        Err(ServiceError::Unavailable)
    ));
    assert_eq!(
        projection
            .inner
            .check(
                AuthorityCheck::new(ironloom_policy::factory::AuthorityCheckData {
                    operator_id: bob.session.operator_id.clone(),
                    worker_id: None,
                    assignment_id: None,
                    resource: ironloom_policy::factory::Resource::new(
                        ironloom_policy::factory::ResourceData {
                            kind: ResourceKind::Lesson,
                            id: id(unknown.as_str()),
                            project_id: None
                        }
                    )
                    .unwrap(),
                    permission: Permission::View,
                    authorization_model: ironloom_runtime::authentication::model_revision(),
                })
                .unwrap()
            )
            .await,
        ironloom_policy::factory::AuthorizationOutcome::Allowed,
        "stock FGA applied broadening before the original result was lost; body readiness remains closed"
    );
    assert!(matches!(
        backend
            .lesson_command(
                alice.session.clone(),
                command(
                    "cannot-overtake",
                    &unknown,
                    origin,
                    2,
                    "set_scope",
                    Some("assignment"),
                    None
                )
            )
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(matches!(
        backend.lesson_command(alice.session.clone(), promote).await,
        Err(ServiceError::Unavailable)
    ));
    assert!(backend.recover_grants().await.is_err());
    assert_eq!(
        projection.calls.load(Ordering::SeqCst),
        calls + 1,
        "admitted unknown never resends or permits newer restriction"
    );
    assert!(matches!(
        backend.lessons(alice.session.clone(), query(origin)).await,
        Err(ServiceError::Unavailable)
    ));
}
async fn single_connection(
    _backend: &FactoryBackend,
    projection: &Arc<Projection>,
    auth: &Arc<AuthenticationBackend>,
    origin: &ProjectId,
    lesson: &LessonId,
    alice: &ironloom_runtime::authentication::SessionGrant,
) {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect(&std::env::var("IRONLOOM_LESSONS_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let store = Store::from_pool(pool);
    let root = tempfile::tempdir().unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        projection.clone(),
        BackendInfrastructure {
            node_id: NodeId::new("lesson-node").unwrap(),
            providers: BTreeSet::new(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
            projects_root: root.path().into(),
        },
    )
    .await
    .unwrap();
    let edit = command(
        "single-slot-content",
        lesson,
        origin,
        3,
        "edit",
        None,
        Some("Single slot content"),
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        backend.lesson_command(alice.session.clone(), edit.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    let (first, second) = tokio::join!(
        backend.lesson_command(alice.session.clone(), edit.clone()),
        backend.lesson_command(alice.session.clone(), edit)
    );
    assert!(first.is_ok() && second.is_ok());
    let scope = command(
        "single-slot-visibility",
        lesson,
        origin,
        4,
        "set_scope",
        Some("project"),
        None,
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        backend.lesson_command(alice.session.clone(), scope.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    backend
        .lesson_command(alice.session.clone(), scope)
        .await
        .unwrap();
    store.close().await;
}
