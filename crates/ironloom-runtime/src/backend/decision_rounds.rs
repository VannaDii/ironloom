//! Explicit same-worker commit decisions preserve completed work and its exact reviewed target.
use super::*;
use ironloom_gates::factory::ReviewDecision;
use ironloom_storage::postgres::dispatch::DispatchLease;
use roles::RoleDialog;

const ROUND_KIND: &str = "assignment_decision_round";
const ROUND_ARCHIVE_KIND: &str = "assignment_decision_history";

/// One service-created decision after actual task completion and current independent approval.
/// This is an immutable request target, never a source-write or delivery grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentDecisionRound {
    number: Counter,
    task: tasks::ApprovedTaskContext,
    review: AssignmentReviewResult,
    prior_complete: ToolCallId,
    prior_outcome_revision: u64,
    prior_outcome: RoleOutcome,
}
impl AssignmentDecisionRound {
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
        if self.prior_outcome.worker_id != self.task.worker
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
        let root = review.target().root();
        self.require_assignment_review_result(claim, root, review)
            .await?;
        if review.decision() != ReviewDecision::Approve {
            return Err(ServiceError::ApprovalRequired);
        }
        let (mut batch, run) = self
            .review_gate_batch(claim, root, review.target().gates())
            .await?;
        let task = self
            .require_current_assignment_task(&mut batch, claim, worker)
            .await?;
        self.require_assignment_review_record(&mut batch, claim, root, review)
            .await?;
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
                    && previous.prior_complete == prior_complete
                {
                    return Ok(previous.clone());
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
    /// Serialized exact-target admission; never excludes a pending source mutation journal.
    pub(super) async fn require_commit_round_record(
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
        self.require_assignment_review_record(
            batch,
            claim,
            expected.review.target().root(),
            &expected.review,
        )
        .await?;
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
