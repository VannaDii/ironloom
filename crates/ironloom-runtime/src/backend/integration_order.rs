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
use tracing::{Instrument, instrument::WithSubscriber};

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
    finalization_request: Option<FinalizationRequest>,
    finalization: Option<MergeFinalization>,
    staged: Option<StagedMerge>,
    result: Option<AssignmentIntegrationResult>,
}
/// Ephemeral continuation of existing ordered effects; all durable state stays in original records.
pub(super) enum DeliveryIntegration {
    Complete,
    Revalidate,
    Boundary(AssignmentProgress),
}
impl FactoryBackend {
    async fn drive_delivery_materialization(
        self: &Arc<Self>,
        claim: &DispatchLease,
        worker: &WorkerId,
        operation: &ActorId,
        providers: &roles::RoleProviders,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<Option<AssignmentProgress>> {
        loop {
            owner.require_active()?;
            if let Some(saved) = self
                .store
                .get(INTEGRATION_KIND, operation)
                .await
                .map_err(database)?
            {
                let saved = integration_record(saved, claim)?;
                if saved.target.worker() != worker {
                    return Err(ServiceError::Conflict.into());
                }
                if saved.materialized.is_some() {
                    return Ok(None);
                }
            }
            if self.reconcile_control_boundary(claim).await?.is_some() {
                return Ok(Some(AssignmentProgress::Controlled));
            }
            // Each iteration consumes a real role/provider/tool transition. Once its original
            // materialization is observed, validate the new source before requesting further Git work.
            match self
                .clone()
                .advance_role_with(
                    claim.clone(),
                    worker.clone(),
                    roles::RoleProviders {
                        adapters: providers.adapters.clone(),
                        configured: providers.configured,
                    },
                )
                .await?
            {
                RoleStep::Response(response) if response.calls.is_empty() => {
                    return Err(ServiceError::Conflict.into());
                }
                RoleStep::Response(_) | RoleStep::Progress => {}
                RoleStep::Waiting => return Ok(Some(AssignmentProgress::WaitingForHuman)),
                RoleStep::Completed(_) | RoleStep::Delegated(_) => {
                    return Err(ServiceError::Conflict.into());
                }
            }
        }
    }
    /// Drives the approved finite order through original implementor decisions, never Git judgment.
    pub(super) async fn continue_delivery_integrations(
        self: &Arc<Self>,
        claim: &DispatchLease,
        review: &AssignmentReviewResult,
        providers: &roles::RoleProviders,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<DeliveryIntegration> {
        let plan = review.target().plan();
        for (index, selection) in plan.integration_order.iter().enumerate() {
            owner.require_active()?;
            let position = Counter::new(
                u64::try_from(index)
                    .map_err(|_| ServiceError::Unavailable)?
                    .checked_add(1)
                    .ok_or(ServiceError::Unavailable)?,
            );
            let key = integration_key(claim, plan, position)?;
            let task = self
                .existing_delivery_task(claim, review.target().root(), plan, &selection.task_id)
                .await?;
            let mut record = self
                .store
                .get(INTEGRATION_KIND, &key)
                .await
                .map_err(database)?
                .map(|saved| integration_record(saved, claim).map(Box::new))
                .transpose()?;
            if let Some(saved) = &record {
                if saved.target.task != task
                    || saved.target.source.selection != *selection
                    || saved.target.position != position
                {
                    return Err(ServiceError::Conflict.into());
                }
                if let Some(result) = &saved.result {
                    let mut batch = self.commit_batch(claim, &task.worker).await?;
                    let run = integration_run(&mut batch, claim).await?;
                    let workspace = self
                        .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
                        .await?;
                    workspace
                        .verify_merge_in_history(
                            saved.finalization.as_ref().ok_or(ServiceError::Conflict)?,
                            saved.staged.as_ref().ok_or(ServiceError::Conflict)?,
                            &result.native,
                        )
                        .await
                        .map_err(merge_error)?;
                    continue;
                }
            } else {
                let target = Box::pin(self.prepare_assignment_integration_target(
                    claim,
                    &task.worker,
                    review,
                ))
                .await?;
                if target.position() != position {
                    return Err(ServiceError::Conflict.into());
                }
                Box::pin(self.prepare_assignment_integration_round(claim, &task.worker, &target))
                    .await?;
            }
            if record
                .as_ref()
                .is_none_or(|saved| saved.materialized.is_none())
            {
                if let Some(boundary) = self
                    .drive_delivery_materialization(claim, &task.worker, &key, providers, owner)
                    .await?
                {
                    return Ok(DeliveryIntegration::Boundary(boundary));
                }
                record = Some(Box::new(integration_record(
                    self.store
                        .get(INTEGRATION_KIND, &key)
                        .await
                        .map_err(database)?
                        .ok_or(ServiceError::Conflict)?,
                    claim,
                )?));
            }
            let record = record.ok_or(ServiceError::Conflict)?;
            let materialized = record.materialized.as_ref().ok_or(ServiceError::Conflict)?;
            if materialized.target != record.target {
                return Err(ServiceError::Conflict.into());
            }
            if !materialized.conflicts().is_empty() {
                let current = self
                    .assignment_commit_round(claim, &task.worker)
                    .await?
                    .ok_or(ServiceError::Conflict)?;
                let repaired = current.repair_materialization() == Some(materialized)
                    && self.delivery_round_completed(claim, &current).await?;
                if !repaired {
                    Box::pin(self.prepare_assignment_integration_repair_round(
                        claim,
                        &task.worker,
                        materialized,
                    ))
                    .await?;
                    match self
                        .drive_finalization_role(claim, &task.worker, providers, owner)
                        .await?
                    {
                        AssignmentProgress::RoleWorkFinished(_) => {
                            return Ok(DeliveryIntegration::Revalidate);
                        }
                        boundary => return Ok(DeliveryIntegration::Boundary(boundary)),
                    }
                }
            }
            if materialized.target.review() == review {
                return Ok(DeliveryIntegration::Revalidate);
            }
            self.require_assignment_review_result(claim, review.target().root(), review)
                .await?;
            let current = self.assignment_commit_round(claim, &task.worker).await?;
            if current.as_ref().is_none_or(|round| {
                round.integration_materialization() != Some(materialized)
                    || round.review() != review
            }) {
                Box::pin(self.prepare_assignment_integration_finalization_round(
                    claim,
                    &task.worker,
                    materialized,
                    review,
                ))
                .await?;
            }
            match self
                .drive_finalization_role(claim, &task.worker, providers, owner)
                .await?
            {
                AssignmentProgress::RoleWorkFinished(_) => {}
                boundary => return Ok(DeliveryIntegration::Boundary(boundary)),
            }
            let finished = Box::new(integration_record(
                self.store
                    .get(INTEGRATION_KIND, &key)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?,
                claim,
            )?);
            let result = finished.result.as_ref().ok_or(ServiceError::Conflict)?;
            Box::pin(self.require_assignment_integration_result(claim, &task.worker, result))
                .await?;
        }
        // Source-changing materialization can complete before the finalization stage CAS on
        // caller loss. Re-enter the same validation pipeline rather than reuse its old opinion.
        if !plan.integration_order.is_empty() {
            match self
                .require_assignment_review_result(claim, review.target().root(), review)
                .await
            {
                Ok(()) => {}
                Err(ServiceError::Conflict | ServiceError::ApprovalRequired) => {
                    return Ok(DeliveryIntegration::Revalidate);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(DeliveryIntegration::Complete)
    }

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
                self.require_integration_source_view(&run, worker, &selection.source_assignment)
                    .await?;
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
            self.require_integration_source_view(&run, worker, &selection.source_assignment)
                .await?;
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
        if let Some(saved) = batch.get(INTEGRATION_KIND, &key).await.map_err(database)?
            && integration_record(saved, claim)?.target != *expected
        {
            return Err(ServiceError::Conflict);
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
    let record: IntegrationRecord =
        serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
    validation::Validate::validate(&record.target.task).map_err(ServiceError::Validation)?;
    let target = &record.target;
    let index = target
        .position
        .get()
        .checked_sub(1)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or(ServiceError::Conflict)?;
    if target.task.plan.project_id != claim.project_id
        || target.review.target().content().content.assignment_id != claim.assignment_id
        || target.review.decision() != ReviewDecision::Approve
        || target.review.target().plan() != &target.task.plan
        || target.task.plan.integration_order.get(index) != Some(&target.source.selection)
        || target.source.selection.task_id != target.task.task.task_id
        || record.materialized.as_ref().is_some_and(|materialized| {
            materialized.target != *target
                || integration_key(claim, &target.task.plan, target.position)
                    .ok()
                    .as_ref()
                    != Some(&materialized.operation)
        })
        || record.finalization_request.is_some() != record.finalization.is_some()
        || record.finalization.is_some() && record.materialized.is_none()
        || record.staged.is_some() && record.finalization.is_none()
        || record.result.as_ref().is_some_and(|result| {
            record.staged.is_none()
                || result.target != *target
                || result.native.destination() != &target.destination_head
                || result.native.source() != target.source.commit.commit()
                || record.finalization_request.as_ref().is_none_or(|request| {
                    request.review != result.review
                        || request.review.decision() != ReviewDecision::Approve
                        || request.review.target().plan() != &target.task.plan
                })
        })
    {
        return Err(ServiceError::Conflict);
    }
    Ok(record)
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

const MATERIALIZE_OPERATION: &str = "source.integrate";
/// Workflow rejection requires a serialized observation that no original effect was admitted.
pub(super) enum IntegrationEffect<T> {
    Applied(T),
    Rejected,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinalizationRequest {
    review: AssignmentReviewResult,
    paths: Vec<String>,
    message: String,
}
impl IntegrationRecord {
    fn materialization_inputs(&self) -> Result<Value, ServiceError> {
        Ok(
            serde_json::json!({"target":self.target,"message":self.message,"original":self.original}),
        )
    }
    fn finalization_inputs(&self) -> Result<Value, ServiceError> {
        Ok(
            serde_json::json!({"target":self.target,"materialized":self.materialized,"request":self.finalization_request,"original":self.finalization}),
        )
    }
}
impl FactoryBackend {
    /// Starts only the original approved integration target. Admission atomically invalidates its
    /// drained freeze, journals exact inputs and acquires actual task paths before source effects.
    /// Caller loss never abandons the owned continuation; pending retries never merge a second time.
    pub(super) async fn materialize_assignment_integration_effect(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        target: AssignmentIntegrationTarget,
        message: String,
        call: ToolCallId,
    ) -> Result<IntegrationEffect<AssignmentIntegrationMaterialization>, ServiceError> {
        match self
            .clone()
            .materialize_integration_for_call(
                claim.clone(),
                worker.clone(),
                target.clone(),
                message,
                Some(call),
            )
            .await
        {
            Ok(result) => Ok(IntegrationEffect::Applied(result)),
            Err(error) => {
                if matches!(
                    error,
                    ServiceError::Conflict | ServiceError::ApprovalRequired
                ) && self
                    .integration_effect_unadmitted(&claim, &worker, &target, None)
                    .await?
                {
                    Ok(IntegrationEffect::Rejected)
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(super) async fn finalize_assignment_integration_effect(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        materialized: AssignmentIntegrationMaterialization,
        review: AssignmentReviewResult,
        content: (Vec<String>, String),
        call: ToolCallId,
    ) -> Result<IntegrationEffect<AssignmentIntegrationResult>, ServiceError> {
        let (paths, message) = content;
        let request = FinalizationRequest {
            review: review.clone(),
            paths: paths.clone(),
            message: message.clone(),
        };
        match self
            .clone()
            .finalize_integration_for_call(
                claim.clone(),
                worker.clone(),
                materialized.clone(),
                review,
                (paths, message),
                Some(call),
            )
            .await
        {
            Ok(result) => Ok(IntegrationEffect::Applied(result)),
            Err(error) => {
                if matches!(
                    error,
                    ServiceError::Conflict | ServiceError::ApprovalRequired
                ) && self
                    .integration_effect_unadmitted(
                        &claim,
                        &worker,
                        &materialized.target,
                        Some((&materialized, &request)),
                    )
                    .await?
                {
                    Ok(IntegrationEffect::Rejected)
                } else {
                    Err(error)
                }
            }
        }
    }

    // Admission and this observation use the same project/config/dispatch locks. An error alone
    // never proves that native work did not start; retained records always prohibit conversion.
    async fn integration_effect_unadmitted(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        target: &AssignmentIntegrationTarget,
        finalization: Option<(&AssignmentIntegrationMaterialization, &FinalizationRequest)>,
    ) -> Result<bool, ServiceError> {
        let mut batch = self.commit_batch(claim, worker).await?;
        self.integration_effect_unadmitted_in_batch(
            &mut batch,
            claim,
            worker,
            target,
            finalization.map(|(materialized, request)| {
                (
                    materialized,
                    &request.review,
                    request.paths.as_slice(),
                    request.message.as_str(),
                )
            }),
        )
        .await
    }

    // The caller retains conversation/project/config/dispatch locks through Failed persistence.
    pub(super) async fn integration_effect_unadmitted_in_batch(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        target: &AssignmentIntegrationTarget,
        finalization: Option<(
            &AssignmentIntegrationMaterialization,
            &AssignmentReviewResult,
            &[String],
            &str,
        )>,
    ) -> Result<bool, ServiceError> {
        if self
            .require_current_assignment_task(batch, claim, worker)
            .await?
            != target.task
        {
            return Err(ServiceError::Conflict);
        }
        let key = integration_key(claim, &target.task.plan, target.position)?;
        let saved = batch.get(INTEGRATION_KIND, &key).await.map_err(database)?;
        let operation = if let Some((materialized, review, paths, message)) = finalization {
            let Some(saved) = saved else {
                return Ok(false);
            };
            let record = integration_record(saved, claim)?;
            if record.target != *target
                || record.materialized.as_ref() != Some(materialized)
                || record.finalization_request.is_some()
                || record.finalization.is_some()
                || record.staged.is_some()
                || record.result.is_some()
            {
                return Ok(false);
            }
            finalization_key(
                &key,
                &FinalizationRequest {
                    review: review.clone(),
                    paths: paths.to_vec(),
                    message: message.to_owned(),
                },
            )?
        } else {
            if saved.is_some() {
                return Ok(false);
            }
            key
        };
        Ok(self
            .store
            .mutation(&operation)
            .await
            .map_err(database)?
            .is_none())
    }

    /// Starts only the original approved integration target. Admission atomically invalidates its
    /// drained freeze, journals exact inputs and acquires actual task paths before source effects.
    /// Caller loss never abandons the owned continuation; pending retries never merge a second time.
    pub async fn materialize_assignment_integration(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        target: AssignmentIntegrationTarget,
        message: String,
    ) -> Result<AssignmentIntegrationMaterialization, ServiceError> {
        self.materialize_integration_for_call(claim, worker, target, message, None)
            .await
    }
    async fn materialize_integration_for_call(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        target: AssignmentIntegrationTarget,
        message: String,
        call: Option<ToolCallId>,
    ) -> Result<AssignmentIntegrationMaterialization, ServiceError> {
        tokio::spawn(
            async move {
                let owner = self.owner_leases.acquire(&self.store, &claim).await?;
                let result = self
                    .materialize_integration_owned(
                        &claim,
                        &worker,
                        &target,
                        message,
                        call.as_ref(),
                        &owner.watch(),
                    )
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
    async fn materialize_integration_owned(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        target: &AssignmentIntegrationTarget,
        message: String,
        call: Option<&ToolCallId>,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<AssignmentIntegrationMaterialization, ServiceError> {
        owner.require_active()?;
        let key = integration_key(claim, &target.task.plan, target.position)?;
        // A repeated admitted operation is observed, never silently re-prepared or re-applied.
        if let Some(saved) = self
            .store
            .get(INTEGRATION_KIND, &key)
            .await
            .map_err(database)?
        {
            let record = integration_record(saved, claim)?;
            if record.target != *target || record.message != message {
                return Err(ServiceError::Conflict);
            }
            let observed = record.materialized.ok_or(ServiceError::Conflict)?;
            self.require_assignment_integration_materialization(claim, worker, &observed)
                .await?;
            return Ok(observed);
        }
        self.require_assignment_integration_target(claim, worker, target)
            .await?;
        let (run, dialog) = self
            .role_dialog(
                claim,
                worker,
                &target.task.task.role_id,
                &target.task.task.brief,
            )
            .await?;
        let mut batch = self.commit_batch(claim, worker).await?;
        if let Some(call) = call {
            self.require_unresolved_integration_call(&mut batch, claim, worker, call)
                .await?;
        }
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != target.task
        {
            return Err(ServiceError::Conflict);
        }
        self.require_validation_record(&mut batch, claim, &target.review.target().content())
            .await?;
        self.require_assignment_review_record(
            &mut batch,
            claim,
            target.review.target().root(),
            &target.review,
        )
        .await?;
        let scope = self
            .approved_role_paths(
                &mut batch,
                &run,
                &dialog,
                ironloom_supervisor::tools::WORKSPACE_WRITE_PERMISSION,
            )
            .await?;
        if scope.write_files != target.task.task.write_files
            || scope.write_directories != target.task.task.write_directories
        {
            return Err(ServiceError::Conflict);
        }
        if self
            .bound_source_commit(&mut batch, claim, &run, worker, &target.source.selection)
            .await?
            != target.source
        {
            return Err(ServiceError::Conflict);
        }
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        let original = workspace
            .inspect_merge(
                target
                    .task
                    .plan
                    .git_identity
                    .as_ref()
                    .ok_or(ServiceError::ApprovalRequired)?,
                target.source.commit.commit(),
                &target.destination_head,
                &target.review.target().content().content.source_digest,
                &scope,
                &message,
            )
            .await
            .map_err(merge_error)?;
        let record = IntegrationRecord {
            target: target.clone(),
            message,
            original,
            computed: None,
            materialized: None,
            finalization_request: None,
            finalization: None,
            staged: None,
            result: None,
        };
        // Source mutation admission and the freeze transition use the same existing dispatch lock.
        batch
            .resume_source(claim, target.review.target().content().freeze_revision)
            .await
            .map_err(database)?;
        owner.require_active()?;
        if !batch
            .prepare_mutation(
                claim,
                &key,
                &actor(MATERIALIZE_OPERATION)?,
                &record.materialization_inputs()?,
            )
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Conflict);
        }
        let paths = integration_paths(&scope)?;
        batch
            .acquire_paths(
                claim,
                worker,
                &ironloom_storage::postgres::paths::PathOperation::Mutation(key.clone()),
                &paths,
            )
            .await
            .map_err(database)?;
        put_integration(&mut batch, claim, &key, None, &record).await?;
        batch
            .append_changes(&[ChangeInput {
                scope: ChangeScope::Assignment(claim.assignment_id.clone()),
                change: Change::StateChanged {},
            }])
            .await
            .map_err(database)?;
        if let Some(call) = call {
            self.require_unresolved_integration_call(&mut batch, claim, worker, call)
                .await?;
        }
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != target.task
        {
            return Err(ServiceError::Conflict);
        }
        self.workspace_authority(claim, worker, &run).await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        owner.require_active()?;
        (*batch)
            .commit(&serde_json::json!({"integration":key,"prepared":true}))
            .await
            .map_err(database)?;
        let native = self
            .continue_integration_materialization(claim, worker, &key, &workspace, record, owner)
            .await;
        if native.is_err() {
            self.mark_integration_uncertain(claim, &key).await?;
        }
        native
    }
    async fn continue_integration_materialization(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        key: &ActorId,
        workspace: &ironloom_worktrees::lifecycle::Workspace,
        mut record: IntegrationRecord,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<AssignmentIntegrationMaterialization, ServiceError> {
        let (mut batch, revision) = self
            .integration_materialization_boundary(claim, worker, key, &record)
            .await?;
        owner.require_active()?;
        let computed = workspace
            .compute_merge(&record.original)
            .await
            .map_err(merge_error)?;
        self.require_commit_paths(
            &integration_run(&mut batch, claim).await?,
            worker,
            computed.paths(),
        )
        .await?;
        record.computed = Some(computed);
        put_integration(&mut batch, claim, key, Some(revision), &record).await?;
        (*batch)
            .commit(&serde_json::json!({"integration":key,"computed":true}))
            .await
            .map_err(database)?;
        let (mut batch, revision) = self
            .integration_materialization_boundary(claim, worker, key, &record)
            .await?;
        owner.require_active()?;
        let observed = workspace
            .materialize_merge(record.computed.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(merge_error)?;
        let result = AssignmentIntegrationMaterialization {
            operation: key.clone(),
            target: record.target.clone(),
            native: observed,
        };
        record.materialized = Some(result.clone());
        // Persist actual physical observation before checking current delivery rights.
        batch
            .observe_mutation(
                claim,
                key,
                ironloom_storage::postgres::mutations::MutationState::Applied,
            )
            .await
            .map_err(database)?;
        batch
            .release_paths(
                claim,
                &ironloom_storage::postgres::paths::PathOperation::Mutation(key.clone()),
            )
            .await
            .map_err(database)?;
        put_integration(&mut batch, claim, key, Some(revision), &record).await?;
        let changes = batch
            .dispatch_changes(&claim.assignment_id)
            .await
            .map_err(database)?;
        batch.append_changes(&changes).await.map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"integration":key,"materialized":true}))
            .await
            .map_err(database)?;
        self.require_assignment_integration_materialization(claim, worker, &result)
            .await?;
        Ok(result)
    }
    async fn integration_materialization_boundary(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        key: &ActorId,
        expected: &IntegrationRecord,
    ) -> Result<(Box<Batch>, u64), ServiceError> {
        let mut batch = self.commit_batch(claim, worker).await?;
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != expected.target.task
        {
            return Err(ServiceError::Conflict);
        }
        batch
            .require_source_mutable(claim)
            .await
            .map_err(database)?;
        let saved = batch
            .get(INTEGRATION_KIND, key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let record = integration_record(saved, claim)?;
        if value(&record)? != value(expected)? {
            return Err(ServiceError::Conflict);
        }
        let mutation = self
            .store
            .mutation(key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if mutation.assignment_id != claim.assignment_id
            || mutation.fence != claim.fence
            || mutation.operation.as_str() != MATERIALIZE_OPERATION
            || mutation.state != ironloom_storage::postgres::mutations::MutationState::Pending
            || mutation.body != expected.materialization_inputs()?
        {
            return Err(ServiceError::Conflict);
        }
        let run = integration_run(&mut batch, claim).await?;
        if self
            .bound_source_commit(
                &mut batch,
                claim,
                &run,
                worker,
                &expected.target.source.selection,
            )
            .await?
            != expected.target.source
        {
            return Err(ServiceError::Conflict);
        }
        if let Some(computed) = &expected.computed {
            self.require_commit_paths(&run, worker, computed.paths())
                .await?;
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        Ok((batch, revision))
    }
    /// Checks actual saved materialization without treating it as completed integration or approval.
    /// Scoped repair may change source afterward; it must obtain fresh combined gates and review.
    pub async fn require_assignment_integration_materialization(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &AssignmentIntegrationMaterialization,
    ) -> Result<(), ServiceError> {
        let mut batch = self.commit_batch(claim, worker).await?;
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != expected.target.task
        {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(INTEGRATION_KIND, &expected.operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = integration_record(saved, claim)?;
        if record.materialized.as_ref() != Some(expected) {
            return Err(ServiceError::Conflict);
        }
        if let Some(result) = &record.result {
            let result = result.clone();
            drop(batch);
            return self
                .require_assignment_integration_result(claim, worker, &result)
                .await;
        }
        self.require_integration_materialization_record(&mut batch, claim, worker, expected)
            .await?;
        let run = integration_run(&mut batch, claim).await?;
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        if workspace
            .observed_revision()
            .await
            .map_err(integration::commit_error)?
            != expected.target.destination_head
            || self
                .bound_source_commit(
                    &mut batch,
                    claim,
                    &run,
                    worker,
                    &expected.target.source.selection,
                )
                .await?
                != expected.target.source
        {
            return Err(ServiceError::Conflict);
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"integration":expected.operation,"materialized":true}))
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Rechecks only the exact saved materialization under the caller's existing authority locks.
    /// This performs no filesystem observation or lock acquisition and grants no new source scope.
    pub(super) async fn require_integration_materialization_record(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &AssignmentIntegrationMaterialization,
    ) -> Result<(), ServiceError> {
        if self
            .require_current_assignment_task(batch, claim, worker)
            .await?
            != expected.target.task
            || integration_key(claim, &expected.target.task.plan, expected.target.position)?
                != expected.operation
        {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(INTEGRATION_KIND, &expected.operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = integration_record(saved, claim)?;
        if record.materialized.as_ref() != Some(expected) || record.result.is_some() {
            return Err(ServiceError::Conflict);
        }
        let mutation = self
            .store
            .mutation(&expected.operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if mutation.assignment_id != claim.assignment_id
            || mutation.fence != claim.fence
            || mutation.operation.as_str() != MATERIALIZE_OPERATION
            || mutation.state != ironloom_storage::postgres::mutations::MutationState::Applied
            || mutation.body != record.materialization_inputs()?
        {
            return Err(ServiceError::Conflict);
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        Ok(())
    }
    async fn integration_observation_batch(
        &self,
        claim: &DispatchLease,
    ) -> Result<Box<Batch>, ServiceError> {
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let mut batch = self
            .workspace_batch(
                &run,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
                &serde_json::json!({"integration_observation":claim.assignment_id}),
            )
            .await?;
        batch
            .lock_source_commit_scope(&workspaces::workspace_scope(&run.project_id)?)
            .await
            .map_err(database)?;
        batch
            .require_mutation_observer(claim)
            .await
            .map_err(database)?;
        Ok(batch)
    }
    async fn mark_integration_uncertain(
        &self,
        claim: &DispatchLease,
        operation: &ActorId,
    ) -> Result<(), ServiceError> {
        let mut batch = self.integration_observation_batch(claim).await?;
        let mutation = self
            .store
            .mutation(operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if mutation.state == ironloom_storage::postgres::mutations::MutationState::Pending {
            batch
                .observe_mutation(
                    claim,
                    operation,
                    ironloom_storage::postgres::mutations::MutationState::Uncertain,
                )
                .await
                .map_err(database)?;
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch)
            .commit(&serde_json::json!({"integration":operation,"uncertain":true}))
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Observes only the original computed materialization after interruption or authority expiry.
    /// Missing/partial source never means NotApplied and never authorizes a second native merge.
    pub async fn reconcile_assignment_integration_materialization(
        &self,
        claim: &DispatchLease,
        expected: &AssignmentIntegrationTarget,
    ) -> Result<(), ServiceError> {
        let operation = integration_key(claim, &expected.task.plan, expected.position)?;
        let mut batch = self.integration_observation_batch(claim).await?;
        let saved = batch
            .get(INTEGRATION_KIND, &operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let mut record = integration_record(saved, claim)?;
        if record.target != *expected {
            return Err(ServiceError::Conflict);
        }
        let mutation = self
            .store
            .mutation(&operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if mutation.assignment_id != claim.assignment_id
            || mutation.fence != claim.fence
            || mutation.operation.as_str() != MATERIALIZE_OPERATION
            || mutation.body != record.materialization_inputs()?
        {
            return Err(ServiceError::Conflict);
        }
        let run = integration_run(&mut batch, claim).await?;
        let workspace = self
            .observe_assignment_workspace(&mut batch, claim, &run)
            .await?;
        let native = workspace
            .observe_materialized_merge(record.computed.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(merge_error)?;
        let result = AssignmentIntegrationMaterialization {
            operation: operation.clone(),
            target: expected.clone(),
            native,
        };
        if record
            .materialized
            .as_ref()
            .is_some_and(|old| old != &result)
        {
            return Err(ServiceError::Conflict);
        }
        let record_changed = record.materialized.is_none();
        record.materialized = Some(result);
        let mut changed = batch
            .observe_mutation(
                claim,
                &operation,
                ironloom_storage::postgres::mutations::MutationState::Applied,
            )
            .await
            .map_err(database)?;
        changed |= batch
            .release_paths(
                claim,
                &ironloom_storage::postgres::paths::PathOperation::Mutation(operation.clone()),
            )
            .await
            .map_err(database)?;
        if record_changed {
            put_integration(&mut batch, claim, &operation, Some(revision), &record).await?;
        }
        if changed || record_changed {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch)
            .commit(&serde_json::json!({"integration":operation,"observed":true}))
            .await
            .map_err(database)?;
        Ok(())
    }
}
fn integration_paths(
    scope: &ironloom_worktrees::factory::WorkerPaths,
) -> Result<Vec<ironloom_storage::postgres::paths::PathAccess>, ServiceError> {
    use ironloom_storage::postgres::paths::{PathAccess, PathArea};
    scope
        .write_files
        .iter()
        .map(|path| PathAccess::new(PathArea::Workspace, path.clone(), false))
        .chain(
            scope
                .write_directories
                .iter()
                .map(|path| PathAccess::new(PathArea::Workspace, path.clone(), true)),
        )
        .collect::<Result<Vec<_>, _>>()
        .map_err(database)
}
async fn put_integration(
    batch: &mut Batch,
    claim: &DispatchLease,
    operation: &ActorId,
    revision: Option<u64>,
    record: &IntegrationRecord,
) -> Result<(), ServiceError> {
    batch
        .put(
            INTEGRATION_KIND,
            operation,
            Some(&claim.project_id),
            Some(&actor(claim.assignment_id.as_str())?),
            revision,
            &value(record)?,
        )
        .await
        .map_err(database)?;
    Ok(())
}

impl FactoryBackend {
    /// Finalizes only a saved materialization and fresh independently reviewed combined content.
    /// Exact paths, original parents, tree/index and identity commit before native staging. Caller
    /// loss cannot abandon the owned operation; uncertainty never permits blind stage/ref retries.
    pub async fn finalize_assignment_integration(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        materialized: AssignmentIntegrationMaterialization,
        review: AssignmentReviewResult,
        paths: Vec<String>,
        message: String,
    ) -> Result<AssignmentIntegrationResult, ServiceError> {
        self.finalize_integration_for_call(
            claim,
            worker,
            materialized,
            review,
            (paths, message),
            None,
        )
        .await
    }
    async fn finalize_integration_for_call(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        materialized: AssignmentIntegrationMaterialization,
        review: AssignmentReviewResult,
        content: (Vec<String>, String),
        call: Option<ToolCallId>,
    ) -> Result<AssignmentIntegrationResult, ServiceError> {
        let (paths, message) = content;
        tokio::spawn(
            async move {
                let owner = self.owner_leases.acquire(&self.store, &claim).await?;
                let result = self
                    .finalize_integration_owned(
                        &claim,
                        &worker,
                        &materialized,
                        FinalizationRequest {
                            review,
                            paths,
                            message,
                        },
                        call.as_ref(),
                        &owner.watch(),
                    )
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
    async fn finalize_integration_owned(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        materialized: &AssignmentIntegrationMaterialization,
        request: FinalizationRequest,
        call: Option<&ToolCallId>,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<AssignmentIntegrationResult, ServiceError> {
        owner.require_active()?;
        if request.review.decision() != ReviewDecision::Approve
            || request.review.target().plan() != &materialized.target.task.plan
        {
            return Err(ServiceError::ApprovalRequired);
        }
        if let Some(saved) = self
            .store
            .get(INTEGRATION_KIND, &materialized.operation)
            .await
            .map_err(database)?
        {
            let record = integration_record(saved, claim)?;
            if let Some(original) = &record.finalization_request {
                if original != &request || record.materialized.as_ref() != Some(materialized) {
                    return Err(ServiceError::Conflict);
                }
                let result = record.result.ok_or(ServiceError::Conflict)?;
                self.require_assignment_integration_result(claim, worker, &result)
                    .await?;
                return Ok(result);
            }
        }
        self.require_assignment_integration_materialization(claim, worker, materialized)
            .await?;
        self.require_assignment_review_result(
            claim,
            request.review.target().root(),
            &request.review,
        )
        .await?;
        let operation = finalization_key(&materialized.operation, &request)?;
        let mut batch = self.commit_batch(claim, worker).await?;
        if let Some(call) = call {
            self.require_unresolved_integration_call(&mut batch, claim, worker, call)
                .await?;
        }
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != materialized.target.task
        {
            return Err(ServiceError::Conflict);
        }
        self.require_validation_record(&mut batch, claim, &request.review.target().content())
            .await?;
        let saved = batch
            .get(INTEGRATION_KIND, &materialized.operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let mut record = integration_record(saved, claim)?;
        if record.materialized.as_ref() != Some(materialized) {
            return Err(ServiceError::Conflict);
        }
        if let Some(original) = &record.finalization_request {
            if original != &request {
                return Err(ServiceError::Conflict);
            }
            let result = record.result.ok_or(ServiceError::Conflict)?;
            drop(batch);
            self.require_assignment_integration_result(claim, worker, &result)
                .await?;
            return Ok(result);
        }
        let run = integration_run(&mut batch, claim).await?;
        self.require_commit_paths(&run, worker, &request.paths)
            .await?;
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        let original = workspace
            .inspect_merge_finalization(
                materialized
                    .target
                    .task
                    .plan
                    .git_identity
                    .as_ref()
                    .ok_or(ServiceError::ApprovalRequired)?,
                &materialized.native,
                &request.review.target().content().content.source_digest,
                &request.paths,
                &request.message,
            )
            .await
            .map_err(merge_error)?;
        record.finalization_request = Some(request);
        record.finalization = Some(original);
        let content = record
            .finalization_request
            .as_ref()
            .ok_or(ServiceError::Conflict)?
            .review
            .target()
            .content();
        let inputs = record.finalization_inputs()?;
        owner.require_active()?;
        if !batch
            .prepare_integration_commit(claim, content.freeze_revision, &operation, &inputs)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Conflict);
        }
        self.require_integration_commit_review(
            &mut batch,
            claim,
            &run,
            &record
                .finalization_request
                .as_ref()
                .ok_or(ServiceError::Conflict)?
                .review,
            &operation,
            &inputs,
        )
        .await?;
        put_integration(
            &mut batch,
            claim,
            &materialized.operation,
            Some(revision),
            &record,
        )
        .await?;
        owner.require_active()?;
        (*batch)
            .commit(
                &serde_json::json!({"integration":materialized.operation,"finalization":operation}),
            )
            .await
            .map_err(database)?;
        let native = self
            .continue_integration_finalization(
                claim,
                worker,
                (&materialized.operation, &operation),
                &workspace,
                record,
                owner,
            )
            .await;
        if native.is_err() {
            self.mark_integration_uncertain(claim, &operation).await?;
        }
        native
    }
    async fn continue_integration_finalization(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        operations: (&ActorId, &ActorId),
        workspace: &ironloom_worktrees::lifecycle::Workspace,
        mut record: IntegrationRecord,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<AssignmentIntegrationResult, ServiceError> {
        let (key, operation) = operations;
        let (mut batch, revision) = self
            .integration_finalization_boundary(claim, worker, key, operation, &record)
            .await?;
        owner.require_active()?;
        let staged = workspace
            .stage_merge_finalization(record.finalization.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(merge_error)?;
        record.staged = Some(staged);
        put_integration(&mut batch, claim, key, Some(revision), &record).await?;
        (*batch)
            .commit(&serde_json::json!({"integration":key,"staged":true}))
            .await
            .map_err(database)?;
        let (mut batch, revision) = self
            .integration_finalization_boundary(claim, worker, key, operation, &record)
            .await?;
        owner.require_active()?;
        let observed = workspace
            .commit_frozen_merge(record.staged.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(merge_error)?;
        let result = AssignmentIntegrationResult {
            target: record.target.clone(),
            review: record
                .finalization_request
                .as_ref()
                .ok_or(ServiceError::Conflict)?
                .review
                .clone(),
            native: observed,
        };
        record.result = Some(result.clone());
        // The confirmed native result is independent from current delivery or review eligibility.
        batch
            .observe_mutation(
                claim,
                operation,
                ironloom_storage::postgres::mutations::MutationState::Applied,
            )
            .await
            .map_err(database)?;
        put_integration(&mut batch, claim, key, Some(revision), &record).await?;
        let changes = batch
            .dispatch_changes(&claim.assignment_id)
            .await
            .map_err(database)?;
        batch.append_changes(&changes).await.map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"integration":key,"applied":true}))
            .await
            .map_err(database)?;
        self.require_assignment_integration_result(claim, worker, &result)
            .await?;
        Ok(result)
    }
    async fn integration_finalization_boundary(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        key: &ActorId,
        operation: &ActorId,
        expected: &IntegrationRecord,
    ) -> Result<(Box<Batch>, u64), ServiceError> {
        let mut batch = self.commit_batch(claim, worker).await?;
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != expected.target.task
        {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(INTEGRATION_KIND, key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let record = integration_record(saved, claim)?;
        if value(&record)? != value(expected)? {
            return Err(ServiceError::Conflict);
        }
        let run = integration_run(&mut batch, claim).await?;
        if self
            .bound_source_commit(
                &mut batch,
                claim,
                &run,
                worker,
                &expected.target.source.selection,
            )
            .await?
            != expected.target.source
        {
            return Err(ServiceError::Conflict);
        }
        let request = expected
            .finalization_request
            .as_ref()
            .ok_or(ServiceError::Conflict)?;
        if finalization_key(key, request)? != *operation {
            return Err(ServiceError::Conflict);
        }
        self.require_commit_paths(&run, worker, &request.paths)
            .await?;
        self.require_integration_commit_review(
            &mut batch,
            claim,
            &run,
            &request.review,
            operation,
            &record.finalization_inputs()?,
        )
        .await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        Ok((batch, revision))
    }
    /// Requires the exact saved observed result plus current combined content, task, review and source
    /// grants. Historical result records remain provenance; they never revive expired authority.
    pub async fn require_assignment_integration_result(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &AssignmentIntegrationResult,
    ) -> Result<(), ServiceError> {
        self.require_assignment_review_result(
            claim,
            expected.review.target().root(),
            &expected.review,
        )
        .await?;
        let key = integration_key(claim, &expected.target.task.plan, expected.target.position)?;
        let mut batch = self.commit_batch(claim, worker).await?;
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != expected.target.task
        {
            return Err(ServiceError::Conflict);
        }
        let record = integration_record(
            batch
                .get(INTEGRATION_KIND, &key)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?,
            claim,
        )?;
        if record.result.as_ref() != Some(expected) {
            return Err(ServiceError::Conflict);
        }
        let run = integration_run(&mut batch, claim).await?;
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        if workspace
            .observe_frozen_merge(record.staged.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(merge_error)?
            != expected.native
            || self
                .bound_source_commit(
                    &mut batch,
                    claim,
                    &run,
                    worker,
                    &expected.target.source.selection,
                )
                .await?
                != expected.target.source
        {
            return Err(ServiceError::Conflict);
        }
        let request = record
            .finalization_request
            .as_ref()
            .ok_or(ServiceError::Conflict)?;
        self.require_commit_paths(&run, worker, &request.paths)
            .await?;
        let operation = finalization_key(&key, request)?;
        batch
            .require_integration_commit_observer(
                claim,
                expected.review.target().content().freeze_revision,
                &operation,
                &record.finalization_inputs()?,
            )
            .await
            .map_err(database)?;
        if self
            .store
            .mutation(&operation)
            .await
            .map_err(database)?
            .is_none_or(|mutation| {
                mutation.state != ironloom_storage::postgres::mutations::MutationState::Applied
            })
        {
            return Err(ServiceError::Conflict);
        }
        self.require_validation_record(&mut batch, claim, &expected.review.target().content())
            .await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"integration":key,"current":true}))
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Observes only the exact original staged two-parent result, including after delivery authority
    /// expires. No staging, object creation or ref update occurs, and uncertainty is never retried.
    pub async fn reconcile_assignment_integration_result(
        &self,
        claim: &DispatchLease,
        target: &AssignmentIntegrationTarget,
    ) -> Result<(), ServiceError> {
        let key = integration_key(claim, &target.task.plan, target.position)?;
        let mut batch = self.integration_observation_batch(claim).await?;
        let saved = batch
            .get(INTEGRATION_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let mut record = integration_record(saved, claim)?;
        if record.target != *target {
            return Err(ServiceError::Conflict);
        }
        let request = record
            .finalization_request
            .as_ref()
            .ok_or(ServiceError::Conflict)?;
        let operation = finalization_key(&key, request)?;
        batch
            .require_integration_commit_observer(
                claim,
                request.review.target().content().freeze_revision,
                &operation,
                &record.finalization_inputs()?,
            )
            .await
            .map_err(database)?;
        let run = integration_run(&mut batch, claim).await?;
        let workspace = self
            .observe_assignment_workspace(&mut batch, claim, &run)
            .await?;
        let native = workspace
            .observe_frozen_merge(record.staged.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(merge_error)?;
        let result = AssignmentIntegrationResult {
            target: target.clone(),
            review: request.review.clone(),
            native,
        };
        if record.result.as_ref().is_some_and(|old| old != &result) {
            return Err(ServiceError::Conflict);
        }
        let record_changed = record.result.is_none();
        record.result = Some(result);
        let changed = batch
            .observe_mutation(
                claim,
                &operation,
                ironloom_storage::postgres::mutations::MutationState::Applied,
            )
            .await
            .map_err(database)?;
        if record_changed {
            put_integration(&mut batch, claim, &key, Some(revision), &record).await?;
        }
        if changed || record_changed {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch)
            .commit(&serde_json::json!({"integration":key,"observed":true}))
            .await
            .map_err(database)?;
        Ok(())
    }
}
fn finalization_key(
    operation: &ActorId,
    request: &FinalizationRequest,
) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "integration-final-{}",
        hex::encode(Sha256::digest(
            serde_json::to_vec(&(operation, request)).map_err(|_| ServiceError::Unavailable)?
        ))
    ))
}
