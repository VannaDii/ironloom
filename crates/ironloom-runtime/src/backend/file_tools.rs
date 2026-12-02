//! Owned file gateway: stored proposals, exact plan/scope/current grants and durable mutation ownership.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::factory::{ToolInvocation, ToolResultStatus};
use ironloom_policy::live::Relationship;
use ironloom_storage::postgres::{
    dispatch::DispatchLease,
    mutations::MutationState,
    paths::{PathAccess, PathArea, PathOperation},
};
use ironloom_supervisor::workspace_tools::FileProposal;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ironloom_supervisor::workspace_tools::FileProposalData;
use roles::RoleDialog;
use tracing::{Instrument, instrument::WithSubscriber};

const FILE_OUTCOME: &str = "file_outcome";
const FILE_OPERATION: &str = "workspace.file";
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileOutcome {
    assignment: AssignmentId,
    worker: WorkerId,
    invocation: ToolInvocation,
    status: ToolResultStatus,
    content: String,
}
impl FactoryBackend {
    /// Keeps native execution and its durable observation owned when a waiting caller disconnects.
    pub(super) fn start_role_file(
        self: Arc<Self>,
        claim: DispatchLease,
        run: AssignmentRun,
        mut dialog: RoleDialog,
        call: ToolInvocation,
    ) -> tokio::task::JoinHandle<Result<(), ServiceError>> {
        tokio::spawn(
            async move {
                let key = file_key(&dialog, &call)?;
                // Saved outcomes are delivery/reconciliation facts, not fresh native work.
                let owner = if self
                    .store
                    .get(FILE_OUTCOME, &key)
                    .await
                    .map_err(database)?
                    .is_none()
                {
                    Some(self.owner_leases.acquire(&self.store, &claim).await?)
                } else {
                    None
                };
                let watch = owner.as_ref().map(owner_lease::OwnerLease::watch);
                let result = async {
                    if let Some(owner) = &owner {
                        owner.require_active()?;
                    }
                    let mut outcome = self
                        .role_file(&claim, &run, &dialog, &call, watch.as_ref())
                        .await?;
                    // A read observation is durable, but its content still requires current delivery authority.
                    // Recheck without reopening the file or repeating any original filesystem operation.
                    if outcome.status == ToolResultStatus::Succeeded
                        && let Ok(proposal) = ironloom_supervisor::workspace_tools::action(&call)
                        && !proposal.writes()
                    {
                        let mut batch = self.file_batch(&run, &call).await?;
                        if let Err(error) = self
                            .file_authority(&mut batch, &claim, &run, &dialog, &call, &proposal)
                            .await
                        {
                            match error {
                                ServiceError::Conflict => return Err(error),
                                _ => {
                                    outcome =
                                        file_failure(&run, &dialog, &call, failure_kind(&error))
                                }
                            }
                        }
                    }
                    self.require_worker(
                        &run.operator_id,
                        &dialog.worker_id,
                        &run.assignment_id,
                        &run.project_id,
                    )
                    .await?;
                    let result = ironloom_models::factory::ToolResult::new(
                        ironloom_models::factory::ToolResultData {
                            tool_call_id: call.tool_call_id.clone(),
                            status: outcome.status,
                            content: outcome.content,
                        },
                    )
                    .map_err(ServiceError::Validation)?;
                    self.role_tool_result_value(&claim, &run, &mut dialog, &call, result, None)
                        .await
                }
                .await;
                if let Some(owner) = owner {
                    owner.finish().await;
                }
                result
            }
            .in_current_span()
            .with_current_subscriber(),
        )
    }
    async fn role_file(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
        owner: Option<&owner_lease::LeaseWatch>,
    ) -> Result<FileOutcome, ServiceError> {
        let span =
            telemetry::worker_span(telemetry::FILE, claim, &dialog.worker_id, &dialog.role_id);
        async {
            self.record_tool_context(original, dialog, call).await;
            let measurement = ironloom_observability::telemetry::Operation::start(telemetry::FILE);
            let result = async {
        let key = file_key(dialog, call)?;
        // A saved observation is a fact, never permission to execute a previous mutation again.
        if let Some(record) = self.store.get(FILE_OUTCOME, &key).await.map_err(database)? {
            let result: FileOutcome =
                serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
            if result.assignment != original.assignment_id
                || result.worker != dialog.worker_id
                || result.invocation != *call
                || record.project.as_ref() != Some(&original.project_id)
                || record.assignment.as_ref() != Some(&original.assignment_id)
            {
                return Err(ServiceError::Unavailable);
            }
            return Ok(result);
        }
        let proposal = match ironloom_supervisor::workspace_tools::action(call) {
            Ok(value) => value,
            Err(_) => return Ok(file_failure(original, dialog, call, "invalid_arguments")),
        };
        if !cfg!(target_os = "linux") {
            return Ok(file_failure(original, dialog, call, "unavailable"));
        }
        let mut batch = self.file_batch(original, call).await?;
        let current = stored_run(
            batch
                .get("assignment", &actor(original.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.assignment_id,
        )?;
        if let Err(error) = self
            .file_authority(&mut batch, claim, &current, dialog, call, &proposal)
            .await
        {
            return match error {
                ServiceError::Authentication(_) => {
                    Ok(file_failure(original, dialog, call, "denied"))
                }
                ServiceError::ApprovalRequired => {
                    Ok(file_failure(original, dialog, call, "approval_required"))
                }
                ServiceError::Validation(_) => Ok(file_failure(original, dialog, call, "denied")),
                ServiceError::Unavailable => {
                    Ok(file_failure(original, dialog, call, "unavailable"))
                }
                other => Err(other),
            };
        }
        // Workspace creation has its own journal; never hold the conversation lock across that operation.
        (*batch).commit(&value(call)?).await.map_err(database)?;
        let workspace = self.assignment_workspace(claim, &dialog.worker_id).await?;
        let mut batch = self.file_batch(original, call).await?;
        let run = stored_run(
            batch
                .get("assignment", &actor(original.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.assignment_id,
        )?;
        self.file_authority(&mut batch, claim, &run, dialog, call, &proposal)
            .await?;
        let body = serde_json::json!({"worker_id":dialog.worker_id,"call":call,"plan":batch.get("role_scope",&actor(dialog.worker_id.as_str())?).await.map_err(database)?.map(|record|record.body)});
        let accesses = proposal
            .paths()
            .into_iter()
            .map(|path| PathAccess::new(PathArea::Workspace, path.into(), false))
            .collect::<Result<Vec<_>, _>>()
            .map_err(database)?;
        if proposal.writes() {
            if !batch
                .prepare_mutation(claim, &key, &actor(FILE_OPERATION)?, &body)
                .await
                .map_err(database)?
            {
                // Neither Pending nor Uncertain permits reexecution after the old fence expires.
                return Err(ServiceError::Conflict);
            }
            batch
                .acquire_paths(
                    claim,
                    &dialog.worker_id,
                    &PathOperation::Mutation(key.clone()),
                    &accesses,
                )
                .await
                .map_err(database)?;
            (*batch).commit(&body).await.map_err(database)?;
            batch = self.file_batch(original, call).await?;
        } else {
            // Reads create no mutation intent or write ownership. The dispatch lock remains held
            // across overlap checks and bounded native I/O, serializing new source writers/freeze.
            batch
                .require_read_paths(claim, &accesses)
                .await
                .map_err(database)?;
        }
        // Keep the assignment lock and current claim/grants through descriptor-relative native I/O.
        let admitted = self
            .file_authority(&mut batch, claim, &run, dialog, call, &proposal)
            .await;
        let (observation, outcome) = match admitted {
            Err(error) => (
                MutationState::NotApplied,
                file_failure(&run, dialog, call, failure_kind(&error)),
            ),
            Ok(()) => {
                let scoped = self.file_scope(&mut batch, &run, dialog, &proposal).await?;
                // Slow authorization checks cannot extend a lease; validate again at native dispatch.
                match batch.require_dispatch(claim).await {
                    Err(_) => (
                        MutationState::NotApplied,
                        file_failure(&run, dialog, call, "unavailable"),
                    ),
                    Ok(()) if owner.is_some_and(|owner| owner.require_active().is_ok()) => {
                        match native_file(workspace.root(), &proposal, scoped).await {
                            Ok(content) => (
                                MutationState::Applied,
                                FileOutcome {
                                    assignment: run.assignment_id.clone(),
                                    worker: dialog.worker_id.clone(),
                                    invocation: call.clone(),
                                    status: ToolResultStatus::Succeeded,
                                    content,
                                },
                            ),
                            Err(_) => (
                                if proposal.writes() {
                                    MutationState::Uncertain
                                } else {
                                    MutationState::NotApplied
                                },
                                file_failure(&run, dialog, call, "unavailable"),
                            ),
                        }
                    }
                    Ok(()) => (
                        MutationState::NotApplied,
                        file_failure(&run, dialog, call, "unavailable"),
                    ),
                }
            }
        };
        if proposal.writes() {
            batch
                .observe_mutation(claim, &key, observation)
                .await
                .map_err(database)?;
            if matches!(
                observation,
                MutationState::Applied | MutationState::NotApplied
            ) {
                batch
                    .release_paths(claim, &PathOperation::Mutation(key.clone()))
                    .await
                    .map_err(database)?;
            }
        }
        batch
            .put(
                FILE_OUTCOME,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                None,
                &value(&outcome)?,
            )
            .await
            .map_err(database)?;
        if proposal.writes() {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch).commit(&value(&outcome)?).await.map_err(database)?;
        Ok(outcome)
            }.await;
            match &result { Ok(outcome) if outcome.status != ToolResultStatus::Succeeded => measurement.failed("tool_failed"), _ => telemetry::finish(measurement, &result) }
            result
        }.instrument(span).await
    }
    pub(super) async fn file_batch(
        &self,
        run: &AssignmentRun,
        call: &ToolInvocation,
    ) -> Result<Box<Batch>, ServiceError> {
        let command = CommandId::new(format!("file-{}", uuid::Uuid::new_v4()))
            .map_err(|_| ServiceError::Unavailable)?;
        match self
            .store
            .begin(
                &run.operator_id,
                &command,
                &value(call)?,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?
        {
            Operation::Write(batch) => Ok(batch),
            Operation::Replay(_) => Err(ServiceError::Unavailable),
        }
    }
    pub(super) async fn role_tool_authority(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
    ) -> Result<AssignmentRun, ServiceError> {
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        let current_run = stored_run(
            batch
                .get("assignment", &actor(run.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.assignment_id,
        )?;
        if current_run.project_id != run.project_id
            || current_run.conversation_id != run.conversation_id
            || current_run.turn_id != run.turn_id
            || !current_run.next_roles.contains(&dialog.role_id)
        {
            return Err(ServiceError::Conflict);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(repair) = dialog
            .call_contexts
            .get(&call.tool_call_id)
            .and_then(|context| context.repair.as_deref())
        {
            self.require_repair_context(batch, claim, repair).await?;
        }
        let run = &current_run;
        self.role_authority(claim, run).await?;
        self.require_worker(
            &run.operator_id,
            &dialog.worker_id,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        if run.pause_requested
            || !matches!(
                run.state,
                ironloom_queue::factory::ExecutionState::Queued
                    | ironloom_queue::factory::ExecutionState::Running
            )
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
        if current.worker_id != dialog.worker_id
            || current.assignment_id != run.assignment_id
            || current.role_id != dialog.role_id
            || current.revision != dialog.revision
            || record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let mut pending = vec![];
        for message in &current.messages {
            pending.extend(message.tool_calls.iter());
            if let Some(result) = &message.tool_result {
                pending.retain(|value| value.tool_call_id != result.tool_call_id);
            }
        }
        if pending.first().copied() != Some(call) {
            return Err(ServiceError::Conflict);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(round) = current
            .call_contexts
            .get(&call.tool_call_id)
            .and_then(|context| context.commit_round.as_deref())
        {
            let writes = if call.name.as_str() == ironloom_supervisor::commands::COMMAND_TOOL {
                true
            } else {
                ironloom_supervisor::workspace_tools::action(call)
                    .map_err(ServiceError::Validation)?
                    .writes()
            };
            if writes {
                if !round.is_integration_repair() {
                    return Err(ServiceError::ApprovalRequired);
                }
                self.require_commit_round_record(batch, claim, round)
                    .await?;
            }
        }
        let (global, local) = self.configuration_records(Some(&run.project_id)).await?;
        let live = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                local.as_ref(),
                Some(batch),
            )
            .await?;
        let (role, profile) = ironloom_supervisor::workflow::configured_role(
            &run.roles,
            &run.models,
            &dialog.role_id,
        )
        .map_err(ServiceError::Validation)?;
        let (live_role, live_profile) = ironloom_supervisor::workflow::configured_role(
            &live.roles,
            &live.models,
            &dialog.role_id,
        )
        .map_err(ServiceError::Validation)?;
        if role != live_role || profile != live_profile {
            return Err(ServiceError::Conflict);
        }
        Ok(current_run)
    }
    async fn file_authority(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        call: &ToolInvocation,
        proposal: &FileProposal,
    ) -> Result<(), ServiceError> {
        let current_run = self
            .role_tool_authority(batch, claim, run, dialog, call)
            .await?;
        let run = &current_run;
        let _ = self.file_scope(batch, run, dialog, proposal).await?;
        for path in proposal.paths() {
            let resource = self.workspace_file_resource(run, path).await?;
            let request = AuthorityCheck::new(AuthorityCheckData {
                operator_id: run.operator_id.clone(),
                worker_id: Some(dialog.worker_id.clone()),
                assignment_id: Some(run.assignment_id.clone()),
                resource,
                permission: if proposal.writes() {
                    Permission::Operate
                } else {
                    Permission::View
                },
                authorization_model: model_revision(),
            })
            .map_err(ServiceError::Validation)?;
            match self.authority.check(request).await {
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
    async fn file_scope(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        proposal: &FileProposal,
    ) -> Result<Option<ironloom_worktrees::files::ScopedAction>, ServiceError> {
        let Some(action) = proposal.mutation() else {
            return Ok(None);
        };
        let paths = self
            .approved_role_paths(
                batch,
                run,
                dialog,
                ironloom_supervisor::tools::WORKSPACE_WRITE_PERMISSION,
            )
            .await?;
        action
            .scope(&paths)
            .map(Some)
            .map_err(ServiceError::Validation)
    }
    pub(super) async fn approved_role_paths(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        dialog: &RoleDialog,
        required_permission: &str,
    ) -> Result<ironloom_worktrees::factory::WorkerPaths, ServiceError> {
        let record = batch
            .get("role_scope", &actor(dialog.worker_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::ApprovalRequired)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || record.body.get("role_id").and_then(Value::as_str) != Some(dialog.role_id.as_str())
        {
            return Err(forbidden());
        }
        let paths: ironloom_worktrees::factory::WorkerPaths = read(
            record
                .body
                .get("paths")
                .cloned()
                .ok_or(ServiceError::Unavailable)?,
        )?;
        if paths.worker_id != dialog.worker_id || paths.assignment_id != run.assignment_id {
            return Err(forbidden());
        }
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        let plan = snapshot
            .plan
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?;
        let approval = snapshot
            .approval
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?;
        self.require_current_plan_validation(batch, plan).await?;
        ironloom_supervisor::workflow::approve(
            plan,
            approval,
            &approval.approved_by,
            &run.project_id,
        )
        .map_err(|_| ServiceError::ApprovalRequired)?;
        let (_, profile) = ironloom_supervisor::workflow::configured_role(
            &run.roles,
            &run.models,
            &dialog.role_id,
        )
        .map_err(ServiceError::Validation)?;
        let binding = serde_json::json!({"plan_id":plan.plan_id,"revision":plan.revision,"content_hash":plan.content_hash});
        if record.body.get("plan") != Some(&binding)
            || !plan.model_assignments.contains(&profile.profile_id)
            || !plan
                .allowed_permissions
                .iter()
                .any(|permission| permission.as_str() == required_permission)
        {
            return Err(ServiceError::ApprovalRequired);
        }
        Ok(paths)
    }
}
impl FactoryBackend {
    /// Projects only the immutable assignment parent of an actual file; current grants remain live.
    pub(super) async fn workspace_file_resource(
        &self,
        run: &AssignmentRun,
        path: &str,
    ) -> Result<Resource, ServiceError> {
        if !ironloom_worktrees::files::ordinary_path(path) {
            return Err(forbidden());
        }
        let resource = Resource::new(ResourceData {
            kind: ResourceKind::File,
            id: actor(&format!("{}/{}", run.assignment_id.as_str(), path))?,
            project_id: Some(run.project_id.clone()),
        })
        .map_err(ServiceError::Validation)?;
        self.authority
            .write(
                vec![
                    Relationship::new(
                        format!("assignment:{}", run.assignment_id.as_str()),
                        "assignment",
                        format!("file:{}", resource.id.as_str()),
                    )
                    .map_err(|_| ServiceError::Unavailable)?,
                ],
                vec![],
            )
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        Ok(resource)
    }
}
pub(super) fn failure_kind(error: &ServiceError) -> &'static str {
    match error {
        ServiceError::Authentication(_) | ServiceError::Validation(_) => "denied",
        ServiceError::ApprovalRequired => "approval_required",
        _ => "unavailable",
    }
}
fn file_failure(
    run: &AssignmentRun,
    dialog: &RoleDialog,
    call: &ToolInvocation,
    reason: &str,
) -> FileOutcome {
    FileOutcome {
        assignment: run.assignment_id.clone(),
        worker: dialog.worker_id.clone(),
        invocation: call.clone(),
        status: ToolResultStatus::Failed,
        content: serde_json::json!({"outcome":reason}).to_string(),
    }
}
fn file_key(dialog: &RoleDialog, call: &ToolInvocation) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "file-{}-{}",
        dialog.worker_id.as_str(),
        call.tool_call_id.as_str()
    ))
}
async fn native_file(
    root: &std::path::Path,
    proposal: &FileProposal,
    scoped: Option<ironloom_worktrees::files::ScopedAction>,
) -> Result<String, ServiceError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let root = root.to_path_buf();
        let proposal = proposal.clone();
        tokio::task::spawn_blocking(move || {
            let files = ironloom_workers::files::Files::open(&root)
                .map_err(|_| ServiceError::Unavailable)?;
            match &*proposal {
                FileProposalData::Read { path } => {
                    files.read(path).map_err(|_| ServiceError::Unavailable)
                }
                _ => {
                    files
                        .apply(scoped.as_ref().ok_or(ServiceError::Unavailable)?)
                        .map_err(|_| ServiceError::Unavailable)?;
                    Ok(serde_json::json!({"outcome":"applied"}).to_string())
                }
            }
        })
        .await
        .map_err(|_| ServiceError::Unavailable)?
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (root, proposal, scoped);
        Err(ServiceError::Unavailable)
    }
}
