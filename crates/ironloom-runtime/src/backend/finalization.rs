//! Bounded continuation of actual root completion through frozen checks and independent review.
use super::*;
use assignments::AssignmentRun;
use ironloom_gates::factory::{ReviewDecision, ValidationContent};
use ironloom_storage::postgres::dispatch::DispatchLease;
use review::{RecordedAssignmentReview, ReviewEligibility};
use sha2::{Digest, Sha256};

const FINALIZATION_KIND: &str = "assignment_finalization";

/// Explicit limits of this owned validation continuation; neither case completes an assignment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "kind",
    content = "data",
    deny_unknown_fields
)]
pub enum AssignmentFinalization {
    /// Actual observations need a role/operator decision when no current repair allowance remains.
    NeedsRoleDecision(FinalizationFeedback),
    /// Current independently approved content is ready for a separate controlled integration step.
    /// Its review token must be rechecked at later use; it never authorizes publication or delivery.
    ReadyForIntegration(AssignmentReviewResult),
}
/// Exact observed blocker from validation, separate from prose and human approval.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "kind",
    content = "data",
    deny_unknown_fields
)]
pub enum FinalizationFeedback {
    /// The actual Complete belongs to an older plan/approval or material policy.
    /// The current plan may already be approved; a genuine new role decision is required.
    ObsoleteCompletion,
    /// Original source effects have not confirmed drain; ownership and freeze remain retained.
    SourceEffectsUnresolved { freeze_revision: u64 },
    /// Exact configured checks completed with a failure.
    RequiredGatesFailed(AssignmentGateResults),
    /// The actual prepared reviewer finished without recording an explicit opinion.
    MissingReview(AssignmentReview),
    /// The original opinion was already obsolete when observed.
    ObsoleteReview(AssignmentReviewResult),
    /// The configured reviewer explicitly requested changes on its original exact target.
    ChangesRequested(AssignmentReviewResult),
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinalizationOwner {
    assignment: AssignmentId,
    project: ProjectId,
    node: NodeId,
    instance: ActorId,
    fence: Counter,
    root: WorkerId,
    outcome_revision: u64,
}
impl FinalizationOwner {
    fn matches(&self, claim: &DispatchLease, root: &WorkerId) -> bool {
        self.assignment == claim.assignment_id
            && self.project == claim.project_id
            && self.node == claim.node_id
            && self.instance == claim.instance
            && self.fence == claim.fence
            && self.root == *root
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "kind",
    content = "data",
    deny_unknown_fields
)]
enum FinalizationStage {
    Reported,
    Frozen(u64),
    Captured {
        content: ValidationContent,
        freeze_revision: u64,
    },
    Gated(AssignmentGateResults),
    Reviewer(AssignmentReview),
    Returned(AssignmentFinalization),
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinalizationRecord {
    owner: FinalizationOwner,
    summary: String,
    complete: ToolCallId,
    plan: ironloom_process_graph::factory::PlanRevision,
    approval: ironloom_process_graph::factory::PlanApproval,
    stage: FinalizationStage,
}
impl validation::Validate for FinalizationRecord {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        validation::required("summary", &self.summary)?;
        validation::positive("fence", self.owner.fence)?;
        validation::positive(
            "outcome_revision",
            Counter::new(self.owner.outcome_revision),
        )?;
        let bound = match &self.stage {
            FinalizationStage::Captured {
                content,
                freeze_revision,
            } => content.assignment_id == self.owner.assignment && *freeze_revision > 0,
            FinalizationStage::Gated(gates) => {
                gates.content().content.assignment_id == self.owner.assignment
            }
            FinalizationStage::Reviewer(target) => {
                target.root() == &self.owner.root
                    && target.content().content.assignment_id == self.owner.assignment
            }
            FinalizationStage::Frozen(revision) => *revision > 0,
            FinalizationStage::Reported | FinalizationStage::Returned(_) => true,
        };
        if !bound {
            return Err(validation::ValidationErrors::field(
                "finalization",
                "original_target_required",
            ));
        }
        Ok(())
    }
}
impl Wire for FinalizationRecord {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
impl FactoryBackend {
    /// Continues only the actual saved root Complete under the same owned scheduler heartbeat.
    /// A typed handoff stops renewal at return; the caller owns any subsequent continuation.
    pub(super) async fn finalize_assignment_handoff(
        self: &Arc<Self>,
        claim: &DispatchLease,
        root: &WorkerId,
        summary: &str,
        providers: roles::RoleProviders,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<AssignmentProgress> {
        let Some((mut key, mut record)) = self
            .poll_finalization(
                Box::pin(self.open_finalization(claim, root, summary)),
                owner,
            )
            .await?
        else {
            return Ok(AssignmentProgress::Finalization(Box::new(
                AssignmentFinalization::NeedsRoleDecision(FinalizationFeedback::ObsoleteCompletion),
            )));
        };
        loop {
            if self.reconcile_control_boundary(claim).await?.is_some() {
                return Ok(AssignmentProgress::Controlled);
            }
            let next = match &record.stage {
                FinalizationStage::Reported => {
                    let frozen = self
                        .poll_finalization(
                            Box::pin(self.freeze_assignment_source(claim, root)),
                            owner,
                        )
                        .await?;
                    FinalizationStage::Frozen(frozen.revision)
                }
                FinalizationStage::Frozen(revision) => {
                    let frozen = self
                        .poll_finalization(
                            Box::pin(self.freeze_assignment_source(claim, root)),
                            owner,
                        )
                        .await?;
                    if frozen.revision != *revision {
                        return Err(ServiceError::Conflict.into());
                    }
                    if !frozen.drained {
                        return Ok(AssignmentProgress::Finalization(Box::new(
                            AssignmentFinalization::NeedsRoleDecision(
                                FinalizationFeedback::SourceEffectsUnresolved {
                                    freeze_revision: *revision,
                                },
                            ),
                        )));
                    }
                    let content = self
                        .poll_finalization(
                            Box::pin(
                                self.capture_assignment_validation_content(claim, root, *revision),
                            ),
                            owner,
                        )
                        .await?;
                    FinalizationStage::Captured {
                        content: content.content,
                        freeze_revision: content.freeze_revision,
                    }
                }
                FinalizationStage::Captured {
                    content,
                    freeze_revision,
                } => {
                    let content = SourceValidationContent {
                        content: content.clone(),
                        freeze_revision: *freeze_revision,
                    };
                    let gates = self
                        .poll_finalization(
                            Box::pin(self.clone().run_assignment_gates(
                                claim.clone(),
                                root.clone(),
                                content,
                            )),
                            owner,
                        )
                        .await?;
                    FinalizationStage::Gated(gates)
                }
                FinalizationStage::Gated(gates) => {
                    if !gates.passed() {
                        FinalizationStage::Returned(AssignmentFinalization::NeedsRoleDecision(
                            FinalizationFeedback::RequiredGatesFailed(gates.clone()),
                        ))
                    } else {
                        let reviewer = self
                            .poll_finalization(
                                Box::pin(self.prepare_assignment_review(claim, root, gates)),
                                owner,
                            )
                            .await?;
                        FinalizationStage::Reviewer(reviewer)
                    }
                }
                FinalizationStage::Reviewer(target) => {
                    let observed = self
                        .drive_finalization_review(claim, target, &providers, owner)
                        .await?;
                    match observed {
                        ReviewProgress::Waiting => return Ok(AssignmentProgress::WaitingForHuman),
                        ReviewProgress::Controlled => return Ok(AssignmentProgress::Controlled),
                        ReviewProgress::Resources => {
                            return Ok(AssignmentProgress::WaitingForResources);
                        }
                        ReviewProgress::Missing => {
                            FinalizationStage::Returned(AssignmentFinalization::NeedsRoleDecision(
                                FinalizationFeedback::MissingReview(target.clone()),
                            ))
                        }
                        ReviewProgress::Observed(observed) => {
                            let handoff = if observed.eligibility == ReviewEligibility::Obsolete {
                                AssignmentFinalization::NeedsRoleDecision(
                                    FinalizationFeedback::ObsoleteReview(observed.result),
                                )
                            } else if observed.result.decision() == ReviewDecision::ChangesRequested
                            {
                                AssignmentFinalization::NeedsRoleDecision(
                                    FinalizationFeedback::ChangesRequested(observed.result),
                                )
                            } else {
                                self.poll_finalization(
                                    Box::pin(self.require_assignment_review_result(
                                        claim,
                                        root,
                                        &observed.result,
                                    )),
                                    owner,
                                )
                                .await?;
                                AssignmentFinalization::ReadyForIntegration(observed.result)
                            };
                            FinalizationStage::Returned(handoff)
                        }
                    }
                }
                FinalizationStage::Returned(handoff) => {
                    if let AssignmentFinalization::ReadyForIntegration(review) = handoff {
                        if self.publication_selected(claim, root, review).await? {
                            match self
                                .poll_finalization(
                                    Box::pin(self.continue_delivery_integrations(
                                        claim, review, &providers, owner,
                                    )),
                                    owner,
                                )
                                .await?
                            {
                                integration_order::DeliveryIntegration::Complete => {}
                                integration_order::DeliveryIntegration::Revalidate => {
                                    record = self
                                        .save_finalization(
                                            claim,
                                            &key,
                                            &record,
                                            FinalizationStage::Reported,
                                        )
                                        .await?;
                                    continue;
                                }
                                integration_order::DeliveryIntegration::Boundary(boundary) => {
                                    return Ok(boundary);
                                }
                            }
                        }
                        if let Some(delivered) = self
                            .poll_finalization(
                                Box::pin(self.publish_finalized_assignment(
                                    claim,
                                    root,
                                    review,
                                    &record.summary,
                                    owner,
                                    &providers,
                                )),
                                owner,
                            )
                            .await?
                        {
                            return Ok(delivered);
                        }
                        self.poll_finalization(
                            Box::pin(self.require_assignment_review_result(claim, root, review)),
                            owner,
                        )
                        .await?;
                    }
                    if let AssignmentFinalization::NeedsRoleDecision(feedback) = handoff
                        && self
                            .poll_finalization(
                                Box::pin(
                                    self.prepare_finalization_repair(claim, &record, feedback),
                                ),
                                owner,
                            )
                            .await?
                    {
                        match self
                            .drive_finalization_role(claim, root, &providers, owner)
                            .await?
                        {
                            AssignmentProgress::RoleWorkFinished(summary) => {
                                let Some((next_key, next_record)) = self
                                    .poll_finalization(
                                        Box::pin(self.open_finalization(claim, root, &summary)),
                                        owner,
                                    )
                                    .await?
                                else {
                                    return Ok(AssignmentProgress::Finalization(Box::new(
                                        AssignmentFinalization::NeedsRoleDecision(
                                            FinalizationFeedback::ObsoleteCompletion,
                                        ),
                                    )));
                                };
                                key = next_key;
                                record = next_record;
                                continue;
                            }
                            progress => return Ok(progress),
                        }
                    }
                    return Ok(AssignmentProgress::Finalization(Box::new(handoff.clone())));
                }
            };
            record = self
                .poll_finalization(
                    Box::pin(self.save_finalization(claim, &key, &record, next)),
                    owner,
                )
                .await?;
        }
    }
    /// Drives the same configured worker through its existing owned decision and real completion.
    pub(super) async fn drive_finalization_role(
        self: &Arc<Self>,
        claim: &DispatchLease,
        root: &WorkerId,
        providers: &roles::RoleProviders,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<AssignmentProgress> {
        let mut stack = vec![root.clone()];
        loop {
            if self.reconcile_control_boundary(claim).await?.is_some() {
                return Ok(AssignmentProgress::Controlled);
            }
            let worker = stack.last().cloned().ok_or(ServiceError::Conflict)?;
            let step = self
                .poll_finalization(
                    self.clone().advance_role_with(
                        claim.clone(),
                        worker,
                        roles::RoleProviders {
                            adapters: providers.adapters.clone(),
                            configured: providers.configured,
                        },
                    ),
                    owner,
                )
                .await;
            let step = match step {
                Ok(step) => step,
                Err(error)
                    if matches!(error.source_error(), ServiceError::ApprovalRequired)
                        && !error.has_pending_reports() =>
                {
                    return Ok(AssignmentProgress::Finalization(Box::new(
                        AssignmentFinalization::NeedsRoleDecision(
                            FinalizationFeedback::ObsoleteCompletion,
                        ),
                    )));
                }
                Err(error) => return Err(error),
            };
            match step {
                RoleStep::Waiting => return Ok(AssignmentProgress::WaitingForHuman),
                RoleStep::Response(response) if response.calls.is_empty() => {
                    return Err(ServiceError::Conflict.into());
                }
                RoleStep::Response(_) | RoleStep::Progress => {}
                RoleStep::Delegated(child) => {
                    if stack.contains(&child) {
                        return Err(ServiceError::Conflict.into());
                    }
                    stack.push(child);
                }
                RoleStep::Completed(summary) => {
                    stack.pop();
                    if stack.is_empty() {
                        return Ok(AssignmentProgress::RoleWorkFinished(summary));
                    }
                }
            }
        }
    }
    /// Runs one step to its end. When the owner is lost meanwhile, the step ends in a conflict,
    /// unless the step itself gave the claim up: then its answer stands.
    pub(super) async fn poll_finalization<T, E: Into<OwnedTaskFailure>>(
        &self,
        operation: BoxFuture<'_, Result<T, E>>,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<T> {
        let maintenance = async {
            owner.lost().await;
            Err::<(), ServiceError>(ServiceError::Conflict)
        };
        tokio::pin!(operation, maintenance);
        tokio::select! {
            biased;
            result=&mut operation=>result.map_err(Into::into),
            lost=&mut maintenance=>{
                // Do not abandon an already admitted physical operation on owner loss. Its own
                // boundary observes completion/uncertainty; no next stage is admitted afterward.
                match operation.await {
                    Ok(answer) if owner.released()=>Ok(answer),
                    Ok(_)=>lost.and(Err(ServiceError::Unavailable)).map_err(Into::into),
                    Err(error)=>Err(error.into()),
                }
            }
        }
    }
    async fn drive_finalization_review(
        self: &Arc<Self>,
        claim: &DispatchLease,
        target: &AssignmentReview,
        providers: &roles::RoleProviders,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<ReviewProgress> {
        let mut stack = vec![target.worker().clone()];
        loop {
            if self.reconcile_control_boundary(claim).await?.is_some() {
                return Ok(ReviewProgress::Controlled);
            }
            let saved = self
                .store
                .get("role_dialog", &actor(target.worker().as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?;
            let dialog: roles::RoleDialog =
                serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
            if dialog.request.is_none()
                && roles::pending_role_calls(&dialog).is_empty()
                && let Some(observed) = self.assignment_review_result(claim, target).await?
            {
                return Ok(ReviewProgress::Observed(Box::new(observed)));
            }
            let worker = stack.last().cloned().ok_or(ServiceError::Unavailable)?;
            let step = self
                .poll_finalization(
                    self.clone().advance_role_with(
                        claim.clone(),
                        worker,
                        roles::RoleProviders {
                            adapters: providers.adapters.clone(),
                            configured: providers.configured,
                        },
                    ),
                    owner,
                )
                .await;
            let step = match step {
                Ok(step) => step,
                Err(error) => {
                    if error.has_pending_reports() {
                        return Err(error);
                    }
                    if self.assignment_waited_for_resources(claim).await? {
                        return Ok(ReviewProgress::Resources);
                    }
                    if self.reconcile_control_boundary(claim).await?.is_some() {
                        return Ok(ReviewProgress::Controlled);
                    }
                    return Err(error);
                }
            };
            match step {
                RoleStep::Waiting => return Ok(ReviewProgress::Waiting),
                RoleStep::Response(response) if response.calls.is_empty() => {
                    return Ok(ReviewProgress::Missing);
                }
                RoleStep::Response(_) | RoleStep::Progress => {}
                RoleStep::Delegated(child) => {
                    if stack.contains(&child) {
                        return Err(ServiceError::Conflict.into());
                    }
                    stack.push(child);
                }
                RoleStep::Completed(_) => {
                    stack.pop();
                    if stack.is_empty() {
                        return Ok(match self.assignment_review_result(claim, target).await? {
                            Some(result) => ReviewProgress::Observed(Box::new(result)),
                            None => ReviewProgress::Missing,
                        });
                    }
                }
            }
        }
    }
    async fn open_finalization(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
        summary: &str,
    ) -> Result<Option<(ActorId, FinalizationRecord)>, ServiceError> {
        let (mut batch, run) = self.finalization_batch(claim, root).await?;
        let outcome = batch
            .get("role_outcome", &actor(root.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.project.as_ref() != Some(&run.project_id)
            || outcome.assignment.as_ref() != Some(&run.assignment_id)
            || outcome.body.get("worker_id") != Some(&value(root)?)
            || outcome.body.get("summary").and_then(Value::as_str) != Some(summary)
        {
            return Err(ServiceError::Conflict);
        }
        let owner = FinalizationOwner {
            assignment: claim.assignment_id.clone(),
            project: claim.project_id.clone(),
            node: claim.node_id.clone(),
            instance: claim.instance.clone(),
            fence: claim.fence,
            root: root.clone(),
            outcome_revision: outcome.revision,
        };
        let saved = batch
            .get("role_dialog", &actor(root.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let dialog: roles::RoleDialog =
            serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
        let complete = self
            .require_completed_role_call(&mut batch, &run, &dialog, summary)
            .await?;
        let original = dialog
            .call_contexts
            .get(&complete)
            .ok_or(ServiceError::Conflict)?;
        let (Some(plan), Some(approval)) = (original.plan.clone(), original.approval.clone())
        else {
            return Ok(None);
        };
        match self
            .require_finalization_plan(&mut batch, &run, &plan, &approval)
            .await
        {
            Ok(()) => {}
            Err(ServiceError::ApprovalRequired) => return Ok(None),
            Err(error) => return Err(error),
        }
        let key = actor(&hex::encode(Sha256::digest(
            serde_json::to_vec(&owner).map_err(|_| ServiceError::Unavailable)?,
        )))?;
        if let Some(saved) = batch.get(FINALIZATION_KIND, &key).await.map_err(database)? {
            let record: FinalizationRecord = read(saved.body)?;
            if record.owner != owner
                || record.summary != summary
                || record.complete != complete
                || record.plan != plan
                || record.approval != approval
            {
                return Err(ServiceError::Conflict);
            }
            return Ok(Some((key, record)));
        }
        let record = FinalizationRecord {
            owner,
            summary: summary.into(),
            complete,
            plan,
            approval,
            stage: FinalizationStage::Reported,
        };
        batch
            .put(
                FINALIZATION_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                None,
                &value(&record)?,
            )
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"finalization":key}))
            .await
            .map_err(database)?;
        Ok(Some((key, record)))
    }
    async fn save_finalization(
        &self,
        claim: &DispatchLease,
        key: &ActorId,
        previous: &FinalizationRecord,
        stage: FinalizationStage,
    ) -> Result<FinalizationRecord, ServiceError> {
        let (mut batch, run) = self.finalization_batch(claim, &previous.owner.root).await?;
        if !previous.owner.matches(claim, &previous.owner.root) {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(FINALIZATION_KIND, key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if saved.body != value(previous)? {
            return Err(ServiceError::Conflict);
        }
        let outcome = batch
            .get("role_outcome", &actor(previous.owner.root.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.revision != previous.owner.outcome_revision {
            return Err(ServiceError::Conflict);
        }
        self.require_finalization_plan(&mut batch, &run, &previous.plan, &previous.approval)
            .await?;
        let next = FinalizationRecord {
            owner: previous.owner.clone(),
            summary: previous.summary.clone(),
            complete: previous.complete.clone(),
            plan: previous.plan.clone(),
            approval: previous.approval.clone(),
            stage,
        };
        validation::Validate::validate(&next).map_err(ServiceError::Validation)?;
        batch
            .put(
                FINALIZATION_KIND,
                key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(saved.revision),
                &value(&next)?,
            )
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"finalization":key}))
            .await
            .map_err(database)?;
        Ok(next)
    }
    async fn require_finalization_plan(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        plan: &ironloom_process_graph::factory::PlanRevision,
        approval: &ironloom_process_graph::factory::PlanApproval,
    ) -> Result<(), ServiceError> {
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if snapshot.plan.as_ref() != Some(plan) || snapshot.approval.as_ref() != Some(approval) {
            return Err(ServiceError::ApprovalRequired);
        }
        self.require_current_plan_validation(batch, plan).await?;
        ironloom_supervisor::workflow::approve(
            plan,
            approval,
            &approval.approved_by,
            &run.project_id,
        )
        .map_err(ServiceError::Validation)
    }
    pub(super) async fn finalization_batch(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
    ) -> Result<(Box<Batch>, AssignmentRun), ServiceError> {
        let run = assignments::stored_run(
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
                &serde_json::json!({"finalization":root}),
            )
            .await?;
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        self.workspace_authority(claim, root, &run).await?;
        Ok((batch, run))
    }
}
enum ReviewProgress {
    Waiting,
    Controlled,
    Resources,
    Missing,
    Observed(Box<RecordedAssignmentReview>),
}

// Repair decisions are part of the existing finalization record family. The assignment-wide
// ordinal survives outcome/plan turnover; it is never derived from a role's prose or tool count.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RepairContext {
    cycle: Box<RepairCycle>,
    worker: WorkerId,
    prior_outcome_revision: u64,
    continuation: FinalizationOwner,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairCycle {
    owner: FinalizationOwner,
    plan: ironloom_process_graph::factory::PlanRevision,
    approval: ironloom_process_graph::factory::PlanApproval,
    feedback: FinalizationFeedback,
    ordinal: Counter,
    prior_complete: ToolCallId,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairState {
    cycle: RepairCycle,
    participants: BTreeMap<WorkerId, u64>,
    continuation: FinalizationOwner,
    human_waits: BTreeMap<QuestionId, RepairHumanWait>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairHumanWait {
    released: FinalizationOwner,
    released_deadline: Counter,
    worker: WorkerId,
    call: ToolCallId,
    answer: Option<AnswerId>,
}
fn repair_key(assignment: &AssignmentId) -> Result<ActorId, ServiceError> {
    actor(&format!("repair:{}", assignment.as_str()))
}
impl RepairContext {
    /// Whether this is the original coordinating role rather than one selected repair task.
    pub(super) fn is_root(&self) -> bool {
        self.worker == self.cycle.owner.root
    }
}
impl FactoryBackend {
    /// Records only the original repair Question's genuinely quiescent claim yield.
    pub(super) async fn record_repair_question_yield(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        question: &ironloom_workers::factory::PendingQuestion,
        origin: Option<&PlanRoleOrigin>,
        released: &DispatchLease,
    ) -> Result<Option<Box<RepairContext>>, ServiceError> {
        let key = repair_key(&claim.assignment_id)?;
        let Some(row) = batch.get(FINALIZATION_KIND, &key).await.map_err(database)? else {
            return Ok(None);
        };
        let mut state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        let mut active = false;
        for (worker, revision) in &state.participants {
            if batch
                .get("role_outcome", &actor(worker.as_str())?)
                .await
                .map_err(database)?
                .is_some_and(|outcome| outcome.revision == *revision)
            {
                active = true;
            }
        }
        if !active {
            return Ok(None);
        }
        let origin = origin.ok_or(ServiceError::Conflict)?;
        let context = self
            .repair_question_context(batch, run, origin, question)
            .await?;
        // yield_suspended_claim already checked every execution ledger under the dispatch lock.
        // Never infer this transition merely from an expired deadline or a later empty ledger.
        self.require_repair_context_after_yield(batch, claim, &context, &state)
            .await?;
        if released.assignment_id != claim.assignment_id
            || released.instance != claim.instance
            || released.fence != claim.fence
            || state.human_waits.contains_key(&question.question_id)
        {
            return Err(ServiceError::Conflict);
        }
        state.human_waits.insert(
            question.question_id.clone(),
            RepairHumanWait {
                released: state.continuation.clone(),
                released_deadline: released.expires_at_ms,
                worker: origin.worker.clone(),
                call: origin.tool_call.clone(),
                answer: None,
            },
        );
        batch
            .put(
                FINALIZATION_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(row.revision),
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        Ok(Some(Box::new(context)))
    }
    async fn require_repair_context_after_yield(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        context: &RepairContext,
        state: &RepairState,
    ) -> Result<(), ServiceError> {
        if !state.continuation.matches(claim, &state.cycle.owner.root)
            || context.continuation != state.continuation
            || *context.cycle != state.cycle
            || state.participants.get(&context.worker) != Some(&context.prior_outcome_revision)
        {
            return Err(ServiceError::Conflict);
        }
        let outcome = batch
            .get("role_outcome", &actor(context.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.revision != context.prior_outcome_revision {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
    /// Rechecks the original repair's current authority after the yield event-head wait.
    pub(super) async fn require_repair_yield_authority(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        context: &RepairContext,
    ) -> Result<(), ServiceError> {
        let state: RepairState = serde_json::from_value(
            batch
                .get(FINALIZATION_KIND, &repair_key(&claim.assignment_id)?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?
                .body,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        self.require_repair_context_after_yield(batch, claim, context, &state)
            .await?;
        self.require_finalization_plan(batch, run, &state.cycle.plan, &state.cycle.approval)
            .await?;
        self.workspace_authority(claim, &context.worker, run).await
    }
    /// Links an actual public answer to its exact yielded repair Question in the same transaction.
    pub(super) async fn record_repair_answer(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        question: &QuestionId,
        answer: &AnswerId,
    ) -> Result<(), ServiceError> {
        let key = repair_key(&run.assignment_id)?;
        let Some(row) = batch.get(FINALIZATION_KIND, &key).await.map_err(database)? else {
            return Ok(());
        };
        let mut state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        let Some(wait) = state.human_waits.get_mut(question) else {
            return Ok(());
        };
        if wait.answer.is_some() {
            return Err(ServiceError::Conflict);
        }
        wait.answer = Some(answer.clone());
        batch
            .put(
                FINALIZATION_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(row.revision),
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Adopts only a genuinely yielded, answered repair under a fresh current claim.
    /// Immutable feedback, original contexts, task mapping and consumed ordinal are never rebound.
    pub(super) async fn prepare_repair_continuation(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<(), ServiceError> {
        let key = repair_key(&claim.assignment_id)?;
        let Some(row) = self
            .store
            .get(FINALIZATION_KIND, &key)
            .await
            .map_err(database)?
        else {
            return Ok(());
        };
        let original: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        if original
            .continuation
            .matches(claim, &original.cycle.owner.root)
        {
            return Ok(());
        }
        // Completed repair state remains historical; it cannot grant another continuation.
        let mut active = false;
        for (participant, revision) in &original.participants {
            if self
                .store
                .get("role_outcome", &actor(participant.as_str())?)
                .await
                .map_err(database)?
                .is_some_and(|outcome| outcome.revision == *revision)
            {
                active = true;
            }
        }
        if !active {
            return Ok(());
        }
        let (mut batch, run) = self
            .finalization_batch(claim, &original.cycle.owner.root)
            .await?;
        let row = batch
            .get(FINALIZATION_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let mut state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        if state.continuation.matches(claim, &state.cycle.owner.root) {
            return Ok(());
        }
        if !state.participants.contains_key(worker)
            || state.continuation.assignment != claim.assignment_id
            || state.continuation.project != claim.project_id
            || state.continuation.node != claim.node_id
            || state.continuation.fence >= claim.fence
        {
            return Err(ServiceError::Conflict);
        }
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?,
            &run.conversation_id,
        )?;
        if !snapshot.pending_questions.is_empty()
            || run.pause_requested
            || !matches!(
                run.state,
                ironloom_queue::factory::ExecutionState::Queued
                    | ironloom_queue::factory::ExecutionState::Running
            )
        {
            return Err(ServiceError::Conflict);
        }
        self.require_finalization_plan(&mut batch, &run, &state.cycle.plan, &state.cycle.approval)
            .await?;
        let mut answered = false;
        for (question_id, wait) in &state.human_waits {
            if wait.released != state.continuation {
                continue;
            }
            answered = true;
            let answer_id = wait.answer.as_ref().ok_or(ServiceError::Conflict)?;
            let question: ironloom_workers::factory::PendingQuestion = read(
                batch
                    .get("question", &actor(question_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?
                    .body,
            )?;
            let answer: ironloom_storage::factory::RememberedAnswer = read(
                batch
                    .get("remembered_answer", &actor(answer_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?
                    .body,
            )?;
            if wait.released_deadline.get() == 0
                || question.question_id != *question_id
                || question.resolved_by.as_ref() != Some(answer_id)
                || question.assignment_id != run.assignment_id
                || question.conversation_id != run.conversation_id
                || question.turn_id != run.turn_id
                || answer.answer_id != *answer_id
                || answer.assignment_id.as_ref() != Some(&run.assignment_id)
                || answer.project_id != run.project_id
                || answer.question != question.text
            {
                return Err(ServiceError::Conflict);
            }
        }
        if !answered || !batch.claim_quiescent(claim).await.map_err(database)? {
            return Err(ServiceError::Conflict);
        }
        for (participant, revision) in &state.participants {
            let allowed = state
                .human_waits
                .values()
                .filter(|wait| &wait.worker == participant && wait.answer.is_some())
                .map(|wait| wait.call.clone())
                .collect();
            let expected = RepairContext {
                cycle: Box::new(state.cycle.clone()),
                worker: participant.clone(),
                prior_outcome_revision: *revision,
                continuation: state.continuation.clone(),
            };
            self.require_repair_resume_dialog(&mut batch, &run, participant, &allowed, &expected)
                .await?;
            if participant != &state.cycle.owner.root {
                let task = self
                    .require_current_assignment_task(&mut batch, claim, participant)
                    .await?;
                if task.plan != state.cycle.plan {
                    return Err(ServiceError::ApprovalRequired);
                }
            }
        }
        // Old mutable-source metadata is still fenced to the yielded owner. Explicitly establish
        // and resume a NEW drained freeze token; no old validation/review result is adopted.
        let frozen = batch.freeze_source(claim).await.map_err(database)?;
        if !frozen.drained {
            return Err(ServiceError::Conflict);
        }
        batch
            .resume_source(claim, frozen.revision)
            .await
            .map_err(database)?;
        state.continuation.instance = claim.instance.clone();
        state.continuation.fence = claim.fence;
        batch
            .put(
                FINALIZATION_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(row.revision),
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        let changes = batch
            .dispatch_changes(&claim.assignment_id)
            .await
            .map_err(database)?;
        batch.append_changes(&changes).await.map_err(database)?;
        // Event-head locking precedes every final current authority/session/deadline check.
        self.require_finalization_plan(&mut batch, &run, &state.cycle.plan, &state.cycle.approval)
            .await?;
        for participant in state.participants.keys() {
            self.workspace_authority(claim, participant, &run).await?;
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        (*batch)
            .commit(&serde_json::json!({"repair_continuation":claim.fence}))
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Permits delivery of only an exact original answered Question, never an old side effect.
    pub(super) async fn require_repair_question_answer(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        call: &ToolCallId,
        question: &ironloom_workers::factory::PendingQuestion,
    ) -> Result<(), ServiceError> {
        let state: RepairState = serde_json::from_value(
            batch
                .get(FINALIZATION_KIND, &repair_key(&claim.assignment_id)?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?
                .body,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let wait = state
            .human_waits
            .get(&question.question_id)
            .ok_or(ServiceError::Conflict)?;
        if !state.continuation.matches(claim, &state.cycle.owner.root)
            || wait.worker != *worker
            || wait.call != *call
            || wait.answer != question.resolved_by
            || wait.answer.is_none()
        {
            return Err(ServiceError::Conflict);
        }
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?,
            &claim.assignment_id,
        )?;
        self.require_finalization_plan(batch, &run, &state.cycle.plan, &state.cycle.approval)
            .await?;
        self.workspace_authority(claim, worker, &run).await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        Ok(())
    }
    /// Whether an exact saved outcome is historical during a selected finite repair.
    pub(super) async fn finite_repair_active(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        revision: u64,
    ) -> Result<bool, ServiceError> {
        let Some(row) = batch
            .get(FINALIZATION_KIND, &repair_key(&claim.assignment_id)?)
            .await
            .map_err(database)?
        else {
            return Ok(false);
        };
        let state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        Ok(state.participants.get(worker) == Some(&revision))
    }
    async fn prepare_finalization_repair(
        &self,
        claim: &DispatchLease,
        record: &FinalizationRecord,
        feedback: &FinalizationFeedback,
    ) -> Result<bool, ServiceError> {
        let limit = record
            .plan
            .validation
            .as_ref()
            .and_then(|policy| policy.max_repair_rounds);
        let Some(limit) = limit else {
            return Ok(false);
        };
        let root = &record.owner.root;
        let key = repair_key(&claim.assignment_id)?;
        // A resumed repair no longer has the old frozen source. Observe its exact saved cycle
        // first, then validate its original current authority under the serialized transaction.
        let existing = self
            .store
            .get(FINALIZATION_KIND, &key)
            .await
            .map_err(database)?;
        if let Some(row) = existing {
            let state: RepairState =
                serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
            if state.cycle.owner == record.owner && state.cycle.feedback == *feedback {
                let expected = RepairContext {
                    continuation: state.continuation,
                    cycle: Box::new(state.cycle),
                    worker: root.clone(),
                    prior_outcome_revision: record.owner.outcome_revision,
                };
                let (mut batch, _) = self.finalization_batch(claim, root).await?;
                self.require_repair_context(&mut batch, claim, &expected)
                    .await?;
                return Ok(true);
            }
        }
        let gates = match feedback {
            FinalizationFeedback::RequiredGatesFailed(gates) if !gates.passed() => gates,
            FinalizationFeedback::ChangesRequested(review) => {
                self.require_assignment_review_result(claim, root, review)
                    .await?;
                review.target().gates()
            }
            _ => return Ok(false),
        };
        self.require_assignment_gate_results(claim, root, gates)
            .await?;
        let (mut batch, run) = self.finalization_batch(claim, root).await?;
        self.require_finalization_plan(&mut batch, &run, &record.plan, &record.approval)
            .await?;
        self.require_validation_record(&mut batch, claim, &gates.content())
            .await?;
        if gates.plan() != &record.plan || !gates.original_claim(claim, root) {
            return Err(ServiceError::Conflict);
        }
        let outcome = batch
            .get("role_outcome", &actor(root.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.revision != record.owner.outcome_revision {
            return Err(ServiceError::Conflict);
        }
        let saved = batch.get(FINALIZATION_KIND, &key).await.map_err(database)?;
        let ordinal = match &saved {
            Some(row) => {
                let state: RepairState = serde_json::from_value(row.body.clone())
                    .map_err(|_| ServiceError::Unavailable)?;
                for (worker, revision) in &state.participants {
                    if batch
                        .get("role_outcome", &actor(worker.as_str())?)
                        .await
                        .map_err(database)?
                        .is_none_or(|row| row.revision == *revision)
                    {
                        return Err(ServiceError::Conflict);
                    }
                }
                state
                    .cycle
                    .ordinal
                    .get()
                    .checked_add(1)
                    .ok_or(ServiceError::Conflict)?
            }
            None => 1,
        };
        if ordinal > limit.get() {
            return Ok(false);
        }
        let cycle = RepairCycle {
            owner: record.owner.clone(),
            plan: record.plan.clone(),
            approval: record.approval.clone(),
            feedback: feedback.clone(),
            ordinal: Counter::new(ordinal),
            prior_complete: record.complete.clone(),
        };
        let state = RepairState {
            continuation: cycle.owner.clone(),
            human_waits: BTreeMap::new(),
            cycle,
            participants: BTreeMap::from([(root.clone(), outcome.revision)]),
        };
        // The exact drained freeze and original authority are checked in the SAME transaction as
        // consuming this ordinal. Source writes cannot slip between those two state transitions.
        batch
            .resume_source(claim, gates.content().freeze_revision)
            .await
            .map_err(database)?;
        batch
            .put(
                FINALIZATION_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                saved.map(|row| row.revision),
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        batch
            .append_changes(&[ChangeInput {
                scope: ChangeScope::Assignment(claim.assignment_id.clone()),
                change: Change::StateChanged {},
            }])
            .await
            .map_err(database)?;
        self.require_finalization_plan(&mut batch, &run, &record.plan, &record.approval)
            .await?;
        self.workspace_authority(claim, root, &run).await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        (*batch)
            .commit(&serde_json::json!({"repair_round":ordinal}))
            .await
            .map_err(database)?;
        Ok(true)
    }
    /// Captures only an active original feedback decision for an actual participating worker.
    pub(super) async fn assignment_repair_context(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<Option<Box<RepairContext>>, ServiceError> {
        let Some(row) = self
            .store
            .get(FINALIZATION_KIND, &repair_key(&claim.assignment_id)?)
            .await
            .map_err(database)?
        else {
            return Ok(None);
        };
        let state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        let Some(revision) = state.participants.get(worker) else {
            return Ok(None);
        };
        let Some(outcome) = self
            .store
            .get("role_outcome", &actor(worker.as_str())?)
            .await
            .map_err(database)?
        else {
            return Err(ServiceError::Conflict);
        };
        if outcome.revision != *revision {
            return Ok(None);
        }
        let context = RepairContext {
            continuation: state.continuation,
            cycle: Box::new(state.cycle),
            worker: worker.clone(),
            prior_outcome_revision: *revision,
        };
        let (mut batch, _) = self
            .finalization_batch(claim, &context.cycle.owner.root)
            .await?;
        match self
            .require_repair_context(&mut batch, claim, &context)
            .await
        {
            Ok(()) => Ok(Some(Box::new(context))),
            // An obsolete cycle grants no request authority. Its retained Complete remains
            // historical; the existing finalization boundary separately checks that plan.
            Err(ServiceError::ApprovalRequired) => Ok(None),
            Err(error) => Err(error),
        }
    }
    /// Rechecks the immutable original feedback context without granting stale validation eligibility.
    pub(super) async fn require_repair_context(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &RepairContext,
    ) -> Result<(), ServiceError> {
        let owner = &expected.cycle.owner;
        if !expected.continuation.matches(claim, &owner.root) {
            return Err(ServiceError::Conflict);
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        self.workspace_authority(claim, &expected.worker, &run)
            .await?;
        let row = batch
            .get(FINALIZATION_KIND, &repair_key(&claim.assignment_id)?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        if state.continuation != expected.continuation
            || state.cycle != *expected.cycle
            || state.participants.get(&expected.worker) != Some(&expected.prior_outcome_revision)
        {
            return Err(ServiceError::Conflict);
        }
        let outcome = batch
            .get("role_outcome", &actor(expected.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.revision != expected.prior_outcome_revision {
            return Err(ServiceError::Conflict);
        }
        self.require_finalization_plan(batch, &run, &expected.cycle.plan, &expected.cycle.approval)
            .await?;
        if expected.worker != owner.root
            && self
                .require_current_assignment_task(batch, claim, &expected.worker)
                .await?
                .plan
                != expected.cycle.plan
        {
            return Err(ServiceError::ApprovalRequired);
        }
        Ok(())
    }
    /// Adds only the actual task selected by the root's original feedback-bound response.
    pub(super) async fn enroll_repair_task(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        root: &RepairContext,
        task: &tasks::ApprovedTaskContext,
    ) -> Result<(), ServiceError> {
        self.require_repair_context(batch, claim, root).await?;
        if root.worker != root.cycle.owner.root
            || task.delegator != root.worker
            || task.plan != root.cycle.plan
        {
            return Err(ServiceError::Conflict);
        }
        let key = repair_key(&claim.assignment_id)?;
        let row = batch
            .get(FINALIZATION_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let mut state: RepairState =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        if state.participants.contains_key(&task.worker) {
            return Ok(());
        }
        let outcome = batch
            .get("role_outcome", &actor(task.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let dialog: roles::RoleDialog = serde_json::from_value(
            batch
                .get("role_dialog", &actor(task.worker.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?
                .body,
        )
        .map_err(|_| ServiceError::Unavailable)?;
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let summary = outcome
            .body
            .get("summary")
            .and_then(Value::as_str)
            .ok_or(ServiceError::Conflict)?;
        self.require_completed_role_call(batch, &run, &dialog, summary)
            .await?;
        state
            .participants
            .insert(task.worker.clone(), outcome.revision);
        batch
            .put(
                FINALIZATION_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(row.revision),
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        Ok(())
    }
    /// Completion cannot skip a selected task's actual new Complete.
    pub(super) async fn require_repair_completion(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        context: &RepairContext,
    ) -> Result<(), ServiceError> {
        self.require_repair_context(batch, claim, context).await?;
        if context.worker == context.cycle.owner.root {
            let row = batch
                .get(FINALIZATION_KIND, &repair_key(&claim.assignment_id)?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            let state: RepairState =
                serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
            for (worker, revision) in state.participants {
                if worker != context.worker
                    && batch
                        .get("role_outcome", &actor(worker.as_str())?)
                        .await
                        .map_err(database)?
                        .is_none_or(|outcome| outcome.revision == revision)
                {
                    return Err(ServiceError::Conflict);
                }
            }
        }
        Ok(())
    }
}
