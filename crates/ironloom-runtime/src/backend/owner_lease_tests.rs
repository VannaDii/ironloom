use super::*;
use ironloom_storage::factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData};
use ironloom_test_support::TestDatabase;
use sqlx::postgres::PgPoolOptions;

struct Fixture {
    store: Store,
    pool: sqlx::PgPool,
    database: TestDatabase,
    operator: OperatorId,
    claim: DispatchLease,
}
impl Fixture {
    async fn open() -> Self {
        let database = TestDatabase::create().await;
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(database.options())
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
        let mut batch = Self::write(&store, &operator).await;
        let project = ProjectId::new("project").unwrap();
        batch
            .create_project(&project, "Project", None)
            .await
            .unwrap();
        let assignment = AssignmentId::new("assignment").unwrap();
        batch
            .enqueue_dispatch(&assignment, &project, &node, &serde_json::json!({}))
            .await
            .unwrap();
        let changes = batch.dispatch_changes(&assignment).await.unwrap();
        batch.append_changes(&changes).await.unwrap();
        batch.commit(&serde_json::json!({})).await.unwrap();
        // An existing short claim is deliberately retained: manager admission must first prove
        // its canonical duration, rather than inherit a claim that misses the required margin.
        let claim = store
            .claim_next(&node, &actor("instance").unwrap(), Duration::from_secs(12))
            .await
            .unwrap()
            .unwrap();
        Self {
            store,
            pool,
            database,
            operator,
            claim,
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
            Operation::Replay(_) => panic!("fresh fixture operation"),
        }
    }
    async fn renewals(&self) -> Vec<StateChange> {
        self.store
            .changes(
                &ironloom_storage::postgres::changes::ChangeCursor {
                    scope: ChangeScope::Assignment(self.claim.assignment_id.clone()),
                    sequence: 0,
                },
                100,
            )
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                matches!(
                    event.change,
                    Change::LeaseChanged {
                        transition: LeaseTransition::Renewed,
                        ..
                    }
                )
            })
            .collect()
    }
    async fn close(self) {
        self.store.close().await;
        self.pool.close().await;
        self.database.remove().await;
    }
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn actual_siblings_share_one_owner_and_finish_without_releasing_another_participant() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let first = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let second = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first.owner, &second.owner));
    assert_eq!(
        fixture.renewals().await.len(),
        1,
        "one startup renewal across both actual participants"
    );
    let current = fixture.store.observe_claim(&fixture.claim).await.unwrap();
    assert!(current.claim.expires_at_ms.get() > fixture.claim.expires_at_ms.get() + 60_000);
    let inert = first.watch();
    first.finish().await;
    second.require_active().unwrap();
    assert_eq!(second.owner.users.load(Ordering::Acquire), 1);
    second.finish().await;
    assert!(inert.require_active().is_err());
    assert_eq!(fixture.renewals().await.len(), 1);
    assert!(
        fixture.store.observe_claim(&fixture.claim).await.is_ok(),
        "participant finish cannot fabricate assignment completion/release"
    );
    drop(inert);
    fixture.close().await;
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn owned_result_wait_renews_once_while_sibling_and_caller_handles_end() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let first = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let second = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let cursor = first.owner.deadline.borrow().observation.cursor().clone();
    let mut changes = fixture.store.subscribe_changes(cursor).await.unwrap();
    first.finish().await;
    sqlx::raw_sql("CREATE FUNCTION ironloom.hold_owner_result() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock(77123); RETURN NEW; END $$; CREATE TRIGGER hold_owner_result BEFORE UPDATE OF receipt ON ironloom.commands FOR EACH ROW EXECUTE FUNCTION ironloom.hold_owner_result()")
        .execute(&fixture.pool).await.unwrap();
    let result = Fixture::write(&fixture.store, &fixture.operator).await;
    let mut blocker = fixture.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(77123)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let (started, writing) = tokio::sync::oneshot::channel();
    let (completed, done) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        // The real receipt UPDATE blocks in the owning disposable DB. Dropping this viewer
        // does not end the task's lease participation or let the write block renewal.
        let _ = started.send(());
        result
            .commit(&serde_json::json!({"completed":true}))
            .await
            .unwrap();
        second.require_active().unwrap();
        second.finish().await;
        let _ = completed.send(());
    });
    drop(task);
    writing.await.unwrap();
    // One observation proves the barrier holds only the result write, not dispatch renewal.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='advisory' AND query LIKE 'UPDATE ironloom.commands SET receipt%')").fetch_one(&fixture.pool).await.unwrap();
    assert!(
        blocked,
        "actual result persistence must be held before the renewal deadline"
    );
    let event = tokio::time::timeout(OWNER_TTL, async {
        loop {
            match changes.next().await.unwrap() {
                ChangeDelivery::Change(event)
                    if matches!(
                        event.change,
                        Change::LeaseChanged {
                            transition: LeaseTransition::Renewed,
                            ..
                        }
                    ) =>
                {
                    break event;
                }
                ChangeDelivery::Change(_) => {}
                ChangeDelivery::ResyncRequired(_) => panic!("unexpected lag"),
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(event.change,Change::LeaseChanged {claim,transition:LeaseTransition::Renewed} if claim.fence==fixture.claim.fence)
    );
    assert_eq!(
        fixture.renewals().await.len(),
        2,
        "exactly one deadline renewal, no child duplicate writes"
    );
    blocker.rollback().await.unwrap();
    done.await.unwrap();
    drop(changes);
    fixture.close().await;
}
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn blocked_renewal_latches_loss_before_expiry_and_late_unblock_cannot_revive_or_release() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let participant = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let watch = participant.watch();
    let original = participant.owner.deadline.borrow().clone();
    let mut held = Fixture::write(&fixture.store, &fixture.operator).await;
    held.require_claim(&fixture.claim).await.unwrap();
    tokio::time::timeout(OWNER_TTL, watch.lost()).await.unwrap();
    assert!(Instant::now() >= original.cutoff());
    assert!(
        Instant::now() < original.expires,
        "loss must precede actual lease expiry by the confirmed margin"
    );
    assert!(watch.require_active().is_err());
    assert_eq!(
        fixture.renewals().await.len(),
        1,
        "blocked renewal never commits a false confirmation"
    );
    drop(held);
    participant.finish().await;
    assert!(
        registry
            .acquire(&fixture.store, &fixture.claim)
            .await
            .is_err()
    );
    assert!(watch.require_active().is_err());
    assert!(
        fixture.store.observe_claim(&fixture.claim).await.is_err(),
        "original uncertainty is fenced for reconciliation"
    );
    drop(watch);
    fixture.close().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn stale_participant_cannot_renew_or_release_a_reconciled_new_owner() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let old = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let inert = old.watch();
    fixture.store.uncertain_claim(&fixture.claim).await.unwrap();
    let mut batch = Fixture::write(&fixture.store, &fixture.operator).await;
    let released = batch.reconcile_claim(&fixture.claim, true).await.unwrap();
    batch
        .append_changes(&[released.change(LeaseTransition::Released)])
        .await
        .unwrap();
    batch
        .commit(&serde_json::json!({"reconciled":true}))
        .await
        .unwrap();
    let next = fixture
        .store
        .claim_next(
            &fixture.claim.node_id,
            &actor("next-instance").unwrap(),
            OWNER_TTL,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(next.fence > fixture.claim.fence);
    tokio::time::timeout(Duration::from_secs(5), inert.lost())
        .await
        .unwrap();
    old.finish().await;
    assert!(
        fixture
            .store
            .renew_claim(&fixture.claim, OWNER_TTL)
            .await
            .is_err()
    );
    let current = fixture.store.observe_claim(&next).await.unwrap();
    assert_eq!(current.claim.instance, next.instance);
    assert_eq!(current.claim.fence, next.fence);
    assert_eq!(current.claim.expires_at_ms, next.expires_at_ms);
    drop(inert);
    fixture.close().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn lost_actual_participant_stops_siblings_but_not_a_dropped_caller_handle() {
    let fixture = Fixture::open().await;
    let registry = OwnerLeases::default();
    let first = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let second = registry
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let watch = second.watch();
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), watch.lost())
        .await
        .unwrap();
    assert!(second.require_active().is_err());
    second.finish().await;
    assert!(fixture.store.observe_claim(&fixture.claim).await.is_err());
    assert_eq!(fixture.renewals().await.len(), 1);
    drop(watch);
    fixture.close().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn observer_uses_common_runner_deadline_facts_and_latches_loss_without_dispatch_revival() {
    use ironloom_storage::postgres::resource_observers::ObserverBinding;
    let fixture = Fixture::open().await;
    let binding = ObserverBinding {
        node_id: fixture.claim.node_id.clone(),
        instance: actor("observer-instance").unwrap(),
        configuration: actor("scripted-observer-config").unwrap(),
        target: ironloom_storage::postgres::resource_observers::ObserverTarget::Mapped {
            pools: vec![DeviceId::new("pool").unwrap()],
        },
    };
    let original = fixture
        .store
        .claim_resource_observer(
            &HostId::new("host").unwrap(),
            &binding,
            Duration::from_secs(12),
        )
        .await
        .unwrap()
        .claim;
    let manager = OwnerLeases::default();
    let first = manager
        .acquire_observer(&fixture.store, &original)
        .await
        .unwrap();
    let second = manager
        .acquire_observer(&fixture.store, &original)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first.owner, &second.owner));
    assert!(first.owner.deadline.borrow().expires - Instant::now() > RENEW_BEFORE);
    let mut updated = first.owner.deadline.subscribe();
    let renewed = fixture
        .store
        .renew_resource_observer(&original, OWNER_TTL)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if updated.borrow_and_update().observation.cursor().sequence >= renewed.cursor.sequence
            {
                break;
            }
            updated.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    first.require_active().unwrap();
    fixture
        .store
        .release_resource_observer(&original)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), first.lost())
        .await
        .unwrap();
    assert!(second.require_active().is_err());
    assert!(
        manager
            .acquire_observer(&fixture.store, &original)
            .await
            .is_err()
    );
    let fresh = fixture
        .store
        .claim_resource_observer(&original.host_id, &binding, OWNER_TTL)
        .await
        .unwrap()
        .claim;
    assert!(fresh.fence > original.fence);
    assert!(
        second.require_active().is_err(),
        "new host fence cannot revive an old participant"
    );
    let replacement = manager
        .acquire_observer(&fixture.store, &fresh)
        .await
        .unwrap();
    replacement.require_active().unwrap();
    replacement.finish().await;
    first.finish().await;
    second.finish().await;
    assert!(
        fixture.store.observe_claim(&fixture.claim).await.is_ok(),
        "observer loss is not assignment uncertainty or physical allocation release"
    );
    fixture.close().await;
}

#[cfg(target_os = "linux")]
struct NoCommandEffects;
#[cfg(target_os = "linux")]
impl Authority for NoCommandEffects {
    fn check(&self, _: AuthorityCheck) -> BoxFuture<'_, AuthorizationOutcome> {
        Box::pin(async { AuthorizationOutcome::Denied })
    }
    fn write(
        &self,
        _: Vec<ironloom_policy::live::Relationship>,
        _: Vec<ironloom_policy::live::Relationship>,
    ) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        Box::pin(async { Err(ironloom_policy::live::AuthorizationError::Unavailable) })
    }
    fn bootstrap(
        &self,
        _: OperatorId,
    ) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        Box::pin(async { Err(ironloom_policy::live::AuthorizationError::Unavailable) })
    }
}

#[cfg(target_os = "linux")]
async fn command_context(
    fixture: &Fixture,
) -> (
    Arc<FactoryBackend>,
    super::super::assignments::AssignmentRun,
    tempfile::TempDir,
) {
    use super::super::assignments::AssignmentRun;
    let authority: Arc<dyn Authority> = Arc::new(NoCommandEffects);
    let auth = Arc::new(
        AuthenticationBackend::new(
            fixture.store.clone(),
            authority.clone(),
            ironloom_storage::secrets::SecretCipher::new(&[7; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let scratch = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        FactoryBackend::new(
            fixture.store.clone(),
            auth,
            authority,
            BackendInfrastructure {
                node_id: fixture.claim.node_id.clone(),
                providers: BTreeSet::new(),
                engines: vec![],
                devices: vec![],
                sandbox_available: false,
                projects_root: scratch.path().to_path_buf(),
            },
        )
        .await
        .unwrap(),
    );
    let run=AssignmentRun {
        assignment_id:fixture.claim.assignment_id.clone(),run_id:RunId::new("original-run").unwrap(),
        project_id:fixture.claim.project_id.clone(),conversation_id:ConversationId::new("original-conversation").unwrap(),
        turn_id:TurnId::new("original-turn").unwrap(),operator_id:fixture.operator.clone(),
        origin_session:AuthenticatedSession::new(AuthenticatedSessionData {operator_id:fixture.operator.clone(),session_id:actor("original-session").unwrap(),method:LoginMethod::Local,expires_at_ms:Counter::new(1)}).unwrap(),
        owner_node:fixture.claim.node_id.clone(),revision:Counter::new(1),state:ironloom_queue::factory::ExecutionState::Running,
        pause_requested:false,control_command:None,control_operator:None,next_roles:vec![],roles:vec![],models:vec![],
        setup:serde_json::from_value(serde_json::json!({"git_identity":{"name":"Fixture","email":"fixture@example.invalid"},"lesson_handling":"project_only","delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false})).unwrap(),
    };
    (backend, run, scratch)
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn closed_pool_retains_original_until_final_join_and_completes_late_scope_metadata() {
    use ironloom_core::{
        CommandCleanupReceipt, CommandExecutionFacts, CommandScopeError, CommandStopCause,
        CommandStopTrigger, CommandStreamError, CommandStreamState,
    };
    let fixture = Fixture::open().await;
    let (backend, run, _scratch) = command_context(&fixture).await;
    let events = fixture
        .store
        .subscribe_current_changes(ChangeScope::Assignment(fixture.claim.assignment_id.clone()))
        .await
        .unwrap();
    let original = ironloom_workers::process::Identity {
        pid: 11,
        boot: actor("original-boot").unwrap(),
        start: Counter::new(3),
    };
    let key = actor("original-operation").unwrap();
    let scope = ironloom_core::LinuxCommandScope {
        boot: original.boot.clone(),
        operation: key.clone(),
        kernel_id: Counter::new(91),
    };
    let mut initial = Fixture::write(&fixture.store, &fixture.operator).await;
    initial
        .prepare_process(
            &fixture.claim,
            &key,
            &WorkerId::new("original-worker").unwrap(),
            &original.boot,
            &serde_json::json!({"command":["controlled-original"]}),
        )
        .await
        .unwrap();
    initial
        .process_scope(&fixture.claim, &key, &scope)
        .await
        .unwrap();
    initial
        .process_started(
            &fixture.claim,
            &key,
            &super::super::owned_process::durable_identity(&original),
        )
        .await
        .unwrap();
    initial
        .commit(&serde_json::json!({"process":key}))
        .await
        .unwrap();
    // Close the real selected Store and its real subscribed feed before starting persistence.
    fixture.store.close().await;
    let (facts_send, facts_receive) = watch::channel(CommandExecutionFacts::empty());
    let (stop_send, mut stop_receive) = watch::channel(None);
    let (stopped_send, stopped_receive) = tokio::sync::oneshot::channel();
    let (finish_send, finish_receive) = tokio::sync::oneshot::channel();
    let expected_scope = scope.clone();
    let owner = tokio::spawn(async move {
        stop_receive.changed().await.unwrap();
        assert_eq!(
            *stop_receive.borrow(),
            Some(CommandStopCause::PersistenceFailure)
        );
        stopped_send.send(()).unwrap();
        finish_receive.await.unwrap();
        let mut final_facts = CommandExecutionFacts::empty();
        final_facts.stdout.captured = b"retained partial".to_vec();
        final_facts.stdout.total_bytes = Counter::new(final_facts.stdout.captured.len() as u64);
        final_facts.stdout.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        final_facts.stderr.state = CommandStreamState::Complete;
        final_facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: expected_scope,
        });
        final_facts.physical_stop = Some(CommandStopTrigger {
            cause: CommandStopCause::PersistenceFailure,
            order: Counter::new(1),
        });
        final_facts.scope_errors.push(CommandScopeError::Control);
        facts_send.send_replace(final_facts.clone());
        final_facts
    });
    let original_for_task = original.clone();
    let claim = fixture.claim.clone();
    let expected_claim = claim.clone();
    let expected_key = key.clone();
    let retention = tokio::spawn(async move {
        backend
            .retain_command_observation_parts(
                &claim,
                &run,
                &key,
                (Some(&original_for_task), None, false, None),
                Some((facts_receive, owner, stop_send)),
                events,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), stopped_receive)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !retention.is_finished(),
        "closed storage must not drop the still-owned original continuation"
    );
    finish_send.send(()).unwrap();
    let failure = tokio::time::timeout(Duration::from_secs(5), retention)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    let (cause, mut reports) = failure.into_parts();
    assert!(matches!(cause, ServiceError::Unavailable));
    assert_eq!(reports.len(), 1);
    let report = reports.pop().unwrap();
    assert_eq!(report.operation, expected_key);
    assert_eq!(report.claim.assignment_id, expected_claim.assignment_id);
    assert_eq!(report.claim.project_id, expected_claim.project_id);
    assert_eq!(report.claim.node_id, expected_claim.node_id);
    assert_eq!(report.claim.instance, expected_claim.instance);
    assert_eq!(report.claim.fence, expected_claim.fence);
    assert_eq!(report.claim.expires_at_ms, expected_claim.expires_at_ms);
    assert_eq!(
        report.root,
        Some(super::super::owned_process::durable_identity(&original))
    );
    assert_eq!(
        report.stage, None,
        "a cgroup receipt cannot invent namespace metadata"
    );
    assert_eq!(report.scope, Some(scope));
    assert!(!report.not_started);
    assert!(!report.release_acknowledged);
    assert_eq!(report.facts.payload, None);
    assert_eq!(report.facts.stdout.captured, b"retained partial");
    assert!(matches!(
        report.facts.stdout.state,
        CommandStreamState::Failed {
            error: CommandStreamError::Read
        }
    ));
    assert!(report.facts.closure.is_some());
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn transient_write_failure_retains_original_and_reconnect_persists_final_facts_once() {
    use ironloom_core::{
        CommandCleanupReceipt, CommandExecutionFacts, CommandStopCause, CommandStopTrigger,
        CommandStreamState,
    };
    use ironloom_storage::postgres::paths::{PathAccess, PathArea, PathOperation};
    let fixture = Fixture::open().await;
    let (backend, run, _scratch) = command_context(&fixture).await;
    let original = ironloom_workers::process::Identity {
        pid: 11,
        boot: actor("original-boot").unwrap(),
        start: Counter::new(3),
    };
    let namespace = ironloom_workers::process::Identity {
        pid: 12,
        boot: original.boot.clone(),
        start: Counter::new(4),
    };
    let key = actor("reconnecting-original").unwrap();
    let command_scope = ironloom_core::LinuxCommandScope {
        boot: original.boot.clone(),
        operation: key.clone(),
        kernel_id: Counter::new(92),
    };
    let worker = WorkerId::new("original-worker").unwrap();
    let mut initial = Fixture::write(&fixture.store, &fixture.operator).await;
    initial
        .prepare_process(
            &fixture.claim,
            &key,
            &worker,
            &original.boot,
            &serde_json::json!({"command":["controlled-original"]}),
        )
        .await
        .unwrap();
    initial
        .process_scope(&fixture.claim, &key, &command_scope)
        .await
        .unwrap();
    initial
        .process_started(
            &fixture.claim,
            &key,
            &super::super::owned_process::durable_identity(&original),
        )
        .await
        .unwrap();
    initial
        .process_stage(
            &fixture.claim,
            &key,
            &super::super::owned_process::durable_identity(&namespace),
        )
        .await
        .unwrap();
    assert!(
        initial
            .request_process_release(&fixture.claim, &key)
            .await
            .unwrap()
    );
    initial
        .acquire_paths(
            &fixture.claim,
            &worker,
            &PathOperation::Process(key.clone()),
            &[PathAccess::new(PathArea::Artifacts, "reconnect/output".into(), true).unwrap()],
        )
        .await
        .unwrap();
    initial
        .commit(&serde_json::json!({"process":key}))
        .await
        .unwrap();
    let scope = ChangeScope::Assignment(fixture.claim.assignment_id.clone());
    let events = fixture
        .store
        .subscribe_current_changes(scope.clone())
        .await
        .unwrap();
    // Only this newly created database is faulted. The failed transaction emits no durable wake.
    sqlx::raw_sql("CREATE FUNCTION public.fail_original_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture unavailable' USING ERRCODE='08006'; END $$; CREATE TRIGGER fail_original_write BEFORE UPDATE ON ironloom.processes FOR EACH ROW EXECUTE FUNCTION public.fail_original_write()")
        .execute(&fixture.pool).await.unwrap();
    let mut prefix = CommandExecutionFacts::empty();
    prefix.stdout.captured = b"original prefix".to_vec();
    prefix.stdout.total_bytes = Counter::new(prefix.stdout.captured.len() as u64);
    let (facts_send, facts_receive) = watch::channel(prefix.clone());
    let (stop_send, mut stop_receive) = watch::channel(None);
    let (stopped_send, stopped_receive) = tokio::sync::oneshot::channel();
    let (finish_send, finish_receive) = tokio::sync::oneshot::channel();
    let mut expected = prefix;
    expected.stdout.state = CommandStreamState::Complete;
    expected.stderr.state = CommandStreamState::Complete;
    expected.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
        scope: command_scope.clone(),
    });
    expected.physical_stop = Some(CommandStopTrigger {
        cause: CommandStopCause::PersistenceFailure,
        order: Counter::new(1),
    });
    let final_owner_facts = expected.clone();
    let owner = tokio::spawn(async move {
        stop_receive.changed().await.unwrap();
        assert_eq!(
            *stop_receive.borrow(),
            Some(CommandStopCause::PersistenceFailure)
        );
        stopped_send.send(()).unwrap();
        finish_receive.await.unwrap();
        facts_send.send_replace(final_owner_facts.clone());
        final_owner_facts
    });
    let task_backend = backend.clone();
    let task_claim = fixture.claim.clone();
    let task_run = run.clone();
    let task_key = key.clone();
    let task_root = original.clone();
    let task_stage = namespace.clone();
    let task_scope = command_scope.clone();
    let retention = tokio::spawn(async move {
        task_backend
            .retain_command_observation_parts(
                &task_claim,
                &task_run,
                &task_key,
                (Some(&task_root), Some(&task_stage), true, Some(&task_scope)),
                Some((facts_receive, owner, stop_send)),
                events,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), stopped_receive)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !retention.is_finished(),
        "the failed writer still owns the original continuation"
    );
    let blocked = fixture.store.process(&key).await.unwrap().unwrap();
    assert_eq!(
        blocked.release,
        ironloom_storage::postgres::processes::ProcessRelease::Requested,
        "the observed ACK cannot escape the failed transaction"
    );
    assert_eq!(blocked.facts, CommandExecutionFacts::empty());
    let held: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ironloom.file_owners WHERE assignment_id=$1")
            .bind(fixture.claim.assignment_id.as_str())
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(held, 1);
    sqlx::raw_sql("DROP TRIGGER fail_original_write ON ironloom.processes; DROP FUNCTION public.fail_original_write()")
        .execute(&fixture.pool).await.unwrap();
    finish_send.send(()).unwrap();
    // Disconnect only this UUID database's actual shared listener. Its real reconnect/resync
    // wakes the retained writer without a fabricated change, status poll, or retry timer.
    let disconnected: Vec<bool> = sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name='ironloom-state-events'")
        .fetch_all(&fixture.pool).await.unwrap();
    assert_eq!(disconnected, vec![true]);
    let actual = tokio::time::timeout(Duration::from_secs(5), retention)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(actual, expected);
    let saved = fixture.store.process(&key).await.unwrap().unwrap();
    assert!(saved.settled());
    assert_eq!(saved.facts, expected);
    assert_eq!(
        saved.identity,
        Some(super::super::owned_process::durable_identity(&original))
    );
    assert_eq!(
        saved.stage,
        Some(super::super::owned_process::durable_identity(&namespace))
    );
    assert_eq!(
        saved.release,
        ironloom_storage::postgres::processes::ProcessRelease::Acknowledged
    );
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ironloom.file_owners WHERE assignment_id=$1")
            .bind(fixture.claim.assignment_id.as_str())
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
    let revision = fixture
        .store
        .subscribe_current_changes(scope.clone())
        .await
        .unwrap()
        .cursor()
        .sequence;
    backend
        .record_original_command_facts(
            &fixture.claim,
            &run,
            &key,
            (
                saved.identity.as_ref(),
                saved.stage.as_ref(),
                true,
                saved.scope.as_ref(),
            ),
            &expected,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture
            .store
            .subscribe_current_changes(scope)
            .await
            .unwrap()
            .cursor()
            .sequence,
        revision,
        "replaying the same original final observation creates no second settlement"
    );
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn original_no_spawn_retention_settles_committed_intent_and_replays_but_never_creates_missing_intent()
 {
    use ironloom_core::{CommandExecutionFacts, CommandStreamState};
    use ironloom_storage::postgres::{
        paths::{PathAccess, PathArea, PathOperation},
        processes::ProcessState,
    };
    let fixture = Fixture::open().await;
    let (backend, run, _scratch) = command_context(&fixture).await;
    let key = actor("committed-no-spawn").unwrap();
    let boot = actor("original-boot").unwrap();
    let worker = WorkerId::new("original-worker").unwrap();
    let event_scope = ChangeScope::Assignment(fixture.claim.assignment_id.clone());
    let events = fixture
        .store
        .subscribe_current_changes(event_scope.clone())
        .await
        .unwrap();
    let mut initial = Fixture::write(&fixture.store, &fixture.operator).await;
    initial
        .prepare_process(
            &fixture.claim,
            &key,
            &worker,
            &boot,
            &serde_json::json!({"command":["never-spawned"]}),
        )
        .await
        .unwrap();
    initial
        .acquire_paths(
            &fixture.claim,
            &worker,
            &PathOperation::Process(key.clone()),
            &[PathAccess::new(PathArea::Artifacts, "no-spawn/output".into(), true).unwrap()],
        )
        .await
        .unwrap();
    initial
        .commit(&serde_json::json!({"process":key}))
        .await
        .unwrap();
    // The caller has no Child, including when this successful COMMIT's response is lost.
    let final_facts = match backend
        .retain_process_intent_commit(
            (&fixture.claim, &run, &key),
            Err(ServiceError::Unavailable),
            events,
        )
        .await
        .unwrap()
    {
        super::super::owned_process::ProcessIntentCommit::Ready(_) => {
            panic!("a lost response cannot authorize creation")
        }
        super::super::owned_process::ProcessIntentCommit::NotStarted { facts, error } => {
            assert!(matches!(error, ServiceError::Unavailable));
            facts
        }
    };
    assert_eq!(final_facts.payload, None);
    assert_eq!(final_facts.closure, None);
    assert_eq!(final_facts.stdout.state, CommandStreamState::Complete);
    assert_eq!(final_facts.stderr.state, CommandStreamState::Complete);
    let record = fixture.store.process(&key).await.unwrap().unwrap();
    assert_eq!(record.state, ProcessState::NotStarted);
    assert_eq!(record.pid, None);
    assert_eq!(
        record.release,
        ironloom_storage::postgres::processes::ProcessRelease::NotRequested
    );
    assert!(record.facts.stdout.captured.is_empty() && record.facts.stderr.captured.is_empty());
    assert!(record.facts.physical_stop.is_none() && record.facts.scope_errors.is_empty());
    assert!(record.settled());
    assert_eq!(record.identity, None);
    assert_eq!(record.stage, None);
    assert_eq!(record.facts, final_facts);
    let paths: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ironloom.file_owners WHERE assignment_id=$1")
            .bind(fixture.claim.assignment_id.as_str())
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(
        paths, 0,
        "only this original no-child operation's paths are released"
    );
    let revision = fixture
        .store
        .subscribe_current_changes(event_scope.clone())
        .await
        .unwrap()
        .cursor()
        .sequence;
    let replay = backend
        .retain_command_observations(
            &fixture.claim,
            &run,
            &key,
            (None, None, false, None),
            None,
            fixture
                .store
                .subscribe_current_changes(event_scope.clone())
                .await
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay, final_facts);
    assert_eq!(
        fixture
            .store
            .subscribe_current_changes(event_scope.clone())
            .await
            .unwrap()
            .cursor()
            .sequence,
        revision,
        "exact replay is silent"
    );
    let missing = actor("rolled-back-original").unwrap();
    let absent = backend
        .retain_command_observations(
            &fixture.claim,
            &run,
            &missing,
            (None, None, false, None),
            None,
            fixture
                .store
                .subscribe_current_changes(event_scope)
                .await
                .unwrap(),
        )
        .await
        .unwrap();
    let mut empty = CommandExecutionFacts::empty();
    empty.stdout.state = CommandStreamState::Complete;
    empty.stderr.state = CommandStreamState::Complete;
    assert_eq!(absent, empty);
    assert!(fixture.store.process(&missing).await.unwrap().is_none());
    fixture.close().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_step_that_lost_its_claim_to_another_owner_ends_in_a_conflict() {
    let fixture = Fixture::open().await;
    let (backend, _run, _scratch) = command_context(&fixture).await;
    let owner = backend
        .owner_leases
        .acquire(&fixture.store, &fixture.claim)
        .await
        .unwrap();
    let watch = owner.watch();
    let (taken, next) = tokio::sync::oneshot::channel();
    let step = Box::pin(async {
        fixture.store.uncertain_claim(&fixture.claim).await.unwrap();
        let mut batch = Fixture::write(&fixture.store, &fixture.operator).await;
        let released = batch.reconcile_claim(&fixture.claim, true).await.unwrap();
        batch
            .append_changes(&[released.change(LeaseTransition::Released)])
            .await
            .unwrap();
        batch
            .commit(&serde_json::json!({"reconciled":true}))
            .await
            .unwrap();
        let next = fixture
            .store
            .claim_next(
                &fixture.claim.node_id,
                &actor("next-instance").unwrap(),
                OWNER_TTL,
            )
            .await
            .unwrap()
            .unwrap();
        taken.send(next).unwrap();
        watch.lost().await;
        // The loss must be seen before this step's own answer.
        tokio::task::yield_now().await;
        Ok::<_, ServiceError>("answered")
    });
    let answer = tokio::time::timeout(
        Duration::from_secs(60),
        backend.poll_finalization(step, &owner),
    )
    .await
    .expect("the owner notices that its claim is gone")
    .map_err(|error| error.source_error().clone());
    assert_eq!(answer, Err(ServiceError::Conflict));
    let next = next.await.unwrap();
    let current = fixture.store.observe_claim(&next).await.unwrap().claim;
    assert_eq!(current.instance, actor("next-instance").unwrap());
    assert_eq!(current.fence, next.fence);
    assert_eq!(
        current.expires_at_ms, next.expires_at_ms,
        "the old owner leaves the new claim alone"
    );
    drop(watch);
    owner.finish().await;
    fixture.close().await;
}
