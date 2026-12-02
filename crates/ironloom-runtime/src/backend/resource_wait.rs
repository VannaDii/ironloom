//! Durable resource waiting for exact unadmitted role work; no inference or queue is fabricated.
use super::*;
use crate::local_engines::ResourceWaitReason;
use assignments::{AssignmentRun, stored_run};
use ironloom_policy::resources::AdmissionFailure;
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::dispatch::DispatchLease;
use ironloom_workers::factory::{StreamKind, WorkerEvent, WorkerEventData};
use sha2::{Digest, Sha256};
use tracing::Instrument;

const RESOURCE_WAIT: &str = "assignment_resource_wait";
const WAKE_PAGE_SIZE: i64 = 100;

/// Exact already-checked refusal context; wake checks never use it as allocation authority.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResourceWaitCapacity {
    load: ironloom_models::factory::EngineLoadRequest,
    requirements: ironloom_models::factory::EngineRequirements,
    configuration_binding: ActorId,
    refused_revision: Counter,
}
impl ResourceWaitCapacity {
    /// Captures only the original service-bound request and typed central refusal revision.
    pub(crate) fn new(
        binding: &EngineRequestBinding,
        requirements: ironloom_models::factory::EngineRequirements,
        revision: Counter,
    ) -> Self {
        Self {
            load: binding.load.clone(),
            requirements,
            configuration_binding: binding.configuration_binding.clone(),
            refused_revision: revision,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceWait {
    assignment: AssignmentId,
    worker: WorkerId,
    role: ActorId,
    fence: Counter,
    reason: ResourceWaitReason,
    released: bool,
    capacity: ResourceWaitCapacity,
    checked_revision: Option<Counter>,
}
impl validation::Validate for ResourceWait {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        validation::positive("fence", self.fence)?;
        validation::positive("refused_revision", self.capacity.refused_revision)?;
        if let Some(revision) = self.checked_revision {
            validation::positive("checked_revision", revision)?;
        }
        Ok(())
    }
}
impl Wire for ResourceWait {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
/// One bounded event-triggered service page; blocked waits retain their original ownership and explanation.
#[derive(Debug)]
pub struct ResourceWakeProgress {
    /// Continue after this assignment when another bounded page may remain.
    pub next: Option<AssignmentId>,
    /// Same assignments requeued without creating a request or reservation.
    pub requeued: Vec<AssignmentId>,
    /// Current authority, configuration or observation could not establish safe wake eligibility.
    pub blocked: Vec<AssignmentId>,
}

impl FactoryBackend {
    /// Publishes only an actual typed capacity refusal, then waits for original ledgers to drain.
    /// Registers durable completion/control notifications before the first snapshot. The actual
    /// owned task retains shared renewal until proven drain and its durable result; caller loss
    /// or a deadline never supplies quiescence or releases uncertain ownership.
    pub(super) async fn wait_for_role_resources(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        role: &ActorId,
        reason: ResourceWaitReason,
        capacity: &ResourceWaitCapacity,
    ) -> Result<(), ServiceError> {
        let original = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let owner = self.owner_leases.acquire(&self.store, claim).await?;
        let result = self
            .wait_for_role_resources_owned(
                claim,
                (worker, role, reason, capacity),
                original,
                &owner,
            )
            .await;
        owner.finish().await;
        result
    }
    async fn wait_for_role_resources_owned(
        &self,
        claim: &DispatchLease,
        context: (
            &WorkerId,
            &ActorId,
            ResourceWaitReason,
            &ResourceWaitCapacity,
        ),
        original: AssignmentRun,
        owner: &owner_lease::OwnerLease,
    ) -> Result<(), ServiceError> {
        let span = telemetry::worker_span(telemetry::RESOURCE_WAIT, claim, context.0, context.1);
        async {
            self.record_project_name(&original).await;
            telemetry::record_worker(&original, context.1, context.0);
            self.record_worker_task(&original, context.0).await;
            telemetry::record_selection(&context.3.load.selection);
            let measurement = ironloom_observability::telemetry::Operation::start(telemetry::RESOURCE_WAIT);
            let result = async {
        let (worker, role, reason, capacity) = context;
        let mut control = owner_control::OwnedControl::register(self, claim, &original).await?;
        let mut completions = self
            .store
            .subscribe_current_changes(ironloom_storage::postgres::changes::ChangeScope::Node(
                claim.node_id.clone(),
            ))
            .await
            .map_err(database)?;
        owner.require_active()?;
        self.authenticated(&original.origin_session).await?;
        self.role_authority(claim, &original).await?;
        let key = actor(claim.assignment_id.as_str())?;
        let command = CommandId::new(format!(
            "resource-wait-{}-{}-{}",
            claim.assignment_id.as_str(),
            claim.fence.get(),
            original.revision.get()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let wait = ResourceWait {
            assignment: claim.assignment_id.clone(),
            worker: worker.clone(),
            role: role.clone(),
            fence: claim.fence,
            reason,
            released: false,
            capacity: capacity.clone(),
            checked_revision: None,
        };
        let operation = self
            .store
            .begin(
                &original.operator_id,
                &command,
                &value(&wait)?,
                &actor(&format!(
                    "conversation:{}",
                    original.conversation_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?;
        if let Operation::Write(mut batch) = operation {
            batch.lock_configuration().await.map_err(database)?;
            batch.require_dispatch(claim).await.map_err(database)?;
            let mut run = stored_run(
                batch
                    .get("assignment", &key)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &claim.assignment_id,
            )?;
            if run.revision != original.revision
                || !matches!(run.state, ExecutionState::Running | ExecutionState::Queued)
                || run.pause_requested
            {
                return Err(ServiceError::Conflict);
            }
            if !batch
                .session_active(&run.origin_session.session_id)
                .await
                .map_err(database)?
            {
                return Err(forbidden());
            }
            self.role_authority(claim, &run).await?;
            self.require_worker(
                &run.operator_id,
                worker,
                &run.assignment_id,
                &run.project_id,
            )
            .await?;
            self.require_wait_configuration(&run, role).await?;
            let dialog = batch
                .get("role_dialog", &actor(worker.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            let dialog: roles::RoleDialog = read(dialog.body)?;
            if dialog.worker_id != *worker
                || dialog.assignment_id != run.assignment_id
                || dialog.role_id != *role
            {
                return Err(ServiceError::Conflict);
            }
            let snapshot = conversations::stored_snapshot(
                batch
                    .get("conversation", &actor(run.conversation_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &run.conversation_id,
            )?;
            if snapshot.active_assignment_id.as_ref() != Some(&run.assignment_id)
                || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
                || !snapshot.pending_questions.is_empty()
            {
                return Err(ServiceError::Conflict);
            }
            let previous_wait = batch
                .get(RESOURCE_WAIT, &key)
                .await
                .map_err(database)?
                .map(|row| row.revision);
            batch
                .put(
                    RESOURCE_WAIT,
                    &key,
                    Some(&run.project_id),
                    Some(&key),
                    previous_wait,
                    &value(&wait)?,
                )
                .await
                .map_err(database)?;
            batch
                .set_dispatch_control(&run.assignment_id, &run.project_id, true, false)
                .await
                .map_err(database)?;
            let previous = run.revision;
            run.revision = Counter::new(
                previous
                    .get()
                    .checked_add(1)
                    .ok_or(ServiceError::Conflict)?,
            );
            run.state = ExecutionState::WaitingForResources;
            batch
                .put(
                    "assignment",
                    &key,
                    Some(&run.project_id),
                    Some(&key),
                    Some(previous.get()),
                    &value(&run)?,
                )
                .await
                .map_err(database)?;
            self.persist_turn_state(&mut batch, &run).await?;
            let mut next = (*snapshot).clone();
            next.execution_state = Some(run.state.clone());
            let event = WorkerEvent::new(WorkerEventData {
                worker_id: worker.clone(),
                turn_id: run.turn_id.clone(),
                item_id: ItemId::new(uuid::Uuid::new_v4().to_string())
                    .map_err(|_| ServiceError::Unavailable)?,
                usage: None,
                assignment_id: run.assignment_id.clone(),
                inference_id: None,
                tool_call_id: None,
                kind: StreamKind::StateChanged,
                text: reason.explanation().into(),
                state: Some(run.state),
            })
            .map_err(ServiceError::Validation)?;
            let changes = batch
                .dispatch_changes(&run.assignment_id)
                .await
                .map_err(database)?;
            self.commit_conversation_change(
                batch,
                commands::ConversationChange {
                    dispatch: Some(commands::DispatchCommit {
                        changes,
                        session: Some(run.origin_session.clone()),
                        released: None,
                        claim: Some(claim.clone()),
                    }),
                    command_id: command,
                    project_id: run.project_id,
                    human_interaction: false,
                    worker_event: Some(event),
                },
                &snapshot,
                next,
                None,
            )
            .await?;
        }
        // A database observation/release remains owned once started. Strong controls and owner
        // loss are still consumed while it waits; they never cancel a possible committed write.
        loop {
            let drain = self.resource_drain_once(claim, &original, &wait, owner);
            tokio::pin!(drain);
            let mut stopped = false;
            let mut dirty = false;
            let mut failure = None;
            let drained = loop {
                tokio::select! {
                    result = &mut drain => break result?,
                    _ = owner.lost(), if !stopped => stopped = true,
                    wake = control.next(), if !stopped => {
                        if matches!(wake, owner_control::OwnerWake::Stop | owner_control::OwnerWake::Expired(_)) {
                            stopped = true;
                        } else {
                            dirty = true;
                        }
                    },
                    event = completions.next(), if !stopped => {
                        match event {
                            Ok(_) => dirty = true,
                            Err(error) => {
                                failure = Some(database(error));
                                stopped = true;
                            }
                        }
                    },
                }
            };
            if drained {
                return Ok(());
            }
            if stopped {
                return Err(failure.unwrap_or(ServiceError::Conflict));
            }
            if dirty {
                continue;
            }
            // Initial observation is unconditional. Every subsequent one requires an actual
            // committed completion/control event or explicit durable-feed resynchronization.
            tokio::select! {
                _ = owner.lost() => return Err(ServiceError::Conflict),
                wake = control.next() => match wake {
                    owner_control::OwnerWake::Recheck => {},
                    owner_control::OwnerWake::Stop | owner_control::OwnerWake::Expired(_) => return Err(ServiceError::Conflict),
                },
                event = completions.next() => { event.map_err(database)?; }
            }
        }
            }.await;
            telemetry::finish(measurement, &result);
            result
        }.instrument(span).await
    }
    async fn resource_drain_once(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
        wait: &ResourceWait,
        owner: &owner_lease::OwnerLease,
    ) -> Result<bool, ServiceError> {
        let key = actor(claim.assignment_id.as_str())?;
        let drain_command = CommandId::new(format!(
            "resource-drain-{}-{}",
            claim.assignment_id.as_str(),
            claim.fence.get()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let operation = self
            .store
            .begin(
                &original.operator_id,
                &drain_command,
                &value(wait)?,
                &actor(&format!(
                    "conversation:{}",
                    original.conversation_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Write(batch) => batch,
            Operation::Replay(outcome) if outcome == serde_json::json!({"released":true}) => {
                return Ok(true);
            }
            Operation::Replay(_) => return Err(ServiceError::Unavailable),
        };
        batch.require_claim(claim).await.map_err(database)?;
        let run = stored_run(
            batch
                .get("assignment", &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if run.state != ExecutionState::WaitingForResources || run.pause_requested {
            return Err(ServiceError::Conflict);
        }
        if batch.claim_quiescent(claim).await.map_err(database)? {
            let released_lease = batch.yield_suspended_claim(claim).await.map_err(database)?;
            let row = batch
                .get(RESOURCE_WAIT, &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            let mut released: ResourceWait = read(row.body)?;
            if released.fence != claim.fence || released.assignment != claim.assignment_id {
                return Err(ServiceError::Conflict);
            }
            released.released = true;
            batch
                .put(
                    RESOURCE_WAIT,
                    &key,
                    Some(&run.project_id),
                    Some(&key),
                    Some(row.revision),
                    &value(&released)?,
                )
                .await
                .map_err(database)?;
            let mut changes = batch
                .dispatch_changes(&run.assignment_id)
                .await
                .map_err(database)?;
            changes.push(
                released_lease
                    .change(ironloom_storage::postgres::changes::LeaseTransition::Released),
            );
            batch.append_changes(&changes).await.map_err(database)?;
            owner.require_active()?;
            if !batch
                .session_active_for(
                    &run.origin_session.session_id,
                    &run.origin_session.operator_id,
                )
                .await
                .map_err(database)?
            {
                return Err(ServiceError::Authentication(
                    AuthenticationError::Unauthenticated,
                ));
            }
            batch
                .require_released_claim(&released_lease)
                .await
                .map_err(database)?;
            batch
                .commit(&serde_json::json!({"released":true}))
                .await
                .map_err(database)?;
            return Ok(true);
        }
        // No command receipt or state change exists for an incomplete observation.
        drop(batch);
        Ok(false)
    }

    async fn require_wait_configuration(
        &self,
        run: &AssignmentRun,
        role: &ActorId,
    ) -> Result<(), ServiceError> {
        let (global, project) = self.configuration_records(Some(&run.project_id)).await?;
        let current = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                project.as_ref(),
                None,
            )
            .await?;
        let selected =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        let actual =
            ironloom_supervisor::workflow::configured_role(&current.roles, &current.models, role)
                .map_err(ServiceError::Validation)?;
        if selected != actual {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    /// Reopens only the same actual unadmitted role under current original session/configuration.
    /// No plan is invented or required for read-only pre-plan preparation; later source actions
    /// retain their independent exact approval checks.
    pub(super) async fn require_resource_resume(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
    ) -> Result<(), ServiceError> {
        let row = batch
            .get(RESOURCE_WAIT, &actor(run.assignment_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let wait: ResourceWait = read(row.body)?;
        if row.project.as_ref() != Some(&run.project_id)
            || row.assignment.as_ref() != Some(&run.assignment_id)
            || wait.assignment != run.assignment_id
            || !wait.released
        {
            return Err(ServiceError::Conflict);
        }
        if !batch
            .session_active_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        self.require_worker(
            &run.operator_id,
            &wait.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_wait_configuration(run, &wait.role).await?;
        let dialog = batch
            .get("role_dialog", &actor(wait.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let dialog: roles::RoleDialog = read(dialog.body)?;
        if dialog.assignment_id != run.assignment_id
            || dialog.worker_id != wait.worker
            || dialog.role_id != wait.role
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    /// Recognizes only this exact original executor's published resource boundary.
    pub(super) async fn assignment_waited_for_resources(
        &self,
        claim: &DispatchLease,
    ) -> Result<bool, ServiceError> {
        let key = actor(claim.assignment_id.as_str())?;
        let run = stored_run(
            self.store
                .get("assignment", &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if run.state != ExecutionState::WaitingForResources {
            return Ok(false);
        }
        let row = self
            .store
            .get(RESOURCE_WAIT, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let wait: ResourceWait = read(row.body)?;
        Ok(row.project.as_ref() == Some(&run.project_id)
            && row.assignment.as_ref() == Some(&run.assignment_id)
            && wait.assignment == claim.assignment_id
            && wait.fence == claim.fence
            && wait.released)
    }
}

impl FactoryBackend {
    /// Checks one bounded page of original resource waits for this enrolled workspace node.
    /// This performs no probe, allocation or inference. Only the existing Resume transaction
    /// requeues an eligible assignment; ordinary claim and reservation decide actual admission.
    /// The background coordinator remains disabled until its finalization continuation is wired.
    pub async fn wake_resource_waits(
        &self,
        after: Option<&AssignmentId>,
    ) -> Result<ResourceWakeProgress, ServiceError> {
        let cursor = after.map(|id| actor(id.as_str())).transpose()?;
        let rows = self
            .store
            .list(RESOURCE_WAIT, None, cursor.as_ref(), WAKE_PAGE_SIZE)
            .await
            .map_err(database)?;
        let next = if rows.len() == WAKE_PAGE_SIZE as usize {
            rows.last()
                .map(|(id, _)| {
                    AssignmentId::new(id.as_str()).map_err(|_| ServiceError::Unavailable)
                })
                .transpose()?
        } else {
            None
        };
        let mut progress = ResourceWakeProgress {
            next,
            requeued: Vec::new(),
            blocked: Vec::new(),
        };
        for (key, record) in rows {
            let assignment =
                AssignmentId::new(key.as_str()).map_err(|_| ServiceError::Unavailable)?;
            match self.wake_resource_wait(&assignment, record).await {
                Ok(true) => progress.requeued.push(assignment),
                Ok(false) => {}
                Err(_) => progress.blocked.push(assignment),
            }
        }
        Ok(progress)
    }

    async fn wake_resource_wait(
        &self,
        assignment: &AssignmentId,
        captured: Record,
    ) -> Result<bool, ServiceError> {
        let key = actor(assignment.as_str())?;
        let wait: ResourceWait = read(captured.body.clone())?;
        if !wait.released {
            return Ok(false);
        }
        let original = stored_run(
            self.store
                .get("assignment", &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            assignment,
        )?;
        if original.owner_node != self.infrastructure.node_id
            || original.state != ExecutionState::WaitingForResources
            || original.pause_requested
        {
            return Ok(false);
        }
        if captured.project.as_ref() != Some(&original.project_id)
            || captured.assignment.as_ref() != Some(assignment)
            || wait.assignment != *assignment
        {
            return Err(ServiceError::Unavailable);
        }
        let registered = wait.reason == ResourceWaitReason::Observation
            || self
                .local_engines
                .upgrade()
                .is_some_and(|owners| owners.uses_registered_observer());
        let (mut revision, mut capacity, expired) = self
            .resource_wait_capacity(&wait.capacity.load, &wait.capacity.requirements, registered)
            .await?;
        if wait.checked_revision == Some(revision) && !expired {
            return Ok(false);
        }
        let ready = if revision != wait.capacity.refused_revision {
            let (_, profile) = ironloom_supervisor::workflow::configured_role(
                &original.roles,
                &original.models,
                &wait.role,
            )
            .map_err(ServiceError::Validation)?;
            match (self.local_engines.upgrade(), profile.local_binding.as_ref()) {
                (Some(owners), Some(binding)) => {
                    owners
                        .has_ready_owner(self, &wait.capacity.load, binding)
                        .await?
                }
                _ => false,
            }
        } else {
            false
        };
        if !ready
            && (expired
                || (capacity == Err(AdmissionFailure::Unknown)
                    && revision != wait.capacity.refused_revision))
        {
            let owners = self
                .local_engines
                .upgrade()
                .ok_or(ServiceError::Unavailable)?;
            owners.refresh_wait_pressure(self).await?;
            (revision, capacity, _) = self
                .resource_wait_capacity(
                    &wait.capacity.load,
                    &wait.capacity.requirements,
                    registered,
                )
                .await?;
        }
        let reclaimable = if wait.reason == ResourceWaitReason::Memory
            && capacity == Err(AdmissionFailure::Memory)
            && revision != wait.capacity.refused_revision
        {
            let pools: Vec<_> = wait
                .capacity
                .load
                .selection
                .devices
                .iter()
                .map(|device| {
                    device
                        .parent_id
                        .as_ref()
                        .unwrap_or(&device.device_id)
                        .clone()
                })
                .collect();
            match self.local_engines.upgrade() {
                Some(owners) => owners.has_idle_owner(self, &pools).await?,
                None => false,
            }
        } else {
            false
        };
        let can_wake = capacity.is_ok() || reclaimable || ready;
        let check = CommandId::new(format!(
            "resource-check-{}-{}-{}",
            assignment.as_str(),
            captured.revision,
            revision.get()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let operation = self
            .store
            .begin(
                &original.operator_id,
                &check,
                &serde_json::json!({"wait":wait,"revision":revision}),
                &actor(&format!(
                    "conversation:{}",
                    original.conversation_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Write(batch) => batch,
            Operation::Replay(_) => return Ok(false),
        };
        batch.lock_configuration().await.map_err(database)?;
        let current = batch
            .get(RESOURCE_WAIT, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let run = stored_run(
            batch
                .get("assignment", &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            assignment,
        )?;
        if current.revision != captured.revision
            || run.revision != original.revision
            || run.state != ExecutionState::WaitingForResources
            || run.pause_requested
        {
            return Ok(false);
        }
        self.authenticated(&run.origin_session).await?;
        for (kind, id, permission) in [
            (
                ResourceKind::Assignment,
                actor(run.assignment_id.as_str())?,
                Permission::Operate,
            ),
            (
                ResourceKind::Conversation,
                actor(run.conversation_id.as_str())?,
                Permission::View,
            ),
        ] {
            self.require(
                &run.operator_id,
                Resource::new(ResourceData {
                    kind,
                    id,
                    project_id: Some(run.project_id.clone()),
                })
                .map_err(ServiceError::Validation)?,
                permission,
            )
            .await?;
        }
        self.require_resource_resume(&mut batch, &run).await?;
        self.require_wait_capacity_configuration(&mut batch, &run, &wait)
            .await?;
        if !can_wake {
            let mut checked = wait;
            checked.checked_revision = Some(revision);
            batch
                .put(
                    RESOURCE_WAIT,
                    &key,
                    Some(&run.project_id),
                    Some(&key),
                    Some(current.revision),
                    &value(&checked)?,
                )
                .await
                .map_err(database)?;
            batch
                .commit(&serde_json::json!({"checked":true}))
                .await
                .map_err(database)?;
            return Ok(false);
        }
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        drop(batch);
        let control = ControlCommand::new(ControlCommandData {
            assignment_id: assignment.clone(),
            action: ControlAction::Resume,
        })
        .map_err(ServiceError::Validation)?;
        let command = Command::new(CommandData {
            command_id: CommandId::new(format!(
                "resource-wake-{}-{}-{}",
                assignment.as_str(),
                wait.fence.get(),
                revision.get()
            ))
            .map_err(|_| ServiceError::Unavailable)?,
            project_id: run.project_id.clone(),
            expected_revision: snapshot.revision,
            action: CommandAction::Control(control),
        })
        .map_err(ServiceError::Validation)?;
        self.wake_resource_command(run.origin_session, command, assignment.clone())
            .await?;
        Ok(true)
    }

    async fn require_wait_capacity_configuration(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        wait: &ResourceWait,
    ) -> Result<(), ServiceError> {
        let enrollment = self
            .store
            .node_enrollment(&self.infrastructure.node_id)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if enrollment.installation_id.as_str() != self.installation.as_str()
            || wait
                .capacity
                .load
                .selection
                .devices
                .iter()
                .any(|device| device.host_id != enrollment.host_id)
        {
            return Err(ServiceError::Conflict);
        }
        let (global, project) = self.configuration_records(Some(&run.project_id)).await?;
        let current = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                project.as_ref(),
                None,
            )
            .await?;
        let (role, profile) = ironloom_supervisor::workflow::configured_role(
            &current.roles,
            &current.models,
            &wait.role,
        )
        .map_err(ServiceError::Validation)?;
        let local = profile
            .local_binding
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let inventory_record = batch
            .get("inventory", &local.inventory_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        if inventory_record.project.is_some() || inventory_record.assignment.is_some() {
            return Err(ServiceError::Unavailable);
        }
        let inventory: ModelInventoryItem = read(inventory_record.body)?;
        if inventory.verification != ModelVerification::Verified
            || !inventory.transfer_complete
            || !inventory.storage_available
        {
            return Err(ServiceError::Unavailable);
        }
        let manifest = inventory
            .verified_manifest_hash
            .as_ref()
            .ok_or(ServiceError::Unavailable)?;
        let load = ironloom_supervisor::local_models::selection(
            role,
            profile,
            &local.inventory_id,
            &inventory.model,
            manifest,
            &wait.capacity.load.selection.devices,
        )
        .map_err(ServiceError::Validation)?;
        if load != wait.capacity.load {
            return Err(ServiceError::Conflict);
        }
        let source = self
            .source_access(
                &run.origin_session,
                Some(&run.project_id),
                &inventory.model.source.host,
            )
            .await?;
        let binding = actor(&hex::encode(Sha256::digest(
            serde_json::to_vec(&(&global, &project, &source.binding, &load))
                .map_err(|_| ServiceError::Unavailable)?,
        )))?;
        if binding != wait.capacity.configuration_binding {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
}

/// Owned bounded resource-wake task. Dropping it stops future pages without aborting a Resume.
pub struct ResourceWaitWaker {
    stop: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<Result<(), ServiceError>>>,
}
impl ResourceWaitWaker {
    /// Joins the current original page/Resume before ending this event consumer.
    pub async fn shutdown(mut self) -> Result<(), ServiceError> {
        self.stop.send_replace(true);
        self.task
            .take()
            .ok_or(ServiceError::Unavailable)?
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }
}
impl Drop for ResourceWaitWaker {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}
impl FactoryBackend {
    /// Registers before the first bounded queue snapshot. Only committed capacity/control changes,
    /// grant invalidations or explicit durable-feed resynchronization trigger subsequent pages.
    /// This opens no engine, probes no device and preserves each original Resume guard.
    pub async fn spawn_resource_wait_waker(
        self: &Arc<Self>,
    ) -> Result<ResourceWaitWaker, ServiceError> {
        use ironloom_storage::postgres::changes::ChangeScope;
        let mut subscriptions = BTreeMap::new();
        for scope in [
            ChangeScope::Node(self.infrastructure.node_id.clone()),
            ChangeScope::Installation(
                InstallationId::new(self.installation.as_str())
                    .map_err(|_| ServiceError::Unavailable)?,
            ),
        ] {
            let stream = self
                .store
                .subscribe_current_changes(scope.clone())
                .await
                .map_err(database)?;
            subscriptions.insert(scope, stream);
        }
        let mut grants = self
            .authority
            .subscribe_invalidation()
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let service = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let mut interests = BTreeSet::from([
                    ironloom_storage::postgres::changes::ChangeScope::Node(
                        service.infrastructure.node_id.clone(),
                    ),
                    ironloom_storage::postgres::changes::ChangeScope::Installation(
                        InstallationId::new(service.installation.as_str())
                            .map_err(|_| ServiceError::Unavailable)?,
                    ),
                ]);
                let mut after = None;
                loop {
                    if *stopped.borrow() {
                        return Ok(());
                    }
                    // Register every exact page interest before its eligibility snapshot. Node
                    // registration already covers waits introduced while these rows are read.
                    service
                        .register_resource_wait_interests(
                            &mut subscriptions,
                            &mut interests,
                            after.as_ref(),
                        )
                        .await?;
                    let progress = service.wake_resource_waits(after.as_ref()).await?;
                    after = progress.next;
                    if after.is_none() {
                        break;
                    }
                }
                subscriptions.retain(|scope, _| interests.contains(scope));
                loop {
                    let events = subscriptions
                        .values_mut()
                        .map(|stream| Box::pin(stream.next()))
                        .collect::<Vec<_>>();
                    tokio::select! {
                        biased;
                        _=stopped.changed()=>return Ok(()),
                        invalidated=grants.next()=>{ invalidated.map_err(|_|ServiceError::Unavailable)?; break; },
                        event=futures_util::future::select_all(events)=>{
                            use ironloom_storage::postgres::changes::{Change,ChangeDelivery,LeaseTransition};
                            match event.0.map_err(database)? {
                                ChangeDelivery::Change(change) if matches!(change.change,Change::LeaseChanged {transition:LeaseTransition::Renewed,..})=>{},
                                _=>break,
                            }
                        },
                    }
                }
            }
        });
        Ok(ResourceWaitWaker {
            stop,
            task: Some(task),
        })
    }
    async fn register_resource_wait_interests(
        &self,
        subscriptions: &mut BTreeMap<
            ironloom_storage::postgres::changes::ChangeScope,
            ironloom_storage::postgres::changes::ChangeSubscription,
        >,
        interests: &mut BTreeSet<ironloom_storage::postgres::changes::ChangeScope>,
        after: Option<&AssignmentId>,
    ) -> Result<(), ServiceError> {
        use ironloom_storage::postgres::changes::ChangeScope;
        let mut scopes = BTreeSet::new();
        scopes.extend(
            self.resource_wait_pools()
                .await?
                .into_iter()
                .map(ChangeScope::ResourcePool),
        );
        let after = after.map(|id| actor(id.as_str())).transpose()?;
        for (key, record) in self
            .store
            .list(RESOURCE_WAIT, None, after.as_ref(), WAKE_PAGE_SIZE)
            .await
            .map_err(database)?
        {
            let wait: ResourceWait = read(record.body)?;
            if !wait.released {
                continue;
            }
            let run = stored_run(
                self.store
                    .get("assignment", &key)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &wait.assignment,
            )?;
            if run.owner_node != self.infrastructure.node_id
                || run.state != ExecutionState::WaitingForResources
            {
                continue;
            }
            scopes.insert(ChangeScope::Assignment(run.assignment_id));
            scopes.insert(ChangeScope::Project(run.project_id));
            scopes.insert(ChangeScope::Operator(run.operator_id));
        }
        interests.extend(scopes.iter().cloned());
        for scope in scopes {
            if let std::collections::btree_map::Entry::Vacant(entry) = subscriptions.entry(scope) {
                let stream = self
                    .store
                    .subscribe_current_changes(entry.key().clone())
                    .await
                    .map_err(database)?;
                entry.insert(stream);
            }
        }
        Ok(())
    }
}
