//! Source freeze orchestration; gate, reviewer and delivery authority remain separate operations.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_storage::postgres::{dispatch::DispatchLease, validation::SourceFreeze};

impl FactoryBackend {
    /// Freezes new assignment source writes immediately and reports whether old work has drained.
    /// Repeating this operation observes the same freeze revision; it never retries native effects.
    /// This does not grant gate, review, commit, publication, merge or deployment permission.
    pub async fn freeze_assignment_source(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<SourceFreeze, ServiceError> {
        let mut batch = self.source_validation_batch(claim, worker).await?;
        let frozen = batch.freeze_source(claim).await.map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"revision":frozen.revision}))
            .await
            .map_err(database)?;
        Ok(frozen)
    }

    /// Reopens editing for one exact drained freeze under current original assignment authority.
    /// The durable revision changes before writes become admissible, invalidating old result tokens.
    pub async fn resume_assignment_source(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        freeze_revision: u64,
    ) -> Result<SourceFreeze, ServiceError> {
        let mut batch = self.source_validation_batch(claim, worker).await?;
        let resumed = batch
            .resume_source(claim, freeze_revision)
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"revision":resumed.revision}))
            .await
            .map_err(database)?;
        Ok(resumed)
    }

    async fn source_validation_batch(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<Box<Batch>, ServiceError> {
        // Reuse the owning worktree lifecycle; a freeze never invents an unattached source tree.
        let _workspace = self.assignment_workspace(claim, worker).await?;
        let id = actor(claim.assignment_id.as_str())?;
        let run = stored_run(
            self.store
                .get("assignment", &id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.workspace_authority(claim, worker, &run).await?;
        let scope = workspaces::workspace_scope(&run.project_id)?;
        let request =
            serde_json::json!({"assignment":run.assignment_id,"worker":worker,"fence":claim.fence});
        let mut batch = self.workspace_batch(&run, &scope, &request).await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        let current: AssignmentRun = stored_run(
            batch
                .get("assignment", &id)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.workspace_authority(claim, worker, &current).await?;
        if !batch
            .session_active(&current.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        Ok(batch)
    }
}
