//! Required gates on exact frozen source, with durable original process ownership and bounded drains.
use super::*;
use assignments::{AssignmentRun, stored_run};
#[cfg(target_os = "linux")]
use ironloom_core::CommandCleanupReceipt;
use ironloom_gates::{GateResult, GateStatus, factory::GateSpec};
use ironloom_process_graph::factory::{PlanApproval, PlanRevision};
use ironloom_storage::postgres::dispatch::DispatchLease;
#[cfg(target_os = "linux")]
use ironloom_storage::postgres::{
    paths::{PathAccess, PathArea, PathOperation},
    processes::ProcessState,
};
#[cfg(target_os = "linux")]
use ironloom_workers::{output, process, sandbox::Launch};
#[cfg(target_os = "linux")]
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use sha2::{Digest, Sha256};
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use tokio::sync::watch;
use tracing::{Instrument, instrument::WithSubscriber};

const GATE_KIND: &str = "gate_execution";
#[cfg(target_os = "linux")]
const NO_EXIT_CODE: i32 = -1;

/// One exact configured required check and its confirmed, bounded observed result.
/// A result alone grants no review, source write, integration or delivery permission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredGateResult {
    spec: GateSpec,
    result: GateResult,
}
impl RequiredGateResult {
    /// Original owner-configured command, never replaced by a model proposal.
    pub fn spec(&self) -> &GateSpec {
        &self.spec
    }
    /// Confirmed original process result, eligible only while the enclosing binding remains current.
    pub fn result(&self) -> &GateResult {
        &self.result
    }
}
/// Required gate results bound to one original claim, worker, exact plan and frozen content.
/// Consumers must recheck this token at each later validation boundary; it is not a reviewer verdict.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentGateResults {
    binding: GateBinding,
    gates: Vec<RequiredGateResult>,
}
impl AssignmentGateResults {
    /// Compares immutable ownership only; current DB liveness and content checks remain separate.
    pub(super) fn original_claim(&self, claim: &DispatchLease, worker: &WorkerId) -> bool {
        self.binding.assignment == claim.assignment_id
            && self.binding.project == claim.project_id
            && self.binding.node == claim.node_id
            && self.binding.instance == claim.instance
            && self.binding.fence == claim.fence
            && self.binding.worker == *worker
    }
    /// Exact original inspected content and frozen revision.
    pub fn content(&self) -> SourceValidationContent {
        self.binding.content()
    }
    /// Exact approved plan, including its material policy epoch.
    pub fn plan(&self) -> &PlanRevision {
        &self.binding.plan
    }
    /// Confirmed results in the explicit configured required-check order.
    pub fn gates(&self) -> &[RequiredGateResult] {
        &self.gates
    }
    /// Reports only whether all explicitly required gates passed. This never supplies missing policy,
    /// reviewer approval, integration order, publication, merge or delivery permission.
    pub fn passed(&self) -> bool {
        self.gates
            .iter()
            .all(|gate| gate.result.status == GateStatus::Passed)
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateBinding {
    assignment: AssignmentId,
    project: ProjectId,
    node: NodeId,
    instance: ActorId,
    fence: Counter,
    worker: WorkerId,
    content: ironloom_gates::factory::ValidationContent,
    freeze_revision: u64,
    plan: PlanRevision,
    approval: PlanApproval,
}
#[cfg(target_os = "linux")]
struct GateExecution {
    claim: DispatchLease,
    binding: GateBinding,
    run: AssignmentRun,
    key: ActorId,
    owner: owner_lease::LeaseWatch,
}
impl GateBinding {
    fn content(&self) -> SourceValidationContent {
        SourceValidationContent {
            content: self.content.clone(),
            freeze_revision: self.freeze_revision,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateRecord {
    binding: GateBinding,
    spec: GateSpec,
    outcome: Option<GateObservation>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateObservation {
    result: GateResult,
    cancelled: bool,
    timed_out: bool,
    stdout_bytes: Counter,
    stderr_bytes: Counter,
    stdout_truncated: bool,
    stderr_truncated: bool,
}
impl FactoryBackend {
    /// Runs only the current approved plan's exact configured required checks on frozen source.
    /// The owned task continues physical monitoring and observation after caller loss. Repeated starts
    /// for the same binding observe saved completion or conflict with the original; they never relaunch.
    /// Source is read-only and only the explicit managed gate-output area is writable. No uncontained
    /// executor, inferred command, fake tool invocation or review/delivery authority is introduced.
    pub async fn run_assignment_gates(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        content: SourceValidationContent,
    ) -> OwnedTaskResult<AssignmentGateResults> {
        tokio::spawn(
            async move {
                let owner = self.owner_leases.acquire(&self.store, &claim).await?;
                let result = self
                    .run_required_gates(claim, worker, content, owner.watch())
                    .await;
                owner.finish().await;
                result
            }
            .in_current_span()
            .with_current_subscriber(),
        )
        .await
        .map_err(|_| ServiceError::Unavailable)?
    }
    /// Rechecks current original authority, exact plan/policy and content plus every saved confirmed
    /// process result before a later consumer uses this token. Historical results remain observations.
    pub async fn require_assignment_gate_results(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &AssignmentGateResults,
    ) -> Result<(), ServiceError> {
        self.require_gate_binding(claim, worker, &expected.binding)
            .await?;
        self.require_saved_gate_results(expected).await?;
        self.require_gate_binding(claim, worker, &expected.binding)
            .await
    }
    async fn require_saved_gate_results(
        &self,
        expected: &AssignmentGateResults,
    ) -> Result<(), ServiceError> {
        let required = &expected
            .binding
            .plan
            .validation
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?
            .required_gates;
        if expected.gates.len() != required.len() {
            return Err(ServiceError::Conflict);
        }
        for (gate, spec) in expected.gates.iter().zip(required) {
            if &gate.spec != spec {
                return Err(ServiceError::Conflict);
            }
            let key = gate_key(&expected.binding, spec)?;
            let saved = self
                .store
                .get(GATE_KIND, &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            let record = gate_record(saved, &expected.binding, spec)?;
            if record
                .outcome
                .as_ref()
                .is_none_or(|outcome| outcome.result != gate.result)
            {
                return Err(ServiceError::Conflict);
            }
            let process = self
                .store
                .process(&key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            if !process.settled()
                || process.assignment != expected.binding.assignment
                || process.worker != expected.binding.worker
                || process.node != expected.binding.node
                || process.instance != expected.binding.instance
                || process.fence != expected.binding.fence
                || gate.result.status == GateStatus::Passed
                    && !owned_process::command_succeeded(&process.facts, &process.accepted_stops)
            {
                return Err(ServiceError::Conflict);
            }
        }
        Ok(())
    }
    /// Locks the original current gate/content binding for the sibling review stage.
    pub(super) async fn review_gate_batch(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
        expected: &AssignmentGateResults,
    ) -> Result<(Box<Batch>, AssignmentRun), ServiceError> {
        let (batch, _, run) = self
            .gate_batch(claim, root, &expected.content(), Some(&expected.binding))
            .await?;
        Ok((batch, run))
    }
    async fn run_required_gates(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        content: SourceValidationContent,
        owner: owner_lease::LeaseWatch,
    ) -> OwnedTaskResult<AssignmentGateResults> {
        self.require_assignment_validation_content(&claim, &worker, &content)
            .await?;
        let (batch, binding, _) = self.gate_batch(&claim, &worker, &content, None).await?;
        drop(batch);
        let specs = binding
            .plan
            .validation
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?
            .required_gates
            .clone();
        let mut gates = Vec::with_capacity(specs.len());
        for (index, spec) in specs.into_iter().enumerate() {
            if index > 0 {
                // A sequence of checks shorter than the per-process renewal interval still owns
                // one continuous claim. Renew at each boundary only after the current binding check.
                self.require_gate_binding(&claim, &worker, &binding).await?;
                owner.require_active()?;
            }
            let result = self
                .clone()
                .run_required_gate(&claim, &binding, &spec, &owner)
                .await?;
            gates.push(RequiredGateResult { spec, result });
        }
        let results = AssignmentGateResults { binding, gates };
        self.require_assignment_gate_results(&claim, &worker, &results)
            .await?;
        Ok(results)
    }
    async fn require_gate_binding(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        binding: &GateBinding,
    ) -> Result<(), ServiceError> {
        let content = binding.content();
        self.require_assignment_validation_content(claim, worker, &content)
            .await?;
        let (batch, _, _) = self
            .gate_batch(claim, worker, &content, Some(binding))
            .await?;
        drop(batch);
        Ok(())
    }
    async fn gate_batch(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        content: &SourceValidationContent,
        expected: Option<&GateBinding>,
    ) -> Result<(Box<Batch>, GateBinding, AssignmentRun), ServiceError> {
        if content.content.assignment_id != claim.assignment_id
            || content.content.mutation_fence != claim.fence
        {
            return Err(ServiceError::Conflict);
        }
        let id = actor(claim.assignment_id.as_str())?;
        let run = stored_run(
            self.store
                .get("assignment", &id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let mut batch = self.gate_observation_batch(&run).await?;
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        let run = stored_run(
            batch
                .get("assignment", &id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.workspace_authority(claim, worker, &run).await?;
        let binding = self
            .gate_authority_in_batch(&mut batch, claim, worker, content, expected, &run)
            .await?;
        self.require_validation_record(&mut batch, claim, content)
            .await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        Ok((batch, binding, run))
    }
    /// Rechecks gate plan/configuration authority without choosing a source-drain exception.
    async fn gate_authority_in_batch(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        content: &SourceValidationContent,
        expected: Option<&GateBinding>,
        run: &AssignmentRun,
    ) -> Result<GateBinding, ServiceError> {
        if content.content.assignment_id != claim.assignment_id
            || content.content.mutation_fence != claim.fence
        {
            return Err(ServiceError::Conflict);
        }
        self.workspace_authority(claim, worker, run).await?;
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&claim.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || !snapshot.pending_questions.is_empty()
        {
            return Err(ServiceError::Conflict);
        }
        let plan = snapshot
            .plan
            .clone()
            .ok_or(ServiceError::ApprovalRequired)?;
        let approval = snapshot
            .approval
            .clone()
            .ok_or(ServiceError::ApprovalRequired)?;
        self.require_current_plan_validation(batch, &plan).await?;
        ironloom_supervisor::workflow::approve(
            &plan,
            &approval,
            &approval.approved_by,
            &run.project_id,
        )
        .map_err(ServiceError::Validation)?;
        self.require(
            &approval.approved_by,
            Resource::new(ResourceData {
                kind: ResourceKind::Project,
                id: actor(run.project_id.as_str())?,
                project_id: Some(run.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Approve,
        )
        .await?;
        let binding = GateBinding {
            assignment: claim.assignment_id.clone(),
            project: claim.project_id.clone(),
            node: claim.node_id.clone(),
            instance: claim.instance.clone(),
            fence: claim.fence,
            worker: worker.clone(),
            content: content.content.clone(),
            freeze_revision: content.freeze_revision,
            plan,
            approval,
        };
        if expected.is_some_and(|expected| expected != &binding) {
            return Err(ServiceError::Conflict);
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        Ok(binding)
    }

    /// Uses only the fixed original commit journal while preserving the exact gate authority/results.
    pub(super) async fn require_source_commit_gates(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentGateResults,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        self.gate_authority_in_batch(
            batch,
            claim,
            &expected.binding.worker,
            &expected.content(),
            Some(&expected.binding),
            run,
        )
        .await?;
        self.require_source_commit_content(batch, claim, &expected.content(), id, inputs)
            .await?;
        self.require_saved_gate_results(expected).await
    }

    /// Rechecks ordinary drained-source gates before recording a confirmed delivery.
    pub(super) async fn require_settled_publication_gates(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentGateResults,
    ) -> Result<(), ServiceError> {
        self.gate_authority_in_batch(
            batch,
            claim,
            &expected.binding.worker,
            &expected.content(),
            Some(&expected.binding),
            run,
        )
        .await?;
        self.require_validation_record(batch, claim, &expected.content())
            .await?;
        self.require_saved_gate_results(expected).await
    }
    /// Retains current gate authority for only the exact original pending publication.
    pub(super) async fn require_publication_gates(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentGateResults,
        original: (&ActorId, &ActorId, &Value),
    ) -> Result<(), ServiceError> {
        self.gate_authority_in_batch(
            batch,
            claim,
            &expected.binding.worker,
            &expected.content(),
            Some(&expected.binding),
            run,
        )
        .await?;
        self.require_publication_content(
            batch,
            claim,
            &expected.content(),
            original.0,
            original.1,
            original.2,
        )
        .await?;
        self.require_saved_gate_results(expected).await
    }

    /// Rechecks only the exact typed ordered-integration finalization journal; ordinary guards
    /// retain their complete source-drain requirement and accept no caller-selected exclusion.
    pub(super) async fn require_integration_commit_gates(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentGateResults,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        self.gate_authority_in_batch(
            batch,
            claim,
            &expected.binding.worker,
            &expected.content(),
            Some(&expected.binding),
            run,
        )
        .await?;
        self.require_integration_commit_content(batch, claim, &expected.content(), id, inputs)
            .await?;
        self.require_saved_gate_results(expected).await
    }

    async fn gate_observation_batch(
        &self,
        run: &AssignmentRun,
    ) -> Result<Box<Batch>, ServiceError> {
        let command = CommandId::new(format!("gate-observation-{}", uuid::Uuid::new_v4()))
            .map_err(|_| ServiceError::Unavailable)?;
        match self
            .store
            .begin(
                &run.operator_id,
                &command,
                &serde_json::json!({"assignment":run.assignment_id}),
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?
        {
            Operation::Write(batch) => Ok(batch),
            Operation::Replay(_) => Err(ServiceError::Unavailable),
        }
    }
    #[cfg(target_os = "macos")]
    async fn run_required_gate(
        self: Arc<Self>,
        _claim: &DispatchLease,
        _binding: &GateBinding,
        _spec: &GateSpec,
        _owner: &owner_lease::LeaseWatch,
    ) -> OwnedTaskResult<GateResult> {
        Err(ServiceError::Unavailable.into())
    }
    #[cfg(target_os = "linux")]
    async fn run_required_gate(
        self: Arc<Self>,
        claim: &DispatchLease,
        binding: &GateBinding,
        spec: &GateSpec,
        owner: &owner_lease::LeaseWatch,
    ) -> OwnedTaskResult<GateResult> {
        let span = telemetry::assignment(claim);
        async {

            let measurement = ironloom_observability::telemetry::Operation::start(telemetry::GATE);
            let result = async {
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.record_project_name(&run).await;
        self.record_existing_worker(&run, &binding.worker).await;
        let control = owner_control::OwnedControl::register(&self, claim, &run).await?;
        let workspace = self.assignment_workspace(claim, &binding.worker).await?;
        // Register native observation before the initial consuming digest check. Its action
        // deadline is fixed; lease renewals never prolong source-observation capability.
        let deadline = std::time::Instant::now()
            .checked_add(Duration::from_millis(spec.timeout_ms.get()))
            .ok_or(ServiceError::Unavailable)?;
        let source = workspace
            .observe_source(deadline)
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        self.require_gate_binding(claim, &binding.worker, binding)
            .await?;
        let runner = self
            .command_runner
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let key = gate_key(binding, spec)?;
        let paths = WorkerPaths::new(WorkerPathsData {
            assignment_id: claim.assignment_id.clone(),
            worker_id: binding.worker.clone(),
            write_files: vec![],
            write_directories: vec![],
            artifact_area: format!("validation/{}", key.as_str()),
        })
        .map_err(ServiceError::Validation)?;
        let artifacts = ironloom_storage::command_artifacts::CommandArtifacts::open(
            &self.infrastructure.projects_root,
            &claim.project_id,
            &claim.assignment_id,
            &paths,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let launch = Launch::new(
            workspace.root().into(),
            artifacts.root().into(),
            paths.clone(),
            spec.argv.clone(),
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let body = value(&launch)?;
        let boot = process::boot_identity().map_err(|_| ServiceError::Unavailable)?;
        let (mut batch, _, run) = self
            .gate_batch(claim, &binding.worker, &binding.content(), Some(binding))
            .await?;
        if let Some(saved) = batch.get(GATE_KIND, &key).await.map_err(database)? {
            let record = gate_record(saved, binding, spec)?;
            return record
                .outcome
                .map(|outcome| outcome.result)
                .ok_or(ServiceError::Conflict);
        }
        if !batch
            .prepare_process(claim, &key, &binding.worker, &boot, &body)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Conflict);
        }
        batch
            .acquire_paths(
                claim,
                &binding.worker,
                &PathOperation::Process(key.clone()),
                &[
                    PathAccess::new(PathArea::Artifacts, paths.artifact_area.clone(), true)
                        .map_err(database)?,
                ],
            )
            .await
            .map_err(database)?;
        let record = GateRecord {
            binding: binding.clone(),
            spec: spec.clone(),
            outcome: None,
        };
        batch
            .put(
                GATE_KIND,
                &key,
                Some(&claim.project_id),
                Some(&actor(claim.assignment_id.as_str())?),
                None,
                &value(&record)?,
            )
            .await
            .map_err(database)?;
        (*batch).commit(&body).await.map_err(database)?;
        if let Err(error) = owner.require_active() {
            self.observe_gate(
                claim,
                &run,
                &key,
                ProcessState::NotStarted,
                Some(unavailable_gate()),
             None)
            .await?;
            return Err(error);
        }
        let mut pending = match runner.prepare(launch).await {
            Ok(pending) => pending,
            Err(_) => {
                self.observe_gate(
                    claim,
                    &run,
                    &key,
                    ProcessState::NotStarted,
                    Some(unavailable_gate()),
                 None)
                .await?;
                return Err(ServiceError::Unavailable);
            }
        };
        let identity = match owned_process::original_identity(&mut pending, &boot) {
            Ok(identity) => identity,
            Err(error) => {
                self.observe_gate(claim, &run, &key, ProcessState::Uncertain, None, None)
                    .await?;
                return Err(error);
            }
        };
        let mut batch = self.gate_observation_batch(&run).await?;
        batch
            .process_started(claim, &key, &owned_process::durable_identity(&identity))
            .await
            .map_err(database)?;
        (*batch).commit(&body).await.map_err(database)?;
        let stage = match owned_process::stage_command(&mut pending, &identity).await {
            Ok(stage) => stage,
            Err(error) => {
                let _ = process::stop(pending.child(), &identity).await;
                self.observe_gate(claim, &run, &key, ProcessState::Uncertain, None, None)
                    .await?;
                let _ = self.store.uncertain_claim(claim).await;
                return Err(error);
            }
        };
        let mut batch = self.gate_observation_batch(&run).await?;
        batch
            .process_stage(claim, &key, &owned_process::durable_identity(&stage))
            .await
            .map_err(database)?;
        (*batch).commit(&body).await.map_err(database)?;
        let release = async {
            self.require_gate_binding(claim, &binding.worker, binding)
                .await?;
            let (batch, _, _) = self
                .gate_batch(claim, &binding.worker, &binding.content(), Some(binding))
                .await?;
            owner.require_active()?;
            let result = owned_process::release_payload(&mut pending).await;
            drop(batch);
            result
        };
        let release = tokio::select! { biased; _=owner.lost()=>Err(ServiceError::Conflict),result=release=>result };
        if let Err(error) = release {
            let stopped = owned_process::stop_staged(pending, &identity, &stage).await;
            let recorded = self.observe_gate(
                claim,
                &run,
                &key,
                if stopped.is_some() {
                    ProcessState::Stopped
                } else {
                    ProcessState::Uncertain
                },
                stopped.map(|_| unavailable_gate()),
                stopped.map(|receipt| (receipt, owner)),
            )
            .await;
            if recorded.is_err() && stopped == Some(CommandCleanupReceipt::MacBestEffortObserved) {
                let _ = self.observe_gate(claim, &run, &key, ProcessState::Uncertain, None, None).await;
                let _ = self.store.uncertain_claim(claim).await;
            }
            recorded?;
            if stopped.is_none() {
                let _ = self.store.uncertain_claim(claim).await;
            }
            return Err(error);
        }
        let (sink, chunks) = output::channel();
        drop(chunks);
        let (cancel, cancelled) = watch::channel(false);
        let (done, completed) = watch::channel(false);
        let process_observation = owned_process::take_observation(&mut pending, &stage)?;
        let monitor = tokio::spawn(output::monitor(
            pending.into_child(),
            identity,
            process_observation,
            Duration::from_millis(spec.timeout_ms.get()),
            cancelled,
            sink,
        ));
        let maintain = tokio::spawn(self.clone().maintain_gate(
            GateExecution {
                claim: claim.clone(),
                binding: binding.clone(),
                run: run.clone(),
                key: key.clone(),
                owner: owner.clone(),
            },
            control,
            source,
            cancel,
            completed,
        ));
        let observed = monitor.await;
        done.send_replace(true);
        let source_changed = maintain.await.unwrap_or(true);
        let outcome = match observed {
            Ok(Ok(outcome)) => outcome,
            _ => {
                self.observe_gate(claim, &run, &key, ProcessState::Uncertain, None, None)
                    .await?;
                let _ = self.store.uncertain_claim(claim).await;
                return Err(ServiceError::Unavailable);
            }
        };
        let cleanup = outcome.cleanup;
        let observation = GateObservation {
            result: GateResult {
                status: if outcome.status.success() && !outcome.cancelled && !outcome.timed_out {
                    GateStatus::Passed
                } else {
                    GateStatus::Failed
                },
                exit_code: outcome.status.code().unwrap_or(NO_EXIT_CODE),
                stdout: outcome.stdout.text,
                stderr: outcome.stderr.text,
            },
            cancelled: outcome.cancelled,
            timed_out: outcome.timed_out,
            stdout_bytes: Counter::new(outcome.stdout.bytes),
            stderr_bytes: Counter::new(outcome.stderr.bytes),
            stdout_truncated: outcome.stdout.truncated,
            stderr_truncated: outcome.stderr.truncated,
        };
        let result = observation.result.clone();
        let recorded = self.observe_gate(claim, &run, &key, ProcessState::Stopped, Some(observation), Some((cleanup, owner))).await;
        if recorded.is_err() && cleanup == CommandCleanupReceipt::MacBestEffortObserved {
            let _ = self.observe_gate(claim, &run, &key, ProcessState::Uncertain, None, None).await;
            let _ = self.store.uncertain_claim(claim).await;
        }
        recorded?;
        if source_changed {
            self.invalidate_observed_source(claim, &binding.worker, &binding.content())
                .await?;
            return Err(ServiceError::Conflict);
        }
        self.require_gate_binding(claim, &binding.worker, binding)
            .await?;
        Ok(result)
            }.await;
            match &result { Ok(gate) if gate.status != GateStatus::Passed => measurement.failed("gate_failed"), _ => telemetry::finish_owned(measurement, &result) }
            result
        }.instrument(span).await
    }
    #[cfg(target_os = "linux")]
    async fn observe_gate(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        key: &ActorId,
        state: ProcessState,
        outcome: Option<GateObservation>,
        cleanup: Option<(CommandCleanupReceipt, &owner_lease::LeaseWatch)>,
    ) -> Result<(), ServiceError> {
        let mut batch = self.gate_observation_batch(run).await?;
        let mut changed = match (state, cleanup) {
            (ProcessState::Stopped, Some((receipt, _))) => {
                batch.process_cleanup(claim, key, receipt).await
            }
            (ProcessState::Stopped, None) | (_, Some(_)) => return Err(ServiceError::Conflict),
            (_, None) => batch.observe_process(claim, key, state).await,
        }
        .map_err(database)?;
        if state.terminal() {
            let saved = batch
                .get(GATE_KIND, key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            let mut record: GateRecord =
                serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
            if record.binding.assignment != claim.assignment_id
                || record.binding.fence != claim.fence
                || record.binding.instance != claim.instance
                || record.outcome.is_some()
            {
                return Err(ServiceError::Conflict);
            }
            if outcome.is_some() {
                record.outcome = outcome;
                batch
                    .put(
                        GATE_KIND,
                        key,
                        Some(&claim.project_id),
                        Some(&actor(claim.assignment_id.as_str())?),
                        Some(saved.revision),
                        &value(&record)?,
                    )
                    .await
                    .map_err(database)?;
                changed = true;
            }
            changed |= batch
                .release_paths(claim, &PathOperation::Process(key.clone()))
                .await
                .map_err(database)?;
        }
        if changed {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        // Mac settlement is an uninterrupted original-owner observation, not a historical
        // namespace fact. Recheck after every awaited write/head lock before committing it.
        if let Some((CommandCleanupReceipt::MacBestEffortObserved, owner)) = cleanup {
            batch.require_claim(claim).await.map_err(database)?;
            owner.require_active()?;
        }
        (*batch)
            .commit(&serde_json::json!({"process":key,"state":state.name()}))
            .await
            .map_err(database)?;
        Ok(())
    }
    // Control observations admit no effect. Capture exact metadata under the existing locks, then
    // release them before external permission I/O so the original owner's renewal can progress.
    #[cfg(target_os = "linux")]
    async fn observe_gate_control(
        &self,
        claim: &DispatchLease,
        binding: &GateBinding,
    ) -> Result<(), ServiceError> {
        let id = actor(claim.assignment_id.as_str())?;
        let run = stored_run(
            self.store
                .get("assignment", &id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let mut batch = self.gate_observation_batch(&run).await?;
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        let run = stored_run(
            batch
                .get("assignment", &id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&claim.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || !snapshot.pending_questions.is_empty()
            || snapshot.plan.as_ref() != Some(&binding.plan)
            || snapshot.approval.as_ref() != Some(&binding.approval)
        {
            return Err(ServiceError::Conflict);
        }
        self.require_current_plan_validation(&mut batch, &binding.plan)
            .await?;
        self.require_validation_record(&mut batch, claim, &binding.content())
            .await?;
        batch
            .require_source_frozen(claim, binding.freeze_revision)
            .await
            .map_err(database)?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        drop(batch);
        self.workspace_authority(claim, &binding.worker, &run)
            .await?;
        self.require(
            &binding.approval.approved_by,
            Resource::new(ResourceData {
                kind: ResourceKind::Project,
                id: actor(run.project_id.as_str())?,
                project_id: Some(run.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Approve,
        )
        .await?;
        self.store.observe_claim(claim).await.map_err(database)?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    async fn maintain_gate(
        self: Arc<Self>,
        execution: GateExecution,
        mut control: owner_control::OwnedControl,
        mut source: ironloom_worktrees::observation::SourceObservation,
        cancel: watch::Sender<bool>,
        mut done: watch::Receiver<bool>,
    ) -> bool {
        use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
        use owner_control::OwnerWake;
        let GateExecution {
            claim,
            binding,
            run,
            key,
            owner,
        } = execution;
        enum Work {
            Recorded,
            Expired,
            Invalidated,
        }
        let mut work = FuturesUnordered::new();
        let mut guard: Option<BoxFuture<'static, Result<(), ServiceError>>> = None;
        let mut dirty = true;
        let mut stopping = false;
        let mut source_changed = false;
        loop {
            if dirty && !stopping {
                dirty = false;
                // Only a superseded read-only observation is cancelled. Admitted cancellation,
                // content invalidation and other durable effects remain in their owned work set.
                drop(guard.take());
                let service = self.clone();
                let original = claim.clone();
                let binding = binding.clone();
                guard = Some(
                    async move { service.observe_gate_control(&original, &binding).await }.boxed(),
                );
            }
            let stop = tokio::select! {
                changed=done.changed()=>{if changed.is_err(){cancel.send_replace(true);}break;},
                _=owner.lost(), if !stopping=>true,
                _=source.changed(), if !source_changed => {
                    source_changed=true;
                    let service=self.clone(); let original=claim.clone(); let binding=binding.clone();
                    work.push(async move { let _=service.invalidate_observed_source(&original,&binding.worker,&binding.content()).await; Work::Invalidated }.boxed());
                    true
                },
                wake=control.next()=>match wake {
                    OwnerWake::Recheck=>{dirty=true;false},
                    OwnerWake::Stop=>true,
                    OwnerWake::Expired(original)=>{ let store=self.store.clone(); work.push(async move {let _=store.expire_claim(&original).await;Work::Expired}.boxed());true },
                },
                result=async {match &mut guard {Some(guard)=>guard.await,None=>std::future::pending().await}}=>{guard=None;result.is_err()},
                result=work.next(), if !work.is_empty()=>match result {
                    Some(Work::Recorded|Work::Expired|Work::Invalidated)|None=>false,
                },
            };
            if stop && !stopping {
                stopping = true;
                drop(guard.take());
                cancel.send_replace(true);
                let service = self.clone();
                let original = claim.clone();
                let run = run.clone();
                let key = key.clone();
                work.push(
                    async move {
                        let _ = service
                            .observe_gate(
                                &original,
                                &run,
                                &key,
                                ProcessState::CancellationRequested,
                                None,
                                None,
                            )
                            .await;
                        Work::Recorded
                    }
                    .boxed(),
                );
            }
        }
        // Discard only a pure authority read; join every already admitted stop, expiry and
        // source-invalidation write before settling the same original process rows.
        drop(guard);
        while work.next().await.is_some() {}
        let close_failed = source.close().await.is_err();
        source_changed || close_failed
    }
}
fn gate_key(binding: &GateBinding, spec: &GateSpec) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "gate-{}",
        hex::encode(Sha256::digest(
            value(&(binding, spec))?.to_string().as_bytes()
        ))
    ))
}
fn gate_record(
    saved: ironloom_storage::postgres::Record,
    binding: &GateBinding,
    spec: &GateSpec,
) -> Result<GateRecord, ServiceError> {
    if saved.project.as_ref() != Some(&binding.project)
        || saved.assignment.as_ref().map(AssignmentId::as_str) != Some(binding.assignment.as_str())
    {
        return Err(ServiceError::Unavailable);
    }
    let record: GateRecord =
        serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
    if &record.binding != binding || &record.spec != spec {
        return Err(ServiceError::Conflict);
    }
    Ok(record)
}
#[cfg(target_os = "linux")]
fn unavailable_gate() -> GateObservation {
    GateObservation {
        result: GateResult::failed(NO_EXIT_CODE, "gate launch unavailable"),
        cancelled: false,
        timed_out: false,
        stdout_bytes: Counter::new(0),
        stderr_bytes: Counter::new(0),
        stdout_truncated: false,
        stderr_truncated: false,
    }
}
