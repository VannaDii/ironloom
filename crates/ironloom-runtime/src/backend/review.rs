//! Independent configured review on one exact current frozen source and confirmed gate target.
use super::*;
use assignments::AssignmentRun;
use ironloom_gates::factory::ReviewDecision;
use ironloom_storage::postgres::dispatch::DispatchLease;
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use sha2::{Digest, Sha256};
use tracing::Instrument;

const REVIEW_KIND: &str = "assignment_review";
/// Original service-created reviewer context marker, shared only by runtime siblings.
pub(super) const REVIEW_WORKER_KIND: &str = "review_worker";

/// One service-created independent reviewer and its exact immutable review target.
/// This handle never authorizes source edits or replaces human/GitHub delivery permissions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentReview {
    key: ActorId,
    root: WorkerId,
    worker: WorkerId,
    role: ActorId,
    brief: String,
    gates: AssignmentGateResults,
}
impl AssignmentReview {
    /// Actual original root worker for sibling integration authority checks.
    pub(super) fn root(&self) -> &WorkerId {
        &self.root
    }
    /// Actual new service-created reviewer; never supplied by a workflow proposal.
    pub fn worker(&self) -> &WorkerId {
        &self.worker
    }
    /// Original explicitly configured reviewer role, with no substitution.
    pub fn role(&self) -> &ActorId {
        &self.role
    }
    /// Exact persisted review brief used by the existing focused dialog.
    pub fn brief(&self) -> &str {
        &self.brief
    }
    /// Original complete gate binding for a serialized sibling continuation.
    pub(super) fn gates(&self) -> &AssignmentGateResults {
        &self.gates
    }
    /// Exact inspected source and freeze revision; later use must recheck current eligibility.
    pub fn content(&self) -> SourceValidationContent {
        self.gates.content()
    }
    /// Exact approved plan and material validation policy epoch.
    pub fn plan(&self) -> &ironloom_process_graph::factory::PlanRevision {
        self.gates.plan()
    }
}

/// An explicit original reviewer decision bound to the exact persisted review target.
/// Only the existing workflow consumer may record it; completion prose is never a verdict.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentReviewResult {
    target: AssignmentReview,
    decision: ReviewDecision,
    summary: String,
}
impl AssignmentReviewResult {
    /// Explicit independent review decision, with no implied delivery permission.
    pub fn decision(&self) -> ReviewDecision {
        self.decision
    }
    /// Original reviewer's explanation retained with this exact target.
    pub fn summary(&self) -> &str {
        &self.summary
    }
    /// Actual original reviewer and inspected target.
    pub fn target(&self) -> &AssignmentReview {
        &self.target
    }
}
/// Whether the original observed opinion was current when recorded; obsolete never upgrades.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReviewEligibility {
    /// Exact target remains eligible, subject to the mandatory later current-use guard.
    Current,
    /// Historical opinion only; a new explicit target and decision are required.
    Obsolete,
}
/// Original opinion and explicit current/obsolete stage result for the actual workflow consumer.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecordedAssignmentReview {
    pub(super) result: AssignmentReviewResult,
    pub(super) eligibility: ReviewEligibility,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewRecord {
    target: AssignmentReview,
    prepared: bool,
    result: Option<RecordedAssignmentReview>,
}

impl validation::Validate for ReviewRecord {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        let target = &self.target;
        if target.worker == target.root
            || review_key(&target.gates).ok().as_ref() != Some(&target.key)
            || target
                .gates
                .plan()
                .validation
                .as_ref()
                .is_none_or(|policy| policy.reviewer_role_id != target.role)
            || !target.gates.passed()
            || self.result.as_ref().is_some_and(|result| {
                !self.prepared
                    || result.result.target != *target
                    || result.result.summary.trim().is_empty()
            })
        {
            return Err(validation::ValidationErrors::field(
                "review",
                "exact_original_target_required",
            ));
        }
        validation::required("brief", &target.brief)
    }
}
impl Wire for ReviewRecord {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
impl FactoryBackend {
    /// Creates or reopens only the same exact review target under the original live assignment.
    /// Uses an actual new configured reviewer, empty source-write scope and existing worker grants
    /// and dialog registration. No Delegate invocation, new queue or role/model choice is invented.
    pub async fn prepare_assignment_review(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
        gates: &AssignmentGateResults,
    ) -> Result<AssignmentReview, ServiceError> {
        self.require_assignment_gate_results(claim, root, gates)
            .await?;
        if !gates.passed() {
            return Err(ServiceError::ApprovalRequired);
        }
        let key = review_key(gates)?;
        let (mut batch, run) = self.review_gate_batch(claim, root, gates).await?;
        let role = gates
            .plan()
            .validation
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?
            .reviewer_role_id
            .clone();
        self.require_review_configuration(&mut batch, &run, gates, &role)
            .await?;
        let existing = batch.get(REVIEW_KIND, &key).await.map_err(database)?;
        let target = if let Some(existing) = existing {
            let record = review_record(existing, &run)?;
            if record.target.key != key
                || record.target.root != *root
                || record.target.gates != *gates
                || record.target.role != role
            {
                return Err(ServiceError::Conflict);
            }
            record.target
        } else {
            let worker = WorkerId::new(format!("review-{}", uuid::Uuid::new_v4()))
                .map_err(|_| ServiceError::Unavailable)?;
            let brief = format!(
                "Independently inspect this exact frozen source and the approved criteria. Report an explicit Review decision; Complete is not approval. Do not edit source. Original target: {}",
                value(gates)?
            );
            let target = AssignmentReview {
                key: key.clone(),
                root: root.clone(),
                worker,
                role,
                brief,
                gates: gates.clone(),
            };
            batch
                .put(
                    REVIEW_KIND,
                    &key,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    None,
                    &value(&ReviewRecord {
                        target: target.clone(),
                        prepared: false,
                        result: None,
                    })?,
                )
                .await
                .map_err(database)?;
            batch
                .put(
                    REVIEW_WORKER_KIND,
                    &actor(target.worker.as_str())?,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    None,
                    &serde_json::json!({"target":key}),
                )
                .await
                .map_err(database)?;
            target
        };
        self.require_review_current(&mut batch, claim, &run).await?;
        (*batch)
            .commit(&serde_json::json!({"review":key}))
            .await
            .map_err(database)?;

        let paths = review_paths(&target)?;
        self.register_role_child(claim, &run, &target.role, &paths)
            .await?;
        // Re-read the assignment because genuine child registration may extend next_roles.
        let current = assignments::stored_run(
            self.store
                .get("assignment", &actor(run.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.assignment_id,
        )?;
        self.authorize_role_worker(claim, &current, &target.role, &target.worker)
            .await?;
        self.role_dialog(claim, &target.worker, &target.role, &target.brief)
            .await?;
        self.require_assignment_gate_results(claim, root, gates)
            .await?;
        let (mut batch, current) = self.review_gate_batch(claim, root, gates).await?;
        self.require_review_configuration(&mut batch, &current, gates, &target.role)
            .await?;
        self.require_readonly_reviewer(&mut batch, &current, &target)
            .await?;
        let saved = batch
            .get(REVIEW_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let mut record = review_record(saved, &current)?;
        if record.target != target {
            return Err(ServiceError::Conflict);
        }
        if !record.prepared {
            record.prepared = true;
            batch
                .put(
                    REVIEW_KIND,
                    &key,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    Some(revision),
                    &value(&record)?,
                )
                .await
                .map_err(database)?;
        }
        self.require_review_current(&mut batch, claim, &current)
            .await?;
        (*batch)
            .commit(&serde_json::json!({"review":key}))
            .await
            .map_err(database)?;
        Ok(target)
    }

    /// Reads only the original prepared context under current claim/session/worker authority.
    /// This permits a historical denied outcome after drift, but grants no current review eligibility.
    pub(super) async fn assignment_review_target(
        &self,
        claim: &DispatchLease,
        reviewer: &WorkerId,
    ) -> Result<AssignmentReview, ServiceError> {
        let pointer = self
            .store
            .get(REVIEW_WORKER_KIND, &actor(reviewer.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if pointer.project.as_ref() != Some(&claim.project_id)
            || pointer.assignment.as_ref() != Some(&claim.assignment_id)
            || pointer
                .body
                .as_object()
                .is_none_or(|object| object.len() != 1)
        {
            return Err(forbidden());
        }
        let key = actor(
            pointer
                .body
                .get("target")
                .and_then(Value::as_str)
                .ok_or(ServiceError::Unavailable)?,
        )?;
        let run = assignments::stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let saved = self
            .store
            .get(REVIEW_KIND, &key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = review_record(saved, &run)?;
        let target = record.target;
        if !record.prepared
            || target.key != key
            || target.worker != *reviewer
            || target.root == *reviewer
        {
            return Err(forbidden());
        }
        let _ = self.review_observation_batch(claim, &run, &target).await?;
        Ok(target)
    }

    /// Observes only the actual saved opinion on the original prepared target.
    /// Historical Obsolete remains historical; consumers must separately require current eligibility.
    pub(super) async fn assignment_review_result(
        &self,
        claim: &DispatchLease,
        prepared: &AssignmentReview,
    ) -> Result<Option<RecordedAssignmentReview>, ServiceError> {
        if self
            .assignment_review_target(claim, prepared.worker())
            .await?
            != *prepared
        {
            return Err(ServiceError::Conflict);
        }
        let run = assignments::stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let mut batch = self.review_observation_batch(claim, &run, prepared).await?;
        let saved = batch
            .get(REVIEW_KIND, &prepared.key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = review_record(saved, &run)?;
        if !record.prepared || record.target != *prepared {
            return Err(ServiceError::Conflict);
        }
        Ok(record.result)
    }

    /// Rechecks the actual reviewer context before any new review request or eligible decision.
    pub(super) async fn require_assignment_review_target(
        &self,
        claim: &DispatchLease,
        reviewer: &WorkerId,
    ) -> Result<AssignmentReview, ServiceError> {
        let target = self.assignment_review_target(claim, reviewer).await?;
        self.require_assignment_gate_results(claim, &target.root, &target.gates)
            .await?;
        let (mut batch, run) = self
            .review_gate_batch(claim, &target.root, &target.gates)
            .await?;
        self.require_review_configuration(&mut batch, &run, &target.gates, &target.role)
            .await?;
        self.require_readonly_reviewer(&mut batch, &run, &target)
            .await?;
        self.require_worker(
            &run.operator_id,
            reviewer,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_review_current(&mut batch, claim, &run).await?;
        Ok(target)
    }

    /// Records the actual reviewer's immutable opinion, never replacing an obsolete target.
    /// The sibling handler must first verify its exact durable original Review intent and worker.
    /// Obsolete opinions produce a failed correlated tool result and require a new prepared target.
    pub(super) async fn record_assignment_review(
        &self,
        claim: &DispatchLease,
        reviewer: &WorkerId,
        decision: ReviewDecision,
        summary: &str,
    ) -> Result<RecordedAssignmentReview, ServiceError> {
        let span = telemetry::assignment(claim);
        async {
            let measurement =
                ironloom_observability::telemetry::Operation::start(telemetry::REVIEW);
            let result = async {
                validation::required("summary", summary).map_err(ServiceError::Validation)?;
                let target = self.assignment_review_target(claim, reviewer).await?;
                let result = AssignmentReviewResult {
                    target: target.clone(),
                    decision,
                    summary: summary.into(),
                };
                let mut eligibility = if self
                    .require_assignment_review_target(claim, reviewer)
                    .await
                    .is_ok()
                {
                    ReviewEligibility::Current
                } else {
                    ReviewEligibility::Obsolete
                };
                let run = assignments::stored_run(
                    self.store
                        .get("assignment", &actor(claim.assignment_id.as_str())?)
                        .await
                        .map_err(database)?
                        .ok_or(ServiceError::Unavailable)?,
                    &claim.assignment_id,
                )?;
                self.record_project_name(&run).await;
                telemetry::record_worker(&run, &target.role, reviewer);
                let mut batch = self.review_observation_batch(claim, &run, &target).await?;
                if self
                    .require_current_plan_validation(&mut batch, target.plan())
                    .await
                    .is_err()
                    || self
                        .require_review_configuration(&mut batch, &run, &target.gates, &target.role)
                        .await
                        .is_err()
                    || self
                        .require_validation_record(&mut batch, claim, &target.content())
                        .await
                        .is_err()
                {
                    eligibility = ReviewEligibility::Obsolete;
                }
                let saved = batch
                    .get(REVIEW_KIND, &target.key)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?;
                let revision = saved.revision;
                let mut record = review_record(saved, &run)?;
                if !record.prepared || record.target != target {
                    return Err(ServiceError::Conflict);
                }
                let mut observed = RecordedAssignmentReview {
                    result,
                    eligibility,
                };
                if let Some(previous) = &record.result {
                    if previous.result != observed.result {
                        return Err(ServiceError::Conflict);
                    }
                    if previous.eligibility == ReviewEligibility::Obsolete {
                        observed.eligibility = ReviewEligibility::Obsolete;
                    }
                }
                record.result = Some(observed.clone());
                batch
                    .put(
                        REVIEW_KIND,
                        &target.key,
                        Some(&run.project_id),
                        Some(&actor(run.assignment_id.as_str())?),
                        Some(revision),
                        &value(&record)?,
                    )
                    .await
                    .map_err(database)?;
                self.require_review_current(&mut batch, claim, &run).await?;
                (*batch)
                    .commit(&value(&observed)?)
                    .await
                    .map_err(database)?;
                // Source capture can observe outside changes while locks are dropped. Preserve the opinion,
                // but never return a current stage if final exact-content verification now rejects it.
                if observed.eligibility == ReviewEligibility::Current
                    && self
                        .require_assignment_review_result(claim, &target.root, &observed.result)
                        .await
                        .is_err()
                {
                    observed.eligibility = ReviewEligibility::Obsolete;
                    let mut batch = self.review_observation_batch(claim, &run, &target).await?;
                    let saved = batch
                        .get(REVIEW_KIND, &target.key)
                        .await
                        .map_err(database)?
                        .ok_or(ServiceError::Conflict)?;
                    let revision = saved.revision;
                    let mut record = review_record(saved, &run)?;
                    if record.target != target
                        || record
                            .result
                            .as_ref()
                            .is_none_or(|previous| previous.result != observed.result)
                    {
                        return Err(ServiceError::Conflict);
                    }
                    record.result = Some(observed.clone());
                    batch
                        .put(
                            REVIEW_KIND,
                            &target.key,
                            Some(&run.project_id),
                            Some(&actor(run.assignment_id.as_str())?),
                            Some(revision),
                            &value(&record)?,
                        )
                        .await
                        .map_err(database)?;
                    self.require_review_current(&mut batch, claim, &run).await?;
                    (*batch)
                        .commit(&value(&observed)?)
                        .await
                        .map_err(database)?;
                }
                Ok(observed)
            }
            .await;
            telemetry::finish(measurement, &result);
            result
        }
        .instrument(span)
        .await
    }

    /// Requires the same persisted explicit verdict and all current original target authority.
    /// Even an eligible Approve is not human plan approval or GitHub merge/deployment authority.
    pub async fn require_assignment_review_result(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
        expected: &AssignmentReviewResult,
    ) -> Result<(), ServiceError> {
        if expected.target.root != *root {
            return Err(forbidden());
        }
        let target = self
            .require_assignment_review_target(claim, &expected.target.worker)
            .await?;
        if target != expected.target {
            return Err(ServiceError::Conflict);
        }
        let saved = self
            .store
            .get(REVIEW_KIND, &target.key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record: ReviewRecord = read(saved.body)?;
        if record.result.as_ref().is_none_or(|recorded| {
            recorded.eligibility != ReviewEligibility::Current || &recorded.result != expected
        }) {
            return Err(ServiceError::Conflict);
        }
        self.require_assignment_gate_results(claim, root, &target.gates)
            .await
    }

    /// Rechecks a saved current approval for only its exact frozen metadata commit continuation.
    pub(super) async fn require_source_commit_review(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentReviewResult,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        let target = &expected.target;
        if expected.decision != ReviewDecision::Approve
            || !target.gates.original_claim(claim, &target.root)
        {
            return Err(ServiceError::ApprovalRequired);
        }
        let saved = batch
            .get(REVIEW_KIND, &target.key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = review_record(saved, run)?;
        if !record.prepared
            || record.target != *target
            || record.result.as_ref().is_none_or(|saved| {
                saved.eligibility != ReviewEligibility::Current || saved.result != *expected
            })
        {
            return Err(ServiceError::Conflict);
        }
        self.require_source_commit_gates(batch, claim, run, &target.gates, id, inputs)
            .await?;
        self.require_review_configuration(batch, run, &target.gates, &target.role)
            .await?;
        self.require_readonly_reviewer(batch, run, target).await?;
        self.require_worker(
            &run.operator_id,
            &target.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_review_current(batch, claim, run).await
    }

    /// Rechecks the exact independent approval after all publication effects are settled.
    pub(super) async fn require_settled_publication_review(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentReviewResult,
    ) -> Result<(), ServiceError> {
        if expected.decision != ReviewDecision::Approve {
            return Err(ServiceError::ApprovalRequired);
        }
        self.require_settled_publication_gates(batch, claim, run, &expected.target.gates)
            .await?;
        self.require_assignment_review_record(batch, claim, &expected.target.root, expected)
            .await?;
        self.require_review_configuration(
            batch,
            run,
            &expected.target.gates,
            &expected.target.role,
        )
        .await?;
        self.require_readonly_reviewer(batch, run, &expected.target)
            .await?;
        self.require_worker(
            &run.operator_id,
            &expected.target.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_review_current(batch, claim, run).await
    }
    /// Rechecks the same review/configuration/worker for the fresh original publication continuation.
    pub(super) async fn require_publication_review(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentReviewResult,
        original: (&ActorId, &ActorId, &Value),
    ) -> Result<(), ServiceError> {
        if expected.decision != ReviewDecision::Approve {
            return Err(ServiceError::ApprovalRequired);
        }
        self.require_publication_gates(batch, claim, run, &expected.target.gates, original)
            .await?;
        self.require_assignment_review_record(batch, claim, &expected.target.root, expected)
            .await?;
        self.require_review_configuration(
            batch,
            run,
            &expected.target.gates,
            &expected.target.role,
        )
        .await?;
        self.require_readonly_reviewer(batch, run, &expected.target)
            .await?;
        self.require_worker(
            &run.operator_id,
            &expected.target.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_review_current(batch, claim, run).await
    }

    /// Rechecks only the exact typed ordered-integration finalization journal; ordinary guards
    /// retain their complete source-drain requirement and accept no caller-selected exclusion.
    pub(super) async fn require_integration_commit_review(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        expected: &AssignmentReviewResult,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        let target = &expected.target;
        if expected.decision != ReviewDecision::Approve
            || !target.gates.original_claim(claim, &target.root)
        {
            return Err(ServiceError::ApprovalRequired);
        }
        let saved = batch
            .get(REVIEW_KIND, &target.key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = review_record(saved, run)?;
        if !record.prepared
            || record.target != *target
            || record.result.as_ref().is_none_or(|saved| {
                saved.eligibility != ReviewEligibility::Current || saved.result != *expected
            })
        {
            return Err(ServiceError::Conflict);
        }
        self.require_integration_commit_gates(batch, claim, run, &target.gates, id, inputs)
            .await?;
        self.require_review_configuration(batch, run, &target.gates, &target.role)
            .await?;
        self.require_readonly_reviewer(batch, run, target).await?;
        self.require_worker(
            &run.operator_id,
            &target.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_review_current(batch, claim, run).await
    }

    /// Rechecks the immutable saved opinion under an already serialized current target.
    /// The caller must separately establish current gates/content/configuration before this check.
    pub(super) async fn require_assignment_review_record(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        root: &WorkerId,
        expected: &AssignmentReviewResult,
    ) -> Result<(), ServiceError> {
        if expected.target.root != *root || !expected.target.gates.original_claim(claim, root) {
            return Err(ServiceError::Conflict);
        }
        let saved = batch
            .get(REVIEW_KIND, &expected.target.key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if saved.project.as_ref() != Some(&claim.project_id)
            || saved.assignment.as_ref() != Some(&claim.assignment_id)
        {
            return Err(ServiceError::Conflict);
        }
        let record: ReviewRecord = read(saved.body)?;
        if record.target != expected.target
            || !record.prepared
            || record.result.as_ref().is_none_or(|recorded| {
                recorded.eligibility != ReviewEligibility::Current || recorded.result != *expected
            })
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    async fn review_observation_batch(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        target: &AssignmentReview,
    ) -> Result<Box<Batch>, ServiceError> {
        if !target.gates.original_claim(claim, &target.root) {
            return Err(ServiceError::Conflict);
        }
        let scope = actor(&format!("conversation:{}", run.conversation_id.as_str()))?;
        let mut batch = self
            .workspace_batch(run, &scope, &serde_json::json!({"review":target.key}))
            .await?;
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        self.workspace_authority(claim, &target.root, run).await?;
        self.require_readonly_reviewer(&mut batch, run, target)
            .await?;
        self.require_worker(
            &run.operator_id,
            &target.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_review_current(&mut batch, claim, run).await?;
        Ok(batch)
    }
    async fn require_review_configuration(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        gates: &AssignmentGateResults,
        role: &ActorId,
    ) -> Result<(), ServiceError> {
        if !gates.passed()
            || gates
                .plan()
                .validation
                .as_ref()
                .is_none_or(|policy| &policy.reviewer_role_id != role)
        {
            return Err(ServiceError::ApprovalRequired);
        }
        let (global, local) = self.configuration_records(Some(&run.project_id)).await?;
        let current = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                local.as_ref(),
                Some(batch),
            )
            .await?;
        let (original_role, original_profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        let (live_role, live_profile) =
            ironloom_supervisor::workflow::configured_role(&current.roles, &current.models, role)
                .map_err(ServiceError::Validation)?;
        if original_role != live_role
            || original_profile != live_profile
            || !gates
                .plan()
                .model_assignments
                .contains(&original_profile.profile_id)
        {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }
    async fn require_readonly_reviewer(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        target: &AssignmentReview,
    ) -> Result<(), ServiceError> {
        if target.worker == target.root {
            return Err(forbidden());
        }
        let saved = batch
            .get("role_scope", &actor(target.worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if saved.project.as_ref() != Some(&run.project_id)
            || saved.assignment.as_ref() != Some(&run.assignment_id)
            || saved.body.get("role_id") != Some(&value(&target.role)?)
        {
            return Err(forbidden());
        }
        let paths: WorkerPaths = read(
            saved
                .body
                .get("paths")
                .cloned()
                .ok_or(ServiceError::Unavailable)?,
        )?;
        if paths != review_paths(target)? {
            return Err(forbidden());
        }
        Ok(())
    }
    async fn require_review_current(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
    ) -> Result<(), ServiceError> {
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        Ok(())
    }
}
fn review_key(gates: &AssignmentGateResults) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "review-{}",
        hex::encode(Sha256::digest(value(gates)?.to_string().as_bytes()))
    ))
}
fn review_paths(target: &AssignmentReview) -> Result<WorkerPaths, ServiceError> {
    WorkerPaths::new(WorkerPathsData {
        assignment_id: target.gates.content().content.assignment_id.clone(),
        worker_id: target.worker.clone(),
        write_files: vec![],
        write_directories: vec![],
        artifact_area: format!("reviews/{}", target.key.as_str()),
    })
    .map_err(ServiceError::Validation)
}
fn review_record(saved: Record, run: &AssignmentRun) -> Result<ReviewRecord, ServiceError> {
    let record: ReviewRecord = read(saved.body)?;
    if saved.project.as_ref() != Some(&run.project_id)
        || saved.assignment.as_ref() != Some(&run.assignment_id)
        || record.target.gates.content().content.assignment_id != run.assignment_id
    {
        return Err(ServiceError::Conflict);
    }
    Ok(record)
}
