//! Explicit same-worker commit decisions preserve completed work and its exact reviewed target.
use super::*;
use ironloom_gates::factory::ReviewDecision;
use ironloom_storage::postgres::dispatch::DispatchLease;
use roles::RoleDialog;

const ROUND_KIND: &str = "assignment_decision_round";
const ROUND_ARCHIVE_KIND: &str = "assignment_decision_history";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "target",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum DecisionPurpose {
    SourceCommit,
    IntegrateSource(Box<AssignmentIntegrationTarget>),
    FinalizeIntegration(Box<AssignmentIntegrationMaterialization>),
    IntegrationRepair(Box<AssignmentIntegrationMaterialization>),
}
/// One service-created decision after actual task completion and current independent approval.
/// This is an immutable request target, never a source-write or delivery grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentDecisionRound {
    purpose: DecisionPurpose,
    number: Counter,
    task: tasks::ApprovedTaskContext,
    review: AssignmentReviewResult,
    prior_complete: ToolCallId,
    prior_outcome_revision: u64,
    prior_outcome: RoleOutcome,
}
impl AssignmentDecisionRound {
    /// Exact prepared materialization target, available only to runtime siblings.
    pub(super) fn integration_target(&self) -> Option<&AssignmentIntegrationTarget> {
        match &self.purpose {
            DecisionPurpose::IntegrateSource(target) => Some(target),
            _ => None,
        }
    }
    /// Exact previously observed materialization for this finalization decision.
    pub(super) fn integration_materialization(
        &self,
    ) -> Option<&AssignmentIntegrationMaterialization> {
        match &self.purpose {
            DecisionPurpose::FinalizeIntegration(target) => Some(target),
            _ => None,
        }
    }
    /// Whether this round permits the original single-parent source commit operation.
    pub(super) fn is_source_commit(&self) -> bool {
        matches!(self.purpose, DecisionPurpose::SourceCommit)
    }
    /// Exact materialization of the original implementor repair decision.
    pub(super) fn repair_materialization(&self) -> Option<&AssignmentIntegrationMaterialization> {
        match &self.purpose {
            DecisionPurpose::IntegrationRepair(target) => Some(target),
            _ => None,
        }
    }
    /// Whether this exact materialization-bound round permits current approved repair tools.
    pub(super) fn is_integration_repair(&self) -> bool {
        matches!(self.purpose, DecisionPurpose::IntegrationRepair(_))
    }
    /// Monotonic decision number for this original actual worker.
    pub fn number(&self) -> Counter {
        self.number
    }
    /// Same original task worker; no replacement role is selected.
    pub fn worker(&self) -> &WorkerId {
        &self.task.worker
    }
    /// Exact original reviewed source, freeze, gates and policy supplied to this decision.
    pub fn review(&self) -> &AssignmentReviewResult {
        &self.review
    }
    /// Actual earlier successful Complete call retained in the focused transcript.
    pub fn prior_complete(&self) -> &ToolCallId {
        &self.prior_complete
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleOutcome {
    worker_id: WorkerId,
    role_id: ActorId,
    summary: String,
}
impl validation::Validate for AssignmentDecisionRound {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        validation::positive("number", self.number)?;
        validation::positive(
            "prior_outcome_revision",
            Counter::new(self.prior_outcome_revision),
        )?;
        validation::Validate::validate(&self.task)?;
        let exact_purpose = match &self.purpose {
            DecisionPurpose::SourceCommit => true,
            DecisionPurpose::IntegrateSource(target) => {
                target.worker() == &self.task.worker && target.review() == &self.review
            }
            DecisionPurpose::FinalizeIntegration(materialized)
            | DecisionPurpose::IntegrationRepair(materialized) => {
                materialized.target().worker() == &self.task.worker
                    && materialized.target().review().target().plan() == self.review.target().plan()
            }
        };
        if !exact_purpose
            || self.prior_outcome.worker_id != self.task.worker
            || self.prior_outcome.role_id != self.task.task.role_id
            || self.task.plan != *self.review.target().plan()
            || self.review.decision() != ReviewDecision::Approve
            || self.prior_outcome.summary.trim().is_empty()
        {
            return Err(validation::ValidationErrors::field(
                "round",
                "original_completed_target_required",
            ));
        }
        Ok(())
    }
}
impl Wire for AssignmentDecisionRound {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
impl FactoryBackend {
    /// Prepares an explicit same-worker commit decision without erasing its previous Complete.
    /// This method does not start inference, loop repair, renew after return or grant delivery rights.
    pub async fn prepare_assignment_commit_round(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        review: &AssignmentReviewResult,
    ) -> Result<AssignmentDecisionRound, ServiceError> {
        self.prepare_assignment_decision_round(claim, worker, review, DecisionPurpose::SourceCommit)
            .await
    }
    /// Prepares a genuine decision on one immutable ordered source target, without merging.
    pub async fn prepare_assignment_integration_round(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        target: &AssignmentIntegrationTarget,
    ) -> Result<AssignmentDecisionRound, ServiceError> {
        self.require_assignment_integration_target(claim, worker, target)
            .await?;
        self.prepare_assignment_decision_round(
            claim,
            worker,
            target.review(),
            DecisionPurpose::IntegrateSource(Box::new(target.clone())),
        )
        .await
    }
    /// Prepares finalization only for an actual materialization and fresh combined review.
    /// This does not prepare repair work or grant publication authority.
    pub async fn prepare_assignment_integration_finalization_round(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        materialized: &AssignmentIntegrationMaterialization,
        review: &AssignmentReviewResult,
    ) -> Result<AssignmentDecisionRound, ServiceError> {
        self.require_assignment_integration_materialization(claim, worker, materialized)
            .await?;
        self.prepare_assignment_decision_round(
            claim,
            worker,
            review,
            DecisionPurpose::FinalizeIntegration(Box::new(materialized.clone())),
        )
        .await
    }
    /// Prepares one explicit scoped repair decision on an observed materialization, preserving
    /// prior completion. This never loops repair or expands the approved task's paths/permissions.
    pub async fn prepare_assignment_integration_repair_round(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        materialized: &AssignmentIntegrationMaterialization,
    ) -> Result<AssignmentDecisionRound, ServiceError> {
        self.require_assignment_integration_materialization(claim, worker, materialized)
            .await?;
        self.prepare_assignment_decision_round(
            claim,
            worker,
            materialized.target().review(),
            DecisionPurpose::IntegrationRepair(Box::new(materialized.clone())),
        )
        .await
    }
    async fn prepare_assignment_decision_round(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        review: &AssignmentReviewResult,
        purpose: DecisionPurpose,
    ) -> Result<AssignmentDecisionRound, ServiceError> {
        let root = review.target().root();
        if !matches!(purpose, DecisionPurpose::IntegrationRepair(_)) {
            self.require_assignment_review_result(claim, root, review)
                .await?;
        }
        if review.decision() != ReviewDecision::Approve {
            return Err(ServiceError::ApprovalRequired);
        }
        let (mut batch, run) = if matches!(purpose, DecisionPurpose::IntegrationRepair(_)) {
            let mut batch = self.commit_batch(claim, worker).await?;
            let run = assignments::stored_run(
                batch
                    .get("assignment", &actor(claim.assignment_id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Unavailable)?,
                &claim.assignment_id,
            )?;
            if let DecisionPurpose::IntegrationRepair(materialized) = &purpose {
                self.require_integration_materialization_record(
                    &mut batch,
                    claim,
                    worker,
                    materialized,
                )
                .await?;
            }
            (batch, run)
        } else {
            self.review_gate_batch(claim, root, review.target().gates())
                .await?
        };
        let task = self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?;
        if !matches!(purpose, DecisionPurpose::IntegrationRepair(_)) {
            self.require_assignment_review_record(&mut batch, claim, root, review)
                .await?;
        }
        if task.plan != *review.target().plan() {
            return Err(ServiceError::ApprovalRequired);
        }
        let key = actor(worker.as_str())?;
        let outcome = batch
            .get("role_outcome", &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.project.as_ref() != Some(&run.project_id)
            || outcome.assignment.as_ref() != Some(&run.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let prior_outcome: RoleOutcome =
            serde_json::from_value(outcome.body).map_err(|_| ServiceError::Unavailable)?;
        let saved = batch
            .get("role_dialog", &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if saved.project.as_ref() != Some(&run.project_id)
            || saved.assignment.as_ref() != Some(&run.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let dialog_revision = saved.revision;
        let dialog: RoleDialog =
            serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
        if dialog.worker_id != *worker || dialog.revision.get() != dialog_revision {
            return Err(ServiceError::Conflict);
        }
        validation::Validate::validate(&dialog).map_err(ServiceError::Validation)?;
        let prior_complete = self
            .require_completed_role_call(&mut batch, &run, &dialog, &prior_outcome.summary)
            .await?;
        let previous = batch.get(ROUND_KIND, &key).await.map_err(database)?;
        let previous_round = previous
            .as_ref()
            .map(|row| read::<AssignmentDecisionRound>(row.body.clone()))
            .transpose()?;
        if let Some(previous) = &previous_round {
            if previous.prior_outcome_revision == outcome.revision {
                if previous.task == task
                    && previous.review == *review
                    && previous.purpose == purpose
                    && previous.prior_complete == prior_complete
                {
                    return Ok(previous.clone());
                }
                if previous.is_integration_repair() {
                    // Resolved edit calls are not a new task completion. The actual repair worker
                    // must report a fresh Complete before another Git/repair decision can begin.
                    return Err(ServiceError::Conflict);
                }
                // A new explicit round may follow an actually resolved old response, but
                // cannot replace an unobserved/pending decision or retry uncertain work.
                // require_completed_role_call above rejects every pending request/tool.
                let resolved = dialog.call_contexts.iter().any(|(call, context)| {
                    context.commit_round.as_deref() == Some(previous)
                        && dialog.messages.iter().any(|message| {
                            message
                                .tool_result
                                .as_ref()
                                .is_some_and(|result| &result.tool_call_id == call)
                        })
                });
                if previous.review.target().gates().original_claim(claim, root) && !resolved {
                    return Err(ServiceError::Conflict);
                }
            }
            if previous.prior_outcome_revision > outcome.revision {
                return Err(ServiceError::Conflict);
            }
        }
        let number = previous_round
            .as_ref()
            .map_or(Some(1), |round| round.number.get().checked_add(1))
            .ok_or(ServiceError::Conflict)?;
        let round = AssignmentDecisionRound {
            purpose,
            number: Counter::new(number),
            task,
            review: review.clone(),
            prior_complete,
            prior_outcome_revision: outcome.revision,
            prior_outcome,
        };
        validation::Validate::validate(&round).map_err(ServiceError::Validation)?;
        let archive = actor(&format!("{}:{}", worker.as_str(), number))?;
        batch
            .put(
                ROUND_ARCHIVE_KIND,
                &archive,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                None,
                &value(&round)?,
            )
            .await
            .map_err(database)?;
        batch
            .put(
                ROUND_KIND,
                &key,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                previous.map(|row| row.revision),
                &value(&round)?,
            )
            .await
            .map_err(database)?;
        (*batch)
            .commit(&serde_json::json!({"round":number,"worker_id":worker}))
            .await
            .map_err(database)?;
        Ok(round)
    }
    /// Rechecks the exact original pending decision and current reviewed target before new work.
    pub async fn require_assignment_commit_round(
        &self,
        claim: &DispatchLease,
        expected: &AssignmentDecisionRound,
    ) -> Result<(), ServiceError> {
        if let DecisionPurpose::IntegrationRepair(materialized) = &expected.purpose {
            self.require_assignment_integration_materialization(
                claim,
                expected.worker(),
                materialized,
            )
            .await?;
            let mut batch = self.commit_batch(claim, expected.worker()).await?;
            return self
                .require_commit_round_record(&mut batch, claim, expected)
                .await;
        }
        match &expected.purpose {
            DecisionPurpose::SourceCommit => {}
            DecisionPurpose::IntegrateSource(target) => {
                self.require_assignment_integration_target(claim, expected.worker(), target)
                    .await?
            }
            DecisionPurpose::FinalizeIntegration(materialized)
            | DecisionPurpose::IntegrationRepair(materialized) => {
                self.require_assignment_integration_materialization(
                    claim,
                    expected.worker(),
                    materialized,
                )
                .await?
            }
        }
        self.require_assignment_review_result(
            claim,
            expected.review.target().root(),
            &expected.review,
        )
        .await?;
        let (mut batch, _) = self
            .review_gate_batch(
                claim,
                expected.review.target().root(),
                expected.review.target().gates(),
            )
            .await?;
        self.require_commit_round_record(&mut batch, claim, expected)
            .await
    }
    /// Reads only the explicit existing original worker round; it never creates one implicitly.
    pub(super) async fn assignment_commit_round(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<Option<AssignmentDecisionRound>, ServiceError> {
        let row = self
            .store
            .get(ROUND_KIND, &actor(worker.as_str())?)
            .await
            .map_err(database)?;
        let Some(row) = row else {
            return Ok(None);
        };
        if row.project.as_ref() != Some(&claim.project_id)
            || row.assignment.as_ref() != Some(&claim.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let round: AssignmentDecisionRound = read(row.body)?;
        if round.worker() != worker {
            return Err(ServiceError::Conflict);
        }
        Ok(Some(round))
    }
    /// Tests the genuine new Complete of this exact original source-commit decision.
    /// Historical task completion cannot skip a newly prepared round on replay.
    pub(super) async fn source_commit_round_completed(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        review: &AssignmentReviewResult,
    ) -> Result<bool, ServiceError> {
        let Some(round) = self.assignment_commit_round(claim, worker).await? else {
            return Ok(false);
        };
        if !round.is_source_commit() || round.review() != review {
            return Ok(false);
        }
        self.delivery_round_completed(claim, &round).await
    }
    /// Requires a genuine correlated new Complete on this exact original decision.
    pub(super) async fn delivery_round_completed(
        &self,
        claim: &DispatchLease,
        round: &AssignmentDecisionRound,
    ) -> Result<bool, ServiceError> {
        let worker = round.worker();
        let mut batch = self.commit_batch(claim, worker).await?;
        let Some(saved) = batch
            .get(ROUND_KIND, &actor(worker.as_str())?)
            .await
            .map_err(database)?
        else {
            return Ok(false);
        };
        if read::<AssignmentDecisionRound>(saved.body)? != *round {
            return Err(ServiceError::Conflict);
        }
        if self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?
            != round.task
        {
            return Err(ServiceError::Conflict);
        }
        let Some(outcome) = batch
            .get("role_outcome", &actor(worker.as_str())?)
            .await
            .map_err(database)?
        else {
            return Ok(false);
        };
        if outcome.revision <= round.prior_outcome_revision {
            return Ok(false);
        }
        if outcome.project.as_ref() != Some(&claim.project_id)
            || outcome.assignment.as_ref() != Some(&claim.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let outcome: RoleOutcome =
            serde_json::from_value(outcome.body).map_err(|_| ServiceError::Unavailable)?;
        let saved = batch
            .get("role_dialog", &actor(worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let dialog: RoleDialog = read(saved.body)?;
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?,
            &claim.assignment_id,
        )?;
        let call = self
            .require_completed_role_call(&mut batch, &run, &dialog, &outcome.summary)
            .await?;
        Ok(dialog
            .call_contexts
            .get(&call)
            .is_some_and(|context| context.commit_round.as_deref() == Some(round)))
    }
    /// Serialized exact-target admission; never excludes a pending source mutation journal.
    pub(super) async fn require_commit_round_record(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &AssignmentDecisionRound,
    ) -> Result<(), ServiceError> {
        self.require_decision_round_identity(batch, claim, expected)
            .await?;
        self.require_round_source_view(batch, claim, expected)
            .await?;
        if let DecisionPurpose::IntegrationRepair(materialized) = &expected.purpose {
            return self
                .require_integration_materialization_record(
                    batch,
                    claim,
                    expected.worker(),
                    materialized,
                )
                .await;
        }
        self.require_assignment_review_record(
            batch,
            claim,
            expected.review.target().root(),
            &expected.review,
        )
        .await?;
        Ok(())
    }
    /// Observes only the exact original round under its current task and owner. It grants no new
    /// effect or target eligibility; a Complete summary after admitted integration stays history.
    pub(super) async fn require_decision_round_identity(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &AssignmentDecisionRound,
    ) -> Result<(), ServiceError> {
        if self
            .require_current_assignment_task(batch, claim, expected.worker())
            .await?
            != expected.task
        {
            return Err(ServiceError::Conflict);
        }
        let key = actor(expected.worker().as_str())?;
        let row = batch
            .get(ROUND_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if read::<AssignmentDecisionRound>(row.body)? != *expected {
            return Err(ServiceError::Conflict);
        }
        let outcome = batch
            .get("role_outcome", &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if outcome.revision != expected.prior_outcome_revision
            || serde_json::from_value::<RoleOutcome>(outcome.body)
                .map_err(|_| ServiceError::Unavailable)?
                != expected.prior_outcome
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
    async fn require_round_source_view(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        round: &AssignmentDecisionRound,
    ) -> Result<(), ServiceError> {
        let source = match &round.purpose {
            DecisionPurpose::SourceCommit => return Ok(()),
            DecisionPurpose::IntegrateSource(target) => target.source_assignment(),
            DecisionPurpose::FinalizeIntegration(materialized)
            | DecisionPurpose::IntegrationRepair(materialized) => {
                materialized.target().source_assignment()
            }
        };
        let run = assignments::stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let check = AuthorityCheck::new(AuthorityCheckData {
            operator_id: run.operator_id,
            worker_id: Some(round.worker().clone()),
            assignment_id: Some(claim.assignment_id.clone()),
            resource: Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(source.as_str())?,
                project_id: Some(claim.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            permission: Permission::View,
            authorization_model: model_revision(),
        })
        .map_err(ServiceError::Validation)?;
        match self.authority.check(check).await {
            AuthorizationOutcome::Allowed => Ok(()),
            AuthorizationOutcome::Denied => Err(forbidden()),
            AuthorizationOutcome::ApprovalRequired => Err(ServiceError::ApprovalRequired),
            AuthorizationOutcome::Unavailable => Err(ServiceError::Unavailable),
        }
    }
    /// An explicitly prepared source-writing repair makes its old Complete historical until the
    /// same worker records a genuinely new outcome. Reads only the existing round and outcome CAS.
    pub(super) async fn assignment_repair_active(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        outcome_revision: u64,
    ) -> Result<bool, ServiceError> {
        if self
            .finite_repair_active(batch, claim, worker, outcome_revision)
            .await?
        {
            return Ok(true);
        }
        let Some(saved) = batch
            .get(ROUND_KIND, &actor(worker.as_str())?)
            .await
            .map_err(database)?
        else {
            return Ok(false);
        };
        if saved.project.as_ref() != Some(&claim.project_id)
            || saved.assignment.as_ref() != Some(&claim.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let round: AssignmentDecisionRound = read(saved.body)?;
        if round.worker() != worker {
            return Err(ServiceError::Conflict);
        }
        Ok(round.is_integration_repair() && round.prior_outcome_revision == outcome_revision)
    }
    /// Whether the retained prior outcome is the one explicitly continued by this round.
    pub(super) async fn commit_round_continues(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        revision: u64,
    ) -> Result<bool, ServiceError> {
        let Some(round) = self.assignment_commit_round(claim, worker).await? else {
            return Ok(false);
        };
        if round.prior_outcome_revision != revision {
            return Ok(false);
        }
        Ok(true)
    }
}
