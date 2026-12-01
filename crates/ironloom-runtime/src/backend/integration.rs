//! Fixed local source commits retain original task, validation and native effect ownership.
//! These records grant no branch publication, GitHub merge or deployment permission.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_gates::factory::ReviewDecision;
use ironloom_storage::postgres::{dispatch::DispatchLease, mutations::MutationState};
use ironloom_worktrees::{
    commits::{CommitPreparation, SourceCommit, StagedCommit},
    lifecycle::Workspace,
};
use sha2::{Digest, Sha256};
use tasks::ApprovedTaskContext;
use tracing::{Instrument, instrument::WithSubscriber};

const COMMIT_KIND: &str = "assignment_source_commit";

/// One original observed local commit and its immutable approved task/review binding.
/// Every later integration or delivery use must recheck current authority separately.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentSourceCommit {
    operation: ActorId,
    request: CommitRequest,
    native: SourceCommit,
}
impl AssignmentSourceCommit {
    /// Exact resulting local Git commit; this never authorizes publication.
    pub fn commit(&self) -> &SourceCommit {
        &self.native
    }
    /// Original explicitly approved requested paths, with ordinary ignore rules retained.
    pub fn paths(&self) -> &[String] {
        &self.request.paths
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitRequest {
    worker: WorkerId,
    review: AssignmentReviewResult,
    paths: Vec<String>,
    message: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitRecord {
    task: ApprovedTaskContext,
    request: CommitRequest,
    original: CommitPreparation,
    staged: Option<StagedCommit>,
    result: Option<AssignmentSourceCommit>,
}
impl CommitRecord {
    fn inputs(&self) -> Result<Value, ServiceError> {
        Ok(serde_json::json!({"task":self.task,"request":self.request,"original":self.original}))
    }
}

/// Exact historical service commit selected by the authorized source assignment's current HEAD.
/// Source claims are provenance only; every destination use needs current independent authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BoundSourceCommit {
    pub(super) selection: ironloom_process_graph::factory::PlanIntegration,
    pub(super) operation: ActorId,
    pub(super) commit: SourceCommit,
}
const SOURCE_RECORD_PAGE: i64 = 100;

impl FactoryBackend {
    /// Resolves one exact Applied record at the existing source assignment HEAD. The caller holds
    /// the project Git lock and has checked the current destination task. Older commits remain
    /// normal history; duplicate matches, manual HEADs and mismatched provenance fail closed.
    pub(super) async fn bound_source_commit(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        destination: &AssignmentRun,
        worker: &WorkerId,
        selection: &ironloom_process_graph::factory::PlanIntegration,
    ) -> Result<BoundSourceCommit, ServiceError> {
        if selection.source_assignment == claim.assignment_id {
            return Err(ServiceError::Conflict);
        }
        self.require_integration_source_view(destination, worker, &selection.source_assignment)
            .await?;
        // Do not expose a foreign assignment's existence or metadata before the actual View check.
        let source = stored_run(
            batch
                .get("assignment", &actor(selection.source_assignment.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &selection.source_assignment,
        )?;
        if source.project_id != claim.project_id || source.owner_node != claim.node_id {
            return Err(ServiceError::Unavailable);
        }
        let saved = batch
            .get(
                workspaces::WORKSPACE_KIND,
                &actor(source.assignment_id.as_str())?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let workspace_binding: ironloom_worktrees::factory::AssignmentWorkspace = read(saved.body)?;
        if workspace_binding.base_revision != selection.source_start_revision {
            return Err(ServiceError::Conflict);
        }
        let workspace = self
            .attach_recorded_workspace(batch, &source, &claim.node_id)
            .await?;
        let head = workspace.observed_revision().await.map_err(commit_error)?;
        let mut selected = None;
        let mut after = None;
        loop {
            let rows = batch
                .assigned_records(
                    COMMIT_KIND,
                    &source.assignment_id,
                    after.as_ref(),
                    SOURCE_RECORD_PAGE,
                )
                .await
                .map_err(database)?;
            if rows.is_empty() {
                break;
            }
            for (id, saved) in rows {
                after = Some(id.clone());
                if saved.project.as_ref() != Some(&claim.project_id)
                    || saved.assignment.as_ref() != Some(&source.assignment_id)
                {
                    return Err(ServiceError::Conflict);
                }
                let record: CommitRecord =
                    serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
                validation::Validate::validate(&record.task).map_err(ServiceError::Validation)?;
                let Some(result) = &record.result else {
                    continue;
                };
                if result.native.commit() != &head {
                    continue;
                }
                if selected.is_some()
                    || result.operation != id
                    || result.request != record.request
                    || record.task.plan.project_id != claim.project_id
                    || record.task.worker != record.request.worker
                    || !source_plan_matches(selection, &record.task.plan)
                    || record.request.review.target().plan() != &record.task.plan
                {
                    return Err(ServiceError::Conflict);
                }
                let mutation = self
                    .store
                    .mutation(&id)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?;
                let content = record.request.review.target().content();
                if content.content.assignment_id != source.assignment_id
                    || mutation.assignment_id != source.assignment_id
                    || mutation.fence != content.content.mutation_fence
                    || mutation.operation.as_str()
                        != ironloom_storage::postgres::source_commits::SOURCE_COMMIT_OPERATION
                    || mutation.state != MutationState::Applied
                    || mutation.body
                        != serde_json::json!({"freeze_revision":content.freeze_revision,"inputs":record.inputs()?})
                {
                    return Err(ServiceError::Conflict);
                }
                workspace
                    .verify_source_commit_object(
                        &record.original,
                        record.staged.as_ref().ok_or(ServiceError::Conflict)?,
                        &result.native,
                    )
                    .await
                    .map_err(commit_error)?;
                selected = Some(BoundSourceCommit {
                    selection: selection.clone(),
                    operation: id,
                    commit: result.native.clone(),
                });
            }
        }
        if workspace.observed_revision().await.map_err(commit_error)? != head {
            return Err(ServiceError::Conflict);
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active(&destination.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        // The current native HEAD was positively observed but is not an eligible service result.
        // An old response must resolve as obsolete, not wait as if the source could not be read.
        selected.ok_or(ServiceError::Conflict)
    }

    /// Rechecks current importing human/worker View independently from historical source leases.
    pub(super) async fn require_integration_source_view(
        &self,
        destination: &AssignmentRun,
        worker: &WorkerId,
        source: &AssignmentId,
    ) -> Result<(), ServiceError> {
        let check = AuthorityCheck::new(AuthorityCheckData {
            operator_id: destination.operator_id.clone(),
            worker_id: Some(worker.clone()),
            assignment_id: Some(destination.assignment_id.clone()),
            resource: Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(source.as_str())?,
                project_id: Some(destination.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            permission: Permission::View,
            authorization_model: model_revision(),
        })
        .map_err(ServiceError::Validation)?;
        match self.authority.check(check).await {
            AuthorizationOutcome::Allowed => {}
            AuthorizationOutcome::Denied => return Err(forbidden()),
            AuthorizationOutcome::ApprovalRequired => return Err(ServiceError::ApprovalRequired),
            AuthorizationOutcome::Unavailable => return Err(ServiceError::Unavailable),
        }
        Ok(())
    }

    /// Commits only explicit approved task paths over exact frozen, gated and independently reviewed
    /// content. The original inputs commit before native staging. Caller loss does not abandon the
    /// owned continuation; a pending/uncertain retry never stages or commits again. Existing unrelated
    /// staged changes are preserved and rejected, and missing configured Git identity is unavailable.
    pub async fn commit_assignment_source(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        review: AssignmentReviewResult,
        paths: Vec<String>,
        message: String,
    ) -> Result<AssignmentSourceCommit, ServiceError> {
        tokio::spawn(
            async move {
                let owner = self.owner_leases.acquire(&self.store, &claim).await?;
                let result = self
                    .commit_source_owned(
                        claim,
                        CommitRequest {
                            worker,
                            review,
                            paths,
                            message,
                        },
                        None,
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

    /// Only the actual saved role effect may classify a positively unadmitted rejection.
    pub(super) async fn commit_assignment_source_effect(
        self: Arc<Self>,
        claim: DispatchLease,
        worker: WorkerId,
        review: AssignmentReviewResult,
        proposal: (Vec<String>, String),
        call: ToolCallId,
    ) -> Result<integration_order::IntegrationEffect<AssignmentSourceCommit>, ServiceError> {
        let request = CommitRequest {
            worker,
            review,
            paths: proposal.0,
            message: proposal.1,
        };
        let backend = self.clone();
        let original_claim = claim.clone();
        let original_request = request.clone();
        let result = tokio::spawn(
            async move {
                let owner = backend
                    .owner_leases
                    .acquire(&backend.store, &original_claim)
                    .await?;
                let result = backend
                    .commit_source_owned(
                        original_claim,
                        original_request,
                        Some(call),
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
        .map_err(|_| ServiceError::Unavailable)?;
        match result {
            Ok(result) => Ok(integration_order::IntegrationEffect::Applied(result)),
            Err(error) => {
                if matches!(
                    error,
                    ServiceError::Conflict | ServiceError::ApprovalRequired
                ) {
                    let mut batch = self.commit_batch(&claim, &request.worker).await?;
                    if self
                        .source_commit_unadmitted_in_batch(
                            &mut batch,
                            &claim,
                            &request.worker,
                            &request.review,
                            (&request.paths, &request.message),
                        )
                        .await?
                    {
                        return Ok(integration_order::IntegrationEffect::Rejected);
                    }
                }
                Err(error)
            }
        }
    }

    /// Caller holds conversation/project/config/dispatch through Failed result persistence.
    pub(super) async fn source_commit_unadmitted_in_batch(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
        review: &AssignmentReviewResult,
        proposal: (&[String], &str),
    ) -> Result<bool, ServiceError> {
        let task = self
            .require_current_assignment_task(batch, claim, worker)
            .await?;
        if task.plan != *review.target().plan() {
            return Err(ServiceError::Conflict);
        }
        require_paths(&task, proposal.0)?;
        let request = CommitRequest {
            worker: worker.clone(),
            review: review.clone(),
            paths: proposal.0.to_vec(),
            message: proposal.1.to_owned(),
        };
        let operation = commit_key(claim, &request)?;
        if batch
            .get(COMMIT_KIND, &operation)
            .await
            .map_err(database)?
            .is_some()
        {
            return Ok(false);
        }
        Ok(self
            .store
            .mutation(&operation)
            .await
            .map_err(database)?
            .is_none())
    }

    async fn commit_source_owned(
        &self,
        claim: DispatchLease,
        request: CommitRequest,
        call: Option<ToolCallId>,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<AssignmentSourceCommit, ServiceError> {
        owner.require_active()?;
        if request.review.decision() != ReviewDecision::Approve {
            return Err(ServiceError::ApprovalRequired);
        }
        let id = commit_key(&claim, &request)?;
        let workspace = self.assignment_workspace(&claim, &request.worker).await?;
        // Normal public guards stay strict. No source-commit exception exists before its original
        // journal has actually been prepared under the same dispatch serialization below.
        self.require_assignment_review_result(
            &claim,
            request.review.target().root(),
            &request.review,
        )
        .await?;
        let mut batch = self.commit_batch(&claim, &request.worker).await?;
        if let Some(call) = &call {
            self.require_unresolved_integration_call(&mut batch, &claim, &request.worker, call)
                .await?;
        }
        let task = self
            .require_current_assignment_task(&mut batch, &claim, &request.worker)
            .await?;
        require_paths(&task, &request.paths)?;
        if task.plan != *request.review.target().plan() {
            return Err(ServiceError::Conflict);
        }
        if let Some(saved) = batch.get(COMMIT_KIND, &id).await.map_err(database)? {
            let record = commit_record(saved, &claim, &request)?;
            if record.task != task {
                return Err(ServiceError::Conflict);
            }
            let result = record.result.ok_or(ServiceError::Conflict)?;
            drop(batch);
            self.require_assignment_source_commit(&claim, &request.worker, &result)
                .await?;
            return Ok(result);
        }
        let content = request.review.target().content();
        self.require_validation_record(&mut batch, &claim, &content)
            .await?;
        let run = commit_run(&mut batch, &claim).await?;
        self.require_commit_paths(&run, &request.worker, &request.paths)
            .await?;
        let original = workspace
            .inspect_commit(
                task.plan
                    .git_identity
                    .as_ref()
                    .ok_or(ServiceError::ApprovalRequired)?,
                &content.content.source_digest,
                &request.paths,
                &request.message,
            )
            .await
            .map_err(commit_error)?;
        let record = CommitRecord {
            task,
            request,
            original,
            staged: None,
            result: None,
        };
        let inputs = record.inputs()?;
        owner.require_active()?;
        if !batch
            .prepare_source_commit(&claim, content.freeze_revision, &id, &inputs)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Conflict);
        }
        let run = commit_run(&mut batch, &claim).await?;
        self.require_source_commit_review(
            &mut batch,
            &claim,
            &run,
            &record.request.review,
            &id,
            &inputs,
        )
        .await?;
        batch.require_dispatch(&claim).await.map_err(database)?;
        put_commit(&mut batch, &claim, &id, None, &record).await?;
        owner.require_active()?;
        (*batch)
            .commit(&serde_json::json!({"source_commit":id}))
            .await
            .map_err(database)?;
        self.continue_source_commit(&claim, &id, &workspace, record, owner)
            .await
    }

    async fn continue_source_commit(
        &self,
        claim: &DispatchLease,
        id: &ActorId,
        workspace: &Workspace,
        mut record: CommitRecord,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<AssignmentSourceCommit, ServiceError> {
        let native = async {
            let (mut batch, revision) = self.commit_continuation(claim, id, &record).await?;
            // Pending is already durable. Cancellation of this caller cannot cancel the owned task.
            owner.require_active()?;
            let staged = workspace
                .stage_frozen_commit(&record.original)
                .await
                .map_err(commit_error)?;
            record.staged = Some(staged);
            put_commit(&mut batch, claim, id, Some(revision), &record).await?;
            (*batch)
                .commit(&serde_json::json!({"source_commit":id,"staged":true}))
                .await
                .map_err(database)?;
            let (mut batch, revision) = self.commit_continuation(claim, id, &record).await?;
            owner.require_active()?;
            let observed = workspace
                .commit_frozen(record.staged.as_ref().ok_or(ServiceError::Conflict)?)
                .await
                .map_err(commit_error)?;
            let result = AssignmentSourceCommit {
                operation: id.clone(),
                request: record.request.clone(),
                native: observed,
            };
            record.result = Some(result.clone());
            // Physical observation is retained even if authority expires during native Git I/O.
            batch
                .observe_mutation(claim, id, MutationState::Applied)
                .await
                .map_err(database)?;
            put_commit(&mut batch, claim, id, Some(revision), &record).await?;
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
            (*batch)
                .commit(&serde_json::json!({"source_commit":id,"applied":true}))
                .await
                .map_err(database)?;
            Ok::<_, ServiceError>(result)
        }
        .await;
        match native {
            Ok(result) => {
                self.require_assignment_source_commit(claim, &record.request.worker, &result)
                    .await?;
                Ok(result)
            }
            Err(error) => {
                // No expiry/error is stop proof. Even a failed stage can have changed the index.
                // Retain the exact journal and all original inputs for observation-only recovery.
                let _ = self.mark_commit_uncertain(claim, id).await;
                Err(error)
            }
        }
    }

    async fn commit_continuation(
        &self,
        claim: &DispatchLease,
        id: &ActorId,
        expected: &CommitRecord,
    ) -> Result<(Box<Batch>, u64), ServiceError> {
        let mut batch = self.commit_batch(claim, &expected.request.worker).await?;
        let saved = batch
            .get(COMMIT_KIND, id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let actual = commit_record(saved, claim, &expected.request)?;
        if value(&actual)? != value(expected)? || actual.result.is_some() {
            return Err(ServiceError::Conflict);
        }
        let task = self
            .require_current_assignment_task(&mut batch, claim, &expected.request.worker)
            .await?;
        if task != expected.task {
            return Err(ServiceError::Conflict);
        }
        require_paths(&task, &expected.request.paths)?;
        let run = commit_run(&mut batch, claim).await?;
        self.require_commit_paths(&run, &expected.request.worker, &expected.request.paths)
            .await?;
        self.require_source_commit_review(
            &mut batch,
            claim,
            &run,
            &expected.request.review,
            id,
            &expected.inputs()?,
        )
        .await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        Ok((batch, revision))
    }

    pub(super) async fn require_commit_paths(
        &self,
        run: &AssignmentRun,
        worker: &WorkerId,
        paths: &[String],
    ) -> Result<(), ServiceError> {
        for path in paths {
            let resource = self.workspace_file_resource(run, path).await?;
            let check = AuthorityCheck::new(AuthorityCheckData {
                operator_id: run.operator_id.clone(),
                worker_id: Some(worker.clone()),
                assignment_id: Some(run.assignment_id.clone()),
                resource,
                permission: Permission::Operate,
                authorization_model: model_revision(),
            })
            .map_err(ServiceError::Validation)?;
            match self.authority.check(check).await {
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

    pub(super) async fn commit_batch(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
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
                &serde_json::json!({"source_commit_worker":worker}),
            )
            .await?;
        batch
            .lock_source_commit_scope(&workspaces::workspace_scope(&run.project_id)?)
            .await
            .map_err(database)?;
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        Ok(batch)
    }

    async fn mark_commit_uncertain(
        &self,
        claim: &DispatchLease,
        id: &ActorId,
    ) -> Result<(), ServiceError> {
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
                &workspaces::workspace_scope(&run.project_id)?,
                &serde_json::json!({"source_commit_observation":id}),
            )
            .await?;
        let changed = batch
            .observe_mutation(claim, id, MutationState::Uncertain)
            .await
            .map_err(database)?;
        if changed {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch)
            .commit(&serde_json::json!({"source_commit":id,"uncertain":true}))
            .await
            .map_err(database)?;
        Ok(())
    }

    /// Observes only the exact original saved commit after interrupted persistence. This never
    /// stages, creates a commit, updates a ref, repairs a worktree or infers failure from absence.
    /// Physical observation may be retained after delivery authority expires; it grants no current
    /// result eligibility. Call `require_assignment_source_commit` separately before later use.
    pub async fn reconcile_assignment_source_commit(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        review: &AssignmentReviewResult,
        paths: &[String],
        message: &str,
    ) -> Result<(), ServiceError> {
        let request = CommitRequest {
            worker: worker.clone(),
            review: review.clone(),
            paths: paths.to_vec(),
            message: message.into(),
        };
        let id = commit_key(claim, &request)?;
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if run.project_id != claim.project_id {
            return Err(ServiceError::Conflict);
        }
        let mut batch = self
            .workspace_batch(
                &run,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
                &serde_json::json!({"source_commit_observation":id}),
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
        let saved = batch
            .get(COMMIT_KIND, &id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let revision = saved.revision;
        let mut record = commit_record(saved, claim, &request)?;
        batch
            .require_source_commit_observer(
                claim,
                review.target().content().freeze_revision,
                &id,
                &record.inputs()?,
            )
            .await
            .map_err(database)?;
        let workspace = self
            .observe_assignment_workspace(&mut batch, claim, &run)
            .await?;
        let native = workspace
            .observe_frozen_commit(record.staged.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(commit_error)?;
        let result = AssignmentSourceCommit {
            operation: id.clone(),
            request,
            native,
        };
        if record.result.as_ref().is_some_and(|saved| saved != &result) {
            return Err(ServiceError::Conflict);
        }
        let record_changed = record.result.is_none();
        record.result = Some(result);
        let changed = batch
            .observe_mutation(claim, &id, MutationState::Applied)
            .await
            .map_err(database)?;
        if record_changed {
            put_commit(&mut batch, claim, &id, Some(revision), &record).await?;
        }
        if changed || record_changed {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch)
            .commit(&serde_json::json!({"source_commit":id,"observed":true}))
            .await
            .map_err(database)?;
        Ok(())
    }

    /// Rechecks the original saved commit and exact current task/content/review authority. Local
    /// commit existence never implies publication, merge, deployment or continued approval.
    pub async fn require_assignment_source_commit(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &AssignmentSourceCommit,
    ) -> Result<(), ServiceError> {
        if &expected.request.worker != worker
            || commit_key(claim, &expected.request)? != expected.operation
        {
            return Err(ServiceError::Conflict);
        }
        self.require_assignment_review_result(
            claim,
            expected.request.review.target().root(),
            &expected.request.review,
        )
        .await?;
        let workspace = self.assignment_workspace(claim, worker).await?;
        let mut batch = self.commit_batch(claim, worker).await?;
        let saved = batch
            .get(COMMIT_KIND, &expected.operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let record = commit_record(saved, claim, &expected.request)?;
        if record.result.as_ref() != Some(expected)
            || self
                .require_current_assignment_task(&mut batch, claim, worker)
                .await?
                != record.task
        {
            return Err(ServiceError::Conflict);
        }
        if workspace
            .observe_frozen_commit(record.staged.as_ref().ok_or(ServiceError::Conflict)?)
            .await
            .map_err(commit_error)?
            != expected.native
        {
            return Err(ServiceError::Conflict);
        }
        let run = commit_run(&mut batch, claim).await?;
        self.require_commit_paths(&run, worker, &record.request.paths)
            .await?;
        batch.require_dispatch(claim).await.map_err(database)?;
        if !batch
            .session_active(&run.origin_session.session_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        (*batch)
            .commit(&serde_json::json!({"source_commit":expected.operation}))
            .await
            .map_err(database)?;
        Ok(())
    }
}
fn commit_key(claim: &DispatchLease, request: &CommitRequest) -> Result<ActorId, ServiceError> {
    actor(&format!(
        "source-commit-{}",
        hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                &claim.assignment_id,
                &claim.project_id,
                &claim.node_id,
                &claim.instance,
                claim.fence,
                request
            ))
            .map_err(|_| ServiceError::Unavailable)?
        ))
    ))
}
fn require_paths(task: &ApprovedTaskContext, paths: &[String]) -> Result<(), ServiceError> {
    if paths.is_empty()
        || paths.iter().any(|path| {
            !ironloom_worktrees::files::ordinary_path(path)
                || !(task.task.write_files.contains(path)
                    || task.task.write_directories.iter().any(|directory| {
                        path == directory
                            || path
                                .strip_prefix(directory)
                                .is_some_and(|suffix| suffix.starts_with('/'))
                    }))
        })
    {
        return Err(forbidden());
    }
    Ok(())
}
async fn commit_run(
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
fn commit_record(
    saved: Record,
    claim: &DispatchLease,
    request: &CommitRequest,
) -> Result<CommitRecord, ServiceError> {
    if saved.project.as_ref() != Some(&claim.project_id)
        || saved.assignment.as_ref() != Some(&claim.assignment_id)
    {
        return Err(ServiceError::Conflict);
    }
    let record: CommitRecord =
        serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
    if record.request != *request {
        return Err(ServiceError::Conflict);
    }
    Ok(record)
}
async fn put_commit(
    batch: &mut Batch,
    claim: &DispatchLease,
    id: &ActorId,
    revision: Option<u64>,
    record: &CommitRecord,
) -> Result<(), ServiceError> {
    batch
        .put(
            COMMIT_KIND,
            id,
            Some(&claim.project_id),
            Some(&actor(claim.assignment_id.as_str())?),
            revision,
            &value(record)?,
        )
        .await
        .map_err(database)?;
    Ok(())
}
pub(super) fn commit_error(error: ironloom_worktrees::commits::CommitError) -> ServiceError {
    match error {
        ironloom_worktrees::commits::CommitError::Unavailable => ServiceError::Unavailable,
        _ => ServiceError::Conflict,
    }
}

fn source_plan_matches(
    selection: &ironloom_process_graph::factory::PlanIntegration,
    plan: &ironloom_process_graph::factory::PlanRevision,
) -> bool {
    plan.plan_id == selection.source_plan_id
        && plan.revision == selection.source_plan_revision
        && plan.content_hash == selection.source_plan_hash
}
