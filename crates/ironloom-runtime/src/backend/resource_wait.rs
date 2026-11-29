//! Durable resource waiting for exact unadmitted role work; no inference or queue is fabricated.
use super::*;
use crate::local_engines::ResourceWaitReason;
use assignments::{AssignmentRun, stored_run};
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::dispatch::DispatchLease;
use ironloom_workers::factory::{StreamKind, WorkerEvent, WorkerEventData};
use std::time::Duration;

const RESOURCE_WAIT: &str = "assignment_resource_wait";
const DRAIN_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceWait {
    assignment: AssignmentId,
    worker: WorkerId,
    role: ActorId,
    fence: Counter,
    reason: ResourceWaitReason,
    released: bool,
}
impl validation::Validate for ResourceWait {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        validation::positive("fence", self.fence)
    }
}
impl Wire for ResourceWait {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
impl FactoryBackend {
    /// Publishes only an actual typed capacity refusal, then waits for original ledgers to drain.
    /// The scheduler polls this future alongside the existing lease renewal. A timeout or caller
    /// disconnect never supplies quiescence; suspended execution keeps all uncertain ownership.
    pub(super) async fn wait_for_role_resources(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        role: &ActorId,
        reason: ResourceWaitReason,
    ) -> Result<(), ServiceError> {
        let original = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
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
            self.commit_conversation_change(
                batch,
                commands::ConversationChange {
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
        loop {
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
                    &value(&wait)?,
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
                    return Ok(());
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
                batch.yield_suspended_claim(claim).await.map_err(database)?;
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
                batch
                    .commit(&serde_json::json!({"released":true}))
                    .await
                    .map_err(database)?;
                return Ok(());
            }
            drop(batch); // Roll back the read-only drain attempt; no pending receipt is retained.
            tokio::time::sleep(DRAIN_INTERVAL).await;
        }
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
