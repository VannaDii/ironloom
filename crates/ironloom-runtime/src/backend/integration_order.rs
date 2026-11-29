//! Ordered integration derives destination and source provenance from an exact approved task.
//! Materialization, conflict repair and a final two-parent result remain separate owned effects.
use super::*;
use assignments::{AssignmentRun, stored_run};
use integration::BoundSourceCommit;
use ironloom_gates::factory::ReviewDecision;
use ironloom_storage::postgres::dispatch::DispatchLease;
use ironloom_worktrees::{
    factory::AssignmentWorkspace,
    merges::{
        ComputedMerge, MaterializedMerge, MergeCommit, MergeFinalization, MergePreparation,
        StagedMerge,
    },
};
use sha2::{Digest, Sha256};
use tasks::ApprovedTaskContext;

const INTEGRATION_KIND: &str = "assignment_integration";

/// Original read-only integration target, captured before the implementing worker's real request.
/// No field grants permission to merge, publish or skip current content and authority checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentIntegrationTarget {
    position: Counter,
    task: ApprovedTaskContext,
    source: BoundSourceCommit,
    review: AssignmentReviewResult,
    destination_head: ActorId,
}
impl AssignmentIntegrationTarget {
    /// One-based position in the exact human-approved integration order.
    pub fn position(&self) -> Counter {
        self.position
    }
    /// Actual original implementing worker; no worker identity is accepted from model arguments.
    pub fn worker(&self) -> &WorkerId {
        &self.task.worker
    }
    /// Original inspected destination and independent review bound before request preparation.
    pub fn review(&self) -> &AssignmentReviewResult {
        &self.review
    }
    /// Exact approved source assignment; the current assignment is always the destination.
    pub fn source_assignment(&self) -> &AssignmentId {
        &self.source.selection.source_assignment
    }
}
/// Observed materialization, including conflicts for a genuine scoped implementor decision.
/// It is never a completed integration step or a substitute for new combined gates and review.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentIntegrationMaterialization {
    operation: ActorId,
    target: AssignmentIntegrationTarget,
    native: MaterializedMerge,
}
impl AssignmentIntegrationMaterialization {
    /// Original approved step and selected immutable source record.
    pub fn target(&self) -> &AssignmentIntegrationTarget {
        &self.target
    }
    /// Native conflict paths; the service does not infer resolution from source markers.
    pub fn conflicts(&self) -> &[String] {
        self.native.conflicts()
    }
}
/// Exact observed final two-parent commit over independently validated combined source.
/// Current later use and remote publication remain independently authorized operations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentIntegrationResult {
    target: AssignmentIntegrationTarget,
    review: AssignmentReviewResult,
    native: MergeCommit,
}
impl AssignmentIntegrationResult {
    /// Exact original approved step, source selection and destination parent.
    pub fn target(&self) -> &AssignmentIntegrationTarget {
        &self.target
    }
    /// Actual local two-parent result; its existence does not authorize remote publication.
    pub fn commit(&self) -> &MergeCommit {
        &self.native
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntegrationRecord {
    target: AssignmentIntegrationTarget,
    message: String,
    original: MergePreparation,
    computed: Option<ComputedMerge>,
    materialized: Option<AssignmentIntegrationMaterialization>,
    finalization: Option<MergeFinalization>,
    staged: Option<StagedMerge>,
    result: Option<AssignmentIntegrationResult>,
}
impl FactoryBackend {
    /// Prepares only the next approved step for its actual task, with no native merge or journal
    /// effect. Earlier steps require exact observed two-parent results, never materialization alone.
    /// Missing or manually replaced source HEADs fail closed; older Applied commits remain history.
    pub async fn prepare_assignment_integration_target(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        review: &AssignmentReviewResult,
    ) -> Result<AssignmentIntegrationTarget, ServiceError> {
        if review.decision() != ReviewDecision::Approve {
            return Err(ServiceError::ApprovalRequired);
        }
        self.require_assignment_review_result(claim, review.target().root(), review)
            .await?;
        let mut batch = self.commit_batch(claim, worker).await?;
        let task = self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?;
        if &task.plan != review.target().plan() {
            return Err(ServiceError::Conflict);
        }
        self.require_validation_record(&mut batch, claim, &review.target().content())
            .await?;
        let run = integration_run(&mut batch, claim).await?;
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        let saved = batch
            .get(
                workspaces::WORKSPACE_KIND,
                &actor(claim.assignment_id.as_str())?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let binding: AssignmentWorkspace = read(saved.body)?;
        let mut expected_head = binding.base_revision.clone();
        for (index, selection) in task.plan.integration_order.iter().enumerate() {
            let position = Counter::new(
                u64::try_from(index)
                    .map_err(|_| ServiceError::Unavailable)?
                    .checked_add(1)
                    .ok_or(ServiceError::Unavailable)?,
            );
            let key = integration_key(claim, &task.plan, position)?;
            if let Some(saved) = batch.get(INTEGRATION_KIND, &key).await.map_err(database)? {
                let record = integration_record(saved, claim)?;
                let result = record.result.as_ref().ok_or(ServiceError::Conflict)?;
                if record.target.position != position
                    || record.target.task.plan != task.plan
                    || record.target.source.selection != *selection
                    || result.target != record.target
                    || result.native.destination() != &expected_head
                    || result.native.source() != record.target.source.commit.commit()
                {
                    return Err(ServiceError::Conflict);
                }
                workspace
                    .verify_merge_commit_object(
                        record.finalization.as_ref().ok_or(ServiceError::Conflict)?,
                        record.staged.as_ref().ok_or(ServiceError::Conflict)?,
                        &result.native,
                    )
                    .await
                    .map_err(merge_error)?;
                expected_head = result.native.commit().clone();
                continue;
            }
            if selection.task_id != task.task.task_id
                || workspace
                    .observed_revision()
                    .await
                    .map_err(integration::commit_error)?
                    != expected_head
            {
                return Err(ServiceError::Conflict);
            }
            let source = self
                .bound_source_commit(&mut batch, claim, &run, worker, selection)
                .await?;
            let target = AssignmentIntegrationTarget {
                position,
                task: task.clone(),
                source,
                review: review.clone(),
                destination_head: expected_head,
            };
            batch.require_dispatch(claim).await.map_err(database)?;
            (*batch)
                .commit(&serde_json::json!({"integration_target":key}))
                .await
                .map_err(database)?;
            self.require_assignment_integration_target(claim, worker, &target)
                .await?;
            return Ok(target);
        }
        Err(ServiceError::Conflict)
    }

    /// Rechecks the immutable prepared target without selecting a newer source record or review.
    /// A source HEAD change, relevant plan edit, revoked grant or resumed source invalidates it.
    pub async fn require_assignment_integration_target(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &AssignmentIntegrationTarget,
    ) -> Result<(), ServiceError> {
        if expected.worker() != worker {
            return Err(ServiceError::Conflict);
        }
        self.require_assignment_review_result(
            claim,
            expected.review.target().root(),
            &expected.review,
        )
        .await?;
        let mut batch = self.commit_batch(claim, worker).await?;
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != expected.task
        {
            return Err(ServiceError::Conflict);
        }
        let run = integration_run(&mut batch, claim).await?;
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        let index = expected
            .position
            .get()
            .checked_sub(1)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(ServiceError::Conflict)?;
        if expected.task.plan.integration_order.get(index) != Some(&expected.source.selection)
            || expected.source.selection.task_id != expected.task.task.task_id
            || expected.review.target().plan() != &expected.task.plan
        {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(
                workspaces::WORKSPACE_KIND,
                &actor(claim.assignment_id.as_str())?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let binding: AssignmentWorkspace = read(saved.body)?;
        let mut previous = binding.base_revision.clone();
        for (offset, selection) in expected.task.plan.integration_order[..index]
            .iter()
            .enumerate()
        {
            let position = Counter::new(
                u64::try_from(offset)
                    .map_err(|_| ServiceError::Unavailable)?
                    .checked_add(1)
                    .ok_or(ServiceError::Unavailable)?,
            );
            let key = integration_key(claim, &expected.task.plan, position)?;
            let record = integration_record(
                batch
                    .get(INTEGRATION_KIND, &key)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?,
                claim,
            )?;
            let result = record.result.as_ref().ok_or(ServiceError::Conflict)?;
            if record.target.position != position
                || record.target.task.plan != expected.task.plan
                || record.target.source.selection != *selection
                || result.target != record.target
                || result.native.destination() != &previous
                || result.native.source() != record.target.source.commit.commit()
            {
                return Err(ServiceError::Conflict);
            }
            workspace
                .verify_merge_commit_object(
                    record.finalization.as_ref().ok_or(ServiceError::Conflict)?,
                    record.staged.as_ref().ok_or(ServiceError::Conflict)?,
                    &result.native,
                )
                .await
                .map_err(merge_error)?;
            previous = result.native.commit().clone();
        }
        if previous != expected.destination_head {
            return Err(ServiceError::Conflict);
        }
        let key = integration_key(claim, &expected.task.plan, expected.position)?;
        if let Some(saved) = batch.get(INTEGRATION_KIND, &key).await.map_err(database)? {
            if integration_record(saved, claim)?.target != *expected {
                return Err(ServiceError::Conflict);
            }
        }
        if workspace
            .observed_revision()
            .await
            .map_err(integration::commit_error)?
            != expected.destination_head
            || self
                .bound_source_commit(&mut batch, claim, &run, worker, &expected.source.selection)
                .await?
                != expected.source
        {
            return Err(ServiceError::Conflict);
        }
        self.require_validation_record(&mut batch, claim, &expected.review.target().content())
            .await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"integration_position":expected.position}))
            .await
            .map_err(database)?;
        Ok(())
    }
}
fn integration_key(
    claim: &DispatchLease,
    plan: &ironloom_process_graph::factory::PlanRevision,
    position: Counter,
) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "integration-{}",
        hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                &claim.assignment_id,
                &claim.project_id,
                &plan.plan_id,
                plan.revision,
                &plan.content_hash,
                position,
            ))
            .map_err(|_| ServiceError::Unavailable)?
        ))
    ))
}
fn integration_record(
    saved: Record,
    claim: &DispatchLease,
) -> Result<IntegrationRecord, ServiceError> {
    if saved.project.as_ref() != Some(&claim.project_id)
        || saved.assignment.as_ref() != Some(&claim.assignment_id)
    {
        return Err(ServiceError::Conflict);
    }
    serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)
}
async fn integration_run(
    batch: &mut Batch,
    claim: &DispatchLease,
) -> Result<AssignmentRun, ServiceError> {
    stored_run(
        batch
            .get("assignment", &actor(claim.assignment_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?,
        &claim.assignment_id,
    )
}
fn merge_error(error: ironloom_worktrees::merges::MergeError) -> ServiceError {
    match error {
        ironloom_worktrees::merges::MergeError::Unavailable => ServiceError::Unavailable,
        _ => ServiceError::Conflict,
    }
}
