//! One durable assignment worktree; Git ownership is serialized by the installation project lock.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::{dispatch::DispatchLease, mutations::MutationState};
use ironloom_worktrees::{
    factory::AssignmentWorkspace, factory::AssignmentWorkspaceData, lifecycle::Workspace,
};

/// Durable original assignment-workspace provenance, shared only by sibling orchestration.
pub(super) const WORKSPACE_KIND: &str = "assignment_workspace";
/// Fixed workspace-creation journal operation required before source provenance is offered.
pub(super) const CREATE_WORKSPACE: &str = "workspace.create";

impl FactoryBackend {
    /// Creates or reattaches the one shared assignment worktree under current node/human/worker grants.
    /// The exact base and pending mutation commit before Git I/O. Recovery only attaches existing work.
    /// Missing, detached, foreign or uncertain work is retained and unavailable, never reset/recreated.
    pub fn assignment_workspace<'a>(
        &'a self,
        claim: &'a DispatchLease,
        worker: &'a WorkerId,
    ) -> BoxFuture<'a, Result<Workspace, ServiceError>> {
        Box::pin(async move {
            let run = stored_run(
                self.store
                    .get("assignment", &actor(claim.assignment_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &claim.assignment_id,
            )?;
            self.workspace_authority(claim, worker, &run).await?;
            let scope = workspace_scope(&run.project_id)?;
            let mutation = actor(&format!("workspace-{}", run.assignment_id.as_str()))?;
            let request = serde_json::json!({"assignment":run.assignment_id,"worker":worker,"fence":claim.fence});
            let mut batch = self.workspace_batch(&run, &scope, &request).await?;
            batch.require_dispatch(claim).await.map_err(database)?;
            let current = stored_run(
                batch
                    .get("assignment", &actor(run.assignment_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &run.assignment_id,
            )?;
            self.workspace_authority(claim, worker, &current).await?;
            let (binding, create) = match batch
                .get(WORKSPACE_KIND, &actor(run.assignment_id.as_str())?)
                .await
                .map_err(database)?
            {
                Some(record) => {
                    if record.project.as_ref() != Some(&run.project_id)
                        || record.assignment.as_ref() != Some(&run.assignment_id)
                    {
                        return Err(ServiceError::Unavailable);
                    }
                    (read::<AssignmentWorkspace>(record.body)?, false)
                }
                None => {
                    let revision = Workspace::repository_revision(
                        &self.infrastructure.projects_root,
                        &run.project_id,
                    )
                    .await
                    .map_err(|_| ServiceError::Unavailable)?;
                    let binding = AssignmentWorkspace::new(AssignmentWorkspaceData {
                        project_id: run.project_id.clone(),
                        assignment_id: run.assignment_id.clone(),
                        owner_node: claim.node_id.clone(),
                        branch: BranchName::new(format!(
                            "assignment/{}",
                            run.assignment_id.as_str()
                        ))
                        .map_err(|_| ServiceError::Unavailable)?,
                        base_revision: revision,
                        mutation_fence: claim.fence,
                    })
                    .map_err(ServiceError::Validation)?;
                    let body = value(&binding)?;
                    if !batch
                        .prepare_mutation(claim, &mutation, &actor(CREATE_WORKSPACE)?, &body)
                        .await
                        .map_err(database)?
                    {
                        return Err(ServiceError::Conflict);
                    }
                    batch
                        .put(
                            WORKSPACE_KIND,
                            &actor(run.assignment_id.as_str())?,
                            Some(&run.project_id),
                            Some(&actor(run.assignment_id.as_str())?),
                            None,
                            &body,
                        )
                        .await
                        .map_err(database)?;
                    (binding, true)
                }
            };
            if binding.project_id != run.project_id
                || binding.assignment_id != run.assignment_id
                || binding.owner_node != claim.node_id
                || binding.branch.as_str() != format!("assignment/{}", run.assignment_id.as_str())
            {
                return Err(ServiceError::Unavailable);
            }
            (*batch).commit(&value(&binding)?).await.map_err(database)?;
            // Hold the same project Git lock throughout native I/O; another assignment cannot race Git state.
            let mut batch = self.workspace_batch(&run, &scope, &request).await?;
            batch.require_dispatch(claim).await.map_err(database)?;
            let current = stored_run(
                batch
                    .get("assignment", &actor(run.assignment_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &run.assignment_id,
            )?;
            self.workspace_authority(claim, worker, &current).await?;
            let pending = self
                .store
                .mutation(&mutation)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            if pending.assignment_id != run.assignment_id
                || pending.operation.as_str() != CREATE_WORKSPACE
                || pending.body != value(&binding)?
            {
                return Err(ServiceError::Unavailable);
            }
            let result = if create {
                Workspace::open(
                    &self.infrastructure.projects_root,
                    &run.project_id,
                    &run.assignment_id,
                    &binding.base_revision,
                )
                .await
            } else {
                Workspace::attach(
                    &self.infrastructure.projects_root,
                    &run.project_id,
                    &run.assignment_id,
                    &binding.base_revision,
                )
                .await
            };
            match result {
                Ok(workspace) => {
                    if pending.state != MutationState::Applied {
                        if pending.fence != claim.fence {
                            return Err(ServiceError::Conflict);
                        }
                        let changed = batch
                            .observe_mutation(claim, &mutation, MutationState::Applied)
                            .await
                            .map_err(database)?;
                        if changed {
                            let changes = batch
                                .dispatch_changes(&claim.assignment_id)
                                .await
                                .map_err(database)?;
                            batch.append_changes(&changes).await.map_err(database)?;
                        }
                    }
                    (*batch).commit(&value(&binding)?).await.map_err(database)?;
                    Ok(workspace)
                }
                Err(_) => {
                    if matches!(
                        pending.state,
                        MutationState::Pending | MutationState::Uncertain
                    ) && pending.fence == claim.fence
                    {
                        let changed = batch
                            .observe_mutation(claim, &mutation, MutationState::Uncertain)
                            .await
                            .map_err(database)?;
                        if changed {
                            let changes = batch
                                .dispatch_changes(&claim.assignment_id)
                                .await
                                .map_err(database)?;
                            batch.append_changes(&changes).await.map_err(database)?;
                        }
                        (*batch).commit(&value(&binding)?).await.map_err(database)?;
                    }
                    Err(ServiceError::Unavailable)
                }
            }
        })
    }
    /// Attaches only the already recorded original worktree while the caller holds the project
    /// Git lock and original mutation-observer fence. This never creates or repairs native state.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn observe_assignment_workspace(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
    ) -> Result<Workspace, ServiceError> {
        batch
            .require_mutation_observer(claim)
            .await
            .map_err(database)?;
        if run.assignment_id != claim.assignment_id || run.project_id != claim.project_id {
            return Err(ServiceError::Conflict);
        }
        self.attach_recorded_workspace(batch, run, &claim.node_id)
            .await
    }

    /// Attaches immutable existing workspace provenance only after the caller establishes current
    /// View authority. The caller holds the project Git lock; no old source lease is adopted.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn attach_recorded_workspace(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        node: &NodeId,
    ) -> Result<Workspace, ServiceError> {
        let saved = batch
            .get(WORKSPACE_KIND, &actor(run.assignment_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if saved.project.as_ref() != Some(&run.project_id)
            || saved.assignment.as_ref() != Some(&run.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let binding: AssignmentWorkspace = read(saved.body)?;
        let original = self
            .store
            .mutation(&actor(&format!(
                "workspace-{}",
                run.assignment_id.as_str()
            ))?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if binding.project_id != run.project_id
            || binding.assignment_id != run.assignment_id
            || binding.owner_node != *node
            || run.owner_node != *node
            || binding.branch.as_str() != format!("assignment/{}", run.assignment_id.as_str())
            || original.assignment_id != binding.assignment_id
            || original.fence != binding.mutation_fence
            || original.operation.as_str() != CREATE_WORKSPACE
            || original.body != value(&binding)?
            || original.state != MutationState::Applied
        {
            return Err(ServiceError::Conflict);
        }
        Workspace::attach(
            &self.infrastructure.projects_root,
            &run.project_id,
            &run.assignment_id,
            &binding.base_revision,
        )
        .await
        .map_err(|_| ServiceError::Unavailable)
    }

    /// Reconciles only the original retained Git effect, even after claim expiry/uncertainty.
    /// It never creates a directory/branch, retries checkout, renews a lease or grants new dispatch.
    /// Missing, initializing, locked or falsely registered work retains its pending ownership.
    pub fn reconcile_assignment_workspace<'a>(
        &'a self,
        claim: &'a DispatchLease,
        worker: &'a WorkerId,
    ) -> BoxFuture<'a, Result<(), ServiceError>> {
        Box::pin(async move {
            let run = stored_run(
                self.store
                    .get("assignment", &actor(claim.assignment_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &claim.assignment_id,
            )?;
            self.workspace_worker_authority(claim, worker, &run).await?;
            let scope = workspace_scope(&run.project_id)?;
            let request = serde_json::json!({"assignment":run.assignment_id,"worker":worker,"fence":claim.fence,"observation_only":true});
            let mut batch = self.workspace_batch(&run, &scope, &request).await?;
            batch
                .require_mutation_observer(claim)
                .await
                .map_err(database)?;
            self.workspace_worker_authority(claim, worker, &run).await?;
            let record = batch
                .get(WORKSPACE_KIND, &actor(run.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            if record.project.as_ref() != Some(&run.project_id)
                || record.assignment.as_ref() != Some(&run.assignment_id)
            {
                return Err(ServiceError::Unavailable);
            }
            let binding: AssignmentWorkspace = read(record.body)?;
            let mutation = actor(&format!("workspace-{}", run.assignment_id.as_str()))?;
            let original = self
                .store
                .mutation(&mutation)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            if binding.project_id != run.project_id
                || binding.assignment_id != run.assignment_id
                || binding.owner_node != claim.node_id
                || binding.mutation_fence != claim.fence
                || binding.branch.as_str() != format!("assignment/{}", run.assignment_id.as_str())
                || original.assignment_id != run.assignment_id
                || original.fence != claim.fence
                || original.operation.as_str() != CREATE_WORKSPACE
                || original.body != value(&binding)?
                || original.state == MutationState::NotApplied
            {
                return Err(ServiceError::Conflict);
            }
            Workspace::attach(
                &self.infrastructure.projects_root,
                &run.project_id,
                &run.assignment_id,
                &binding.base_revision,
            )
            .await
            .map_err(|_| ServiceError::Unavailable)?;
            let changed = batch
                .observe_mutation(claim, &mutation, MutationState::Applied)
                .await
                .map_err(database)?;
            if changed {
                let changes = batch
                    .dispatch_changes(&claim.assignment_id)
                    .await
                    .map_err(database)?;
                batch.append_changes(&changes).await.map_err(database)?;
            }
            (*batch).commit(&value(&binding)?).await.map_err(database)?;
            Ok(())
        })
    }
    /// Rechecks current original assignment, worker and human authority before workspace changes.
    pub(super) async fn workspace_authority(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        run: &AssignmentRun,
    ) -> Result<(), ServiceError> {
        if run.pause_requested
            || !matches!(run.state, ExecutionState::Queued | ExecutionState::Running)
        {
            return Err(ServiceError::Conflict);
        }
        self.workspace_worker_authority(claim, worker, run).await
    }
    async fn workspace_worker_authority(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        run: &AssignmentRun,
    ) -> Result<(), ServiceError> {
        self.role_authority(claim, run).await?;
        let record = self
            .store
            .get("role_worker", &actor(worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if record.project.as_ref() != Some(&run.project_id)
            || record.assignment.as_ref() != Some(&run.assignment_id)
            || record.body.get("worker_id").and_then(Value::as_str) != Some(worker.as_str())
        {
            return Err(forbidden());
        }
        self.require_worker(
            &run.operator_id,
            worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await
    }
    /// Starts an owned project-Git operation under the existing installation scope lock.
    pub(super) async fn workspace_batch(
        &self,
        run: &AssignmentRun,
        scope: &ActorId,
        body: &Value,
    ) -> Result<Box<Batch>, ServiceError> {
        let command = CommandId::new(format!("workspace-{}", uuid::Uuid::new_v4()))
            .map_err(|_| ServiceError::Unavailable)?;
        match self
            .store
            .begin(&run.operator_id, &command, body, scope)
            .await
            .map_err(database)?
        {
            Operation::Write(batch) => Ok(batch),
            Operation::Replay(_) => Err(ServiceError::Unavailable),
        }
    }
}

/// One existing project Git serialization scope shared by workspaces and final source validation.
pub(super) fn workspace_scope(project: &ProjectId) -> Result<ActorId, ServiceError> {
    actor(&format!("project-git:{}", project.as_str()))
}
