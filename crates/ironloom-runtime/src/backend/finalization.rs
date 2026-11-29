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
    /// Actual observations require role/operator judgment; this method does not loop repair.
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
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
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
        lease: &mut DispatchLease,
        heartbeat: &mut tokio::time::Interval,
    ) -> Result<AssignmentProgress, ServiceError> {
        let Some((key, mut record)) = self
            .poll_finalization(
                Box::pin(self.open_finalization(claim, root, summary)),
                lease,
                heartbeat,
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
                            lease,
                            heartbeat,
                        )
                        .await?;
                    FinalizationStage::Frozen(frozen.revision)
                }
                FinalizationStage::Frozen(revision) => {
                    let frozen = self
                        .poll_finalization(
                            Box::pin(self.freeze_assignment_source(claim, root)),
                            lease,
                            heartbeat,
                        )
                        .await?;
                    if frozen.revision != *revision {
                        return Err(ServiceError::Conflict);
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
                            lease,
                            heartbeat,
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
                            lease,
                            heartbeat,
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
                                lease,
                                heartbeat,
                            )
                            .await?;
                        FinalizationStage::Reviewer(reviewer)
                    }
                }
                FinalizationStage::Reviewer(target) => {
                    let observed = self
                        .drive_finalization_review(claim, target, &providers, lease, heartbeat)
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
                                    lease,
                                    heartbeat,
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
                        self.poll_finalization(
                            Box::pin(self.require_assignment_review_result(claim, root, review)),
                            lease,
                            heartbeat,
                        )
                        .await?;
                    }
                    return Ok(AssignmentProgress::Finalization(Box::new(handoff.clone())));
                }
            };
            record = self
                .poll_finalization(
                    Box::pin(self.save_finalization(claim, &key, &record, next)),
                    lease,
                    heartbeat,
                )
                .await?;
        }
    }
    async fn poll_finalization<T>(
        &self,
        operation: BoxFuture<'_, Result<T, ServiceError>>,
        lease: &mut DispatchLease,
        heartbeat: &mut tokio::time::Interval,
    ) -> Result<T, ServiceError> {
        let maintenance = self.maintain_assignment(lease, heartbeat);
        tokio::pin!(operation, maintenance);
        tokio::select! {
            biased;
            result=&mut operation=>result,
            owner=&mut maintenance=>{
                // Do not abandon an already admitted physical operation on owner loss. Its own
                // boundary observes completion/uncertainty; no next stage is admitted afterward.
                match operation.await {Ok(_)=>owner.and(Err(ServiceError::Unavailable)),Err(error)=>Err(error)}
            }
        }
    }
    async fn drive_finalization_review(
        self: &Arc<Self>,
        claim: &DispatchLease,
        target: &AssignmentReview,
        providers: &roles::RoleProviders,
        lease: &mut DispatchLease,
        heartbeat: &mut tokio::time::Interval,
    ) -> Result<ReviewProgress, ServiceError> {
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
                    lease,
                    heartbeat,
                )
                .await;
            let step = match step {
                Ok(step) => step,
                Err(error) => {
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
                        return Err(ServiceError::Conflict);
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
    async fn finalization_batch(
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
