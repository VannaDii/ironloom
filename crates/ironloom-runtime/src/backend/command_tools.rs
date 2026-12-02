//! Owned contained commands: durable original process identity, continuously drained output and live control.
use super::*;
use assignments::AssignmentRun;
use ironloom_core::CommandCleanupReceipt;
use ironloom_models::factory::{ToolInvocation, ToolResult, ToolResultData, ToolResultStatus};
use ironloom_storage::postgres::{
    dispatch::DispatchLease,
    paths::{PathAccess, PathArea, PathOperation},
    processes::ProcessState,
};
use ironloom_supervisor::commands::{COMMAND_EXECUTE_PERMISSION, CommandProposal};
use ironloom_workers::{output, process, sandbox::Launch};
use roles::RoleDialog;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{Instrument, instrument::WithSubscriber};

const COMMAND_OUTCOME: &str = "command_outcome";

// Result and physical cleanup belong to the same original process observation.
struct CommandObservation<'a> {
    outcome: Option<&'a CommandOutcome>,
    cleanup: Option<(CommandCleanupReceipt, &'a owner_lease::LeaseWatch)>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandOutcome {
    assignment: AssignmentId,
    worker: WorkerId,
    invocation: ToolInvocation,
    status: ToolResultStatus,
    content: String,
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
        #[cfg(target_os = "linux")]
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
            let measurement = ironloom_observability::telemetry::Operation::start(telemetry::COMMAND);
            let result = async {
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
            let saved: CommandOutcome =
                serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
            if saved.assignment != run.assignment_id
                || saved.worker != dialog.worker_id
                || saved.invocation != *call
                || record.project.as_ref() != Some(&run.project_id)
                || record.assignment.as_ref() != Some(&run.assignment_id)
            {
                return Err(ServiceError::Unavailable);
            }
            return Ok(saved);
        }
        let proposal = match ironloom_supervisor::commands::action(call) {
            Ok(proposal) => proposal,
            Err(_) => return Ok(command_failure(run, dialog, call, "invalid_arguments")),
        };
        let control = owner_control::OwnedControl::register(&self, claim, run).await?;
        let mut batch = self.file_batch(run, call).await?;
        if let Err(error) = self
            .command_authority(&mut batch, claim, run, dialog, call)
            .await
        {
            return match error {
                ServiceError::Conflict => Err(error),
                _ => Ok(command_failure(
                    run,
                    dialog,
                    call,
                    file_tools::failure_kind(&error),
                )),
            };
        }
        drop(batch);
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
        let body = value(&launch)?;
        let boot = process::boot_identity().map_err(|_| ServiceError::Unavailable)?;
        if !batch
            .prepare_process(claim, &key, &dialog.worker_id, &boot, &body)
            .await
            .map_err(database)?
        {
            // Prepared/running/uncertain replay observes the original process; it never launches again.
            return Err(ServiceError::Conflict);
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
        (*batch).commit(&body).await.map_err(database)?;
        if let Err(error) = owner.require_active() {
            self.finish_command(claim,
run,
call,
&key,
ProcessState::NotStarted,
CommandObservation { outcome: None, cleanup: None })
                .await?;
            return Err(error);
        }
        let mut pending = match runner.prepare(launch).await {
            Ok(pending) => pending,
            Err(_) => {
                let failed = command_failure(run, dialog, call, "unavailable");
                self.finish_command(claim,
run,
call,
&key,
ProcessState::NotStarted,
CommandObservation { outcome: Some(&failed), cleanup: None })
                .await?;
                return Ok(failed);
            }
        };
        let identity = match owned_process::original_identity(&mut pending, &boot) {
            Ok(identity) => identity,
            _ => {
                // A created child with unconfirmed identity is never reported as not started.
                self.finish_command(claim,
run,
call,
&key,
ProcessState::Uncertain,
CommandObservation { outcome: None, cleanup: None })
                    .await?;
                return Err(ServiceError::Unavailable);
            }
        };
        let mut batch = self.file_batch(run, call).await?;
        batch
            .process_started(claim, &key, &owned_process::durable_identity(&identity))
            .await
            .map_err(database)?;
        (*batch).commit(&body).await.map_err(database)?;
        let stage = match owned_process::stage_command(&mut pending, &identity).await {
            Ok(stage) => stage,
            _ => {
                // Namespace setup may already exist. Outer reap alone cannot prove it stopped.
                let _ = process::stop(pending.child(), &identity).await;
                self.finish_command(claim,
run,
call,
&key,
ProcessState::Uncertain,
CommandObservation { outcome: None, cleanup: None })
                    .await?;
                let _ = self.store.uncertain_claim(claim).await;
                return Err(ServiceError::Unavailable);
            }
        };
        let mut batch = self.file_batch(run, call).await?;
        batch
            .process_stage(claim, &key, &owned_process::durable_identity(&stage))
            .await
            .map_err(database)?;
        // Both original helper and platform-stage identities are durable while the payload is blocked.
        (*batch).commit(&body).await.map_err(database)?;
        let released = {
            let mut batch = self.file_batch(run, call).await?;
            let authority = tokio::select! {
                biased;
                _=owner.lost()=>Err(ServiceError::Conflict),
                result=self.command_authority(&mut batch,claim,run,dialog,call)=>result.and_then(|paths| {owner.require_active()?;Ok(paths)}),
            };
            let released = match authority {
                Ok(_) => owned_process::release_payload(&mut pending).await,
                Err(error) => Err(error),
            };
            drop(batch);
            released
        };
        if let Err(error) = released {
            let quiescent =
                owned_process::stop_staged(pending, &identity, &stage).await;
            let state = if quiescent.is_some() {
                ProcessState::Stopped
            } else {
                ProcessState::Uncertain
            };
            let failed = command_failure(run, dialog, call, file_tools::failure_kind(&error));
            let recorded = self.finish_command(claim,
run,
call,
&key,
state,
CommandObservation { outcome: state.terminal().then_some(&failed), cleanup: quiescent.map(|receipt| (receipt, owner)) })
            .await;
            if recorded.is_err() && quiescent == Some(CommandCleanupReceipt::MacBestEffortObserved) {
                let _ = self.finish_command(claim, run, call, &key, ProcessState::Uncertain,
                    CommandObservation { outcome: None, cleanup: None }).await;
                let _ = self.store.uncertain_claim(claim).await;
            }
            recorded?;
            return if state.terminal() {
                Ok(failed)
            } else {
                Err(ServiceError::Unavailable)
            };
        }
        let process_observation = owned_process::take_observation(&mut pending, &stage)?;
        self.monitor_role_command(
            CommandExecution {
                claim: claim.clone(),
                run: run.clone(),
                dialog: dialog.clone(),
                call: call.clone(),
                key,
                owner: owner.clone(),
            },
            pending.into_child(),
            identity,
            process_observation,
            proposal,
            control,
        )
        .await
            }.await;
            match &result { Ok(outcome) if outcome.status != ToolResultStatus::Succeeded => measurement.failed("command_failed"), _ => telemetry::finish_owned(measurement, &result) }
            result
        }.instrument(span).await
    }
    async fn finish_command(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        call: &ToolInvocation,
        key: &ActorId,
        state: ProcessState,
        observation: CommandObservation<'_>,
    ) -> Result<(), ServiceError> {
        let CommandObservation { outcome, cleanup } = observation;
        let mut batch = self.file_batch(run, call).await?;
        let mut changed = match (state, cleanup) {
            (ProcessState::Stopped, Some((receipt, _))) => {
                batch.process_cleanup(claim, key, receipt).await
            }
            (ProcessState::Stopped, None) | (_, Some(_)) => return Err(ServiceError::Conflict),
            (_, None) => batch.observe_process(claim, key, state).await,
        }
        .map_err(database)?;
        if state.terminal() {
            changed |= batch
                .release_paths(claim, &PathOperation::Process(key.clone()))
                .await
                .map_err(database)?;
        }
        if let Some(outcome) = outcome {
            batch
                .put(
                    COMMAND_OUTCOME,
                    key,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    None,
                    &value(outcome)?,
                )
                .await
                .map_err(database)?;
            changed = true;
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
        child: tokio::process::Child,
        identity: process::Identity,
        observation: owned_process::Observation,
        proposal: CommandProposal,
        control: owner_control::OwnedControl,
    ) -> OwnedTaskResult<CommandOutcome> {
        let (sink, chunks) = output::channel();
        let (cancel, cancelled) = watch::channel(false);
        let (done, completed) = watch::channel(false);
        // The monitor always polls the original child and drains both pipes, even if
        // authorization, storage, event delivery or the awaiting caller stalls.
        let monitor = tokio::spawn(output::monitor(
            child,
            identity,
            observation,
            Duration::from_millis(proposal.timeout_ms.get()),
            cancelled,
            sink,
        ));
        let maintenance = tokio::spawn(self.clone().maintain_command(
            execution.clone(),
            control,
            cancel.clone(),
            completed.clone(),
        ));
        let events =
            tokio::spawn(
                self.clone()
                    .command_events(execution.clone(), chunks, cancel, completed),
            );
        let observed = monitor.await.map_err(|_| ServiceError::Unavailable);
        done.send_replace(true);
        // Drop awaited authorization/transaction guards before recording final process facts.
        let _ = maintenance.await;
        let _ = events.await;
        let CommandExecution {
            claim,
            run,
            dialog,
            call,
            key,
            owner,
        } = execution;
        let outcome = match observed {
            Ok(Ok(outcome)) => outcome,
            _ => {
                self.finish_command(
                    &claim,
                    &run,
                    &call,
                    &key,
                    ProcessState::Uncertain,
                    CommandObservation {
                        outcome: None,
                        cleanup: None,
                    },
                )
                .await?;
                let _ = self.store.uncertain_claim(&claim).await;
                return Err(ServiceError::Unavailable);
            }
        };
        let cleanup = outcome.cleanup;
        let result = CommandOutcome {
            assignment: run.assignment_id.clone(), worker: dialog.worker_id.clone(), invocation: call.clone(),
            status: if outcome.status.success() && !outcome.cancelled && !outcome.timed_out { ToolResultStatus::Succeeded } else { ToolResultStatus::Failed },
            content: serde_json::json!({
                "outcome":"exited", "exit_code":outcome.status.code(), "cancelled":outcome.cancelled, "timed_out":outcome.timed_out,
                "stdout":{"text":outcome.stdout.text,"bytes":Counter::new(outcome.stdout.bytes),"truncated":outcome.stdout.truncated},
                "stderr":{"text":outcome.stderr.text,"bytes":Counter::new(outcome.stderr.bytes),"truncated":outcome.stderr.truncated},
            }).to_string(),
        };
        let recorded = self
            .finish_command(
                &claim,
                &run,
                &call,
                &key,
                ProcessState::Stopped,
                CommandObservation {
                    outcome: Some(&result),
                    cleanup: Some((cleanup, &owner)),
                },
            )
            .await;
        if recorded.is_err() && cleanup == CommandCleanupReceipt::MacBestEffortObserved {
            // A successful physical monitor cannot restore a lost original execution owner.
            let _ = self
                .finish_command(
                    &claim,
                    &run,
                    &call,
                    &key,
                    ProcessState::Uncertain,
                    CommandObservation {
                        outcome: None,
                        cleanup: None,
                    },
                )
                .await;
            let _ = self.store.uncertain_claim(&claim).await;
        }
        recorded?;
        Ok(result)
    }
    async fn maintain_command(
        self: Arc<Self>,
        execution: CommandExecution,
        mut control: owner_control::OwnedControl,
        cancel: watch::Sender<bool>,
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
                changed=done.changed()=>{if changed.is_err(){cancel.send_replace(true);}break;},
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
                cancel.send_replace(true);
                let service = self.clone();
                let execution = execution.clone();
                work.push(
                    async move {
                        let _ = service
                            .finish_command(
                                &execution.claim,
                                &execution.run,
                                &execution.call,
                                &execution.key,
                                ProcessState::CancellationRequested,
                                CommandObservation {
                                    outcome: None,
                                    cleanup: None,
                                },
                            )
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
    async fn command_events(
        self: Arc<Self>,
        execution: CommandExecution,
        mut chunks: mpsc::Receiver<output::Chunk>,
        cancel: watch::Sender<bool>,
        mut done: watch::Receiver<bool>,
    ) {
        loop {
            let chunk = tokio::select! {
                _ = done.changed() => return,
                chunk = chunks.recv() => match chunk { Some(chunk) => chunk, None => return },
            };
            let published = tokio::select! {
                _ = done.changed() => return,
                result = self.command_chunk(&execution, chunk) => result,
            };
            if published.is_err() {
                cancel.send_replace(true);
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
