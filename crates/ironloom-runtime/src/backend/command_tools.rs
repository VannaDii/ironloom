//! Owned contained commands: durable original process identity, continuously drained output and live control.
use super::*;
use assignments::AssignmentRun;
use ironloom_core::{CommandExecutionFacts, CommandPayloadExit, CommandStopCause};
use ironloom_models::factory::{ToolInvocation, ToolResult, ToolResultData, ToolResultStatus};
use ironloom_storage::postgres::changes::{ChangeScope, ChangeSubscription};
use ironloom_storage::postgres::{
    dispatch::DispatchLease,
    paths::{PathAccess, PathArea, PathOperation},
    processes::{ProcessRecord, ProcessState},
};
use ironloom_supervisor::commands::COMMAND_EXECUTE_PERMISSION;
use ironloom_workers::{output, process, sandbox::Launch};
use roles::RoleDialog;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{Instrument, instrument::WithSubscriber};

const COMMAND_OUTCOME: &str = "command_outcome";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandOutcome {
    assignment: AssignmentId,
    worker: WorkerId,
    invocation: ToolInvocation,
    status: ToolResultStatus,
    content: String,
}
// Fresh private intent binds the entire original invocation, including timeout, for replay.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandIntent {
    run_id: RunId,
    invocation: ToolInvocation,
    launch: Launch,
    service_owner: ironloom_core::CommandProcessIdentity,
    #[serde(deserialize_with = "Option::deserialize")]
    container_owner: Option<crate::command_supervision::ContainerOwner>,
    #[serde(deserialize_with = "Option::deserialize")]
    delegated_root: Option<std::path::PathBuf>,
}
#[derive(Clone)]
struct CommandExecution {
    claim: DispatchLease,
    run: AssignmentRun,
    dialog: RoleDialog,
    call: ToolInvocation,
    key: ActorId,
    owner: owner_lease::LeaseWatch,
}
impl FactoryBackend {
    pub(super) fn start_role_command(
        self: Arc<Self>,
        claim: DispatchLease,
        run: AssignmentRun,
        mut dialog: RoleDialog,
        call: ToolInvocation,
    ) -> tokio::task::JoinHandle<OwnedTaskResult<()>> {
        tokio::spawn(
            async move {
                let owner = self.owner_leases.acquire(&self.store, &claim).await?;
                let lease = owner.watch();
                let result = async {
                    lease.require_active()?;
                    let mut result = self
                        .clone()
                        .role_command(&claim, &run, &dialog, &call, &lease)
                        .await?;
                    // Saved output is an observation, never a permanent permission to deliver it.
                    let mut batch = self.file_batch(&run, &call).await?;
                    if let Err(error) = self
                        .command_authority(&mut batch, &claim, &run, &dialog, &call)
                        .await
                    {
                        if matches!(error, ServiceError::Conflict) {
                            return Err(error.into());
                        }
                        result =
                            command_failure(&run, &dialog, &call, file_tools::failure_kind(&error));
                    }
                    drop(batch);
                    self.require_worker(
                        &run.operator_id,
                        &dialog.worker_id,
                        &run.assignment_id,
                        &run.project_id,
                    )
                    .await?;
                    let result = ToolResult::new(ToolResultData {
                        tool_call_id: call.tool_call_id.clone(),
                        status: result.status,
                        content: result.content,
                    })
                    .map_err(ServiceError::Validation)?;
                    self.role_tool_result_value(&claim, &run, &mut dialog, &call, result, None)
                        .await
                        .map_err(Into::into)
                }
                .await;
                owner.finish().await;
                result
            }
            .in_current_span()
            .with_current_subscriber(),
        )
    }
    async fn command_authority(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        original: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
    ) -> Result<ironloom_worktrees::factory::WorkerPaths, ServiceError> {
        let run = self
            .role_tool_authority(batch, claim, original, dialog, call)
            .await?;
        let paths = self
            .approved_role_paths(batch, &run, dialog, COMMAND_EXECUTE_PERMISSION)
            .await?;
        self.require_command_paths(&run, dialog, &paths).await?;
        // Awaited grants cannot extend the original dispatch lifetime.
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        Ok(paths)
    }
    async fn require_command_paths(
        &self,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        paths: &ironloom_worktrees::factory::WorkerPaths,
    ) -> Result<(), ServiceError> {
        for path in paths
            .write_directories
            .iter()
            .chain(paths.write_files.iter())
        {
            let resource = self.workspace_file_resource(run, path).await?;
            match self
                .authority
                .check(
                    AuthorityCheck::new(AuthorityCheckData {
                        operator_id: run.operator_id.clone(),
                        worker_id: Some(dialog.worker_id.clone()),
                        assignment_id: Some(run.assignment_id.clone()),
                        resource,
                        permission: Permission::Operate,
                        authorization_model: model_revision(),
                    })
                    .map_err(ServiceError::Validation)?,
                )
                .await
            {
                AuthorizationOutcome::Allowed => {}
                AuthorizationOutcome::Denied => return Err(forbidden()),
                AuthorizationOutcome::ApprovalRequired => {
                    return Err(ServiceError::ApprovalRequired);
                }
                AuthorizationOutcome::Unavailable => return Err(ServiceError::Unavailable),
            }
        }
        Ok(())
    }
    // This is observation only: release metadata locks before permission/credential I/O.
    // The original native admission and result transactions still run command_authority.
    async fn observe_command_control(
        &self,
        execution: &CommandExecution,
    ) -> Result<(), ServiceError> {
        let CommandExecution {
            claim,
            run: original,
            dialog,
            call,
            ..
        } = execution;
        // A committed stop/session change must not queue behind an output receipt or another
        // admitted guard holding the conversation scope. These are pure, one-shot observations.
        if self
            .store
            .session_valid_for(&original.origin_session.session_id, &original.operator_id)
            .await
            .map_err(database)?
            .is_none()
        {
            return Err(forbidden());
        }
        let current = assignments::stored_run(
            self.store
                .get("assignment", &actor(original.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.assignment_id,
        )?;
        if current.origin_session != original.origin_session
            || current.project_id != original.project_id
            || current.conversation_id != original.conversation_id
            || current.turn_id != original.turn_id
            || current.pause_requested
            || !matches!(
                current.state,
                ironloom_queue::factory::ExecutionState::Queued
                    | ironloom_queue::factory::ExecutionState::Running
            )
        {
            return Err(ServiceError::Conflict);
        }
        self.role_authority(claim, &current).await?;
        self.require_worker(
            &current.operator_id,
            &dialog.worker_id,
            &current.assignment_id,
            &current.project_id,
        )
        .await?;
        let mut batch = self.file_batch(original, call).await?;
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(original.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.assignment_id,
        )?;
        if run.project_id != original.project_id
            || run.conversation_id != original.conversation_id
            || run.turn_id != original.turn_id
            || run.origin_session != original.origin_session
            || run.pause_requested
            || !run.next_roles.contains(&dialog.role_id)
            || !matches!(
                run.state,
                ironloom_queue::factory::ExecutionState::Queued
                    | ironloom_queue::factory::ExecutionState::Running
            )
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
        let record = batch
            .get("role_dialog", &actor(dialog.worker_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let current: RoleDialog =
            serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || current.worker_id != dialog.worker_id
            || current.assignment_id != run.assignment_id
            || current.role_id != dialog.role_id
            || current.revision != dialog.revision
            || roles::pending_role_calls(&current).first() != Some(call)
        {
            return Err(ServiceError::Conflict);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(context) = current.call_contexts.get(&call.tool_call_id) {
            if let Some(repair) = context.repair.as_deref() {
                self.require_repair_context(&mut batch, claim, repair)
                    .await?;
            }
            if let Some(round) = context.commit_round.as_deref() {
                if !round.is_integration_repair() {
                    return Err(ServiceError::ApprovalRequired);
                }
                self.require_commit_round_record(&mut batch, claim, round)
                    .await?;
            }
        }
        let paths = self
            .approved_role_paths(&mut batch, &run, dialog, COMMAND_EXECUTE_PERMISSION)
            .await?;
        let (global, local) = self.configuration_records(Some(&run.project_id)).await?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        drop(batch);
        self.role_authority(claim, &run).await?;
        self.require_worker(
            &run.operator_id,
            &dialog.worker_id,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_command_paths(&run, dialog, &paths).await?;
        let live = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                local.as_ref(),
                None,
            )
            .await?;
        let expected = ironloom_supervisor::workflow::configured_role(
            &run.roles,
            &run.models,
            &dialog.role_id,
        )
        .map_err(ServiceError::Validation)?;
        let current = ironloom_supervisor::workflow::configured_role(
            &live.roles,
            &live.models,
            &dialog.role_id,
        )
        .map_err(ServiceError::Validation)?;
        if expected != current {
            return Err(ServiceError::Conflict);
        }
        self.store.observe_claim(claim).await.map_err(database)?;
        Ok(())
    }
    async fn role_command(
        self: Arc<Self>,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
        owner: &owner_lease::LeaseWatch,
    ) -> OwnedTaskResult<CommandOutcome> {
        let span = telemetry::worker_span(
            telemetry::COMMAND,
            claim,
            &dialog.worker_id,
            &dialog.role_id,
        );
        async {
            self.record_tool_context(run, dialog, call).await;
            let measurement =
                ironloom_observability::telemetry::Operation::start(telemetry::COMMAND);
            let result: OwnedTaskResult<CommandOutcome> = async {
                let key = actor(&format!(
                    "command-{}-{}",
                    dialog.worker_id.as_str(),
                    call.tool_call_id.as_str()
                ))?;
                if let Some(record) = self
                    .store
                    .get(COMMAND_OUTCOME, &key)
                    .await
                    .map_err(database)?
                {
                    let saved: CommandOutcome = serde_json::from_value(record.body)
                        .map_err(|_| ServiceError::Unavailable)?;
                    if saved.assignment != run.assignment_id
                        || saved.worker != dialog.worker_id
                        || saved.invocation != *call
                        || record.project.as_ref() != Some(&run.project_id)
                        || record.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Unavailable.into());
                    }
                    return Ok(saved);
                }
                let proposal = match ironloom_supervisor::commands::action(call) {
                    Ok(proposal) => proposal,
                    Err(_) => return Ok(command_failure(run, dialog, call, "invalid_arguments")),
                };
                let control = owner_control::OwnedControl::register(&self, claim, run).await?;
                let events = self
                    .store
                    .subscribe_current_changes(ChangeScope::Assignment(run.assignment_id.clone()))
                    .await
                    .map_err(database)?;
                let mut batch = self.file_batch(run, call).await?;
                if let Err(error) = self
                    .command_authority(&mut batch, claim, run, dialog, call)
                    .await
                {
                    return match error {
                        ServiceError::Conflict => Err(error.into()),
                        _ => Ok(command_failure(
                            run,
                            dialog,
                            call,
                            file_tools::failure_kind(&error),
                        )),
                    };
                }
                drop(batch);
                if let Some(original) = self.store.process(&key).await.map_err(database)? {
                    return replay_command_result(run, dialog, call, &original).map_err(Into::into);
                }
                let Some(runner) = self.command_runner.as_ref() else {
                    return Ok(command_failure(run, dialog, call, "unavailable"));
                };
                let workspace = self.assignment_workspace(claim, &dialog.worker_id).await?;
                let mut batch = self.file_batch(run, call).await?;
                let paths = self
                    .command_authority(&mut batch, claim, run, dialog, call)
                    .await?;
                let artifacts = ironloom_storage::command_artifacts::CommandArtifacts::open(
                    &self.infrastructure.projects_root,
                    &run.project_id,
                    &run.assignment_id,
                    &paths,
                )
                .map_err(|_| ServiceError::Unavailable)?;
                let launch = Launch::new(
                    workspace.root().into(),
                    artifacts.root().into(),
                    paths.clone(),
                    proposal.argv.clone(),
                )
                .map_err(|_| ServiceError::Unavailable)?;
                let body = value(&CommandIntent {
                    run_id: run.run_id.clone(),
                    invocation: call.clone(),
                    launch: launch.clone(),
                    service_owner: owned_process::original_service_identity()?,
                    container_owner: owned_process::original_container_owner()?,
                    delegated_root: owned_process::delegated_command_root(runner),
                })?;
                let boot = process::boot_identity().map_err(|_| ServiceError::Unavailable)?;
                if !batch
                    .prepare_process(claim, &key, &dialog.worker_id, &boot, &body)
                    .await
                    .map_err(database)?
                {
                    // Existing operations observe the original owner; they never launch again.
                    return Err(ServiceError::Conflict.into());
                }
                let accesses = command_paths(&paths)?;
                batch
                    .acquire_paths(
                        claim,
                        &dialog.worker_id,
                        &PathOperation::Process(key.clone()),
                        &accesses,
                    )
                    .await
                    .map_err(database)?;
                let execution = CommandExecution {
                    claim: claim.clone(),
                    run: run.clone(),
                    dialog: dialog.clone(),
                    call: call.clone(),
                    key,
                    owner: owner.clone(),
                };
                let events = match self
                    .retain_process_intent_commit(
                        (claim, run, &execution.key),
                        (*batch).commit(&body).await.map_err(database),
                        events,
                    )
                    .await?
                {
                    owned_process::ProcessIntentCommit::Ready(events) => events,
                    owned_process::ProcessIntentCommit::NotStarted { facts, error } => {
                        self.cache_not_started(&execution, &facts).await?;
                        return Err(error.into());
                    }
                };
                if let Err(error) = owner.require_active() {
                    self.finish_not_started(&execution, events).await?;
                    return Err(error.into());
                }
                #[cfg(target_os = "linux")]
                let (scope, events) = self
                    .allocate_command_scope((claim, run, &execution.key), runner, owner, events)
                    .await?;
                #[cfg(target_os = "linux")]
                let scope_identity = Some(scope.identity().clone());
                #[cfg(target_os = "macos")]
                let scope_identity = None;
                let (sink, chunks) = output::channel();
                #[cfg(target_os = "linux")]
                let prepared = runner
                    .prepare(launch, owned_process::COMMAND_STOP_GRACE, scope)
                    .await;
                #[cfg(target_os = "macos")]
                let prepared = runner
                    .prepare(launch, owned_process::COMMAND_STOP_GRACE)
                    .await;
                let mut pending = match prepared {
                    Ok(pending) => pending,
                    #[cfg(target_os = "linux")]
                    Err(failure) => {
                        return self
                            .monitor_role_command(
                                execution,
                                failure.abort(CommandStopCause::ControlFailure),
                                (None, None, scope_identity),
                                chunks,
                                control,
                                events,
                            )
                            .await;
                    }
                    #[cfg(target_os = "macos")]
                    Err(_) => return self.finish_not_started(&execution, events).await,
                };
                let original = pending
                    .original_identity()
                    .cloned()
                    .filter(|identity| identity.boot == boot);
                let mut stage = None;
                let physical = match original.as_ref() {
                    Some(original) => {
                        match owned_process::stage_command(&mut pending, original).await {
                            Ok(observed) => {
                                stage = Some(observed.clone());
                                match owned_process::take_observation(&mut pending, &observed) {
                                    Ok(observation) => output::monitor(
                                        pending.into_child(),
                                        original.clone(),
                                        observation,
                                        Duration::from_millis(proposal.timeout_ms.get()),
                                        sink,
                                    ),
                                    Err(_) => pending.abort(
                                        Some(original.clone()),
                                        CommandStopCause::ControlFailure,
                                    ),
                                }
                            }
                            Err(_) => pending
                                .abort(Some(original.clone()), CommandStopCause::ControlFailure),
                        }
                    }
                    None => pending.abort(None, CommandStopCause::ControlFailure),
                };
                self.monitor_role_command(
                    execution,
                    physical,
                    (original, stage, scope_identity),
                    chunks,
                    control,
                    events,
                )
                .await
            }
            .await;
            match &result {
                Ok(outcome) if outcome.status != ToolResultStatus::Succeeded => {
                    measurement.failed("command_failed")
                }
                _ => telemetry::finish_owned(measurement, &result),
            }
            result
        }
        .instrument(span)
        .await
    }
    // This path is reachable only before Runner::prepare created any actual child.
    async fn finish_not_started(
        &self,
        execution: &CommandExecution,
        events: ChangeSubscription,
    ) -> OwnedTaskResult<CommandOutcome> {
        let facts = self
            .retain_command_observations(
                &execution.claim,
                &execution.run,
                &execution.key,
                (None, None, false, None),
                None,
                events,
            )
            .await?;
        self.cache_not_started(execution, &facts).await
    }
    async fn cache_not_started(
        &self,
        execution: &CommandExecution,
        facts: &CommandExecutionFacts,
    ) -> OwnedTaskResult<CommandOutcome> {
        let result = observed_command_result(
            &execution.run,
            &execution.dialog,
            &execution.call,
            facts,
            &[],
            true,
        );
        let mut batch = self.file_batch(&execution.run, &execution.call).await?;
        batch
            .put(
                COMMAND_OUTCOME,
                &execution.key,
                Some(&execution.run.project_id),
                Some(&actor(execution.run.assignment_id.as_str())?),
                None,
                &value(&result)?,
            )
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"process":execution.key,"outcome":result.status}))
            .await
            .map_err(database)?;
        Ok(result)
    }
}

fn command_paths(
    paths: &ironloom_worktrees::factory::WorkerPaths,
) -> Result<Vec<PathAccess>, ServiceError> {
    paths
        .write_directories
        .iter()
        .map(|path| (PathArea::Workspace, path, true))
        .chain(
            paths
                .write_files
                .iter()
                .map(|path| (PathArea::Workspace, path, false)),
        )
        .chain(std::iter::once((
            PathArea::Artifacts,
            &paths.artifact_area,
            true,
        )))
        .map(|(area, path, subtree)| PathAccess::new(area, path.clone(), subtree).map_err(database))
        .collect()
}
fn command_failure(
    run: &AssignmentRun,
    dialog: &RoleDialog,
    call: &ToolInvocation,
    reason: &str,
) -> CommandOutcome {
    CommandOutcome {
        assignment: run.assignment_id.clone(),
        worker: dialog.worker_id.clone(),
        invocation: call.clone(),
        status: ToolResultStatus::Failed,
        content: serde_json::json!({"outcome":reason}).to_string(),
    }
}
impl FactoryBackend {
    async fn monitor_role_command(
        self: Arc<Self>,
        execution: CommandExecution,
        mut physical: output::Execution,
        identities: (
            Option<process::Identity>,
            Option<process::Identity>,
            Option<ironloom_core::LinuxCommandScope>,
        ),
        chunks: mpsc::Receiver<output::Chunk>,
        control: owner_control::OwnedControl,
        events: ChangeSubscription,
    ) -> OwnedTaskResult<CommandOutcome> {
        let (done, completed) = watch::channel(false);
        let maintenance = tokio::spawn(
            self.clone()
                .maintain_command(
                    execution.clone(),
                    control,
                    physical.stop.clone(),
                    physical.facts.clone(),
                    completed.clone(),
                )
                .in_current_span()
                .with_current_subscriber(),
        );
        let display = tokio::spawn(
            self.clone()
                .command_events(
                    execution.clone(),
                    chunks,
                    physical.stop.clone(),
                    physical.facts.clone(),
                    completed,
                )
                .in_current_span()
                .with_current_subscriber(),
        );
        // Missing setup identity never becomes a caller-invented cleanup receipt. The same
        // retained producer/persistence owner keeps it and accepts only its actual final facts.
        let (original, stage, scope) = identities;
        let mut release_acknowledged = false;
        if let (Some(original), Some(stage)) = (&original, &stage)
            && physical.facts.borrow().physical_stop.is_none()
        {
            let admitted = self
                .admit_command_release(&execution, original, stage, &mut physical.release)
                .await;
            if let Err(error) = &admitted {
                owned_process::request_stop(
                    &physical.stop,
                    if *error == ServiceError::Unavailable {
                        CommandStopCause::PersistenceFailure
                    } else {
                        CommandStopCause::AuthorityLoss
                    },
                );
            }
            if let Ok(acknowledged) = admitted {
                release_acknowledged = acknowledged;
            }
        }
        let facts = self
            .retain_command_observations(
                &execution.claim,
                &execution.run,
                &execution.key,
                (
                    original.as_ref(),
                    stage.as_ref(),
                    release_acknowledged,
                    scope.as_ref(),
                ),
                Some(physical),
                events,
            )
            .await;
        done.send_replace(true);
        let _ = maintenance.await;
        let _ = display.await;
        let _facts = facts?;
        // Final collection is already durable; accepted stops cannot change after settlement.
        let record = self
            .store
            .process(&execution.key)
            .await
            .map_err(database)?
            .filter(|record| record.settled())
            .ok_or(ServiceError::Unavailable)?;
        let result =
            replay_command_result(&execution.run, &execution.dialog, &execution.call, &record)?;
        let mut batch = self.file_batch(&execution.run, &execution.call).await?;
        batch
            .put(
                COMMAND_OUTCOME,
                &execution.key,
                Some(&execution.run.project_id),
                Some(&actor(execution.run.assignment_id.as_str())?),
                None,
                &value(&result)?,
            )
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"process":execution.key,"outcome":result.status}))
            .await
            .map_err(database)?;
        Ok(result)
    }
    async fn admit_command_release(
        &self,
        execution: &CommandExecution,
        original: &process::Identity,
        stage: &process::Identity,
        release: &mut output::ReleaseHandle,
    ) -> Result<bool, ServiceError> {
        let mut batch = self.file_batch(&execution.run, &execution.call).await?;
        batch
            .process_started(
                &execution.claim,
                &execution.key,
                &owned_process::durable_identity(original),
            )
            .await
            .map_err(database)?;
        batch
            .process_stage(
                &execution.claim,
                &execution.key,
                &owned_process::durable_identity(stage),
            )
            .await
            .map_err(database)?;
        self.command_authority(
            &mut batch,
            &execution.claim,
            &execution.run,
            &execution.dialog,
            &execution.call,
        )
        .await?;
        execution.owner.require_active()?;
        if !batch
            .request_process_release(&execution.claim, &execution.key)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Conflict);
        }
        batch
            .require_dispatch(&execution.claim)
            .await
            .map_err(database)?;
        execution.owner.require_active()?;
        (*batch)
            .commit(&serde_json::json!({"process":execution.key,"release":"requested"}))
            .await
            .map_err(database)?;
        execution.owner.require_active()?;
        if !owned_process::release_payload(release).await? {
            return Err(ServiceError::Conflict);
        }
        // The same original observation transaction persists this known acknowledgement.
        // No SQL await can erase it and no failure permits another release request.
        Ok(true)
    }
    async fn maintain_command(
        self: Arc<Self>,
        execution: CommandExecution,
        mut control: owner_control::OwnedControl,
        cancel: watch::Sender<Option<CommandStopCause>>,
        mut facts: watch::Receiver<CommandExecutionFacts>,
        mut done: watch::Receiver<bool>,
    ) {
        use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
        use owner_control::OwnerWake;
        enum Work {
            Recorded,
            Expired,
        }
        let mut work = FuturesUnordered::new();
        let mut guard: Option<BoxFuture<'static, Result<(), ServiceError>>> = None;
        let mut dirty = true;
        let mut stopping = false;
        loop {
            if dirty && !stopping {
                dirty = false;
                // A real invalidation supersedes only its pure observation, never admitted work.
                drop(guard.take());
                let service = self.clone();
                let execution = execution.clone();
                guard =
                    Some(async move { service.observe_command_control(&execution).await }.boxed());
            }
            let stop = tokio::select! {
                changed=done.changed()=>{if changed.is_err(){owned_process::request_stop(&cancel, CommandStopCause::AuthorityLoss);}break;},
                closed=facts.wait_for(|latest| latest.closure.is_some())=>{if closed.is_err(){owned_process::request_stop(&cancel, CommandStopCause::ControlFailure);}break;},
                _=execution.owner.lost(), if !stopping=>true,
                wake = control.next() => match wake {
                    OwnerWake::Recheck => { dirty=true; false },
                    OwnerWake::Stop => true,
                    OwnerWake::Expired(original) => {
                        let store=self.store.clone();
                        work.push(async move { let _=store.expire_claim(&original).await; Work::Expired }.boxed());
                        true
                    },
                },
                result=async {match &mut guard {Some(guard)=>guard.await,None=>std::future::pending().await}}=>{guard=None;result.is_err()},
                result = work.next(), if !work.is_empty() => match result {
                    Some(Work::Recorded | Work::Expired) | None => false,
                },
            };
            if stop && !stopping {
                stopping = true;
                drop(guard.take());
                owned_process::request_stop(&cancel, CommandStopCause::AuthorityLoss);
                let service = self.clone();
                let execution = execution.clone();
                work.push(
                    async move {
                        let _ = service
                            .accept_command_stop(&execution, CommandStopCause::AuthorityLoss)
                            .await;
                        Work::Recorded
                    }
                    .boxed(),
                );
            }
        }
        // Only a superseded pure authority read may be dropped. Accepted stop/expiry writes
        // remain owned through completion before final observation uses these same rows.
        drop(guard);
        while work.next().await.is_some() {}
    }
    async fn accept_command_stop(
        &self,
        execution: &CommandExecution,
        cause: CommandStopCause,
    ) -> Result<(), ServiceError> {
        let mut batch = self.file_batch(&execution.run, &execution.call).await?;
        batch
            .request_process_stop(&execution.claim, &execution.key, cause)
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"process":execution.key,"stop":cause}))
            .await
            .map_err(database)?;
        Ok(())
    }
    async fn command_events(
        self: Arc<Self>,
        execution: CommandExecution,
        mut chunks: mpsc::Receiver<output::Chunk>,
        cancel: watch::Sender<Option<CommandStopCause>>,
        mut facts: watch::Receiver<CommandExecutionFacts>,
        mut done: watch::Receiver<bool>,
    ) {
        let mut stopping = cancel.subscribe();
        loop {
            let chunk = tokio::select! {
                _ = done.changed() => return,
                _ = stopping.wait_for(Option::is_some) => return,
                _ = facts.wait_for(|latest| latest.closure.is_some()) => return,
                chunk = chunks.recv() => match chunk { Some(chunk) => chunk, None => return },
            };
            let published = tokio::select! {
                _ = done.changed() => return,
                _ = stopping.wait_for(Option::is_some) => return,
                _ = facts.wait_for(|latest| latest.closure.is_some()) => return,
                result = self.command_chunk(&execution, chunk) => result,
            };
            if published.is_err() {
                owned_process::request_stop(&cancel, CommandStopCause::OutputFailure);
                return;
            }
        }
    }
    async fn command_chunk(
        &self,
        execution: &CommandExecution,
        chunk: output::Chunk,
    ) -> Result<(), ServiceError> {
        use ironloom_workers::factory::{StreamKind, WorkerEvent, WorkerEventData};
        let CommandExecution {
            claim,
            run,
            dialog,
            call,
            ..
        } = execution;
        let event = WorkerEvent::new(WorkerEventData {
            worker_id: dialog.worker_id.clone(),
            turn_id: run.turn_id.clone(),
            item_id: dialog.last_item.clone().ok_or(ServiceError::Unavailable)?,
            usage: None,
            assignment_id: run.assignment_id.clone(),
            inference_id: None,
            tool_call_id: Some(call.tool_call_id.clone()),
            kind: if chunk.stderr {
                StreamKind::Stderr
            } else {
                StreamKind::Stdout
            },
            text: chunk.text,
            state: None,
        })
        .map_err(ServiceError::Validation)?;
        let command = CommandId::new(format!("command-output-{}", uuid::Uuid::new_v4()))
            .map_err(|_| ServiceError::Unavailable)?;
        let mut batch = match self
            .store
            .begin(
                &run.operator_id,
                &command,
                &value(&event)?,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?
        {
            Operation::Replay(_) => return Ok(()),
            Operation::Write(batch) => batch,
        };
        self.command_authority(&mut batch, claim, run, dialog, call)
            .await?;
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        self.commit_conversation_change(
            batch,
            commands::ConversationChange {
                dispatch: None,
                command_id: command,
                project_id: run.project_id.clone(),
                human_interaction: false,
                worker_event: Some(event),
            },
            &snapshot,
            (*snapshot).clone(),
            None,
        )
        .await?;
        Ok(())
    }
}

fn replay_command_result(
    run: &AssignmentRun,
    dialog: &RoleDialog,
    call: &ToolInvocation,
    record: &ProcessRecord,
) -> Result<CommandOutcome, ServiceError> {
    let intent: CommandIntent =
        serde_json::from_value(record.launch.clone()).map_err(|_| ServiceError::Unavailable)?;
    if record.assignment != run.assignment_id
        || record.worker != dialog.worker_id
        || intent.run_id != run.run_id
        || intent.invocation != *call
        || !record.settled()
    {
        return Err(ServiceError::Conflict);
    }
    Ok(observed_command_result(
        run,
        dialog,
        call,
        &record.facts,
        &record.accepted_stops,
        record.state == ProcessState::NotStarted,
    ))
}
fn observed_command_result(
    run: &AssignmentRun,
    dialog: &RoleDialog,
    call: &ToolInvocation,
    facts: &CommandExecutionFacts,
    accepted_stops: &[CommandStopCause],
    not_started: bool,
) -> CommandOutcome {
    CommandOutcome {
        assignment: run.assignment_id.clone(),
        worker: dialog.worker_id.clone(),
        invocation: call.clone(),
        status: if owned_process::command_succeeded(facts, accepted_stops) {
            ToolResultStatus::Succeeded
        } else {
            ToolResultStatus::Failed
        },
        content: command_content(facts, not_started).to_string(),
    }
}

fn command_content(facts: &CommandExecutionFacts, not_started: bool) -> Value {
    serde_json::json!({"not_started":not_started,"outcome":if not_started {"not_started"} else if facts.payload.is_some() {"exited"} else {"unobserved"},"payload":facts.payload,
            "cancelled":facts.physical_stop.as_ref().is_some_and(|stop| stop.cause != CommandStopCause::Timeout),
            "timed_out":facts.physical_stop.as_ref().is_some_and(|stop| stop.cause == CommandStopCause::Timeout),
            "exit_code":match facts.payload {Some(CommandPayloadExit::Code {code})=>Some(code),_=>None},
            "physical_stop":facts.physical_stop,"scope_errors":facts.scope_errors,
            "stdout":{"text":String::from_utf8_lossy(&facts.stdout.captured),"bytes":facts.stdout.total_bytes,"truncated":facts.stdout.truncated(),"state":facts.stdout.state},
            "stderr":{"text":String::from_utf8_lossy(&facts.stderr.captured),"bytes":facts.stderr.total_bytes,"truncated":facts.stderr.truncated(),"state":facts.stderr.state}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::{CommandScopeError, CommandStreamError, CommandStreamState};

    #[test]
    fn observed_failure_preserves_known_exit_partial_output_and_independent_errors() {
        let mut facts = CommandExecutionFacts::empty();
        facts.payload = Some(CommandPayloadExit::Code { code: 143 });
        facts.stdout.captured = b"known prefix".to_vec();
        facts.stdout.total_bytes = Counter::new(12);
        facts.stdout.state = CommandStreamState::Failed {
            error: CommandStreamError::Read,
        };
        facts.stderr.state = CommandStreamState::Complete;
        facts.scope_errors.push(CommandScopeError::Control);
        let content = command_content(&facts, false);
        assert_eq!(content["exit_code"], 143);
        assert_eq!(content["stdout"]["text"], "known prefix");
        assert_eq!(content["stdout"]["bytes"], "12");
        assert_eq!(content["stdout"]["state"]["type"], "failed");
        assert_eq!(content["stdout"]["state"]["error"], "read");
        assert_eq!(content["scope_errors"], serde_json::json!(["control"]));
        assert!(!owned_process::command_succeeded(&facts, &[]));
        facts.payload = Some(CommandPayloadExit::Signal { signal: 15 });
        let signalled = command_content(&facts, false);
        assert!(signalled["exit_code"].is_null());
        assert_eq!(
            signalled["payload"],
            serde_json::to_value(facts.payload).unwrap()
        );
        facts.payload = None;
        assert!(command_content(&facts, false)["payload"].is_null());
    }
}
