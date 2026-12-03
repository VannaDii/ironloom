use super::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{changes::ChangeCursor, mutations::MutationState},
};
use sqlx::{ConnectOptions, postgres::PgPoolOptions};
use std::{str::FromStr, time::Duration};
use tokio::sync::{mpsc, oneshot};

const TEST_BOUND: Duration = Duration::from_secs(15);

struct Fixture {
    store: Store,
    pool: sqlx::PgPool,
    admin: sqlx::PgPool,
    name: String,
    operator: OperatorId,
    project: ProjectId,
    node: NodeId,
}
impl Fixture {
    async fn open() -> Self {
        let options = sqlx::postgres::PgConnectOptions::from_str(
            &std::env::var("IRONLOOM_TEST_DATABASE_URL").expect("disposable PostgreSQL fixture"),
        )
        .unwrap()
        .disable_statement_logging();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let name = format!("ironloom_node_dispatch_{}", uuid::Uuid::new_v4().simple());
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
            .initialize(&actor("installation").unwrap(), b"fixture-bootstrap")
            .await
            .unwrap();
        let operator = OperatorId::new("owner").unwrap();
        store
            .register_local(&operator, "owner", "fixture-password-hash")
            .await
            .unwrap();
        let node = NodeId::new("node").unwrap();
        store
            .enroll_node(
                NodeEnrollment::new(NodeEnrollmentData {
                    installation_id: InstallationId::new("installation").unwrap(),
                    node_id: node.clone(),
                    host_id: HostId::new("host").unwrap(),
                    approved_by: operator.clone(),
                    public_key: actor("key").unwrap(),
                    key_access_ref: CredentialId::new("key-ref").unwrap(),
                    protocol_revision: Counter::new(1),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let project = ProjectId::new("project").unwrap();
        let mut batch = write(&store, &operator).await;
        batch
            .create_project(&project, "Project", None)
            .await
            .unwrap();
        batch.commit(&serde_json::json!({})).await.unwrap();
        Self {
            store,
            pool,
            admin,
            name,
            operator,
            project,
            node,
        }
    }
    async fn enqueue(&self, id: &str) {
        let mut batch = write(&self.store, &self.operator).await;
        let assignment = AssignmentId::new(id).unwrap();
        batch
            .enqueue_dispatch(
                &assignment,
                &self.project,
                &self.node,
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        let changes = batch.dispatch_changes(&assignment).await.unwrap();
        batch.append_changes(&changes).await.unwrap();
        batch.commit(&serde_json::json!({})).await.unwrap();
    }
    async fn listener(&self) -> ChangeSubscription {
        self.store
            .subscribe_current_changes(ChangeScope::Node(self.node.clone()))
            .await
            .unwrap()
    }
    async fn close(self) {
        self.store.close().await;
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {}", self.name)))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}
async fn write(store: &Store, operator: &OperatorId) -> Box<Batch> {
    let id = actor(&uuid::Uuid::new_v4().to_string()).unwrap();
    match store
        .begin(
            operator,
            &CommandId::new(id.as_str()).unwrap(),
            &serde_json::json!({}),
            &id,
        )
        .await
        .unwrap()
    {
        Operation::Write(batch) => batch,
        Operation::Replay(_) => panic!("fresh fixture command"),
    }
}
fn boundary() -> AssignmentProgress {
    AssignmentProgress::Finalization(Box::new(AssignmentFinalization::NeedsRoleDecision(
        FinalizationFeedback::ObsoleteCompletion,
    )))
}
async fn joined(task: JoinHandle<DispatchTeardown>) {
    let result = tokio::time::timeout(TEST_BOUND, task)
        .await
        .unwrap()
        .unwrap();
    result.result.unwrap();
    assert!(
        result.pending.is_empty(),
        "this fixture has no unpersisted command observations"
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; deterministic scheduler outcomes only"]
async fn initial_queue_registration_race_and_new_queue_events_keep_typed_handoffs() {
    let fixture = Fixture::open().await;
    fixture.enqueue("before-registration").await;
    let listener = fixture.listener().await;
    // This enqueue commits after registration but before the first queue read.
    fixture.enqueue("during-registration").await;
    let (stop, stopping) = watch::channel(false);
    let (seen, mut receives) = mpsc::unbounded_channel();
    let store = fixture.store.clone();
    let node = fixture.node.clone();
    let task = tokio::spawn(run(
        store,
        node,
        actor("instance").unwrap(),
        listener,
        stopping,
        move |claim| {
            let seen = seen.clone();
            tokio::spawn(async move {
                seen.send(claim).unwrap();
                Ok(boundary())
            })
        },
    ));
    let mut claims = Vec::new();
    for _ in 0..2 {
        claims.push(
            tokio::time::timeout(TEST_BOUND, receives.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    fixture.enqueue("after-startup").await;
    claims.push(
        tokio::time::timeout(TEST_BOUND, receives.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    stop.send_replace(true);
    joined(task).await;
    assert_eq!(
        claims
            .iter()
            .map(|claim| claim.assignment_id.as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    for claim in claims {
        // Typed handoff grants neither a release nor an automatic next fence.
        let events = fixture
            .store
            .changes(
                &ChangeCursor {
                    scope: ChangeScope::Assignment(claim.assignment_id),
                    sequence: 0,
                },
                100,
            )
            .await
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.change, Change::LeaseChanged { .. }))
                .count(),
            1
        );
    }
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; deterministic scheduler outcomes only"]
async fn competing_node_runners_admit_each_original_assignment_once() {
    let fixture = Fixture::open().await;
    let first = fixture.listener().await;
    let second = fixture.listener().await;
    fixture.enqueue("contended").await;
    let (stop, stopping) = watch::channel(false);
    let (seen, mut receives) = mpsc::unbounded_channel();
    let mut tasks = Vec::new();
    for (index, listener) in [first, second].into_iter().enumerate() {
        let seen = seen.clone();
        tasks.push(tokio::spawn(run(
            fixture.store.clone(),
            fixture.node.clone(),
            actor(&format!("instance-{index}")).unwrap(),
            listener,
            stopping.clone(),
            move |claim| {
                let seen = seen.clone();
                tokio::spawn(async move {
                    seen.send(claim).unwrap();
                    Ok(boundary())
                })
            },
        )));
    }
    let original = tokio::time::timeout(TEST_BOUND, receives.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.fence.get(), 1);
    stop.send_replace(true);
    for task in tasks {
        joined(task).await;
    }
    assert!(receives.try_recv().is_err());
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual owner and pending mutation, no native execution"]
async fn stop_fences_original_and_joins_owned_cleanup_without_releasing_pending_mutation() {
    retained_cleanup_after_stop(false).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual owned dispatch and pending mutation"]
async fn failed_maintenance_registration_joins_dispatch_before_dependency_teardown() {
    retained_cleanup_after_stop(true).await;
}

async fn retained_cleanup_after_stop(failed_registration: bool) {
    let fixture = Fixture::open().await;
    fixture.enqueue("held").await;
    let listener = fixture.listener().await;
    let (stop, stopping) = watch::channel(false);
    let (admitted, mut admissions) = mpsc::unbounded_channel();
    let (drained, mut drains) = mpsc::unbounded_channel();
    let (release, released) = oneshot::channel();
    let released = Arc::new(std::sync::Mutex::new(Some(released)));
    let store = fixture.store.clone();
    let operator = fixture.operator.clone();
    let task = tokio::spawn(run(
        fixture.store.clone(),
        fixture.node.clone(),
        actor("instance").unwrap(),
        listener,
        stopping,
        move |claim| {
            let store = store.clone();
            let operator = operator.clone();
            let admitted = admitted.clone();
            let drained = drained.clone();
            let released = released.lock().unwrap().take().unwrap();
            tokio::spawn(async move {
                let owner = owner_lease::OwnerLeases::default()
                    .acquire(&store, &claim)
                    .await?;
                let mut controls = store
                    .subscribe_current_changes(ChangeScope::Assignment(claim.assignment_id.clone()))
                    .await
                    .unwrap();
                let mut batch = write(&store, &operator).await;
                batch
                    .prepare_mutation(
                        &claim,
                        &actor("held-mutation").unwrap(),
                        &actor("held-operation").unwrap(),
                        &serde_json::json!({"fixture":"no native dispatch"}),
                    )
                    .await
                    .unwrap();
                batch.commit(&serde_json::json!({})).await.unwrap();
                admitted.send(claim.clone()).unwrap();
                loop {
                    controls.next().await.unwrap();
                    if store.observe_claim(&claim).await.is_err() {
                        break;
                    }
                }
                drained.send(()).unwrap();
                released.await.unwrap();
                owner.finish().await;
                if failed_registration {
                    // Controlled final facts stand in for the already-joined physical owner.
                    // The actual dispatch task and service failure path must carry them intact.
                    let mut facts = ironloom_core::CommandExecutionFacts::empty();
                    facts.stdout.captured = b"private retained output".to_vec();
                    facts.stdout.total_bytes = Counter::new(facts.stdout.captured.len() as u64);
                    facts.stdout.state = ironloom_core::CommandStreamState::Complete;
                    facts.stderr.state = ironloom_core::CommandStreamState::Failed {
                        error: ironloom_core::CommandStreamError::Read,
                    };
                    let root = ironloom_core::CommandProcessIdentity::Linux {
                        boot: actor("original-boot").unwrap(),
                        pid: 41,
                        start: Counter::new(7),
                    };
                    let stage = ironloom_core::CommandProcessIdentity::Linux {
                        boot: actor("original-boot").unwrap(),
                        pid: 42,
                        start: Counter::new(8),
                    };
                    let scope = ironloom_core::LinuxCommandScope {
                        boot: actor("original-boot").unwrap(),
                        operation: actor("uncommitted-original").unwrap(),
                        kernel_id: Counter::new(9),
                    };
                    facts.closure = Some(ironloom_core::CommandCleanupReceipt::LinuxCgroupEmpty {
                        scope: scope.clone(),
                    });
                    Err(OwnedTaskFailure::from_parts(
                        ServiceError::Unavailable,
                        vec![PendingCommandReport {
                            #[cfg(target_os = "linux")]
                            allocation: None,
                            operation: actor("uncommitted-original").unwrap(),
                            scope: Some(scope),
                            claim,
                            not_started: false,
                            root: Some(root),
                            stage: Some(stage),
                            release_acknowledged: true,
                            facts,
                        }],
                    ))
                } else {
                    Err(ServiceError::Conflict.into())
                }
            })
        },
    ));
    let claim = tokio::time::timeout(TEST_BOUND, admissions.recv())
        .await
        .unwrap()
        .unwrap();
    let task = if failed_registration {
        let expected_claim = claim.clone();
        tokio::spawn(async move {
            let result = crate::server::settle_maintenance_registration(
                Err(ServiceError::Unavailable),
                NodeDispatch {
                    stop,
                    task: Some(task),
                },
            )
            .await;
            assert!(
                result.is_err(),
                "original registration error must be retained after cleanup"
            );
            let mut error = result.err().unwrap();
            assert_eq!(error.pending_reports().len(), 1);
            let redacted = format!("{error:?} {error}");
            assert!(!redacted.contains("private retained output"));
            assert!(!redacted.contains("uncommitted-original"));
            let mut reports = error.take_pending_reports();
            let report = reports.pop().unwrap();
            assert!(
                reports.is_empty(),
                "the actual drained assignment transfers its report once"
            );
            assert_eq!(report.operation, actor("uncommitted-original").unwrap());
            assert_eq!(report.claim.assignment_id, expected_claim.assignment_id);
            assert_eq!(report.claim.project_id, expected_claim.project_id);
            assert_eq!(report.claim.node_id, expected_claim.node_id);
            assert_eq!(report.claim.instance, expected_claim.instance);
            assert_eq!(report.claim.fence, expected_claim.fence);
            assert_eq!(report.claim.expires_at_ms, expected_claim.expires_at_ms);
            assert!(!report.not_started);
            assert!(report.release_acknowledged);
            assert_eq!(
                report.root,
                Some(ironloom_core::CommandProcessIdentity::Linux {
                    boot: actor("original-boot").unwrap(),
                    pid: 41,
                    start: Counter::new(7),
                })
            );
            assert_eq!(
                report.stage,
                Some(ironloom_core::CommandProcessIdentity::Linux {
                    boot: actor("original-boot").unwrap(),
                    pid: 42,
                    start: Counter::new(8),
                })
            );
            assert_eq!(
                report.facts.closure,
                Some(ironloom_core::CommandCleanupReceipt::LinuxCgroupEmpty {
                    scope: report.scope.clone().unwrap(),
                })
            );
            assert!(
                report.facts.payload.is_none(),
                "closure must not invent an exit"
            );
            assert_eq!(report.facts.stdout.captured, b"private retained output");
            assert_eq!(
                report.facts.stdout.total_bytes.get(),
                report.facts.stdout.captured.len() as u64
            );
            assert_eq!(
                report.facts.stdout.state,
                ironloom_core::CommandStreamState::Complete
            );
            assert_eq!(
                report.facts.stderr.state,
                ironloom_core::CommandStreamState::Failed {
                    error: ironloom_core::CommandStreamError::Read,
                }
            );
            DispatchTeardown {
                result: Ok(()),
                pending: Vec::new(),
            }
        })
    } else {
        stop.send_replace(true);
        task
    };
    tokio::time::timeout(TEST_BOUND, drains.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !task.is_finished(),
        "physical cleanup remains owned after fencing"
    );
    let retained = fixture
        .store
        .mutation(&actor("held-mutation").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.state, MutationState::Pending);
    assert!(fixture.store.observe_claim(&claim).await.is_err());
    release.send(()).unwrap();
    joined(task).await;
    assert_eq!(
        fixture
            .store
            .uncertain_claims(&fixture.node, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        fixture
            .store
            .claim_next(
                &fixture.node,
                &actor("replacement").unwrap(),
                owner_lease::OWNER_TTL
            )
            .await
            .unwrap()
            .is_none()
    );
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; actual release/reclaim and held original task tails"]
async fn prior_released_task_finish_cannot_remove_fresh_fence_from_shutdown() {
    use ironloom_storage::postgres::changes::LeaseTransition;
    let fixture = Fixture::open().await;
    fixture.enqueue("overlapping").await;
    let listener = fixture.listener().await;
    let (stop, stopping) = watch::channel(false);
    let (seen, mut events) = mpsc::unbounded_channel();
    let (old_release, old_released) = oneshot::channel();
    let old_released = Arc::new(std::sync::Mutex::new(Some(old_released)));
    let (new_release, new_released) = oneshot::channel();
    let new_released = Arc::new(std::sync::Mutex::new(Some(new_released)));
    let store = fixture.store.clone();
    let operator = fixture.operator.clone();
    let task = tokio::spawn(run(
        fixture.store.clone(),
        fixture.node.clone(),
        actor("instance").unwrap(),
        listener,
        stopping,
        move |claim| {
            let store = store.clone();
            let operator = operator.clone();
            let seen = seen.clone();
            let old = if claim.assignment_id.as_str() == "overlapping" && claim.fence.get() == 1 {
                old_released.lock().unwrap().take()
            } else {
                None
            };
            let new = if claim.assignment_id.as_str() == "overlapping" && claim.fence.get() == 2 {
                new_released.lock().unwrap().take()
            } else {
                None
            };
            tokio::spawn(async move {
                if let Some(old) = old {
                    let mut batch = write(&store, &operator).await;
                    batch
                        .set_dispatch_control(&claim.assignment_id, &claim.project_id, true, false)
                        .await
                        .unwrap();
                    let released = batch.yield_suspended_claim(&claim).await.unwrap();
                    let mut changes = batch.dispatch_changes(&claim.assignment_id).await.unwrap();
                    changes.push(released.change(LeaseTransition::Released));
                    batch.append_changes(&changes).await.unwrap();
                    batch.require_released_claim(&released).await.unwrap();
                    batch.commit(&serde_json::json!({})).await.unwrap();
                    seen.send(("released", claim)).unwrap();
                    old.await.unwrap();
                    Ok(AssignmentProgress::Controlled)
                } else if let Some(new) = new {
                    let mut changes = store
                        .subscribe_current_changes(ChangeScope::Assignment(
                            claim.assignment_id.clone(),
                        ))
                        .await
                        .unwrap();
                    seen.send(("fresh", claim.clone())).unwrap();
                    loop {
                        changes.next().await.unwrap();
                        if store.observe_claim(&claim).await.is_err() {
                            break;
                        }
                    }
                    seen.send(("fenced", claim)).unwrap();
                    new.await.unwrap();
                    Err(ServiceError::Conflict.into())
                } else {
                    seen.send(("marker", claim)).unwrap();
                    Ok(boundary())
                }
            })
        },
    ));
    let (phase, original) = tokio::time::timeout(TEST_BOUND, events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(phase, "released");
    let mut batch = write(&fixture.store, &fixture.operator).await;
    batch
        .set_dispatch_control(&original.assignment_id, &original.project_id, false, false)
        .await
        .unwrap();
    let changes = batch
        .dispatch_changes(&original.assignment_id)
        .await
        .unwrap();
    batch.append_changes(&changes).await.unwrap();
    batch.commit(&serde_json::json!({})).await.unwrap();
    let (phase, fresh) = tokio::time::timeout(TEST_BOUND, events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(phase, "fresh");
    assert_eq!(fresh.fence.get(), original.fence.get() + 1);
    old_release.send(()).unwrap();
    // Queue progress after the already-ready original Finished forces the runner to keep driving
    // both generations, rather than using a timer to guess whether the old tail was consumed.
    fixture.enqueue("marker").await;
    let (phase, _) = tokio::time::timeout(TEST_BOUND, events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(phase, "marker");
    stop.send_replace(true);
    let (phase, fenced) = tokio::time::timeout(TEST_BOUND, events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(phase, "fenced");
    assert_eq!(fenced.fence, fresh.fence);
    assert!(!task.is_finished(), "fresh original cleanup remains joined");
    new_release.send(()).unwrap();
    joined(task).await;
    let retained = fixture
        .store
        .uncertain_claims(&fixture.node, None)
        .await
        .unwrap();
    assert_eq!(retained.iter().filter(|claim| claim.assignment_id == fresh.assignment_id && claim.fence == fresh.fence).count(), 1);
    fixture.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; original pending mutation error, no native execution"]
async fn scheduler_error_fences_pending_original_without_requeue_or_effect_replay() {
    let fixture = Fixture::open().await;
    fixture.enqueue("failed-original").await;
    let listener = fixture.listener().await;
    let mut observed = fixture
        .store
        .subscribe_current_changes(ChangeScope::Assignment(
            AssignmentId::new("failed-original").unwrap(),
        ))
        .await
        .unwrap();
    let (stop, stopping) = watch::channel(false);
    let (seen, mut launched) = mpsc::unbounded_channel();
    let store = fixture.store.clone();
    let operator = fixture.operator.clone();
    let task = tokio::spawn(run(
        fixture.store.clone(),
        fixture.node.clone(),
        actor("instance").unwrap(),
        listener,
        stopping,
        move |claim| {
            let store = store.clone();
            let operator = operator.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut batch = write(&store, &operator).await;
                batch
                    .prepare_mutation(
                        &claim,
                        &actor("failed-original-mutation").unwrap(),
                        &actor("failed-operation").unwrap(),
                        &serde_json::json!({"fixture":"original intent"}),
                    )
                    .await
                    .unwrap();
                batch.commit(&serde_json::json!({})).await.unwrap();
                seen.send(claim).unwrap();
                Err(ServiceError::Unavailable.into())
            })
        },
    ));
    let claim = tokio::time::timeout(TEST_BOUND, launched.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TEST_BOUND, async {
        loop {
            observed.next().await.unwrap();
            if !fixture
                .store
                .uncertain_claims(&fixture.node, None)
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(fixture.store.observe_claim(&claim).await.is_err());
    assert_eq!(
        fixture
            .store
            .mutation(&actor("failed-original-mutation").unwrap())
            .await
            .unwrap()
            .unwrap()
            .state,
        MutationState::Pending
    );
    stop.send_replace(true);
    joined(task).await;
    assert!(launched.try_recv().is_err());
    assert!(
        fixture
            .store
            .claim_next(
                &fixture.node,
                &actor("replacement").unwrap(),
                owner_lease::OWNER_TTL
            )
            .await
            .unwrap()
            .is_none()
    );
    fixture.close().await;
}
