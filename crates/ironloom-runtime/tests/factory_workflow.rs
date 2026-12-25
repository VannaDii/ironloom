#[cfg(target_os = "linux")]
#[path = "factory_workflow/command_cases.rs"]
mod command_cases;
#[path = "factory_workflow/dispatch_cases.rs"]
mod dispatch_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/finalization_cases.rs"]
mod finalization_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/finite_repair_cases.rs"]
mod finite_repair_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/maintenance_cases.rs"]
mod maintenance_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/node_dispatch_cases.rs"]
mod node_dispatch_cases;
#[path = "factory_workflow/projection_cases.rs"]
mod projection_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/publication_cases.rs"]
mod publication_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/sibling_cases.rs"]
mod sibling_cases;
#[cfg(target_os = "linux")]
#[path = "factory_workflow/worker_grant_cases.rs"]
mod worker_grant_cases;
use ironloom_core::*;
use ironloom_policy::live::{Authority, OpenFga, Relationship};
use ironloom_runtime::{
    authentication::AuthenticationBackend,
    authorization::LiveAuthority,
    backend::{BackendInfrastructure, FactoryBackend},
};
use ironloom_service::factory::*;
use ironloom_storage::{
    factory::{FactoryStore, NodeEnrollment, NodeEnrollmentData},
    postgres::{Operation, Store},
    secrets::SecretCipher,
};
#[cfg(target_os = "linux")]
use ironloom_test_support::ClaimKey;
use ironloom_test_support::{CommitRelay, GrantHook, TestDatabase, TestOpenFga};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
struct ScriptedResponse(Arc<std::sync::atomic::AtomicUsize>);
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
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                for (kind, text) in [
                    ("text_delta", "A scripted scoped response."),
                    ("completed", ""),
                ] {
                    let event = serde_json::from_value(json!({
                        "worker_id":if request.inference_id.as_str()=="scripted-foreign-response" {"foreign-worker"} else {request.worker_id.as_str()},"turn_id":request.turn_id,"item_id":request.item_id,
                        "usage":null,"assignment_id":request.assignment_id,"inference_id":request.inference_id,
                        "tool_call_id":null,"kind":kind,"text":text,"state":null
                    })).unwrap();
                    if sender.send(event).await.is_err() {
                        return;
                    }
                }
            });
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
struct ScriptedWorkflow(
    Arc<std::sync::Mutex<Vec<ironloom_models::factory::InferenceRequest>>>,
    Arc<std::sync::atomic::AtomicU8>,
    Arc<std::sync::Mutex<Option<ActorId>>>,
);
struct SchedulerGate {
    pool: sqlx::PgPool,
    worker: std::sync::Mutex<Option<WorkerId>>,
    plan: std::sync::Mutex<Option<(WorkerId, ToolCallId)>>,
    task_registration: std::sync::Mutex<Option<AssignmentId>>,
    sibling_registration: std::sync::Mutex<Option<AssignmentId>>,
    sibling_held: tokio::sync::Notify,
    sibling_resume: tokio::sync::Semaphore,
    sibling_progressed: std::sync::atomic::AtomicBool,
    sibling_progress: tokio::sync::Notify,
    sibling_finish: tokio::sync::Semaphore,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl SchedulerGate {
    /// A new pool on the same database, which the caller may close.
    #[cfg(target_os = "linux")]
    async fn connect(&self) -> Result<sqlx::PgPool, sqlx::Error> {
        sqlx::PgPool::connect_with(sqlx::postgres::PgConnectOptions::clone(
            &self.pool.connect_options(),
        ))
        .await
    }
    fn open(database: String) -> BoxFuture<'static, Arc<Self>> {
        Box::pin(async move {
            Arc::new(SchedulerGate {
                pool: Box::pin(sqlx::PgPool::connect(&database)).await.unwrap(),
                worker: std::sync::Mutex::new(None),
                plan: std::sync::Mutex::new(None),
                task_registration: std::sync::Mutex::new(None),
                sibling_registration: std::sync::Mutex::new(None),
                sibling_held: tokio::sync::Notify::new(),
                sibling_resume: tokio::sync::Semaphore::new(0),
                sibling_progressed: std::sync::atomic::AtomicBool::new(false),
                sibling_progress: tokio::sync::Notify::new(),
                sibling_finish: tokio::sync::Semaphore::new(0),
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            })
        })
    }
    fn wait_for_blocked_renewal(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            tokio::time::timeout(HUNG, Box::pin(async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND query LIKE 'UPDATE ironloom.dispatch SET lease_expires_at=%' AND cardinality(pg_blocking_pids(pid))>0)")
                .fetch_one(&self.pool).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })).await.expect("assignment heartbeat did not actually wait behind the held dispatch row");
        })
    }
}
const AUTHORITY_UNAVAILABLE: u8 = 2;
/// Ends a wait in which nothing happens any more. It says nothing about speed: the unoptimised
/// service needs 8 seconds of processor time for one delivery, and a busy machine makes that a minute.
const HUNG: std::time::Duration = std::time::Duration::from_secs(300);

/// Waits until the running work reaches `point`, and fails at once if it ends without doing so.
#[cfg(target_os = "linux")]
async fn reached<T, E: std::fmt::Debug>(
    point: impl Future<Output = ()>,
    running: &mut tokio::task::JoinHandle<Result<T, E>>,
) {
    tokio::select! {
        biased;
        () = point => {}
        ended = running => panic!("the work ended first: {:?}", ended.map(|ended| ended.map(|_| ()))),
        () = tokio::time::sleep(HUNG) => panic!("the work neither got there nor ended"),
    }
}

/// The answer, or a failure that names its cause.
#[cfg(target_os = "linux")]
fn answered<T>(ended: Result<T, ironloom_runtime::backend::OwnedTaskFailure>) -> T {
    ended.unwrap_or_else(|error| panic!("the work ended with {:?}", error.source_error()))
}

#[cfg(target_os = "linux")]
fn claim_key(claim: &ironloom_storage::postgres::dispatch::DispatchLease) -> ClaimKey {
    ClaimKey {
        assignment: claim.assignment_id.as_str().into(),
        instance: claim.instance.as_str().into(),
        fence: claim.fence.get().try_into().unwrap(),
    }
}

struct FileGrantFixture {
    invalidations: tokio::sync::watch::Sender<u64>,
    scheduler_gate: Arc<SchedulerGate>,
    authority: Arc<dyn Authority>,
    failure: Arc<std::sync::atomic::AtomicU8>,
    completed_effect: Arc<std::sync::Mutex<Option<ActorId>>>,
    store: Store,
    #[cfg(target_os = "linux")]
    openfga: String,
}
struct FixtureGrantChange(tokio::sync::watch::Receiver<u64>);
impl ironloom_policy::live::AuthorityInvalidation for FixtureGrantChange {
    fn next(&mut self) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        Box::pin(async move {
            self.0
                .changed()
                .await
                .map_err(|_| ironloom_policy::live::AuthorizationError::Unavailable)
        })
    }
}
impl Authority for FileGrantFixture {
    fn subscribe_invalidation(
        &self,
    ) -> BoxFuture<
        '_,
        Result<
            Box<dyn ironloom_policy::live::AuthorityInvalidation>,
            ironloom_policy::live::AuthorizationError,
        >,
    > {
        Box::pin(async move {
            Ok(Box::new(FixtureGrantChange(self.invalidations.subscribe()))
                as Box<dyn ironloom_policy::live::AuthorityInvalidation>)
        })
    }
    fn check(
        &self,
        request: ironloom_policy::factory::AuthorityCheck,
    ) -> BoxFuture<'_, ironloom_policy::factory::AuthorizationOutcome> {
        Box::pin(async move {
            use ironloom_policy::factory::{AuthorizationOutcome, ResourceKind};
            let sibling_assignment = self
                .scheduler_gate
                .sibling_registration
                .lock()
                .unwrap()
                .clone();
            if request.worker_id.is_none() && request.resource.kind==ResourceKind::Assignment
                && let Some(assignment)=sibling_assignment
                && request.resource.id.as_str()==assignment.as_str()
                && sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM ironloom.records task JOIN ironloom.records scope ON scope.kind='role_scope' AND scope.record_id=task.record_id LEFT JOIN ironloom.records worker ON worker.kind='role_worker' AND worker.record_id=task.record_id WHERE task.kind='plan_task_worker' AND task.assignment_id=$1 AND task.body->'task'->>'task_id'='third' AND worker.record_id IS NULL)")
                    .bind(assignment.as_str()).fetch_one(&self.scheduler_gate.pool).await.unwrap()
                && self.scheduler_gate.sibling_registration.lock().unwrap().take().is_some()
            {
                // This genuine newly scoped child is checked before role_dialog opens its
                // registration transaction; the hold owns no dispatch/database lock.
                self.scheduler_gate.sibling_held.notify_one();
                self.scheduler_gate.sibling_resume.acquire().await.unwrap().forget();
                self.scheduler_gate.sibling_progressed.store(true,std::sync::atomic::Ordering::SeqCst);
                self.scheduler_gate.sibling_progress.notify_one();
                self.scheduler_gate.sibling_finish.acquire().await.unwrap().forget();
            }
            let task_assignment = self
                .scheduler_gate
                .task_registration
                .lock()
                .unwrap()
                .clone();
            if request.worker_id.is_none() && request.resource.kind == ResourceKind::Assignment
                && let Some(assignment) = task_assignment
                && request.resource.id.as_str() == assignment.as_str()
                && sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM ironloom.records task JOIN ironloom.records scope ON scope.kind='role_scope' AND scope.record_id=task.record_id LEFT JOIN ironloom.records worker ON worker.kind='role_worker' AND worker.record_id=task.record_id WHERE task.kind='plan_task_worker' AND task.assignment_id=$1 AND worker.record_id IS NULL)")
                    .bind(assignment.as_str()).fetch_one(&self.scheduler_gate.pool).await.unwrap()
                && self.scheduler_gate.task_registration.lock().unwrap().take().is_some()
            {
                self.scheduler_gate.entered.notify_one();
                self.scheduler_gate.release.notified().await;
            }
            let plan = self.scheduler_gate.plan.lock().unwrap().clone();
            if request.worker_id.is_none()
                && request.resource.kind == ResourceKind::Assignment
                && let Some((worker, call)) = plan
                && self
                    .store
                    .get(
                        "role_call",
                        &ActorId::new(format!("{}:{}", worker.as_str(), call.as_str())).unwrap(),
                    )
                    .await
                    .unwrap()
                    .is_some()
                && self.scheduler_gate.plan.lock().unwrap().take().is_some()
            {
                self.scheduler_gate.entered.notify_one();
                self.scheduler_gate.release.notified().await;
                if self
                    .failure
                    .compare_exchange(
                        AUTHORITY_UNAVAILABLE,
                        0,
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    return AuthorizationOutcome::Unavailable;
                }
            }
            // Gate only the inline workflow-intent authority check: its completed
            // dialog is already committed and require_dispatch holds the actual row.
            let worker = self.scheduler_gate.worker.lock().unwrap().clone();
            if request.worker_id.is_none() && request.resource.kind == ResourceKind::Assignment
                && let Some(worker) = worker
                && let Some(record) = self.store.get("role_dialog", &ActorId::new(worker.as_str()).unwrap()).await.unwrap()
                && record.body.get("request").is_some_and(serde_json::Value::is_null)
                && record.body["messages"].as_array().unwrap().iter().any(|message| message["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty()))
                && sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND state='idle in transaction' AND query LIKE 'SELECT NOT suspended AND NOT cancellation_requested FROM ironloom.dispatch%')")
                    .fetch_one(&self.scheduler_gate.pool).await.unwrap()
                && self.scheduler_gate.worker.lock().unwrap().take().is_some()
            {
                self.scheduler_gate.entered.notify_one();
                self.scheduler_gate.release.notified().await;
            }
            let failure = self.failure.load(std::sync::atomic::Ordering::SeqCst);
            if failure == projection_cases::ACK_OPERATE_REVOKED
                && request.resource.kind == ResourceKind::Assignment
                && request.permission == ironloom_policy::factory::Permission::Operate
            {
                return AuthorizationOutcome::Denied;
            }
            if matches!(failure, 5 | 7)
                && request.worker_id.is_some()
                && request.resource.kind == ResourceKind::Assignment
            {
                let target = self.completed_effect.lock().unwrap().clone();
                if let Some(target) = target
                    && self
                        .store
                        .get(
                            if failure == 7 {
                                "command_outcome"
                            } else {
                                "file_outcome"
                            },
                            &target,
                        )
                        .await
                        .unwrap()
                        .is_some()
                {
                    return AuthorizationOutcome::Denied;
                }
            }
            if request.resource.kind == ResourceKind::File {
                let destination = request.resource.id.as_str().ends_with("/tool-two.txt");
                let source = request.resource.id.as_str().ends_with("/tool-one.txt");
                match failure {
                    1 if destination => return AuthorizationOutcome::Denied,
                    AUTHORITY_UNAVAILABLE if destination => {
                        return AuthorizationOutcome::Unavailable;
                    }
                    3 if destination => return AuthorizationOutcome::ApprovalRequired,
                    4 if source => return AuthorizationOutcome::Denied,
                    8 if request.resource.id.as_str().ends_with("/command-owned") => {
                        return AuthorizationOutcome::Denied;
                    }
                    6 if request
                        .resource
                        .id
                        .as_str()
                        .ends_with("/before-restart.txt") =>
                    {
                        return AuthorizationOutcome::Denied;
                    }
                    _ => {}
                }
            }
            self.authority.check(request).await
        })
    }
    fn write(
        &self,
        writes: Vec<Relationship>,
        deletes: Vec<Relationship>,
    ) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        Box::pin(async move {
            let lose_worker_result = writes.iter().any(|tuple| {
                serde_json::to_value(tuple).unwrap()["user"] == "worker:grant-unknown-worker"
            });
            let hold_maintenance = writes.iter().any(|tuple| {
                serde_json::to_value(tuple).unwrap()["user"] == "worker:maintenance-held-worker"
            });
            self.authority.write(writes, deletes).await?;
            if hold_maintenance {
                self.scheduler_gate.entered.notify_one();
                self.scheduler_gate.release.notified().await;
            }
            if lose_worker_result {
                return Err(ironloom_policy::live::AuthorizationError::Unavailable);
            }
            self.invalidations.send_modify(|revision| *revision += 1);
            Ok(())
        })
    }
    fn bootstrap(
        &self,
        operator: OperatorId,
    ) -> BoxFuture<'_, Result<(), ironloom_policy::live::AuthorizationError>> {
        self.authority.bootstrap(operator)
    }
}
impl ironloom_models::providers::Provider for ScriptedWorkflow {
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
            self.0.lock().unwrap().push(request.clone());
            let brief = request
                .messages
                .iter()
                .find(|message| message.role == ironloom_models::factory::MessageRole::User)
                .and_then(|message| message.text.as_deref())
                .unwrap();
            let results = request
                .messages
                .iter()
                .filter(|message| {
                    message
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.tool_call_id.as_str() != "early-outcome")
                })
                .count();
            let args = if brief == "Independent child context" {
                match results {
                    0 => json!({"action":"read","path":"before-restart.txt"}),
                    1 => json!({"action":"read","path":"../private"}),
                    2 => {
                        json!({"action":"write","path":"tool-one.txt","contents":"owned file result"})
                    }
                    3 => json!({"action":"move","from":"tool-one.txt","to":"outside-owned.txt"}),
                    4 => json!({"action":"move","from":"outside-owned.txt","to":"tool-two.txt"}),
                    5..=9 => json!({"action":"move","from":"tool-one.txt","to":"tool-two.txt"}),
                    10 => json!({"action":"read","path":"tool-two.txt"}),
                    11 => json!({"action":"remove","path":"tool-two.txt"}),
                    _ => {
                        json!({"action":"complete","summary":"Child reviewed only its focused context"})
                    }
                }
            } else {
                match results {
                    0 => {
                        json!({"action":"ask","text":"Which exact scope?","choices":["small"],"allow_multiple":false,"allow_text":true})
                    }
                    1 => {
                        json!({"action":"plan","scope":"Implement the selected small scope","assumptions":[],"integration_order":[],"tasks":[{"task_id":"focused-child","role_id":"product-manager","brief":"Independent child context","write_files":["tool-one.txt","tool-two.txt"],"write_directories":[],"depends_on":[]}],"acceptance_criteria":["Scripted role flow passes"],"model_assignments":["fixture-profile"],"allowed_permissions":["workspace.write"]})
                    }
                    2 => {
                        json!({"action":"delegate_task","task_id":"focused-child"})
                    }
                    _ => {
                        json!({"action":"complete","summary":"Root task accounted for the child outcome"})
                    }
                }
            };
            self.1.store(
                if brief == "Independent child context" {
                    match results {
                        0 | 2 => 5,
                        5 => 1,
                        6 => 2,
                        7 => 3,
                        8 => 4,
                        _ => 0,
                    }
                } else {
                    0
                },
                std::sync::atomic::Ordering::SeqCst,
            );
            let name = if brief == "Independent child context" && results < 12 {
                "files"
            } else {
                "workflow"
            };
            let call = json!({"tool_call_id":format!("{}-call-{results}",request.worker_id.as_str()),"name":name,"arguments":args});
            if brief == "Independent child context" && matches!(results, 0 | 2) {
                *self.2.lock().unwrap() = Some(id(&format!(
                    "file-{}-{}",
                    request.worker_id.as_str(),
                    call["tool_call_id"].as_str().unwrap()
                )));
            }
            let (sender, receiver) = tokio::sync::mpsc::channel(3);
            if results == 0 && brief != "Independent child context" {
                let early = json!({"tool_call_id":"early-outcome","name":"workflow","arguments":{"action":"complete","summary":"An early report cannot discard my following question"}});
                sender.send(serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"usage":null,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":"early-outcome","kind":"tool_ready","text":early.to_string(),"state":null})).unwrap()).await.unwrap();
            }
            for (kind, text, call_id) in [
                (
                    "tool_ready",
                    call.to_string(),
                    Some(call["tool_call_id"].as_str().unwrap()),
                ),
                ("completed", String::new(), None),
            ] {
                sender.send(serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"usage":null,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"tool_call_id":call_id,"kind":kind,"text":text,"state":null})).unwrap()).await.unwrap();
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
fn id(text: &str) -> ActorId {
    ActorId::new(text).unwrap()
}
fn control(
    command: &str,
    project: &ProjectId,
    assignment: &AssignmentId,
    revision: u64,
    action: &str,
) -> Command {
    serde_json::from_value(json!({"command_id":command,"project_id":project,"expected_revision":revision.to_string(),"action":{"type":"control","data":{"assignment_id":assignment,"action":action}}})).unwrap()
}
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn human_input_atomically_creates_owned_queue_history_and_instruction_copies() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::All)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn answered_repair_question_continues_same_worker_under_fresh_claim() {
    ironloom_test_support::on_large_stack(|| async {
        use tracing::instrument::WithSubscriber;
        let logs = opentelemetry_sdk::logs::InMemoryLogExporter::default();
        let logger = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
            .with_simple_exporter(logs.clone())
            .build();
        ironloom_test_support::keep_log_points_on();
        let telemetry = ironloom_observability::telemetry::Telemetry::new(
            opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_sampler(opentelemetry_sdk::trace::Sampler::AlwaysOff)
                .build(),
            logger.clone(),
            opentelemetry_sdk::metrics::SdkMeterProvider::builder().build(),
        );
        Box::pin(workflow_fixture(WorkflowCases::AnsweredRepairs))
            .with_subscriber(telemetry.dispatch())
            .await;
        logger.force_flush().unwrap();
        let observed = logs.get_emitted_logs().unwrap();
        let sibling = observed
            .iter()
            .filter(|log| {
                [
                    ("operation", "tool.workflow"),
                    ("ironloom.tool.id", "finite-repair-sibling-question"),
                ]
                .iter()
                .all(|(expected_key, expected_value)| {
                    log.record.attributes_iter().any(|(key, value)| {
                        key.as_str() == *expected_key
                            && value == &opentelemetry::logs::AnyValue::from(*expected_value)
                    })
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            sibling.len(),
            1,
            "the original denied sibling has one actual workflow outcome"
        );
        for (expected_key, expected_value) in
            [("outcome", "error"), ("error_class", "workflow_failed")]
        {
            assert!(
                sibling[0].record.attributes_iter().any(|(key, value)| {
                    key.as_str() == expected_key
                        && value == &opentelemetry::logs::AnyValue::from(expected_value)
                }),
                "persisting a denied result is scheduler progress, not successful tool execution"
            );
        }
        telemetry.shutdown();
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn worker_grant_original_receipts_and_unknowns_never_restore_revocation() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::WorkerGrants)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn finalization_publishes_exact_committed_branch_and_original_pull_request() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::Publication)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn lost_original_pull_request_response_reconciles_without_resend() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::PublicationLost)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn finalization_prepares_genuine_worker_source_commit_before_delivery() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::PublicationWrites)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn finalization_drives_original_ordered_integration_before_delivery() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::PublicationIntegration)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn cancellation_during_ordered_integration_is_reported_as_confirmed() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::PublicationCancelled)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn plan_from_a_reviewer_waits_for_its_approval() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::ReviewerPlan)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn lost_delivery_caller_does_not_abandon_original_publication() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::PublicationCallerLoss)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn permission_recovery_uses_committed_events_and_settles_original_write_on_shutdown() {
    ironloom_test_support::on_large_stack(|| async {
        tokio::time::timeout(HUNG, workflow_fixture(WorkflowCases::Maintenance))
            .await
            .unwrap();
    });
}

enum WorkflowCases {
    All,
    #[cfg(target_os = "macos")]
    NativeCommands,
    #[cfg(target_os = "linux")]
    Publication,
    #[cfg(target_os = "linux")]
    PublicationLost,
    #[cfg(target_os = "linux")]
    PublicationWrites,
    #[cfg(target_os = "linux")]
    PublicationIntegration,
    #[cfg(target_os = "linux")]
    PublicationCancelled,
    #[cfg(target_os = "linux")]
    ReviewerPlan,
    #[cfg(target_os = "linux")]
    PublicationCallerLoss,
    #[cfg(target_os = "linux")]
    WorkerGrants,
    #[cfg(target_os = "linux")]
    Maintenance,
    #[cfg(target_os = "linux")]
    FiniteRepairs,
    #[cfg(target_os = "linux")]
    AnsweredRepairs,
    #[cfg(target_os = "linux")]
    NodeDispatch,
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn finite_repair_preserves_budget_and_original_obsolete_intents() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::FiniteRepairs)).await;
    });
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn node_dispatch_runs_public_question_answer_under_new_fence() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::NodeDispatch)).await;
    });
}

#[cfg(target_os = "macos")]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL and OpenFGA, which the Mac test run does not start yet"
)]
fn native_unavailable_keeps_configuration_usable_and_rejects_execution() {
    ironloom_test_support::on_large_stack(|| async {
        Box::pin(workflow_fixture(WorkflowCases::NativeCommands)).await;
    });
}

async fn workflow_fixture(cases: WorkflowCases) {
    let database = TestDatabase::create().await;
    let openfga = TestOpenFga::start(GrantHook::Installed).await;
    let relay = Arc::new(CommitRelay::start(&database).await);
    let store = Store::connect(relay.url()).await.unwrap();
    let installation = id(&format!("workflow-{}", uuid::Uuid::new_v4()));
    store
        .initialize(&installation, b"workflow-fixture-token")
        .await
        .unwrap();
    let live_authority = Arc::new(
        LiveAuthority::open(store.clone(), OpenFga::new(openfga.url(), None).unwrap())
            .await
            .unwrap(),
    );
    let file_failure = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let completed_effect = Arc::new(std::sync::Mutex::new(None));
    let scheduler_gate = SchedulerGate::open(database.url()).await;
    let authority = Arc::new(FileGrantFixture {
        #[cfg(target_os = "linux")]
        openfga: openfga.url(),
        invalidations: tokio::sync::watch::channel(0).0,
        scheduler_gate: scheduler_gate.clone(),
        authority: live_authority,
        failure: file_failure.clone(),
        completed_effect: completed_effect.clone(),
        store: store.clone(),
    });
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&[8; 32]),
            BTreeMap::new(),
        )
        .await
        .unwrap(),
    );
    let alice = auth
        .register(
            serde_json::from_value(
                json!({"username":"workflow-owner","password":"fixture-password-only"}),
            )
            .unwrap(),
            None,
            Some("workflow-fixture-token"),
        )
        .await
        .unwrap();
    auth.bootstrap(
        alice.session.clone(),
        serde_json::from_value(json!({"token":"workflow-fixture-token"})).unwrap(),
    )
    .await
    .unwrap();
    let bob = auth
        .register(
            serde_json::from_value(
                json!({"username":"workflow-member","password":"fixture-password-only"}),
            )
            .unwrap(),
            Some(alice.session.clone()),
            None,
        )
        .await
        .unwrap();

    // Source observation rejects aliased ancestors; macOS TMPDIR may start at /var.
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let node = NodeId::new("workflow-node").unwrap();
    store
        .enroll_node(
            NodeEnrollment::new(NodeEnrollmentData {
                installation_id: InstallationId::new(installation.as_str()).unwrap(),
                node_id: node.clone(),
                host_id: HostId::new("workflow-host").unwrap(),
                approved_by: alice.session.operator_id.clone(),
                public_key: id("fixture-public-key"),
                key_access_ref: CredentialId::new("fixture-key-reference").unwrap(),
                protocol_revision: Counter::new(1),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: node.clone(),
            providers: BTreeSet::from([id("fixture")]),
            engines: vec![],
            devices: vec![],
            sandbox_available: cfg!(target_os = "linux"),
            projects_root: root.path().into(),
        },
    )
    .await
    .unwrap();

    let credential = Box::pin(backend.credential(alice.session.clone(),serde_json::from_value(json!({
        "command_id":"workflow-credential","credential_id":null,"expected_revision":"0","operation":"create","label":"fixture-token",
        "secret":{"type":"token","value":"inert fixture value, never sent to a provider"},"grantee":null,"permissions":[],"revoke":false
    })).unwrap())).await.unwrap().unwrap().credential_id.clone();
    let project = ProjectId::new("workflow-project").unwrap();
    let repository = root.path().join(project.as_str()).join("repository");
    tokio::fs::create_dir_all(&repository).await.unwrap();
    for arguments in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        assert!(
            tokio::process::Command::new("/usr/bin/git")
                .env_clear()
                .args(["-c", "core.hooksPath=/dev/null", "-C"])
                .arg(&repository)
                .args(arguments)
                .output()
                .await
                .unwrap()
                .status
                .success()
        );
    }

    let Operation::Write(mut batch) = store
        .begin(
            &alice.session.operator_id,
            &CommandId::new("prepare-project").unwrap(),
            &json!({"fixture":"prepare"}),
            &id("prepare"),
        )
        .await
        .unwrap()
    else {
        panic!("new fixture")
    };
    batch
        .create_project(&project, "Workflow", Some(&id(node.as_str())))
        .await
        .unwrap();
    (*batch).commit(&json!({"prepared":true})).await.unwrap();
    authority
        .write(
            vec![
                Relationship::new(
                    format!("operator:{}", alice.session.operator_id.as_str()),
                    "owner",
                    format!("project:{}", project.as_str()),
                )
                .unwrap(),
                Relationship::new(
                    format!("operator:{}", alice.session.operator_id.as_str()),
                    "owner",
                    format!("credential:{}", credential.as_str()),
                )
                .unwrap(),
            ],
            vec![],
        )
        .await
        .unwrap();
    let configuration:ConfigurationCommand=serde_json::from_value(json!({"command_id":"setup-workflow","project_id":null,"expected_revision":"1","changes":{"setup":{"lesson_handling":"project_only","git_identity":{"name":"Fixture Author","email":"fixture@example.invalid"},"delivery_confirmed":true,"publish_branch":false,"merge":false,"deploy":false},"source_accounts":[{"host":"huggingface","access":{"type":"credential","credential_id":credential}}],"endpoints":[{"provider":"fixture","base":"http://127.0.0.1:8099/","dialect":"responses","billing":"api_key","streaming":false,"tools":true,"stream_usage":true,"reasoning_efforts":[]}],"models":[{"profile_id":"fixture-profile","provider":"fixture","model_id":"scripted","generation_controls":{"max_output_tokens":"128","max_duration_ms":"1000","repetition_window":"16"},"credential_id":credential,"billing":"api_key","engine":null,"device_bindings":[]}],"roles":[{"name":"Fixture worker","role_id":"product-manager","enabled":true,"model_profile_id":"fixture-profile","reasoning_applicable":false,"reasoning_effort":null,"device_bindings":[],"instructions_id":"product-manager"}]}})).unwrap();
    let config = backend
        .configure(alice.session.clone(), configuration)
        .await
        .unwrap();
    #[cfg(target_os = "macos")]
    if matches!(cases, WorkflowCases::NativeCommands) {
        // No conforming native command scope is available. Keep real readiness false;
        // configuration remains usable, but public Input must not create executable work.
        assert!(!config.execution_ready);
        assert!(
            config
                .unmet_prerequisites
                .iter()
                .any(|reason| reason.as_str() == "sandbox_unavailable")
        );
        let current = backend
            .configuration(alice.session.clone(), Some(project.clone()))
            .await
            .unwrap();
        let configured = backend.configure(alice.session.clone(), policy_command(
            "native-unavailable-validation", &project, current.revision,
            json!({"required_gates":[{"gate_id":"fixture-required","argv":["check","--exact"],"timeout_ms":"1000"}],"reviewer_role_id":"product-manager"}),
        )).await.unwrap();
        assert!(configured.validation.is_some());
        assert!(!configured.execution_ready);
        let conversation = backend
            .create_conversation(
                alice.session.clone(),
                CreateConversation::new(CreateConversationData {
                    command_id: CommandId::new("native-unavailable-conversation").unwrap(),
                    project_id: project.clone(),
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .session
            .conversation_id
            .clone();
        let before = backend
            .snapshot(alice.session.clone(), conversation.clone())
            .await
            .unwrap();
        let rejected = backend.command(alice.session.clone(), serde_json::from_value(json!({
            "command_id":"native-unavailable-input", "project_id":project,
            "expected_revision":before.revision,
            "action":{"type":"input","data":{"conversation_id":conversation,"text":"Native admission remains held"}}
        })).unwrap()).await;
        assert!(matches!(rejected, Err(ServiceError::Unavailable)));
        let after = backend
            .snapshot(alice.session.clone(), conversation)
            .await
            .unwrap();
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.execution_state, before.execution_state);
        assert!(
            store
                .claim_next(
                    &node,
                    &id("must-not-admit-native"),
                    std::time::Duration::from_secs(30)
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .configuration(alice.session.clone(), Some(project.clone()))
                .await
                .unwrap()
                .validation
                .is_some()
        );
        store.close().await;
        return;
    }
    assert!(config.execution_ready, "{:?}", config.unmet_prerequisites);
    #[cfg(target_os = "linux")]
    if !matches!(cases, WorkflowCases::All) {
        let restart = finite_repair_cases::Restart::new(
            auth.clone(),
            authority.clone(),
            root.path().into(),
            relay.clone(),
        );
        match cases {
            WorkflowCases::Publication
            | WorkflowCases::PublicationLost
            | WorkflowCases::PublicationWrites
            | WorkflowCases::PublicationIntegration
            | WorkflowCases::PublicationCancelled
            | WorkflowCases::ReviewerPlan
            | WorkflowCases::PublicationCallerLoss => {
                Box::pin(publication_cases::run(
                    &backend,
                    &store,
                    &alice.session,
                    &project,
                    &node,
                    &credential,
                    (
                        &database,
                        root.path(),
                        Some(&relay),
                        match cases {
                            WorkflowCases::PublicationLost => publication_cases::Case::LostResponse,
                            WorkflowCases::PublicationWrites => publication_cases::Case::Writes,
                            WorkflowCases::PublicationIntegration => {
                                publication_cases::Case::Integration
                            }
                            WorkflowCases::ReviewerPlan => publication_cases::Case::ReviewerPlan,
                            WorkflowCases::PublicationCancelled => {
                                publication_cases::Case::CancelledIntegration
                            }
                            WorkflowCases::PublicationCallerLoss => {
                                publication_cases::Case::CallerLoss
                            }
                            _ => publication_cases::Case::Committed,
                        },
                    ),
                ))
                .await;
            }
            WorkflowCases::Maintenance => {
                Box::pin(maintenance_cases::run(
                    &backend,
                    &store,
                    &authority,
                    &auth,
                    &alice.session,
                    &project,
                    BackendInfrastructure {
                        node_id: node.clone(),
                        providers: BTreeSet::from([id("fixture")]),
                        engines: vec![],
                        devices: vec![],
                        sandbox_available: true,
                        projects_root: root.path().into(),
                    },
                ))
                .await;
            }
            WorkflowCases::WorkerGrants => {
                Box::pin(worker_grant_cases::run(
                    &backend,
                    &store,
                    &authority,
                    &alice.session,
                    &project,
                    &node,
                ))
                .await;
            }
            WorkflowCases::NodeDispatch => {
                Box::pin(node_dispatch_cases::run(
                    &database,
                    &backend,
                    &store,
                    &alice.session,
                    &project,
                ))
                .await;
            }
            WorkflowCases::AnsweredRepairs => {
                Box::pin(finite_repair_cases::run_questions(
                    &backend,
                    &store,
                    &alice.session,
                    &project,
                    &node,
                    restart,
                ))
                .await
            }
            WorkflowCases::FiniteRepairs => {
                Box::pin(finite_repair_cases::run(
                    &backend,
                    &store,
                    &alice.session,
                    &project,
                    &node,
                    restart,
                ))
                .await
            }
            WorkflowCases::All => unreachable!(),
        }
        store.close().await;
        return;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cases;

    assert!(
        !config.endpoints[0].streaming,
        "registered API-key endpoints support bounded nonstreaming normalization"
    );
    assert_eq!(
        backend
            .configuration(alice.session.clone(), None)
            .await
            .unwrap()
            .endpoints,
        config.endpoints
    );
    assert_eq!(config.source_accounts[0].host.as_str(), "huggingface");
    let project_override = |key: &str, revision: u64, endpoints: serde_json::Value| {
        serde_json::from_value(json!({"command_id":key,"project_id":project,"expected_revision":revision.to_string(),"changes":{"endpoints":endpoints}})).unwrap()
    };
    let unavailable = backend
        .configure(
            alice.session.clone(),
            project_override("clear-project-endpoints", 1, json!([])),
        )
        .await
        .unwrap();
    assert!(!unavailable.execution_ready);
    assert!(unavailable.endpoints.is_empty());
    assert_eq!(unavailable.source_accounts, config.source_accounts);
    let restored = backend
        .configure(
            alice.session.clone(),
            project_override(
                "set-project-endpoints",
                2,
                serde_json::to_value(&config.endpoints).unwrap(),
            ),
        )
        .await
        .unwrap();
    assert!(restored.execution_ready);
    assert_eq!(restored.endpoints, config.endpoints);
    let bob_user = format!("operator:{}", bob.session.operator_id.as_str());
    let alice_user = format!("operator:{}", alice.session.operator_id.as_str());
    let credential_object = format!("credential:{}", credential.as_str());
    authority
        .write(
            vec![
                Relationship::new(
                    &bob_user,
                    "manager",
                    format!("project:{}", project.as_str()),
                )
                .unwrap(),
                Relationship::new(&bob_user, "user", &credential_object).unwrap(),
            ],
            vec![],
        )
        .await
        .unwrap();
    let mut redirected = serde_json::to_value(&config.endpoints).unwrap();
    redirected[0]["base"] = json!("https://unapproved.example.test/");
    assert!(matches!(
        backend
            .configure(
                bob.session.clone(),
                project_override("use-only-cannot-redirect", 3, redirected.clone())
            )
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    let unchanged:ConfigurationCommand=serde_json::from_value(json!({"command_id":"use-existing-source-binding","project_id":project,"expected_revision":"3","changes":{"source_accounts":config.source_accounts}})).unwrap();
    let preserved = backend
        .configure(bob.session.clone(), unchanged)
        .await
        .unwrap();
    assert_eq!(preserved.endpoints, config.endpoints);
    let source_redirect:ConfigurationCommand=serde_json::from_value(json!({"command_id":"use-only-cannot-change-source-host","project_id":project,"expected_revision":"4","changes":{"source_accounts":[{"host":"different-source-host","access":{"type":"credential","credential_id":credential}}]}})).unwrap();
    assert!(matches!(
        backend
            .configure(bob.session.clone(), source_redirect)
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert_eq!(
        backend
            .configuration(bob.session.clone(), Some(project.clone()))
            .await
            .unwrap()
            .revision
            .get(),
        4
    );
    // A global endpoint change also checks credentials present only in private project overrides.
    let private_project = ProjectId::new("private-credential-binding").unwrap();
    let Operation::Write(mut seed) = store
        .begin(
            &bob.session.operator_id,
            &CommandId::new("seed-private-binding-project").unwrap(),
            &json!({}),
            &id("binding-fixture"),
        )
        .await
        .unwrap()
    else {
        panic!("new private fixture")
    };
    seed.create_project(
        &private_project,
        "Private binding",
        Some(&id(node.as_str())),
    )
    .await
    .unwrap();
    (*seed).commit(&json!({"created":true})).await.unwrap();
    authority
        .write(
            vec![
                Relationship::new(
                    &bob_user,
                    "owner",
                    format!("project:{}", private_project.as_str()),
                )
                .unwrap(),
            ],
            vec![],
        )
        .await
        .unwrap();
    backend.configure(bob.session.clone(),serde_json::from_value(json!({"command_id":"retain-private-model-selection","project_id":private_project,"expected_revision":"1","changes":{"roles":config.roles,"models":[config.models[0],{"profile_id":"explicit-local-fixture","provider":"local","model_id":"selected-quantization","generation_controls":{"max_output_tokens":"100","max_duration_ms":"1000","repetition_window":"20"},"credential_id":null,"billing":"local_estimate","engine":{"name":"fixture-engine","version":"1","backend":"simulated","configuration_hash":"fixture"},"device_bindings":[],"local_binding":{"inventory_id":"not-loaded-fixture","weights":["weights/selected-q4.gguf"],"tokenizer":null,"template":null,"options":{"context_tokens":"8192","concurrency":"1","draft":null,"cache":null,"accelerators":[]}}}]}})).unwrap()).await.unwrap();
    let private_settings = backend
        .configuration(bob.session.clone(), Some(private_project.clone()))
        .await
        .unwrap();
    let binding = private_settings
        .models
        .iter()
        .find(|model| model.profile_id.as_str() == "explicit-local-fixture")
        .unwrap()
        .local_binding
        .as_ref()
        .unwrap();
    assert_eq!(binding.inventory_id.as_str(), "not-loaded-fixture");
    assert_eq!(binding.weights, vec!["weights/selected-q4.gguf"]);
    assert_eq!(binding.options.context_tokens.get(), 8192);
    backend.configure(alice.session.clone(),serde_json::from_value(json!({"command_id":"clear-global-model-selection","project_id":null,"expected_revision":"2","changes":{"roles":[],"models":[]}})).unwrap()).await.unwrap();
    authority
        .write(
            vec![Relationship::new(&alice_user, "user", &credential_object).unwrap()],
            vec![Relationship::new(&alice_user, "owner", &credential_object).unwrap()],
        )
        .await
        .unwrap();
    assert!(matches!(
        backend
            .configuration(alice.session.clone(), Some(private_project))
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert!(matches!(backend.configure(alice.session.clone(),serde_json::from_value(json!({"command_id":"global-admin-cannot-redirect-private-credential","project_id":null,"expected_revision":"3","changes":{"endpoints":redirected}})).unwrap()).await,Err(ServiceError::Authentication(AuthenticationError::Forbidden))));
    let unchanged = backend
        .configuration(alice.session.clone(), None)
        .await
        .unwrap();
    assert_eq!(unchanged.revision.get(), 3);
    assert_eq!(unchanged.endpoints, config.endpoints);
    authority
        .write(
            vec![Relationship::new(&alice_user, "owner", &credential_object).unwrap()],
            vec![
                Relationship::new(&alice_user, "user", &credential_object).unwrap(),
                Relationship::new(
                    &bob_user,
                    "manager",
                    format!("project:{}", project.as_str()),
                )
                .unwrap(),
            ],
        )
        .await
        .unwrap();
    backend.configure(alice.session.clone(),serde_json::from_value(json!({"command_id":"restore-global-model-selection","project_id":null,"expected_revision":"3","changes":{"roles":config.roles,"models":config.models}})).unwrap()).await.unwrap();

    Box::pin(dispatch_cases::revoked_origin_control(
        &backend,
        &store,
        &auth,
        &alice.session,
        &project,
        &node,
    ))
    .await;

    let initial = backend
        .create_conversation(
            alice.session.clone(),
            CreateConversation::new(CreateConversationData {
                command_id: CommandId::new("workflow-conversation").unwrap(),
                project_id: project.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let command:Command=serde_json::from_value(json!({"command_id":"human-idea","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":initial.session.conversation_id,"text":"Build the deterministic fixture project; do not run a model."}}})).unwrap();
    let (a, b) = tokio::join!(
        backend.command(alice.session.clone(), command.clone()),
        backend.command(alice.session.clone(), command.clone())
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_ne!(a.disposition, b.disposition);
    assert_eq!(a.cursor, b.cursor);
    let snapshot = backend
        .snapshot(
            alice.session.clone(),
            initial.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Queued)
    );
    assert_eq!(snapshot.revision.get(), 2);
    let assignment = snapshot.active_assignment_id.clone().unwrap();
    let turn = snapshot.session.active_turn_id.clone().unwrap();
    assert_eq!(snapshot.cursor.sequence.get(), 1);
    let history = backend
        .history(
            alice.session.clone(),
            HistoryQuery::new(HistoryQueryData {
                as_of: snapshot.cursor.clone(),
                direction: HistoryDirection::Forward,
                before: None,
                after: None,
                turn_id: Some(turn.clone()),
                limit: Counter::new(10),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(history.items.len(), 1);
    assert_eq!(
        history.items[0].message.role,
        ironloom_models::factory::MessageRole::User
    );
    assert_eq!(
        history.items[0].message.text.as_deref(),
        Some("Build the deterministic fixture project; do not run a model.")
    );
    assert_eq!(history.items[0].turn_id, turn);
    let run = store
        .get("assignment", &id(assignment.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.assignment.as_ref(), Some(&assignment));
    assert_eq!(run.body["operator_id"], json!(alice.session.operator_id));
    assert_eq!(run.body["owner_node"], json!(node));
    assert_eq!(run.body["next_roles"], json!(["product-manager"]));
    let copy = store
        .get(
            "instruction_copy",
            &id(&format!("{}:product-manager", assignment.as_str())),
        )
        .await
        .unwrap()
        .unwrap();
    let copy: ironloom_process_graph::factory::InstructionCopy =
        serde_json::from_value(copy.body).unwrap();
    assert_eq!(copy.assignment_id, assignment);
    assert_eq!(copy.acknowledged_revision.get(), 0);
    assert!(copy.content.contains("Refine the human's idea"));
    let original_copies = backend
        .instruction_copies(alice.session.clone(), assignment.clone())
        .await
        .unwrap();
    assert_eq!(original_copies.len(), 1);
    assert_eq!(original_copies[0].acknowledged_revision.get(), 0);
    assert!(matches!(
        backend
            .instruction_copies(bob.session.clone(), assignment.clone())
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    for (command, revision, update, content) in [
        ("preserve-active-instructions", 1, false, "New work only"),
        (
            "update-active-instructions",
            2,
            true,
            "Apply at the next controllable boundary",
        ),
    ] {
        backend.instruction(alice.session.clone(),InstructionCommand::new(InstructionCommandData{command_id:CommandId::new(command).unwrap(),project_id:None,instruction_id:InstructionId::new("product-manager").unwrap(),expected_revision:Counter::new(revision),content:content.into(),active_update:if update {ironloom_process_graph::factory::ActiveInstructionUpdate::UpdateSelectedCopies}else{ironloom_process_graph::factory::ActiveInstructionUpdate::PreserveCopies},assignments:if update {vec![assignment.clone()]}else{vec![]}}).unwrap()).await.unwrap();
        let copies = backend
            .instruction_copies(alice.session.clone(), assignment.clone())
            .await
            .unwrap();
        assert_eq!(
            copies[0].acknowledged_revision.get(),
            0,
            "an unstarted worker has not acknowledged an update"
        );
        if update {
            assert_eq!(copies[0].content, content);
            assert_eq!(copies[0].revision.get(), 2);
        } else {
            assert_eq!(copies[0].content, original_copies[0].content);
        }
    }

    let mut another = (*command).clone();
    another.command_id = CommandId::new("another-idea-during-turn").unwrap();
    another.expected_revision = Counter::new(2);
    assert!(matches!(
        backend
            .command(alice.session.clone(), Command::new(another).unwrap())
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(matches!(
        backend.command(bob.session.clone(), command.clone()).await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    let pause = control("pause-queued", &project, &assignment, 2, "pause");
    backend
        .command(alice.session.clone(), pause.clone())
        .await
        .unwrap();
    let paused = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        paused.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Paused)
    );
    assert_eq!(paused.pause_requested, Some(false));
    assert!(
        store
            .claim_next(
                &node,
                &id("paused-instance"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    backend
        .command(
            alice.session.clone(),
            control("resume-queued", &project, &assignment, 3, "resume"),
        )
        .await
        .unwrap();
    let steer:Command=serde_json::from_value(json!({"command_id":"steer-original-turn","project_id":project,"expected_revision":"4","action":{"type":"steer","data":{"conversation_id":snapshot.session.conversation_id,"expected_turn_id":turn,"text":"Keep the original scope and preserve this exact wording."}}})).unwrap();
    backend
        .command(alice.session.clone(), steer.clone())
        .await
        .unwrap();
    assert_eq!(
        backend
            .command(alice.session.clone(), pause)
            .await
            .unwrap()
            .disposition,
        CommandDisposition::Replayed
    );
    let lease = store
        .claim_next(
            &node,
            &id("fixture-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.assignment_id, assignment);
    assert_eq!(lease.project_id, project);
    assert_eq!(
        lease.body["conversation_id"],
        json!(snapshot.session.conversation_id)
    );
    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/contracts/decode.json")).unwrap();
    let mut request = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "role-and-tool-roundtrip")
        .unwrap()["input"]
        .clone();
    let inference = InferenceId::new("prepared-only-no-model-call").unwrap();
    let worker = WorkerId::new("prepared-worker").unwrap();
    request["assignment_id"] = json!(assignment);
    request["worker_id"] = json!(worker);
    request["inference_id"] = json!(inference);
    request["turn_id"] = json!(turn);
    let Operation::Write(mut batch) = store
        .begin(
            &alice.session.operator_id,
            &CommandId::new("prepare-never-dispatched").unwrap(),
            &json!({"fixture":"not-dispatched"}),
            &id("prepare-io"),
        )
        .await
        .unwrap()
    else {
        panic!("new IO fixture")
    };
    assert!(
        batch
            .prepare_inference(&lease, &worker, &inference, &request)
            .await
            .unwrap()
    );
    (*batch).commit(&json!({"prepared":true})).await.unwrap();
    backend
        .command(
            alice.session.clone(),
            control(
                "request-pause-at-boundary",
                &project,
                &assignment,
                5,
                "pause",
            ),
        )
        .await
        .unwrap();
    let pending = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(pending.pause_requested, Some(true));
    assert_ne!(
        pending.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Paused)
    );
    assert!(
        backend
            .reconcile_control_boundary(&lease)
            .await
            .unwrap()
            .is_none()
    );
    let Operation::Write(mut batch) = store
        .begin(
            &alice.session.operator_id,
            &CommandId::new("confirm-never-dispatched").unwrap(),
            &json!({"fixture":"confirmed-not-started"}),
            &id("observe-io"),
        )
        .await
        .unwrap()
    else {
        panic!("new IO observation")
    };
    batch
        .observe_inference(
            &lease,
            &inference,
            ironloom_storage::postgres::requests::InferenceState::NotStarted,
            Some(&json!({"adapter_called":false})),
        )
        .await
        .unwrap();
    (*batch).commit(&json!({"observed":true})).await.unwrap();
    backend
        .reconcile_control_boundary(&lease)
        .await
        .unwrap()
        .unwrap();
    let confirmed = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        confirmed.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Paused)
    );
    assert_eq!(confirmed.pause_requested, Some(false));
    assert_eq!(
        confirmed.session.last_human_interaction_ms, pending.session.last_human_interaction_ms,
        "background observations must not reorder the dashboard"
    );
    backend
        .command(
            alice.session.clone(),
            control("resume-confirmed-pause", &project, &assignment, 7, "resume"),
        )
        .await
        .unwrap();
    let lease = store
        .claim_next(
            &node,
            &id("resumed-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.fence.get(), 2);
    // Claiming with no I/O still requires the actual owner's pause acknowledgment/yield.
    backend
        .command(
            alice.session.clone(),
            control("pause-claimed-idle", &project, &assignment, 8, "pause"),
        )
        .await
        .unwrap();
    let idle_pause = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(idle_pause.pause_requested, Some(true));
    assert_ne!(
        idle_pause.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Paused)
    );
    backend
        .reconcile_control_boundary(&lease)
        .await
        .unwrap()
        .unwrap();
    let idle_confirmed = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(idle_confirmed.pause_requested, Some(false));
    assert_eq!(
        idle_confirmed.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Paused)
    );
    assert!(
        store
            .claim_next(
                &node,
                &id("cannot-claim-paused"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    backend
        .command(
            alice.session.clone(),
            control("resume-claimed-idle", &project, &assignment, 10, "resume"),
        )
        .await
        .unwrap();
    let lease = store
        .claim_next(
            &node,
            &id("idle-resumed-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.fence.get(), 3);
    backend
        .command(
            alice.session.clone(),
            control("request-cancel", &project, &assignment, 11, "cancel"),
        )
        .await
        .unwrap();
    let requested = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        requested.execution_state,
        Some(ironloom_queue::factory::ExecutionState::CancellationRequested)
    );
    let cancelled = backend
        .reconcile_control_boundary(&lease)
        .await
        .unwrap()
        .unwrap();
    let terminated = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        terminated.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Terminated)
    );
    assert!(terminated.active_assignment_id.is_none());
    assert!(terminated.session.active_turn_id.is_none());
    assert!(terminated.pause_requested.is_none());
    assert_eq!(
        terminated.session.last_human_interaction_ms,
        requested.session.last_human_interaction_ms
    );
    assert_eq!(cancelled.cursor.as_ref(), Some(&terminated.cursor));
    let turn_record = store
        .get("turn", &id(turn.as_str()))
        .await
        .unwrap()
        .unwrap();
    assert!(turn_record.body["started_at_ms"].is_null());
    assert!(turn_record.body["completed_at_ms"].is_string());
    assert_eq!(
        backend
            .command(alice.session.clone(), steer)
            .await
            .unwrap()
            .disposition,
        CommandDisposition::Replayed,
        "replay must precede mutable active-turn checks"
    );
    // Native history uses persisted outcomes at the consumed watermark, never current idle state.
    let window =
        |as_of, anchor, forward, inclusive, limit| ironloom_storage::postgres::TurnWindow {
            conversation: &snapshot.session.conversation_id,
            as_of,
            anchor,
            forward,
            inclusive,
            limit,
        };
    assert!(
        store
            .turns(window(0, None, true, false, 100))
            .await
            .unwrap()
            .is_empty()
    );
    for (sequence, state) in [(1, "queued"), (2, "paused"), (12, "terminated")] {
        let rows = store
            .turns(window(sequence, None, true, false, 100))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, turn);
        assert_eq!(rows[0].1["state"], state);
    }
    let history = backend
        .history(
            alice.session.clone(),
            HistoryQuery::new(HistoryQueryData {
                as_of: terminated.cursor.clone(),
                direction: HistoryDirection::Forward,
                before: None,
                after: None,
                turn_id: Some(turn.clone()),
                limit: Counter::new(100),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(history.items.len(), 2);
    let requested_ids = vec![
        history.items[1].item_id.clone(),
        history.items[0].item_id.clone(),
    ];
    let exact = store
        .history_items(&snapshot.session.conversation_id, 12, &turn, &requested_ids)
        .await
        .unwrap();
    assert_eq!(exact[0]["item_id"], json!(history.items[0].item_id));
    assert_eq!(exact[1]["item_id"], json!(history.items[1].item_id));
    assert!(matches!(
        store
            .history_items(&snapshot.session.conversation_id, 1, &turn, &requested_ids)
            .await,
        Err(ironloom_storage::postgres::DatabaseError::NotFound)
    ));
    assert!(matches!(
        store
            .history_items(
                &snapshot.session.conversation_id,
                12,
                &TurnId::new("foreign-turn").unwrap(),
                &requested_ids
            )
            .await,
        Err(ironloom_storage::postgres::DatabaseError::NotFound)
    ));
    assert!(matches!(
        store
            .history_items(
                &snapshot.session.conversation_id,
                12,
                &turn,
                &[requested_ids[0].clone(), requested_ids[0].clone()]
            )
            .await,
        Err(ironloom_storage::postgres::DatabaseError::Conflict)
    ));
    let second:Command=serde_json::from_value(json!({"command_id":"second-explicit-turn","project_id":project,"expected_revision":terminated.revision,"action":{"type":"input","data":{"conversation_id":snapshot.session.conversation_id,"text":"Second explicit turn; no provider call."}}})).unwrap();
    backend
        .command(alice.session.clone(), second)
        .await
        .unwrap();
    let second = backend
        .snapshot(
            alice.session.clone(),
            snapshot.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let second_turn = second.session.active_turn_id.clone().unwrap();
    let second_assignment = second.active_assignment_id.clone().unwrap();
    assert_ne!(second_turn, turn);
    assert!(matches!(
        store
            .turns(window(12, Some(&second_turn), true, false, 100))
            .await,
        Err(ironloom_storage::postgres::DatabaseError::Conflict)
    ));
    assert_eq!(
        store.turns(window(13, None, true, false, 1)).await.unwrap()[0].0,
        turn
    );
    assert_eq!(
        store
            .turns(window(13, None, false, false, 1))
            .await
            .unwrap()[0]
            .0,
        second_turn
    );
    assert_eq!(
        store
            .turns(window(13, Some(&turn), true, false, 100))
            .await
            .unwrap()[0]
            .0,
        second_turn
    );
    assert_eq!(
        store
            .turns(window(13, Some(&second_turn), false, false, 100))
            .await
            .unwrap()[0]
            .0,
        turn
    );
    assert_eq!(
        store
            .turns(window(13, Some(&second_turn), false, true, 1))
            .await
            .unwrap()[0]
            .0,
        second_turn
    );
    assert!(
        store
            .turns(window(13, Some(&second_turn), true, false, 100))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        store.turns(window(u64::MAX, None, true, false, 100)).await,
        Err(ironloom_storage::postgres::DatabaseError::Conflict)
    ));
    backend
        .command(
            alice.session.clone(),
            control(
                "cancel-second-turn",
                &project,
                &second_assignment,
                second.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    let second_lease = store
        .claim_next(
            &node,
            &id("second-turn-owner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second_lease.assignment_id, second_assignment);
    backend
        .reconcile_control_boundary(&second_lease)
        .await
        .unwrap()
        .unwrap();
    // A complete scripted response can yield a question without retaining an executor claim.
    let questions = backend
        .create_conversation(
            alice.session.clone(),
            CreateConversation::new(CreateConversationData {
                command_id: CommandId::new("question-conversation").unwrap(),
                project_id: project.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let question_conversation = questions.session.conversation_id.clone();
    let input: Command = serde_json::from_value(json!({
        "command_id":"question-idea","project_id":project,"expected_revision":"1",
        "action":{"type":"input","data":{"conversation_id":question_conversation,"text":"Ask about the exact scope before continuing."}}
    })).unwrap();
    backend.command(alice.session.clone(), input).await.unwrap();
    let waiting = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    let question_assignment = waiting.active_assignment_id.clone().unwrap();
    let question_turn = waiting.session.active_turn_id.clone().unwrap();
    let question_claim = store
        .claim_next(
            &node,
            &id("question-runner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(question_claim.assignment_id, question_assignment);
    let copies = backend
        .instruction_copies(alice.session.clone(), question_assignment.clone())
        .await
        .unwrap();
    let inference = InferenceId::new("scripted-owned-response").unwrap();
    let request: ironloom_models::factory::InferenceRequest = serde_json::from_value(json!({
        "inference_id":inference,"assignment_id":question_assignment,"worker_id":"question-role-worker",
        "turn_id":question_turn,"item_id":"question-assistant-item",
        "selection":{"profile_id":"fixture-profile","provider":"fixture","billing":"api_key",
            "model_id":"scripted","revision":null,"quantization":null,"checkpoint_hash":null,
            "engine":null,"credential_id":credential,"reasoning_effort":null,"devices":[]},
        "controls":{"max_output_tokens":"128","max_duration_ms":"1000","repetition_window":"16"},
        "engine_options":null,"messages":[
            {"role":"developer","text":copies[0].content,"tool_calls":[],"tool_result":null},
            {"role":"user","text":"Ask about exact scope.","tool_calls":[],"tool_result":null}
        ],"tools":[]
    })).unwrap();
    let provider_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let providers: BTreeMap<ActorId, Arc<dyn ironloom_models::providers::Provider>> =
        BTreeMap::from([(
            id("fixture"),
            Arc::new(ScriptedResponse(provider_calls.clone()))
                as Arc<dyn ironloom_models::providers::Provider>,
        )]);
    // Dropping the waiting handle must not tie request draining to a viewer/caller lifetime.
    drop(Arc::new(backend.clone()).start_response(
        question_claim.clone(),
        id("product-manager"),
        request.clone(),
        providers.clone(),
    ));
    tokio::time::timeout(HUNG, async {
        loop {
            if store.inference_record(&inference).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        Arc::new(backend.clone())
            .start_response(
                question_claim.clone(),
                id("product-manager"),
                request.clone(),
                providers.clone()
            )
            .await
            .unwrap(),
        Err(ServiceError::Conflict)
    ));
    assert!(
        !store
            .uncertain_claims(&node, None)
            .await
            .unwrap()
            .iter()
            .any(|claim| claim.assignment_id == question_assignment)
    );
    tokio::time::timeout(HUNG, async {
        loop {
            if store
                .inference_record(&inference)
                .await
                .unwrap()
                .is_some_and(|record| {
                    record.state == ironloom_storage::postgres::requests::InferenceState::Completed
                })
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let response_snapshot = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    assert_eq!(
        response_snapshot.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Running)
    );
    assert_eq!(
        response_snapshot.active_assignment_id.as_ref(),
        Some(&question_assignment)
    );
    let response_history = backend
        .history(
            alice.session.clone(),
            serde_json::from_value(json!({
                "as_of":response_snapshot.cursor,"direction":"forward","before":null,"after":null,
                "turn_id":question_turn,"limit":"10"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response_history
            .items
            .last()
            .unwrap()
            .message
            .text
            .as_deref(),
        Some("A scripted scoped response.")
    );
    assert_eq!(
        backend
            .instruction_copies(alice.session.clone(), question_assignment.clone())
            .await
            .unwrap()[0]
            .acknowledged_revision,
        copies[0].revision
    );
    assert!(matches!(
        Arc::new(backend.clone())
            .start_response(
                question_claim.clone(),
                id("product-manager"),
                request.clone(),
                providers.clone()
            )
            .await
            .unwrap(),
        Err(ServiceError::Conflict)
    ));
    assert_eq!(provider_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let question: ironloom_workers::factory::PendingQuestion = serde_json::from_value(json!({
        "question_id":"scope-question","assignment_id":question_assignment,"conversation_id":question_conversation,
        "turn_id":question_turn,"item_id":"question-assistant-item","revision":"1",
        "text":"Which scope should the implementation preserve?","choices":["small","large"],
        "allow_multiple":false,"allow_text":true,"resolved_by":null
    })).unwrap();
    backend
        .publish_question(&question_claim, question.clone())
        .await
        .unwrap();
    assert!(
        store
            .claim_next(
                &node,
                &id("another-question-runner"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    let waiting = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    assert_eq!(waiting.pending_questions, vec![question]);
    assert_eq!(
        waiting.execution_state,
        Some(ironloom_queue::factory::ExecutionState::WaitingForHuman)
    );
    let answer = |key: &str, revision: u64, choice: &str| -> Command {
        serde_json::from_value(json!({"command_id":key,"project_id":project,"expected_revision":revision.to_string(),
            "action":{"type":"answer","data":{"question_id":"scope-question","turn_id":question_turn,
            "item_id":"question-assistant-item","expected_revision":"1","choices":[choice],"text":"Preserve this exact answer wording."}}
        })).unwrap()
    };
    assert!(matches!(
        backend
            .command(alice.session.clone(), answer("stale-answer", 2, "small"))
            .await,
        Err(ServiceError::Conflict)
    ));
    assert!(matches!(
        backend
            .command(
                alice.session.clone(),
                answer("invalid-choice", waiting.revision.get(), "unoffered")
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    // Answering a paused assignment records the answer without silently resuming it.
    backend
        .command(
            alice.session.clone(),
            control(
                "pause-question",
                &project,
                &question_assignment,
                waiting.revision.get(),
                "pause",
            ),
        )
        .await
        .unwrap();
    let paused_question = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    let accepted_answer = answer("answer-scope", paused_question.revision.get(), "small");
    backend
        .command(alice.session.clone(), accepted_answer.clone())
        .await
        .unwrap();
    let answered = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    assert!(answered.pending_questions.is_empty());
    assert_eq!(
        answered.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Paused)
    );
    assert_eq!(
        backend
            .command(alice.session.clone(), accepted_answer)
            .await
            .unwrap()
            .disposition,
        CommandDisposition::Replayed
    );
    let resolved = store
        .get("question", &id("scope-question"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.revision, 2);
    let resolved: ironloom_workers::factory::PendingQuestion =
        serde_json::from_value(resolved.body).unwrap();
    let remembered = store
        .get(
            "remembered_answer",
            &id(resolved.resolved_by.as_ref().unwrap().as_str()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        remembered.body["question"],
        "Which scope should the implementation preserve?"
    );
    assert_eq!(
        remembered.body["answer"],
        "small\nPreserve this exact answer wording."
    );
    assert!(
        store
            .claim_next(
                &node,
                &id("paused-answer-runner"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    backend
        .command(
            alice.session.clone(),
            control(
                "resume-answer",
                &project,
                &question_assignment,
                answered.revision.get(),
                "resume",
            ),
        )
        .await
        .unwrap();
    let resumed_claim = store
        .claim_next(
            &node,
            &id("resumed-question-runner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let unconfigured = backend
        .configuration(alice.session.clone(), Some(project.clone()))
        .await
        .unwrap();
    assert!(unconfigured.validation.is_none() && unconfigured.validation_revision.is_none());
    let policy = serde_json::json!({"required_gates":[{"gate_id":"fixture-required","argv":["check","--exact"],"timeout_ms":"1000"}],"reviewer_role_id":"product-manager"});
    let configured = tokio::spawn({
        let backend = backend.clone();
        let store = store.clone();
        let session = alice.session.clone();
        let project = project.clone();
        let node = node.clone();
        async move {
            Box::pin(unknown_policy_replan_fixture(
                &backend, &store, &session, &project, &node, policy,
            ))
            .await
        }
    })
    .await
    .unwrap();
    assert_eq!(configured.validation_revision, Some(configured.revision));
    let draft_plan: ironloom_process_graph::factory::PlanRevision = serde_json::from_value(json!({
        "plan_id":"exact-work-plan","revision":"1","project_id":project,"scope":"The exact scoped work.",
        "assumptions":[],"integration_order":[],"tasks":[],"acceptance_criteria":["The scripted workflow passes."],"content_hash":"untrusted-draft-hash",
        "model_assignments":["fixture-profile"],"allowed_permissions":["workspace.read:v1"]
    })).unwrap();
    backend
        .publish_plan(&resumed_claim, draft_plan.clone())
        .await
        .unwrap();
    let proposed = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    let published = proposed.plan.as_ref().unwrap();
    assert_ne!(published.content_hash, draft_plan.content_hash);
    assert_eq!(
        published.content_hash,
        ironloom_process_graph::plan::content_hash(published).unwrap()
    );
    let approval = |key: &str,
                    revision: u64,
                    plan: &ironloom_process_graph::factory::PlanRevision,
                    operator: &OperatorId,
                    hash: &ActorId|
     -> Command {
        serde_json::from_value(json!({"command_id":key,"project_id":project,"expected_revision":revision.to_string(),
            "action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,
                "content_hash":hash,"approved_by":operator}}}
        })).unwrap()
    };
    assert!(matches!(
        backend
            .command(
                alice.session.clone(),
                approval(
                    "wrong-plan-hash",
                    proposed.revision.get(),
                    published,
                    &alice.session.operator_id,
                    &id("changed-scope")
                )
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    assert!(matches!(
        backend
            .command(
                alice.session.clone(),
                approval(
                    "forged-plan-human",
                    proposed.revision.get(),
                    published,
                    &bob.session.operator_id,
                    &published.content_hash
                )
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    let approve_first = approval(
        "approve-exact-plan",
        proposed.revision.get(),
        published,
        &alice.session.operator_id,
        &published.content_hash,
    );
    backend
        .command(alice.session.clone(), approve_first.clone())
        .await
        .unwrap();
    let revision_claim = store
        .claim_next(
            &node,
            &id("plan-refinement-runner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let mut revised = (**published).clone();
    revised.revision = Counter::new(2);
    revised.scope = "The explicitly revised scoped work.".into();
    backend
        .publish_plan(
            &revision_claim,
            ironloom_process_graph::factory::PlanRevision::new(revised).unwrap(),
        )
        .await
        .unwrap();
    let changed_plan = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    assert!(changed_plan.approval.is_none());
    assert!(matches!(
        backend
            .command(
                alice.session.clone(),
                approval(
                    "old-approval-cannot-approve-revision",
                    changed_plan.revision.get(),
                    published,
                    &alice.session.operator_id,
                    &published.content_hash
                )
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    assert_eq!(
        backend
            .command(alice.session.clone(), approve_first)
            .await
            .unwrap()
            .disposition,
        CommandDisposition::Replayed
    );
    assert!(
        backend
            .snapshot(alice.session.clone(), question_conversation.clone())
            .await
            .unwrap()
            .approval
            .is_none()
    );
    let exact = changed_plan.plan.as_ref().unwrap();
    backend
        .command(
            alice.session.clone(),
            approval(
                "approve-revised-plan",
                changed_plan.revision.get(),
                exact,
                &alice.session.operator_id,
                &exact.content_hash,
            ),
        )
        .await
        .unwrap();
    let approved_plan = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    backend.command(alice.session.clone(), serde_json::from_value(json!({
        "command_id":"independent-monetary-budget-edit","project_id":project,"expected_revision":approved_plan.revision,
        "action":{"type":"budget","data":{"conversation_id":question_conversation,"budget":{
            "revision":"1","limit_micros":null,"currency":"USD","incurred_micros":"0","reserved_micros":"0","uncertain_usage":false
        }}}
    })).unwrap()).await.unwrap();
    let edited_budget = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    assert_eq!(edited_budget.plan, approved_plan.plan);
    assert_eq!(edited_budget.approval, approved_plan.approval);
    let resumed_claim = store
        .claim_next(
            &node,
            &id("approved-plan-runner"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let mut foreign = (*request).clone();
    foreign.inference_id = InferenceId::new("scripted-foreign-response").unwrap();
    foreign.item_id = ItemId::new("foreign-event-item").unwrap();
    assert!(matches!(
        Arc::new(backend.clone())
            .start_response(
                resumed_claim.clone(),
                id("product-manager"),
                ironloom_models::factory::InferenceRequest::new(foreign).unwrap(),
                providers
            )
            .await
            .unwrap(),
        Err(ServiceError::Validation(_))
    ));
    assert_eq!(
        store
            .inference_record(&InferenceId::new("scripted-foreign-response").unwrap())
            .await
            .unwrap()
            .unwrap()
            .state,
        ironloom_storage::postgres::requests::InferenceState::Uncertain
    );
    assert!(
        store
            .uncertain_claims(&node, None)
            .await
            .unwrap()
            .iter()
            .any(|claim| claim.assignment_id == question_assignment)
    );
    let interrupted_question = backend
        .snapshot(alice.session.clone(), question_conversation.clone())
        .await
        .unwrap();
    backend
        .command(
            alice.session.clone(),
            control(
                "cancel-question",
                &project,
                &question_assignment,
                interrupted_question.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        backend.reconcile_control_boundary(&resumed_claim).await,
        Err(ServiceError::Conflict)
    ));
    // Focused role dialogs build exact configured requests and survive loss of the requesting caller.
    let role_conversation = backend
        .create_conversation(
            alice.session.clone(),
            CreateConversation::new(CreateConversationData {
                command_id: CommandId::new("role-dialog-conversation").unwrap(),
                project_id: project.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(alice.session.clone(),serde_json::from_value(json!({"command_id":"role-dialog-input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":role_conversation.session.conversation_id,"text":"Focused original idea"}}})).unwrap()).await.unwrap();
    let role_snapshot = backend
        .snapshot(
            alice.session.clone(),
            role_conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let role_assignment = role_snapshot.active_assignment_id.clone().unwrap();
    let role_claim = store
        .claim_next(
            &node,
            &id("dialog-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(role_claim.assignment_id, role_assignment);
    let role_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let role_providers: BTreeMap<ActorId, Arc<dyn ironloom_models::providers::Provider>> =
        BTreeMap::from([(
            id("fixture"),
            Arc::new(ScriptedResponse(role_calls.clone()))
                as Arc<dyn ironloom_models::providers::Provider>,
        )]);
    let owned = Arc::new(backend.clone()).start_role_response(
        role_claim.clone(),
        WorkerId::new("focused-role-worker").unwrap(),
        id("product-manager"),
        "Only this focused brief".into(),
        role_providers.clone(),
    );
    drop(owned);
    let dialog_deadline = tokio::time::Instant::now() + HUNG;
    let dialog_record = loop {
        assert!(
            tokio::time::Instant::now() < dialog_deadline,
            "owned role response did not commit"
        );
        let record = store
            .get("role_dialog", &id("focused-role-worker"))
            .await
            .unwrap();
        if let Some(record) = record
            && record.body["messages"].as_array().unwrap().len() == 2
        {
            break record;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(
        dialog_record.body["messages"][0]["text"],
        "Only this focused brief"
    );
    assert_eq!(
        dialog_record.body["messages"][1]["text"],
        "A scripted scoped response."
    );
    assert!(dialog_record.body["request"].is_null());
    assert_eq!(role_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(matches!(
        Arc::new(backend.clone())
            .start_role_response(
                role_claim.clone(),
                WorkerId::new("focused-role-worker").unwrap(),
                id("product-manager"),
                "Changed task identity".into(),
                role_providers.clone()
            )
            .await
            .unwrap(),
        Err(ServiceError::Conflict)
    ));
    assert_eq!(role_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Actual Git creation and process-restart attachment preserve the shared assignment worktree.
    let worker = WorkerId::new("focused-role-worker").unwrap();
    assert!(matches!(
        backend
            .assignment_workspace(&role_claim, &WorkerId::new("unregistered-worker").unwrap())
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    let workspace = backend
        .assignment_workspace(&role_claim, &worker)
        .await
        .unwrap();
    assert_eq!(
        workspace.root(),
        root.path()
            .join(project.as_str())
            .join("worktrees")
            .join(role_assignment.as_str())
    );
    tokio::fs::write(
        workspace.root().join("retained.txt"),
        b"uncommitted assignment work",
    )
    .await
    .unwrap();
    let restarted = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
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
    .unwrap();
    let attached = restarted
        .assignment_workspace(&role_claim, &worker)
        .await
        .unwrap();
    assert_eq!(attached.root(), workspace.root());
    assert_eq!(
        tokio::fs::read(attached.root().join("retained.txt"))
            .await
            .unwrap(),
        b"uncommitted assignment work"
    );
    let mut stale = role_claim.clone();
    stale.fence = Counter::new(stale.fence.get() + 1);
    assert!(matches!(
        backend.assignment_workspace(&stale, &worker).await,
        Err(ServiceError::Conflict)
    ));
    // A completed initial projection must never restore an explicitly revoked worker grant.
    authority
        .write(
            vec![],
            vec![
                Relationship::new(
                    "worker:focused-role-worker",
                    "delegated",
                    format!("assignment:{}", role_assignment.as_str()),
                )
                .unwrap(),
            ],
        )
        .await
        .unwrap();
    for _ in 0..2 {
        backend.recover_grants().await.unwrap();
        assert!(matches!(
            Arc::new(backend.clone())
                .start_role_response(
                    role_claim.clone(),
                    WorkerId::new("focused-role-worker").unwrap(),
                    id("product-manager"),
                    "Only this focused brief".into(),
                    role_providers.clone(),
                )
                .await
                .unwrap(),
            Err(ServiceError::Authentication(AuthenticationError::Forbidden))
        ));
        assert_eq!(role_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    assert!(matches!(
        backend.assignment_workspace(&role_claim, &worker).await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    let role_current = backend
        .snapshot(
            alice.session.clone(),
            role_conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    backend
        .command(
            alice.session.clone(),
            control(
                "cancel-dialog",
                &project,
                &role_assignment,
                role_current.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    backend
        .reconcile_control_boundary(&role_claim)
        .await
        .unwrap()
        .unwrap();
    // Owned scheduling drives actual questions, exact approval and focused child tool results.
    let file_authority = authority.clone();
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        file_authority.clone(),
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
    .unwrap();
    let protocol = backend
        .create_conversation(
            alice.session.clone(),
            CreateConversation::new(CreateConversationData {
                command_id: CommandId::new("protocol-conversation").unwrap(),
                project_id: project.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(alice.session.clone(),serde_json::from_value(json!({"command_id":"protocol-input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":protocol.session.conversation_id,"text":"Exercise the actual scripted workflow"}}})).unwrap()).await.unwrap();
    let protocol_snapshot = backend
        .snapshot(
            alice.session.clone(),
            protocol.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let protocol_assignment = protocol_snapshot.active_assignment_id.clone().unwrap();
    let mut protocol_claim = store
        .claim_next(
            &node,
            &id("protocol-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(protocol_claim.assignment_id, protocol_assignment);
    let root_worker = WorkerId::new(format!("{}-root", protocol_assignment.as_str())).unwrap();
    let protocol_requests = Arc::new(std::sync::Mutex::new(vec![]));
    let protocol_providers: BTreeMap<ActorId, Arc<dyn ironloom_models::providers::Provider>> =
        BTreeMap::from([(
            id("fixture"),
            Arc::new(ScriptedWorkflow(
                protocol_requests.clone(),
                file_failure.clone(),
                completed_effect.clone(),
            )) as Arc<dyn ironloom_models::providers::Provider>,
        )]);
    *scheduler_gate.worker.lock().unwrap() = Some(root_worker.clone());
    let running = Arc::new(backend.clone())
        .start_assignment(protocol_claim.clone(), protocol_providers.clone());
    tokio::time::timeout(HUNG, scheduler_gate.entered.notified())
        .await
        .expect("inline workflow intent did not hold dispatch");
    scheduler_gate.wait_for_blocked_renewal().await;
    scheduler_gate.release.notify_one();
    // Caller loss still leaves the owned scheduler responsible for committing the question.
    drop(running);
    let deadline = tokio::time::Instant::now() + HUNG;
    let waiting = loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "owned assignment did not publish its question"
        );
        let snapshot = backend
            .snapshot(
                alice.session.clone(),
                protocol.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        if !snapshot.pending_questions.is_empty() {
            break snapshot;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert!(
        store
            .claim_next(
                &node,
                &id("not-a-human-answer"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get("role_outcome", &id(root_worker.as_str()))
            .await
            .unwrap()
            .is_none(),
        "early completion must not hide later calls"
    );
    let dialog = store
        .get("role_dialog", &id(root_worker.as_str()))
        .await
        .unwrap()
        .unwrap();
    let early_results = dialog.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["tool_result"]["tool_call_id"] == "early-outcome")
        .count();
    assert_eq!(
        early_results, 1,
        "completion proposal still receives its matched result"
    );
    let question = &waiting.pending_questions[0];
    let question_items = store
        .history_items(
            &protocol.session.conversation_id,
            waiting.cursor.sequence.get(),
            &question.turn_id,
            std::slice::from_ref(&question.item_id),
        )
        .await
        .unwrap();
    let question_item: HistoryItem = serde_json::from_value(question_items[0].clone()).unwrap();
    assert_eq!(
        question_item
            .message
            .tool_calls
            .iter()
            .find(|call| call.arguments["action"] == "ask")
            .unwrap()
            .arguments["text"],
        question.text
    );
    backend.command(alice.session.clone(),serde_json::from_value(json!({"command_id":"steer-does-not-bypass-question","project_id":project,"expected_revision":waiting.revision,"action":{"type":"steer","data":{"conversation_id":protocol.session.conversation_id,"expected_turn_id":waiting.session.active_turn_id,"text":"Retain the pending material question."}}})).unwrap()).await.unwrap();
    let after_steer = backend
        .snapshot(
            alice.session.clone(),
            protocol.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(after_steer.pending_questions, waiting.pending_questions);
    assert!(
        store
            .claim_next(
                &node,
                &id("steer-cannot-answer-question"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    let waiting = after_steer;
    backend.command(alice.session.clone(),serde_json::from_value(json!({"command_id":"protocol-answer","project_id":project,"expected_revision":waiting.revision,"action":{"type":"answer","data":{"question_id":question.question_id,"turn_id":question.turn_id,"item_id":question.item_id,"expected_revision":question.revision,"choices":["small"],"text":"Keep the exact original answer"}}})).unwrap()).await.unwrap();
    protocol_claim = store
        .claim_next(
            &node,
            &id("protocol-instance-resumed"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    // Simulate a crash after Git applied but before its journal observation committed.
    let recovered_binding = ironloom_worktrees::factory::AssignmentWorkspace::new(
        ironloom_worktrees::factory::AssignmentWorkspaceData {
            project_id: project.clone(),
            assignment_id: protocol_assignment.clone(),
            owner_node: node.clone(),
            branch: BranchName::new(format!("assignment/{}", protocol_assignment.as_str()))
                .unwrap(),
            base_revision: ironloom_worktrees::lifecycle::Workspace::repository_revision(
                root.path(),
                &project,
            )
            .await
            .unwrap(),
            mutation_fence: protocol_claim.fence,
        },
    )
    .unwrap();
    let recovered_mutation = id(&format!("workspace-{}", protocol_assignment.as_str()));
    let binding_body = serde_json::to_value(&recovered_binding).unwrap();
    let Operation::Write(mut interrupted) = store
        .begin(
            &alice.session.operator_id,
            &CommandId::new("interrupted-workspace-create").unwrap(),
            &binding_body,
            &id(&format!("project-git:{}", project.as_str())),
        )
        .await
        .unwrap()
    else {
        panic!("fresh mutation")
    };
    interrupted
        .prepare_mutation(
            &protocol_claim,
            &recovered_mutation,
            &id("workspace.create"),
            &binding_body,
        )
        .await
        .unwrap();
    interrupted
        .put(
            "assignment_workspace",
            &id(protocol_assignment.as_str()),
            Some(&project),
            Some(&id(protocol_assignment.as_str())),
            None,
            &binding_body,
        )
        .await
        .unwrap();
    (*interrupted).commit(&binding_body).await.unwrap();
    let interrupted_workspace = ironloom_worktrees::lifecycle::Workspace::open(
        root.path(),
        &project,
        &protocol_assignment,
        &recovered_binding.base_revision,
    )
    .await
    .unwrap();
    tokio::fs::write(
        interrupted_workspace.root().join("before-restart.txt"),
        b"retained interrupted work",
    )
    .await
    .unwrap();
    protocol_claim = Box::pin(async {
        let mut recovering_claim = protocol_claim.clone();
        recovering_claim = store
            .renew_claim(&recovering_claim, std::time::Duration::from_millis(50))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
        store.uncertain_claim(&recovering_claim).await.unwrap();
        assert!(
            matches!(
                backend
                    .assignment_workspace(&recovering_claim, &root_worker)
                    .await,
                Err(ServiceError::Conflict)
            ),
            "expired ownership must never create or dispatch Git work"
        );
        let Operation::Write(mut blocked) = store
            .begin(
                &alice.session.operator_id,
                &CommandId::new("reconcile-before-workspace-observation").unwrap(),
                &json!({"reconcile":true}),
                &id("workspace-reconcile-fixture"),
            )
            .await
            .unwrap()
        else {
            panic!("fresh reconciliation")
        };
        assert!(
            blocked
                .reconcile_claim(&recovering_claim, true)
                .await
                .is_err(),
            "pending Git ownership must block claim reuse"
        );
        drop(blocked);
        let lock_status = tokio::process::Command::new("/usr/bin/git")
            .arg("-C")
            .arg(&repository)
            .args(["worktree", "lock", "--reason", "initializing"])
            .arg(interrupted_workspace.root())
            .status()
            .await
            .unwrap();
        assert!(lock_status.success());
        assert!(matches!(
            backend
                .reconcile_assignment_workspace(&recovering_claim, &root_worker)
                .await,
            Err(ServiceError::Unavailable)
        ));
        assert_eq!(
            store
                .mutation(&recovered_mutation)
                .await
                .unwrap()
                .unwrap()
                .state,
            ironloom_storage::postgres::mutations::MutationState::Pending
        );
        assert!(
            tokio::process::Command::new("/usr/bin/git")
                .arg("-C")
                .arg(&repository)
                .args(["worktree", "unlock"])
                .arg(interrupted_workspace.root())
                .status()
                .await
                .unwrap()
                .success()
        );
        backend
            .reconcile_assignment_workspace(&recovering_claim, &root_worker)
            .await
            .unwrap();
        let Operation::Write(mut recovered) = store
            .begin(
                &alice.session.operator_id,
                &CommandId::new("reconcile-after-workspace-observation").unwrap(),
                &json!({"reconcile":true}),
                &id("workspace-reconcile-fixture"),
            )
            .await
            .unwrap()
        else {
            panic!("fresh reconciliation")
        };
        recovered
            .reconcile_claim(&recovering_claim, true)
            .await
            .unwrap();
        (*recovered)
            .commit(&json!({"requeued":true}))
            .await
            .unwrap();
        let original_fence = recovering_claim.fence;
        recovering_claim = store
            .claim_next(
                &node,
                &id("protocol-after-workspace-recovery"),
                std::time::Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(recovering_claim.fence > original_fence);
        recovering_claim
    })
    .await;
    let recovered_workspace = backend
        .assignment_workspace(&protocol_claim, &root_worker)
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(recovered_workspace.root().join("before-restart.txt"))
            .await
            .unwrap(),
        b"retained interrupted work"
    );
    assert_eq!(
        store
            .mutation(&recovered_mutation)
            .await
            .unwrap()
            .unwrap()
            .state,
        ironloom_storage::postgres::mutations::MutationState::Applied
    );
    assert!(matches!(
        Arc::new(backend.clone())
            .start_assignment(protocol_claim.clone(), protocol_providers.clone())
            .await
            .unwrap()
            .unwrap(),
        ironloom_runtime::backend::AssignmentProgress::WaitingForHuman
    ));
    let waiting = backend
        .snapshot(
            alice.session.clone(),
            protocol.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = waiting.plan.as_ref().unwrap();
    backend.command(alice.session.clone(),serde_json::from_value(json!({"command_id":"protocol-approval","project_id":project,"expected_revision":waiting.revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":alice.session.operator_id}}}})).unwrap()).await.unwrap();
    protocol_claim = store
        .claim_next(
            &node,
            &id("protocol-approved"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let interrupted = Arc::new(backend.clone())
        .start_assignment(protocol_claim.clone(), protocol_providers.clone())
        .await
        .unwrap();
    assert!(
        matches!(&interrupted, Err(error) if matches!(error.source_error(),ServiceError::Authentication(_))),
        "fixture must interrupt result delivery after confirmed file persistence; actual error: {:?}",
        interrupted.as_ref().err()
    );
    let saved_read = completed_effect.lock().unwrap().clone().unwrap();
    let observed_read = store
        .get("file_outcome", &saved_read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed_read.body["content"], "retained interrupted work");
    // Reconstruct after the read fact committed but before its result reached the worker.
    // Only file View is revoked: assignment/worker authority remains available.
    file_failure.store(6, std::sync::atomic::Ordering::SeqCst);
    let reconstructed = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        file_authority.clone(),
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
    .unwrap();
    let interrupted = Arc::new(reconstructed)
        .start_assignment(protocol_claim.clone(), protocol_providers.clone())
        .await
        .unwrap();
    assert!(
        matches!(interrupted, Err(error) if matches!(error.source_error(),ServiceError::Authentication(_))),
        "later write must still exercise lost result delivery independently"
    );
    let repaired_requests = protocol_requests.lock().unwrap().clone();
    let repaired = repaired_requests
        .iter()
        .rev()
        .find(|request| request.worker_id != root_worker)
        .unwrap();
    let denied_read = repaired
        .messages
        .iter()
        .filter_map(|message| message.tool_result.as_ref())
        .next()
        .unwrap();
    assert_eq!(
        denied_read.status,
        ironloom_models::factory::ToolResultStatus::Failed
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&denied_read.content).unwrap()["outcome"],
        "denied"
    );
    assert!(
        !serde_json::to_string(repaired)
            .unwrap()
            .contains("retained interrupted work")
    );
    assert_eq!(
        store
            .get("file_outcome", &saved_read)
            .await
            .unwrap()
            .unwrap()
            .body,
        observed_read.body,
        "delivery denial must preserve the original observation"
    );
    let committed_effect = completed_effect.lock().unwrap().clone().unwrap();
    assert!(
        store
            .get("file_outcome", &committed_effect)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        tokio::fs::read(recovered_workspace.root().join("tool-one.txt"))
            .await
            .unwrap(),
        b"owned file result"
    );
    tokio::fs::write(
        recovered_workspace.root().join("tool-one.txt"),
        b"retained after lost result delivery",
    )
    .await
    .unwrap();
    file_failure.store(0, std::sync::atomic::Ordering::SeqCst);
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        file_authority.clone(),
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
    .unwrap();
    let result = Arc::new(backend.clone())
        .start_assignment(protocol_claim.clone(), protocol_providers)
        .await
        .unwrap()
        .unwrap();
    let ironloom_runtime::backend::AssignmentProgress::RoleWorkFinished(summary) = result else {
        panic!("expected actual role outcome, not assignment completion");
    };
    assert_eq!(summary, "Root task accounted for the child outcome");
    let requests = protocol_requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 17);
    let child_final = requests
        .iter()
        .rev()
        .find(|request| request.worker_id != root_worker)
        .unwrap();
    let file_results = child_final
        .messages
        .iter()
        .filter_map(|message| message.tool_result.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(file_results.len(), 12);
    assert_eq!(
        file_results[0].status,
        ironloom_models::factory::ToolResultStatus::Failed
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&file_results[0].content).unwrap()["outcome"],
        "denied"
    );
    assert_eq!(
        file_results[1].status,
        ironloom_models::factory::ToolResultStatus::Failed
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&file_results[1].content).unwrap()["outcome"],
        "invalid_arguments"
    );
    for index in [3, 4, 5, 8] {
        assert_eq!(
            file_results[index].status,
            ironloom_models::factory::ToolResultStatus::Failed
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&file_results[index].content).unwrap()["outcome"],
            "denied"
        );
    }
    for (index, expected) in [(6, "unavailable"), (7, "approval_required")] {
        assert_eq!(
            file_results[index].status,
            ironloom_models::factory::ToolResultStatus::Failed
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&file_results[index].content).unwrap()["outcome"],
            expected
        );
    }
    assert_eq!(
        file_results[10].content,
        "retained after lost result delivery"
    );
    for index in [2, 9, 10, 11] {
        assert_eq!(
            file_results[index].status,
            ironloom_models::factory::ToolResultStatus::Succeeded
        );
    }
    assert!(!recovered_workspace.root().join("tool-one.txt").exists());
    assert!(!recovered_workspace.root().join("tool-two.txt").exists());
    assert!(
        !recovered_workspace
            .root()
            .join("outside-owned.txt")
            .exists()
    );
    assert_eq!(
        tokio::fs::read(recovered_workspace.root().join("before-restart.txt"))
            .await
            .unwrap(),
        b"retained interrupted work"
    );
    assert!(
        requests[1]
            .messages
            .iter()
            .filter_map(|message| message.tool_result.as_ref())
            .any(|result| result.content == "small\nKeep the exact original answer")
    );
    let child_request = requests
        .iter()
        .find(|request| request.worker_id != root_worker)
        .unwrap();
    assert_eq!(
        child_request
            .messages
            .iter()
            .filter(|message| message.role == ironloom_models::factory::MessageRole::User)
            .count(),
        1
    );
    assert_eq!(
        child_request
            .messages
            .iter()
            .find(|message| message.role == ironloom_models::factory::MessageRole::User)
            .unwrap()
            .text
            .as_deref(),
        Some("Independent child context")
    );
    assert!(
        !child_request
            .messages
            .iter()
            .any(|message| message.role == ironloom_models::factory::MessageRole::Assistant)
    );
    let after = backend
        .snapshot(
            alice.session.clone(),
            protocol.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        after.execution_state,
        Some(ironloom_queue::factory::ExecutionState::Running)
    );
    backend
        .command(
            alice.session.clone(),
            control(
                "cancel-protocol",
                &project,
                &protocol_assignment,
                after.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    backend
        .reconcile_control_boundary(&protocol_claim)
        .await
        .unwrap()
        .unwrap();
    #[cfg(target_os = "linux")]
    command_cases::CommandFixture {
        backend: backend.clone(),
        store: store.clone(),
        session: alice.session.clone(),
        project: project.clone(),
        node: node.clone(),
        authentication: auth.clone(),
        authority: file_authority.clone(),
        projects_root: root.path().into(),
        failure: file_failure.clone(),
        completed_effect: completed_effect.clone(),
    }
    .exercise()
    .await;
    tokio::spawn({
        let backend = backend.clone();
        let store = store.clone();
        let session = alice.session.clone();
        let project = project.clone();
        let node = node.clone();
        let auth = auth.clone();
        let gate = file_authority.scheduler_gate.clone();
        async move {
            Box::pin(validation_policy_fixture(
                &backend, &store, &session, &project, &node, &auth, &gate,
            ))
            .await;
        }
    })
    .await
    .unwrap();
    tokio::spawn({
        let backend = backend.clone();
        let store = store.clone();
        let session = alice.session.clone();
        let project = project.clone();
        let node = node.clone();
        let gate = file_authority.scheduler_gate.clone();
        let failure = file_failure.clone();
        async move {
            Box::pin(approved_task_fixture(
                &backend, &store, &session, &project, &node, &gate, &failure,
            ))
            .await;
        }
    })
    .await
    .unwrap();
    #[cfg(target_os = "linux")]
    tokio::spawn({
        let backend = backend.clone();
        let store = store.clone();
        let session = alice.session.clone();
        let project = project.clone();
        let node = node.clone();
        let restart = finite_repair_cases::Restart::new(
            auth.clone(),
            file_authority.clone(),
            root.path().into(),
            relay.clone(),
        );
        async move {
            Box::pin(finite_repair_cases::run(
                &backend, &store, &session, &project, &node, restart,
            ))
            .await;
        }
    })
    .await
    .unwrap();
    // Accepted command replay is independent from later editable model/team configuration.
    tokio::spawn({
        let backend = backend.clone();
        let session = alice.session.clone();
        async move {
            // Keep required role/profile validity while changing the later model selection.
            let current = backend.configuration(session.clone(), None).await.unwrap();
            let mut models = serde_json::to_value(&current.models).unwrap();
            models[0]["model_id"] = json!("later-explicit-model");
            Box::pin(backend.configure(session, serde_json::from_value(json!({"command_id":"change-team-model","project_id":null,"expected_revision":current.revision,"changes":{"models":models}})).unwrap())).await.unwrap();
        }
    }).await.unwrap();
    let replay = backend
        .command(alice.session.clone(), command)
        .await
        .unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(
        store
            .events(&snapshot.session.conversation_id, 0, 100)
            .await
            .unwrap()
            .len(),
        15
    );
    assert!(
        store
            .claim_next(
                &node,
                &id("another-instance"),
                std::time::Duration::from_secs(30)
            )
            .await
            .unwrap()
            .is_none()
    );
    store.close().await;
}

struct PolicyCall {
    call: &'static str,
    name: &'static str,
    arguments: serde_json::Value,
}
impl ironloom_models::providers::Provider for PolicyCall {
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
        policy_calls(request, std::slice::from_ref(self))
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
struct PolicyCalls(Vec<PolicyCall>);
impl ironloom_models::providers::Provider for PolicyCalls {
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
        policy_calls(request, &self.0)
    }
    fn cancel(
        &self,
        _: InferenceId,
    ) -> BoxFuture<'_, Result<(), ironloom_models::providers::AdapterError>> {
        Box::pin(async { Ok(()) })
    }
}
fn policy_calls(
    request: ironloom_models::factory::InferenceRequest,
    calls: &[PolicyCall],
) -> BoxFuture<
    '_,
    Result<ironloom_models::providers::InferenceStream, ironloom_models::providers::AdapterError>,
> {
    Box::pin(async move {
        let (sender, receiver) = tokio::sync::mpsc::channel(calls.len() + 1);
        for call in calls {
            let invocation =
                json!({"tool_call_id":call.call,"name":call.name,"arguments":call.arguments});
            sender.send(serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"usage":null,"tool_call_id":call.call,"kind":"tool_ready","text":invocation.to_string(),"state":null})).unwrap()).await.unwrap();
        }
        sender.send(serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,"assignment_id":request.assignment_id,"inference_id":request.inference_id,"usage":null,"tool_call_id":null,"kind":"completed","text":"","state":null})).unwrap()).await.unwrap();
        Ok(receiver)
    })
}
fn policy_command(
    key: &str,
    project: &ProjectId,
    revision: Counter,
    policy: serde_json::Value,
) -> ConfigurationCommand {
    serde_json::from_value(json!({"command_id":key,"project_id":project,"expected_revision":revision,"changes":{"validation":policy}})).unwrap()
}
async fn validation_policy_fixture(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    auth: &AuthenticationBackend,
    gate: &Arc<SchedulerGate>,
) {
    let original = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    let policy = serde_json::to_value(original.validation.as_ref().unwrap()).unwrap();
    let unknown = auth
        .register(
            serde_json::from_value(
                json!({"username":"policy-outsider","password":"fixture-password-only"}),
            )
            .unwrap(),
            Some(session.clone()),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        backend
            .configure(
                unknown.session,
                policy_command(
                    "outsider-policy",
                    project,
                    original.revision,
                    policy.clone()
                )
            )
            .await,
        Err(ServiceError::Authentication(AuthenticationError::Forbidden))
    ));
    assert_eq!(
        backend
            .configuration(session.clone(), Some(project.clone()))
            .await
            .unwrap(),
        original
    );
    let mut bad = policy.clone();
    bad["reviewer_role_id"] = json!("unconfigured-reviewer");
    assert!(matches!(
        backend
            .configure(
                session.clone(),
                policy_command("unknown-reviewer-policy", project, original.revision, bad)
            )
            .await,
        Err(ServiceError::Validation(_))
    ));
    assert_eq!(
        backend
            .configuration(session.clone(), Some(project.clone()))
            .await
            .unwrap(),
        original
    );
    let (a, b) = tokio::join!(
        backend.configure(
            session.clone(),
            policy_command(
                "same-policy-race-a",
                project,
                original.revision,
                policy.clone()
            )
        ),
        backend.configure(
            session.clone(),
            policy_command(
                "same-policy-race-b",
                project,
                original.revision,
                policy.clone()
            )
        )
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(matches!(
        if a.is_err() { a } else { b },
        Err(ServiceError::Conflict)
    ));
    let unchanged = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    assert_eq!(
        unchanged.validation_revision, original.validation_revision,
        "same values keep their material epoch despite CAS revision advancement"
    );
    // Exercise the policy guard while approval is actually admissible by state.
    let waiting = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"stale-policy-conversation","project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(session.clone(), serde_json::from_value(json!({"command_id":"stale-policy-input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":waiting.session.conversation_id,"text":"Check historical plan approval against current requirements"}}})).unwrap()).await.unwrap();
    let waiting_claim = store
        .claim_next(
            node,
            &id("stale-policy-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let plan_worker = WorkerId::new("stale-policy-root").unwrap();
    let plan_arguments = json!({"action":"plan","scope":"Inspect exact requirements","assumptions":[],"integration_order":[],"tasks":[],"acceptance_criteria":["Old policy epochs cannot approve"],"model_assignments":["fixture-profile"],"allowed_permissions":[]});
    let plan_provider = |call| {
        BTreeMap::from([(
            id("fixture"),
            Arc::new(PolicyCall {
                call,
                name: "workflow",
                arguments: plan_arguments.clone(),
            }) as Arc<dyn ironloom_models::providers::Provider>,
        )])
    };
    Arc::new(backend.clone())
        .start_role_response(
            waiting_claim.clone(),
            plan_worker.clone(),
            id("product-manager"),
            "Plan against exact requirements".into(),
            plan_provider("stale-policy-plan"),
        )
        .await
        .unwrap()
        .unwrap();
    *gate.plan.lock().unwrap() = Some((
        plan_worker.clone(),
        ToolCallId::new("stale-policy-plan").unwrap(),
    ));
    let publication = tokio::spawn({
        let backend = Arc::new(backend.clone());
        let claim = waiting_claim.clone();
        let worker = plan_worker.clone();
        async move { backend.advance_role(claim, worker, BTreeMap::new()).await }
    });
    tokio::time::timeout(HUNG, gate.entered.notified())
        .await
        .expect("actual durable Plan intent must precede the publication barrier");
    let intent_id = id("stale-policy-root:stale-policy-plan");
    let saved_intent = store.get("role_call", &intent_id).await.unwrap().unwrap();
    let captured_plan: ironloom_process_graph::factory::PlanRevision =
        serde_json::from_value(saved_intent.body["effect"]["data"].clone()).unwrap();
    assert_eq!(
        captured_plan.validation_revision,
        unchanged.validation_revision
    );
    let mut changed_policy = policy.clone();
    changed_policy["required_gates"][0]["argv"] = json!(["different-check"]);
    let changed = backend
        .configure(
            session.clone(),
            policy_command(
                "policy-between-intent-and-publication",
                project,
                unchanged.revision,
                changed_policy,
            ),
        )
        .await
        .unwrap();
    assert_ne!(
        changed.validation_revision,
        captured_plan.validation_revision
    );
    gate.release.notify_one();
    let published = publication.await.unwrap();
    assert!(
        matches!(published, Ok(ironloom_runtime::backend::RoleStep::Waiting)),
        "original bound intent must publish read-only despite policy drift: {:?}",
        published.err()
    );
    assert_eq!(
        store
            .get("role_call", &intent_id)
            .await
            .unwrap()
            .unwrap()
            .body,
        saved_intent.body,
        "publication must not resnapshot or overwrite original intent"
    );
    let waiting_snapshot = backend
        .snapshot(session.clone(), waiting.session.conversation_id.clone())
        .await
        .unwrap();
    let waiting_plan = waiting_snapshot.plan.as_ref().unwrap();
    assert_eq!(waiting_plan, &captured_plan);
    for (key, changed) in [
        ("waiting-policy-B", true),
        ("waiting-policy-restored-A", false),
    ] {
        let current = backend
            .configuration(session.clone(), Some(project.clone()))
            .await
            .unwrap();
        let mut next = policy.clone();
        if changed {
            next["required_gates"][0]["argv"] = json!(["different-check"]);
        }
        let updated = backend
            .configure(
                session.clone(),
                policy_command(key, project, current.revision, next),
            )
            .await
            .unwrap();
        assert_ne!(
            updated.validation_revision,
            waiting_plan.validation_revision
        );
        let before = backend
            .snapshot(session.clone(), waiting.session.conversation_id.clone())
            .await
            .unwrap();
        let rejected = backend.command(session.clone(), serde_json::from_value(json!({"command_id":format!("approve-{key}"),"project_id":project,"expected_revision":before.revision,"action":{"type":"approve","data":{"plan":{"plan_id":waiting_plan.plan_id,"revision":waiting_plan.revision,"content_hash":waiting_plan.content_hash,"approved_by":session.operator_id}}}})).unwrap()).await;
        assert!(
            matches!(rejected, Err(ServiceError::ApprovalRequired)),
            "waiting old-policy approval: {rejected:?}"
        );
        assert_eq!(
            backend
                .snapshot(session.clone(), waiting.session.conversation_id.clone())
                .await
                .unwrap(),
            before
        );
    }
    let before = backend
        .snapshot(session.clone(), waiting.session.conversation_id.clone())
        .await
        .unwrap();
    backend.command(session.clone(), serde_json::from_value(json!({"command_id":"steer-after-intent-policy-drift","project_id":project,"expected_revision":before.revision,"action":{"type":"steer","data":{"conversation_id":waiting.session.conversation_id,"expected_turn_id":before.session.active_turn_id,"text":"Replan with the current exact requirements"}}})).unwrap()).await.unwrap();
    let replanning = store
        .claim_next(
            node,
            &id("stale-policy-replan"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replanning.assignment_id, waiting_claim.assignment_id);
    assert!(replanning.fence > waiting_claim.fence);
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(replanning.clone(), plan_worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(
                replanning.clone(),
                plan_worker.clone(),
                plan_provider("stale-policy-revised-plan")
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(replanning, plan_worker, BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Waiting
    ));
    let revised = backend
        .snapshot(session.clone(), waiting.session.conversation_id.clone())
        .await
        .unwrap();
    let current = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    let revised_plan = revised.plan.as_ref().unwrap();
    assert_eq!(revised_plan.plan_id, waiting_plan.plan_id);
    assert!(revised_plan.revision > waiting_plan.revision);
    assert_eq!(
        revised_plan.validation_revision,
        current.validation_revision
    );
    assert_ne!(revised_plan.content_hash, waiting_plan.content_hash);
    assert!(revised.approval.is_none());
    backend.command(session.clone(), serde_json::from_value(json!({"command_id":"approve-policy-drift-revision","project_id":project,"expected_revision":revised.revision,"action":{"type":"approve","data":{"plan":{"plan_id":revised_plan.plan_id,"revision":revised_plan.revision,"content_hash":revised_plan.content_hash,"approved_by":session.operator_id}}}})).unwrap()).await.unwrap();
    let before = backend
        .snapshot(session.clone(), waiting.session.conversation_id.clone())
        .await
        .unwrap();
    backend
        .command(
            session.clone(),
            control(
                "cancel-stale-policy",
                project,
                &waiting_claim.assignment_id,
                before.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    let cancelled = store
        .claim_next(
            node,
            &id("cancel-stale-policy-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.assignment_id, waiting_claim.assignment_id);
    backend
        .reconcile_control_boundary(&cancelled)
        .await
        .unwrap()
        .unwrap();
    let unchanged = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"policy-conversation","project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(session.clone(),serde_json::from_value(json!({"command_id":"policy-input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Exercise exact project validation policy"}}})).unwrap()).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("policy-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let draft=serde_json::from_value(json!({"plan_id":"policy-plan","revision":"1","project_id":project,"scope":"Write one explicitly owned file","assumptions":[],"integration_order":[],"tasks":[{"task_id":"policy-write","role_id":"product-manager","brief":"Policy-bound file mutation","write_files":["policy-owned.txt"],"write_directories":[],"depends_on":[]}],"acceptance_criteria":["Only current policy authorizes source mutation"],"content_hash":"untrusted","model_assignments":["fixture-profile"],"allowed_permissions":["workspace.write"]})).unwrap();
    backend.publish_plan(&claim, draft).await.unwrap();
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = snapshot.plan.clone().unwrap();
    assert_eq!(plan.validation, unchanged.validation);
    assert_eq!(plan.validation_revision, unchanged.validation_revision);
    let approve = |key: &str, revision: Counter| -> Command {
        serde_json::from_value(json!({"command_id":key,"project_id":project,"expected_revision":revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":session.operator_id}}}})).unwrap()
    };
    backend
        .command(
            session.clone(),
            approve("policy-approval", snapshot.revision),
        )
        .await
        .unwrap();
    let claim = store
        .claim_next(
            node,
            &id("policy-instance-approved"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new("policy-root").unwrap();
    let response = PolicyCall {
        call: "policy-delegate",
        name: "workflow",
        arguments: json!({"action":"delegate_task","task_id":"policy-write"}),
    };
    Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            root.clone(),
            id("product-manager"),
            "Explicit policy delegation".into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(response) as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
        .await
        .unwrap()
        .unwrap();
    let ironloom_runtime::backend::RoleStep::Delegated(child) = Arc::new(backend.clone())
        .advance_role(claim.clone(), root, BTreeMap::new())
        .await
        .unwrap()
    else {
        panic!("actual delegated child required")
    };
    let writes = [
        ("policy-write-current", "original", true),
        ("policy-write-changed", "must not write B", false),
        ("policy-write-restored", "must not write restored A", false),
    ];
    // All three real calls are admitted before the policy interleave. Only their saved effects
    // may resolve afterwards; no new response can be opened for an obsolete task context.
    let response = PolicyCalls(
        writes
            .iter()
            .map(|(key, contents, _)| PolicyCall {
                call: key,
                name: "files",
                arguments: json!({"action":"write","path":"policy-owned.txt","contents":contents}),
            })
            .collect(),
    );
    Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            child.clone(),
            id("product-manager"),
            "Policy-bound file mutation".into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(response) as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
        .await
        .unwrap()
        .unwrap();
    for (key, _, expect_allowed) in writes {
        if !expect_allowed {
            let current = backend
                .configuration(session.clone(), Some(project.clone()))
                .await
                .unwrap();
            let mut next = policy.clone();
            if key == "policy-write-changed" {
                next["required_gates"][0]["argv"] = json!(["different-check"]);
            }
            let updated = backend
                .configure(
                    session.clone(),
                    policy_command(key, project, current.revision, next),
                )
                .await
                .unwrap();
            assert_ne!(updated.validation_revision, plan.validation_revision);
            if key == "policy-write-restored" {
                assert_eq!(updated.validation, plan.validation);
            }
            let before = backend
                .snapshot(
                    session.clone(),
                    conversation.session.conversation_id.clone(),
                )
                .await
                .unwrap();
            let rejected = backend
                .command(session.clone(), approve(key, before.revision))
                .await;
            assert!(
                matches!(rejected, Err(ServiceError::Conflict)),
                "running assignment cannot accept another approval after {key}: {rejected:?}"
            );
            assert_eq!(
                backend
                    .snapshot(
                        session.clone(),
                        conversation.session.conversation_id.clone()
                    )
                    .await
                    .unwrap(),
                before,
                "denied approval leaves original history unchanged"
            );
        }
        assert!(matches!(
            Arc::new(backend.clone())
                .advance_role(claim.clone(), child.clone(), BTreeMap::new())
                .await
                .unwrap(),
            ironloom_runtime::backend::RoleStep::Progress
        ));
        let workspace = backend.assignment_workspace(&claim, &child).await.unwrap();
        assert_eq!(
            tokio::fs::read(workspace.root().join("policy-owned.txt"))
                .await
                .unwrap(),
            b"original"
        );
        let key = id(&format!("file-{}-{key}", child.as_str()));
        assert_eq!(
            store.get("file_outcome", &key).await.unwrap().is_some(),
            expect_allowed,
            "denied write never creates a physical outcome"
        );
        assert_eq!(
            store.mutation(&key).await.unwrap().is_some(),
            expect_allowed,
            "denied write never creates a source journal"
        );
    }
    let denied = Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            child.clone(),
            id("product-manager"),
            "Policy-bound file mutation".into(),
            BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(
        matches!(denied, Err(ServiceError::ApprovalRequired)),
        "a new response must not reuse the obsolete approved task"
    );
    let before = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert!(
        before.approval.is_some(),
        "historical human approval is retained without current execution authority"
    );
    backend
        .command(
            session.clone(),
            control(
                "cancel-policy-fixture",
                project,
                &claim.assignment_id,
                before.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    backend
        .reconcile_control_boundary(&claim)
        .await
        .unwrap()
        .unwrap();
}

async fn unknown_policy_replan_fixture(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    policy: serde_json::Value,
) -> ConfigurationSnapshot {
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"unknown-policy-conversation","project_id":project}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    backend.command(session.clone(),serde_json::from_value(json!({"command_id":"unknown-policy-input","project_id":project,"expected_revision":"1","action":{"type":"input","data":{"conversation_id":conversation.session.conversation_id,"text":"Plan only with explicit project requirements"}}})).unwrap()).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("unknown-policy-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let queued = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        queued.active_assignment_id.as_ref(),
        Some(&claim.assignment_id)
    );
    let worker = WorkerId::new("unknown-policy-root").unwrap();
    let args = json!({"action":"plan","scope":"Exact settings-bound work","assumptions":[],"integration_order":[],"tasks":[],"acceptance_criteria":["Current requirements are visible"],"model_assignments":["fixture-profile"],"allowed_permissions":[]});
    let provider = |call| {
        BTreeMap::from([(
            id("fixture"),
            Arc::new(PolicyCall {
                call,
                name: "workflow",
                arguments: args.clone(),
            }) as Arc<dyn ironloom_models::providers::Provider>,
        )])
    };
    Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            worker.clone(),
            id("product-manager"),
            "Plan under explicit project requirements".into(),
            provider("unknown-policy-plan"),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(claim.clone(), worker.clone(), BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Waiting
    ));
    let before = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let old = before.plan.as_ref().unwrap();
    assert!(old.validation.is_none() && old.validation_revision.is_none());
    let approve = |key: &str,
                   revision: Counter,
                   plan: &ironloom_process_graph::factory::PlanRevision|
     -> Command {
        serde_json::from_value(json!({"command_id":key,"project_id":project,"expected_revision":revision,"action":{"type":"approve","data":{"plan":{"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash,"approved_by":session.operator_id}}}})).unwrap()
    };
    assert!(matches!(
        backend
            .command(
                session.clone(),
                approve("unknown-policy-denied", before.revision, old)
            )
            .await,
        Err(ServiceError::ApprovalRequired)
    ));
    assert_eq!(
        backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone()
            )
            .await
            .unwrap(),
        before
    );
    let current = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    let configured = backend
        .configure(
            session.clone(),
            policy_command(
                "configure-validation-requirements",
                project,
                current.revision,
                policy,
            ),
        )
        .await
        .unwrap();
    // A genuine human steering command requeues this same original root for a new decision.
    backend.command(session.clone(),serde_json::from_value(json!({"command_id":"replan-after-configuring-policy","project_id":project,"expected_revision":before.revision,"action":{"type":"steer","data":{"conversation_id":conversation.session.conversation_id,"expected_turn_id":before.session.active_turn_id,"text":"Revise the plan against the explicit current validation requirements."}}})).unwrap()).await.unwrap();
    let next = store
        .claim_next(
            node,
            &id("policy-replan-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.assignment_id, claim.assignment_id);
    assert!(next.fence > claim.fence);
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(
                next.clone(),
                worker.clone(),
                provider("configured-policy-plan")
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Progress
    ));
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(
                next.clone(),
                worker.clone(),
                provider("configured-policy-plan")
            )
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Response(_)
    ));
    assert!(matches!(
        Arc::new(backend.clone())
            .advance_role(next.clone(), worker, BTreeMap::new())
            .await
            .unwrap(),
        ironloom_runtime::backend::RoleStep::Waiting
    ));
    let rebound = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    let plan = rebound.plan.as_ref().unwrap();
    assert_eq!(plan.plan_id, old.plan_id);
    assert!(plan.revision > old.revision);
    assert_eq!(plan.validation, configured.validation);
    assert_eq!(plan.validation_revision, configured.validation_revision);
    assert_ne!(plan.content_hash, old.content_hash);
    assert!(rebound.approval.is_none());
    assert!(
        backend
            .command(
                session.clone(),
                approve("old-unknown-plan-cannot-approve", rebound.revision, old)
            )
            .await
            .is_err()
    );
    backend
        .command(
            session.clone(),
            approve("approve-current-configured-plan", rebound.revision, plan),
        )
        .await
        .unwrap();
    let final_claim = store
        .claim_next(
            node,
            &id("policy-configured-approved"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let final_snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    backend
        .command(
            session.clone(),
            control(
                "cancel-replan-fixture",
                project,
                &final_claim.assignment_id,
                final_snapshot.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    backend
        .reconcile_control_boundary(&final_claim)
        .await
        .unwrap()
        .unwrap();
    configured
}

async fn actual_task_call(
    backend: &FactoryBackend,
    claim: &ironloom_storage::postgres::dispatch::DispatchLease,
    worker: &WorkerId,
    brief: &str,
    call: PolicyCall,
) -> ironloom_runtime::backend::RoleStep {
    Arc::new(backend.clone())
        .start_role_response(
            claim.clone(),
            worker.clone(),
            id("product-manager"),
            brief.into(),
            BTreeMap::from([(
                id("fixture"),
                Arc::new(call) as Arc<dyn ironloom_models::providers::Provider>,
            )]),
        )
        .await
        .unwrap()
        .unwrap();
    Arc::new(backend.clone())
        .advance_role(claim.clone(), worker.clone(), BTreeMap::new())
        .await
        .unwrap()
}

async fn approved_task_fixture(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
    failure: &Arc<std::sync::atomic::AtomicU8>,
) {
    use ironloom_runtime::backend::RoleStep;
    let conversation = backend
        .create_conversation(
            session.clone(),
            serde_json::from_value(json!({"command_id":"task-conversation", "project_id":project}))
                .unwrap(),
        )
        .await
        .unwrap();
    backend.command(session.clone(), serde_json::from_value(json!({"command_id":"task-input", "project_id":project,
        "expected_revision":"1", "action":{"type":"input", "data":{"conversation_id":conversation.session.conversation_id,
        "text":"Exercise exact approved task dependencies"}}})).unwrap()).await.unwrap();
    let mut claim = store
        .claim_next(
            node,
            &id("task-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new("task-root").unwrap();
    let mut first_worker = None;
    for revision in 1..=2 {
        let first_brief = format!("Original prerequisite for revision {revision}");
        let second_brief = format!("Dependent verification for revision {revision}");
        let plan = serde_json::from_value(json!({"plan_id":"task-plan", "revision":revision.to_string(),
            "project_id":project, "scope":"Exact task dependency dispatch", "assumptions":[],
            "integration_order":[],"tasks":[{"task_id":"first", "role_id":"product-manager", "brief":first_brief,
                "write_files":["task-owned.txt"], "write_directories":[], "depends_on":[]},
                {"task_id":"second", "role_id":"product-manager", "brief":second_brief,
                "write_files":[], "write_directories":[], "depends_on":["first"]}],
            "acceptance_criteria":["Prerequisites complete before dependent dispatch"], "content_hash":"untrusted",
            "model_assignments":["fixture-profile"], "allowed_permissions":["workspace.write"]})).unwrap();
        if revision == 2 {
            Arc::new(backend.clone())
                .start_role_response(
                    claim.clone(),
                    root.clone(),
                    id("product-manager"),
                    "Coordinate only the approved tasks".into(),
                    BTreeMap::from([(
                        id("fixture"),
                        Arc::new(PolicyCall {
                            call: "task-before-new-plan",
                            name: "workflow",
                            arguments: json!({"action":"delegate_task","task_id":"first"}),
                        }) as Arc<dyn ironloom_models::providers::Provider>,
                    )]),
                )
                .await
                .unwrap()
                .unwrap();
        }
        backend.publish_plan(&claim, plan).await.unwrap();
        let snapshot = backend
            .snapshot(
                session.clone(),
                conversation.session.conversation_id.clone(),
            )
            .await
            .unwrap();
        let plan = snapshot.plan.as_ref().unwrap();
        backend.command(session.clone(), serde_json::from_value(json!({"command_id":format!("task-approve-{revision}"),
            "project_id":project, "expected_revision":snapshot.revision, "action":{"type":"approve", "data":{"plan":{
                "plan_id":plan.plan_id, "revision":plan.revision, "content_hash":plan.content_hash, "approved_by":session.operator_id}}}})).unwrap()).await.unwrap();
        claim = store
            .claim_next(
                node,
                &id("task-instance-approved"),
                std::time::Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        if revision == 2 {
            let before = store
                .assignment_records("plan_task_worker", &claim.assignment_id, None, 10)
                .await
                .unwrap();
            assert!(
                matches!(
                    Arc::new(backend.clone())
                        .advance_role(claim.clone(), root.clone(), BTreeMap::new())
                        .await
                        .unwrap(),
                    RoleStep::Progress
                ),
                "an old response cannot select a new plan's task"
            );
            let after = store
                .assignment_records("plan_task_worker", &claim.assignment_id, None, 10)
                .await
                .unwrap();
            assert_eq!(
                before
                    .iter()
                    .map(|(id, row)| (id, &row.body, row.revision))
                    .collect::<Vec<_>>(),
                after
                    .iter()
                    .map(|(id, row)| (id, &row.body, row.revision))
                    .collect::<Vec<_>>(),
                "old response creates no worker under the replacement plan"
            );
            let dialog = store
                .get("role_dialog", &id(root.as_str()))
                .await
                .unwrap()
                .unwrap();
            let result = dialog.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|message| {
                    let result = &message["tool_result"];
                    (result["tool_call_id"] == "task-before-new-plan").then_some(result)
                })
                .expect("actual old call receives its correlated result");
            assert_eq!(result["status"], "failed");
        }
        // Every decision is a real admitted provider response and correlated tool invocation.
        let step = actual_task_call(
            backend,
            &claim,
            &root,
            "Coordinate only the approved tasks",
            PolicyCall {
                call: if revision == 1 {
                    "task-premature-one"
                } else {
                    "task-premature-two"
                },
                name: "workflow",
                arguments: json!({"action":"delegate_task", "task_id":"second"}),
            },
        )
        .await;
        assert!(
            matches!(step, RoleStep::Progress),
            "an incomplete dependency returns a result, never an invented worker"
        );
        let call = PolicyCall {
            call: if revision == 1 {
                "task-first-one"
            } else {
                "task-first-two"
            },
            name: "workflow",
            arguments: json!({"action":"delegate_task","task_id":"first"}),
        };
        let step = if revision == 1 {
            Arc::new(backend.clone())
                .start_role_response(
                    claim.clone(),
                    root.clone(),
                    id("product-manager"),
                    "Coordinate only the approved tasks".into(),
                    BTreeMap::from([(
                        id("fixture"),
                        Arc::new(call) as Arc<dyn ironloom_models::providers::Provider>,
                    )]),
                )
                .await
                .unwrap()
                .unwrap();
            *gate.task_registration.lock().unwrap() = Some(claim.assignment_id.clone());
            let pending = tokio::spawn({
                let backend = Arc::new(backend.clone());
                let claim = claim.clone();
                let root = root.clone();
                async move { backend.advance_role(claim, root, BTreeMap::new()).await }
            });
            tokio::time::timeout(HUNG, gate.entered.notified())
                .await
                .expect("actual task scope registration did not reach its committed boundary");
            let workers = store
                .assignment_records("plan_task_worker", &claim.assignment_id, None, 10)
                .await
                .unwrap();
            assert_eq!(workers.len(), 1);
            let child = workers[0].0.clone();
            assert!(store.get("role_scope", &child).await.unwrap().is_some());
            assert!(store.get("role_worker", &child).await.unwrap().is_none());
            pending.abort();
            assert!(matches!(pending.await, Err(error) if error.is_cancelled()));
            let resumed = Arc::new(backend.clone())
                .advance_role(claim.clone(), root.clone(), BTreeMap::new())
                .await
                .unwrap();
            assert!(
                matches!(&resumed,RoleStep::Delegated(worker) if worker.as_str()==child.as_str()),
                "partial registration must resume the exact original worker"
            );
            resumed
        } else {
            actual_task_call(
                backend,
                &claim,
                &root,
                "Coordinate only the approved tasks",
                call,
            )
            .await
        };
        let RoleStep::Delegated(first) = step else {
            panic!("first approved task must create an actual worker")
        };
        if let Some(old) = &first_worker {
            assert_ne!(
                &first, old,
                "new plan revision cannot borrow the old completion or worker context"
            );
        }
        first_worker = Some(first.clone());
        let source = backend.assignment_workspace(&claim, &first).await.unwrap();
        assert_eq!(
            source.root(),
            backend
                .assignment_workspace(&claim, &root)
                .await
                .unwrap()
                .root()
        );
        let result = actual_task_call(
            backend,
            &claim,
            &first,
            &first_brief,
            PolicyCall {
                call: if revision == 1 {
                    "task-first-complete-one"
                } else {
                    "task-first-complete-two"
                },
                name: "workflow",
                arguments: json!({"action":"complete", "summary":"Actual prerequisite completed"}),
            },
        )
        .await;
        assert!(matches!(result, RoleStep::Completed(_)));
        assert!(
            matches!(
                Arc::new(backend.clone())
                    .advance_role(claim.clone(), root.clone(), BTreeMap::new())
                    .await
                    .unwrap(),
                RoleStep::Progress
            ),
            "the original parent delegation consumes the actual child outcome"
        );
        let step = actual_task_call(
            backend,
            &claim,
            &root,
            "Coordinate only the approved tasks",
            PolicyCall {
                call: if revision == 1 {
                    "task-second-one"
                } else {
                    "task-second-two"
                },
                name: "workflow",
                arguments: json!({"action":"delegate_task", "task_id":"second"}),
            },
        )
        .await;
        let RoleStep::Delegated(second) = step else {
            panic!("actual completion must unlock the approved dependent task")
        };
        assert_ne!(first, second);
        let retry = Arc::new(backend.clone())
            .advance_role(claim.clone(), root.clone(), BTreeMap::new())
            .await
            .unwrap();
        let RoleStep::Delegated(repeated) = retry else {
            panic!("retry must reference the actual pending worker")
        };
        assert_eq!(
            repeated, second,
            "another invocation must not create a duplicate task worker"
        );
        let result = actual_task_call(backend, &claim, &second, &second_brief, PolicyCall {
            call: if revision == 1 {"task-second-complete-one"} else {"task-second-complete-two"}, name:"workflow",
            arguments:json!({"action":"complete", "summary":"Actual dependent task completed"}),
        }).await;
        assert!(matches!(result, RoleStep::Completed(_)));
        assert!(matches!(
            Arc::new(backend.clone())
                .advance_role(claim.clone(), root.clone(), BTreeMap::new())
                .await
                .unwrap(),
            RoleStep::Progress
        ));
        let result = actual_task_call(
            backend,
            &claim,
            &root,
            "Coordinate only the approved tasks",
            PolicyCall {
                call: if revision == 1 {
                    "task-observe-one"
                } else {
                    "task-observe-two"
                },
                name: "workflow",
                arguments: json!({"action":"delegate_task", "task_id":"second"}),
            },
        )
        .await;
        assert!(
            matches!(result, RoleStep::Progress),
            "completed task replay observes the original result without re-running it"
        );
    }
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    backend
        .command(
            session.clone(),
            control(
                "task-fixture-cancel",
                project,
                &claim.assignment_id,
                snapshot.revision.get(),
                "cancel",
            ),
        )
        .await
        .unwrap();
    backend
        .reconcile_control_boundary(&claim)
        .await
        .unwrap()
        .unwrap();
    Box::pin(shared_instruction_fixture(
        backend, store, session, project, node, gate, failure,
    ))
    .await;
    #[cfg(target_os = "linux")]
    Box::pin(sibling_cases::run(
        backend, store, session, project, node, gate,
    ))
    .await;
    #[cfg(target_os = "linux")]
    Box::pin(finalization_cases::run(
        backend, store, session, project, node, gate,
    ))
    .await;
}

struct InstructionResponse {
    content: String,
    store: Store,
    before: ironloom_storage::postgres::changes::ChangeCursor,
    expected_ack_changes: usize,
}
impl ironloom_models::providers::Provider for InstructionResponse {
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
        let developer = request
            .messages
            .iter()
            .filter(|message| message.role == ironloom_models::factory::MessageRole::Developer)
            .collect::<Vec<_>>();
        assert_eq!(developer.len(), 1);
        assert_eq!(developer[0].text.as_deref(), Some(self.content.as_str()));
        Box::pin(async move {
            let changes = self
                .store
                .changes(
                    &self.before,
                    ironloom_storage::postgres::changes::CHANGE_PAGE_LIMIT,
                )
                .await
                .unwrap();
            assert_eq!(
                changes
                    .iter()
                    .filter(|change| matches!(
                        change.change,
                        ironloom_storage::postgres::changes::Change::StateChanged {}
                    ))
                    .count(),
                self.expected_ack_changes,
                "only a changed genuine ACK emits state before provider observations"
            );
            let (sender, receiver) = tokio::sync::mpsc::channel(2);
            for (kind, text) in [
                ("text_delta", "Shared instructions inspected."),
                ("completed", ""),
            ] {
                sender.send(serde_json::from_value(json!({"worker_id":request.worker_id,"turn_id":request.turn_id,"item_id":request.item_id,
                    "assignment_id":request.assignment_id,"inference_id":request.inference_id,"usage":null,"tool_call_id":null,
                    "kind":kind,"text":text,"state":null})).unwrap()).await.unwrap();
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

async fn shared_instruction_fixture(
    backend: &FactoryBackend,
    store: &Store,
    session: &AuthenticatedSession,
    project: &ProjectId,
    node: &NodeId,
    gate: &Arc<SchedulerGate>,
    failure: &Arc<std::sync::atomic::AtomicU8>,
) {
    use ironloom_runtime::backend::RoleStep;
    let configuration = backend
        .configuration(session.clone(), Some(project.clone()))
        .await
        .unwrap();
    let mut roles = serde_json::to_value(&configuration.roles).unwrap();
    let mut alias = roles
        .as_array()
        .unwrap()
        .iter()
        .find(|role| role["role_id"] == "product-manager")
        .unwrap()
        .clone();
    alias["role_id"] = json!("instruction-alias");
    roles.as_array_mut().unwrap().push(alias);
    Box::pin(
        backend.configure(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"configure-instruction-alias", "project_id":project,
        "expected_revision":configuration.revision, "changes":{"roles":roles}}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    let conversation = Box::pin(
        backend.create_conversation(
            session.clone(),
            serde_json::from_value(
                json!({"command_id":"instruction-alias-conversation", "project_id":project}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    Box::pin(backend.command(session.clone(), serde_json::from_value(json!({"command_id":"instruction-alias-input", "project_id":project,
        "expected_revision":"1", "action":{"type":"input", "data":{"conversation_id":conversation.session.conversation_id, "text":"Read with a shared configured instruction template"}}})).unwrap())).await.unwrap();
    let claim = store
        .claim_next(
            node,
            &id("instruction-alias-instance"),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let root = WorkerId::new("instruction-alias-root").unwrap();
    let step = actual_task_call(backend, &claim, &root, "Delegate read-only inspection", PolicyCall {
        call:"instruction-alias-delegate", name:"workflow", arguments:json!({"action":"delegate", "role_id":"instruction-alias", "brief":"Inspect using the configured shared template", "write_files":[], "write_directories":[]})
    }).await;
    let RoleStep::Delegated(child) = step else {
        panic!("actual read-only delegation must create the configured alias worker")
    };
    let copies = backend
        .instruction_copies(session.clone(), claim.assignment_id.clone())
        .await
        .unwrap();
    assert_eq!(
        copies.len(),
        1,
        "both configured roles share the actual producer's one template copy"
    );
    let original = copies[0].clone();
    for (index, expected) in [
        original.content.clone(),
        "Updated shared instructions at the next actual request".into(),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 1 {
            let template = backend
                .instructions(
                    session.clone(),
                    serde_json::from_value(json!({"project_id":null,"after":null,"limit":"100"}))
                        .unwrap(),
                )
                .await
                .unwrap()
                .instructions
                .iter()
                .find(|template| template.instruction_id.as_str() == "product-manager")
                .cloned()
                .unwrap();
            Box::pin(backend.instruction(session.clone(), InstructionCommand::new(InstructionCommandData {
                command_id:CommandId::new("apply-shared-instruction-alias").unwrap(), project_id:None,
                instruction_id:InstructionId::new("product-manager").unwrap(), expected_revision:template.revision,
                content:expected.clone(), active_update:ironloom_process_graph::factory::ActiveInstructionUpdate::UpdateSelectedCopies,
                assignments:vec![claim.assignment_id.clone()]
            }).unwrap())).await.unwrap();
            let pending = backend
                .instruction_copies(session.clone(), claim.assignment_id.clone())
                .await
                .unwrap();
            assert!(pending[0].acknowledged_revision < pending[0].revision);
        }
        let scope = ironloom_storage::postgres::changes::ChangeScope::Assignment(
            claim.assignment_id.clone(),
        );
        let (_, before) = store
            .get_with_change_cursor(
                "instruction_copy",
                &id(&format!("{}:product-manager", claim.assignment_id.as_str())),
                &scope,
            )
            .await
            .unwrap();
        if index == 1 {
            Box::pin(projection_cases::held_ack_revocation(
                backend, store, &claim, &child, gate, failure,
            ))
            .await;
        }
        Arc::new(backend.clone())
            .start_role_response(
                claim.clone(),
                child.clone(),
                id("instruction-alias"),
                "Inspect using the configured shared template".into(),
                BTreeMap::from([(
                    id("fixture"),
                    Arc::new(InstructionResponse {
                        content: expected.clone(),
                        store: store.clone(),
                        before: before.clone(),
                        expected_ack_changes: usize::from(index == 1),
                    }) as Arc<dyn ironloom_models::providers::Provider>,
                )]),
            )
            .await
            .unwrap()
            .unwrap();
        let applied = backend
            .instruction_copies(session.clone(), claim.assignment_id.clone())
            .await
            .unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].content, expected);
        assert_eq!(applied[0].acknowledged_revision, applied[0].revision);
    }
    let snapshot = backend
        .snapshot(
            session.clone(),
            conversation.session.conversation_id.clone(),
        )
        .await
        .unwrap();
    Box::pin(backend.command(
        session.clone(),
        control(
            "cancel-instruction-alias",
            project,
            &claim.assignment_id,
            snapshot.revision.get(),
            "cancel",
        ),
    ))
    .await
    .unwrap();
    backend
        .reconcile_control_boundary(&claim)
        .await
        .unwrap()
        .unwrap();
}

// Physical command tests require an explicitly delegated, service-owned cgroup subtree.
#[cfg(target_os = "linux")]
fn command_cgroup_root() -> std::path::PathBuf {
    std::env::var_os(ironloom_config::infrastructure::COMMAND_CGROUP_ROOT_ENV)
        .expect("explicit delegated cgroup required for physical command fixtures")
        .into()
}
