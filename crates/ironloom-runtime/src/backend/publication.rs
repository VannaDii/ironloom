//! Exact branch/PR delivery after the original root completion and current final gates/review.
use super::*;
use assignments::{AssignmentRun, stored_run};
use conversations::stored_snapshot;
use ironloom_config::factory::PublicationDestination;
use ironloom_github::publication::{
    PublicationRequest, PublicationRequestData, PublishedPullRequest,
};
use ironloom_storage::postgres::{
    dispatch::DispatchLease,
    mutations::MutationState,
    publications::{BRANCH_PUBLICATION_OPERATION, PR_PUBLICATION_OPERATION},
};
use ironloom_worktrees::{
    lifecycle::Workspace, projects::ProjectToken, publication::GitPublication,
};
use sha2::{Digest, Sha256};

const KIND: &str = "assignment_publication";
const DESTINATION_KIND: &str = "publication_destination";
use ironloom_github::publication::MAX_TITLE_BYTES as TITLE_BYTES;

/// Trusted native push boundary; implementations receive only service-resolved original inputs.
/// Production uses the fixed official Git command; deterministic hosts may bind an inert adapter.
pub trait PublicationWriter: Send + Sync {
    /// Executes once after original admission. Failure remains uncertain, never retry permission.
    fn push<'a>(
        &'a self,
        workspace: &'a Workspace,
        request: &'a GitPublication,
        token: &'a ProjectToken,
    ) -> BoxFuture<'a, Result<(), ServiceError>>;
}
/// Confirmed exact branch and original pull request; this grants no merge/deployment authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentPublication {
    /// Original service-owned publication identity.
    pub operation: ActorId,
    /// Exact immutable remote request, including selected repository/branches and source OID.
    pub request: PublicationRequest,
    /// Positively observed original PR.
    pub pull_request: PublishedPullRequest,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    installation_revision: Counter,
    project_revision: Counter,
    destination: PublicationDestination,
    credential_revision: Counter,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationRecord {
    worker: WorkerId,
    review: AssignmentReviewResult,
    binding: Binding,
    git: GitPublication,
    request: PublicationRequest,
    native_finished: bool,
    branch_applied: bool,
    result: Option<PublishedPullRequest>,
}
impl validation::Validate for PublicationRecord {
    fn validate(&self) -> Result<(), validation::ValidationErrors> {
        if self.worker != *self.review.target().root()
            || self.review.decision() != ironloom_gates::factory::ReviewDecision::Approve
            || self.git.repository != self.request.repository
            || self.git.branch != self.request.branch
            || self.git.commit != self.request.commit
            || self.git.source_digest != self.review.target().content().content.source_digest
            || self.binding.destination.repository != self.request.repository
            || self.binding.destination.branch != self.request.branch
            || self.binding.destination.base_branch != self.request.base_branch
            || self.review.target().plan().git_identity.as_ref() != Some(&self.git.identity)
            || self.branch_applied && !self.native_finished
            || self.result.is_some() && !self.branch_applied
        {
            return Err(validation::ValidationErrors::field(
                "publication",
                "exact_original_required",
            ));
        }
        Ok(())
    }
}
impl Wire for PublicationRecord {
    fn decode(bytes: &[u8]) -> Result<Self, validation::ValidationErrors> {
        Ok((*decode::<validation::Validated<Self>>(bytes)?).clone())
    }
}
fn key(value: &impl Serialize) -> Result<ActorId, ServiceError> {
    actor(&hex::encode(Sha256::digest(
        serde_json::to_vec(value).map_err(|_| ServiceError::Unavailable)?,
    )))
}
fn effect(id: &ActorId, operation: &str) -> Result<ActorId, ServiceError> {
    key(&(id, operation))
}
fn title(scope: &str) -> String {
    let line = scope
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(scope)
        .trim();
    let end = line
        .char_indices()
        .map(|(offset, ch)| offset + ch.len_utf8())
        .take_while(|end| *end <= TITLE_BYTES)
        .last()
        .unwrap_or(0);
    line[..end].to_owned()
}
impl FactoryBackend {
    /// Binds a trusted native transport for deterministic composition; it cannot select authority,
    /// destination, source, credential or alternate delivery semantics.
    pub fn with_publication_writer(mut self, writer: Arc<dyn PublicationWriter>) -> Self {
        self.publication_writer = Some(writer);
        self
    }
    async fn publication_binding(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
    ) -> Result<Option<(Binding, Vec<u8>)>, ServiceError> {
        let global = batch
            .get(CONFIGURATION_KIND, &configuration_key(None)?)
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, None))
            .transpose()?;
        let local = batch
            .get(
                CONFIGURATION_KIND,
                &configuration_key(Some(&run.project_id))?,
            )
            .await
            .map_err(database)?
            .map(|record| configuration_record(record, Some(&run.project_id)))
            .transpose()?;
        let (Some(global), Some(local)) = (global, local) else {
            return Ok(None);
        };
        let Some(setup) = global.changes.setup.as_ref() else {
            return Ok(None);
        };
        if !setup.delivery_confirmed || !setup.publish_branch {
            return Ok(None);
        }
        let Some(destination) = local
            .changes
            .publication
            .as_ref()
            .and_then(|value| value.destination.clone())
        else {
            return Ok(None);
        };
        let (revision, token) = self
            .publication_credential_material(batch, &run.operator_id, &destination.credential_id)
            .await?;
        Ok(Some((
            Binding {
                installation_revision: global.revision,
                project_revision: local.revision,
                destination,
                credential_revision: revision,
            },
            token,
        )))
    }
    async fn publication_authority(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        run: &AssignmentRun,
        worker: &WorkerId,
        credential: &CredentialId,
    ) -> Result<(), ServiceError> {
        self.role_authority(claim, run).await?;
        self.require_worker(
            &run.operator_id,
            worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.publication_credential_authority(run, worker, credential)
            .await?;
        if !batch
            .session_active_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
        {
            return Err(forbidden());
        }
        batch.require_dispatch(claim).await.map_err(database)
    }
    async fn publication_credential_authority(
        &self,
        run: &AssignmentRun,
        worker: &WorkerId,
        credential: &CredentialId,
    ) -> Result<(), ServiceError> {
        let check = AuthorityCheck::new(AuthorityCheckData {
            operator_id: run.operator_id.clone(),
            worker_id: Some(worker.clone()),
            assignment_id: Some(run.assignment_id.clone()),
            resource: Resource::new(ResourceData {
                kind: ResourceKind::Credential,
                id: actor(credential.as_str())?,
                project_id: None,
            })
            .map_err(ServiceError::Validation)?,
            permission: Permission::UseCredential,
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
    fn github_client(
        secret: Vec<u8>,
        transport: Option<Arc<dyn ironloom_github::GitHubTransport + Send + Sync>>,
    ) -> Result<
        ironloom_github::GitHubApiClient<Arc<dyn ironloom_github::GitHubTransport + Send + Sync>>,
        ServiceError,
    > {
        let token = String::from_utf8(secret).map_err(|_| ServiceError::Unavailable)?;
        Ok(ironloom_github::GitHubApiClient::new(
            token,
            transport
                .unwrap_or_else(|| Arc::new(ironloom_github::GitHubHttpTransport::public_api())),
        ))
    }
    /// Checks existing explicit delivery consent and current owner/credential authority.
    pub(super) async fn publication_selected(
        &self,
        claim: &DispatchLease,
        root: &WorkerId,
        review: &AssignmentReviewResult,
    ) -> Result<bool, ServiceError> {
        if !review
            .target()
            .plan()
            .allowed_permissions
            .iter()
            .any(|permission| {
                permission.as_str() == ironloom_supervisor::tools::PUBLICATION_PERMISSION
            })
        {
            return Ok(false);
        }
        let mut batch = self.commit_batch(claim, root).await?;
        let run = publication_run(&mut batch, claim).await?;
        let Some((binding, _)) = self.publication_binding(&mut batch, &run).await? else {
            return Ok(false);
        };
        self.publication_authority(
            &mut batch,
            claim,
            &run,
            root,
            &binding.destination.credential_id,
        )
        .await?;
        Ok(true)
    }
    async fn prepare_publication_source_commits(
        self: &Arc<Self>,
        claim: &DispatchLease,
        review: &AssignmentReviewResult,
        providers: &roles::RoleProviders,
        owner: &owner_lease::OwnerLease,
    ) -> OwnedTaskResult<Option<AssignmentProgress>> {
        let mut after = None;
        loop {
            let rows = self
                .store
                .assignment_records(
                    tasks::TASK_WORKER_KIND,
                    &claim.assignment_id,
                    after.as_ref(),
                    MAX_SESSION_PAGE as u32,
                )
                .await
                .map_err(database)?;
            let exhausted = rows.len() < MAX_SESSION_PAGE as usize;
            for (id, saved) in rows {
                after = Some(id);
                let task: tasks::ApprovedTaskContext = read(saved.body)?;
                if task.plan != *review.target().plan()
                    || task
                        .plan
                        .integration_order
                        .iter()
                        .any(|selection| selection.task_id == task.task.task_id)
                    || (task.task.write_files.is_empty() && task.task.write_directories.is_empty())
                {
                    continue;
                }
                owner.require_active()?;
                if self
                    .source_commit_round_completed(claim, &task.worker, review)
                    .await?
                {
                    continue;
                }
                self.prepare_assignment_commit_round(claim, &task.worker, review)
                    .await?;
                match self
                    .drive_finalization_role(claim, &task.worker, providers, owner)
                    .await?
                {
                    AssignmentProgress::RoleWorkFinished(_) => {}
                    boundary => return Ok(Some(boundary)),
                }
                if !self
                    .source_commit_round_completed(claim, &task.worker, review)
                    .await?
                {
                    return Err(ServiceError::Conflict.into());
                }
            }
            if exhausted {
                return Ok(None);
            }
        }
    }
    pub(super) async fn publish_finalized_assignment(
        self: &Arc<Self>,
        claim: &DispatchLease,
        root: &WorkerId,
        review: &AssignmentReviewResult,
        summary: &str,
        owner: &owner_lease::OwnerLease,
        providers: &roles::RoleProviders,
    ) -> OwnedTaskResult<Option<AssignmentProgress>> {
        if !review
            .target()
            .plan()
            .allowed_permissions
            .iter()
            .any(|permission| {
                permission.as_str() == ironloom_supervisor::tools::PUBLICATION_PERMISSION
            })
        {
            return Ok(None);
        }
        let id = key(&(&claim.assignment_id, claim.fence, root, review))?;
        let existing = self.store.get(KIND, &id).await.map_err(database)?;
        let (mut record, fresh) = if let Some(saved) = existing {
            if saved.project.as_ref() != Some(&claim.project_id)
                || saved.assignment.as_ref() != Some(&claim.assignment_id)
            {
                return Err(ServiceError::Conflict.into());
            }
            let record: PublicationRecord = read(saved.body)?;
            if record.worker != *root || record.review != *review || record.request.operation != id
            {
                return Err(ServiceError::Conflict.into());
            }
            (record, false)
        } else {
            self.require_assignment_review_result(claim, root, review)
                .await?;
            let mut batch = self.commit_batch(claim, root).await?;
            let run = publication_run(&mut batch, claim).await?;
            let Some((binding, _)) = self.publication_binding(&mut batch, &run).await? else {
                return Ok(None);
            };
            self.publication_authority(
                &mut batch,
                claim,
                &run,
                root,
                &binding.destination.credential_id,
            )
            .await?;
            drop(batch);
            if let Some(boundary) = self
                .prepare_publication_source_commits(claim, review, providers, owner)
                .await?
            {
                return Ok(Some(boundary));
            }
            self.require_assignment_review_result(claim, root, review)
                .await?;
            let mut batch = self.commit_batch(claim, root).await?;
            let run = publication_run(&mut batch, claim).await?;
            let Some((current, _)) = self.publication_binding(&mut batch, &run).await? else {
                return Err(ServiceError::ApprovalRequired.into());
            };
            if current != binding {
                return Err(ServiceError::ApprovalRequired.into());
            }
            let workspace = self
                .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
                .await?;
            let digest = review.target().content().content.source_digest.clone();
            let commit = workspace
                .publication_head(&digest)
                .await
                .map_err(|_| ServiceError::Conflict)?;
            let request = PublicationRequest::new(PublicationRequestData {
                operation: id.clone(),
                repository: binding.destination.repository.clone(),
                branch: binding.destination.branch.clone(),
                base_branch: binding.destination.base_branch.clone(),
                commit: commit.clone(),
                title: title(&review.target().plan().scope),
                body: summary.to_owned(),
            })
            .map_err(ServiceError::Validation)?;
            let record = PublicationRecord {
                worker: root.clone(),
                review: review.clone(),
                git: GitPublication {
                    repository: request.repository.clone(),
                    branch: request.branch.clone(),
                    commit,
                    source_digest: digest,
                    identity: review
                        .target()
                        .plan()
                        .git_identity
                        .clone()
                        .ok_or(ServiceError::ApprovalRequired)?,
                },
                binding,
                request,
                native_finished: false,
                branch_applied: false,
                result: None,
            };
            // GitHub repository names are case-insensitive. The same remote branch must not gain
            // a second unresolved original merely through another project or spelling.
            let destination = key(&(
                record.request.repository.as_str().to_ascii_lowercase(),
                &record.request.branch,
            ))?;
            if let Some(previous) = batch
                .get(DESTINATION_KIND, &destination)
                .await
                .map_err(database)?
            {
                let revision = previous.revision;
                let prior: ActorId =
                    serde_json::from_value(previous.body).map_err(|_| ServiceError::Unavailable)?;
                let saved = batch
                    .get(KIND, &prior)
                    .await
                    .map_err(database)?
                    .ok_or(ServiceError::Conflict)?;
                let previous: PublicationRecord = read(saved.body)?;
                if previous.result.is_none() || !previous.branch_applied {
                    return Err(ServiceError::Conflict.into());
                }
                batch
                    .put(
                        DESTINATION_KIND,
                        &destination,
                        None,
                        None,
                        Some(revision),
                        &value(&id)?,
                    )
                    .await
                    .map_err(database)?;
            } else {
                batch
                    .put(
                        DESTINATION_KIND,
                        &destination,
                        None,
                        None,
                        None,
                        &value(&id)?,
                    )
                    .await
                    .map_err(database)?;
            }
            let operation = actor(BRANCH_PUBLICATION_OPERATION)?;
            let mutation = effect(&id, BRANCH_PUBLICATION_OPERATION)?;
            let body = value(&record)?;
            if !batch
                .prepare_publication(
                    claim,
                    review.target().content().freeze_revision,
                    &mutation,
                    &operation,
                    &body,
                )
                .await
                .map_err(database)?
            {
                return Err(ServiceError::Conflict.into());
            }
            batch
                .put(
                    KIND,
                    &id,
                    Some(&claim.project_id),
                    Some(&actor(claim.assignment_id.as_str())?),
                    None,
                    &body,
                )
                .await
                .map_err(database)?;
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
            self.require_publication_review(
                &mut batch,
                claim,
                &run,
                review,
                (&mutation, &operation, &body),
            )
            .await?;
            self.require_publication_binding(&mut batch, &run, &record)
                .await?;
            self.publication_authority(
                &mut batch,
                claim,
                &run,
                root,
                &record.binding.destination.credential_id,
            )
            .await?;
            owner.require_active()?;
            (*batch)
                .commit(&serde_json::json!({"publication":id,"admitted":"branch"}))
                .await
                .map_err(database)?;
            (record, true)
        };
        if fresh {
            let (batch, workspace, secret) = self
                .publication_continuation(claim, &record, BRANCH_PUBLICATION_OPERATION, owner)
                .await?;
            let token = ProjectToken::new(secret).map_err(|_| ServiceError::Unavailable)?;
            let sent = if let Some(writer) = &self.publication_writer {
                writer.push(&workspace, &record.git, &token).await
            } else {
                workspace
                    .push_publication(&record.git, &token)
                    .await
                    .map_err(|_| ServiceError::Unavailable)
            };
            drop(batch);
            if sent.is_err() {
                self.observe_publication_mutation(
                    claim,
                    &id,
                    BRANCH_PUBLICATION_OPERATION,
                    MutationState::Uncertain,
                    None,
                )
                .await?;
                return Err(ServiceError::Conflict.into());
            }
            record.native_finished = true;
            self.save_publication_observation(claim, &record).await?;
        }
        if !record.branch_applied {
            // Without the original native return there is no proof the Git child finished. A
            // matching remote ref alone must not release its retained workspace ownership.
            if !record.native_finished {
                return Err(ServiceError::Conflict.into());
            }
            let (batch, _, secret) = self
                .publication_continuation(claim, &record, BRANCH_PUBLICATION_OPERATION, owner)
                .await?;
            let transport = self.project_github.clone();
            let repository = record.request.repository.clone();
            let branch = record.request.branch.clone();
            let observed = tokio::task::spawn_blocking(move || {
                Self::github_client(secret, transport)?
                    .publication_branch(&repository, &branch)
                    .map_err(|_| ServiceError::Unavailable)
            })
            .await
            .map_err(|_| ServiceError::Unavailable)?
            .map_err(|_| ServiceError::Unavailable)?;
            drop(batch);
            if observed.as_ref() != Some(&record.request.commit) {
                return Err(ServiceError::Conflict.into());
            }
            record.branch_applied = true;
            self.observe_publication_mutation(
                claim,
                &id,
                BRANCH_PUBLICATION_OPERATION,
                MutationState::Applied,
                Some(&record),
            )
            .await?;
        }
        if record.result.is_none() {
            let operation = actor(PR_PUBLICATION_OPERATION)?;
            let mutation = effect(&id, PR_PUBLICATION_OPERATION)?;
            let body = publication_pr_inputs(&record)?;
            let mut batch = self.commit_batch(claim, root).await?;
            let run = publication_run(&mut batch, claim).await?;
            let fresh = batch
                .prepare_publication(
                    claim,
                    review.target().content().freeze_revision,
                    &mutation,
                    &operation,
                    &body,
                )
                .await
                .map_err(database)?;
            if fresh {
                let changes = batch
                    .dispatch_changes(&claim.assignment_id)
                    .await
                    .map_err(database)?;
                batch.append_changes(&changes).await.map_err(database)?;
                self.require_publication_review(
                    &mut batch,
                    claim,
                    &run,
                    review,
                    (&mutation, &operation, &body),
                )
                .await?;
                self.require_publication_binding(&mut batch, &run, &record)
                    .await?;
                self.publication_authority(
                    &mut batch,
                    claim,
                    &run,
                    root,
                    &record.binding.destination.credential_id,
                )
                .await?;
                owner.require_active()?;
                (*batch)
                    .commit(&serde_json::json!({"publication":id,"admitted":"pull_request"}))
                    .await
                    .map_err(database)?;
                let (batch, _, secret) = self
                    .publication_continuation(claim, &record, PR_PUBLICATION_OPERATION, owner)
                    .await?;
                let transport = self.project_github.clone();
                let request = record.request.clone();
                let result = tokio::task::spawn_blocking(move || {
                    Self::github_client(secret, transport)?
                        .create_publication(&request)
                        .map_err(|_| ServiceError::Unavailable)
                })
                .await
                .map_err(|_| ServiceError::Unavailable)?;
                drop(batch);
                match result {
                    Ok(result) => record.result = Some(result),
                    Err(_) => {
                        self.observe_publication_mutation(
                            claim,
                            &id,
                            PR_PUBLICATION_OPERATION,
                            MutationState::Uncertain,
                            None,
                        )
                        .await?;
                        return Err(ServiceError::Conflict.into());
                    }
                }
            } else {
                drop(batch);
                // A finite read may prove the exact originally admitted PR. Absence never means
                // not sent, and this path never calls create_publication again.
                let mut batch = self.commit_batch(claim, root).await?;
                let run = publication_run(&mut batch, claim).await?;
                let secret = self
                    .require_publication_binding(&mut batch, &run, &record)
                    .await?;
                self.publication_authority(
                    &mut batch,
                    claim,
                    &run,
                    root,
                    &record.binding.destination.credential_id,
                )
                .await?;
                owner.require_active()?;
                let transport = self.project_github.clone();
                let request = record.request.clone();
                record.result = tokio::task::spawn_blocking(move || {
                    Self::github_client(secret, transport)?
                        .observe_publication(&request)
                        .map_err(|_| ServiceError::Unavailable)
                })
                .await
                .map_err(|_| ServiceError::Unavailable)?
                .map_err(|_| ServiceError::Unavailable)?;
                drop(batch);
                if record.result.is_none() {
                    return Err(ServiceError::Conflict.into());
                }
            }
            self.observe_publication_mutation(
                claim,
                &id,
                PR_PUBLICATION_OPERATION,
                MutationState::Applied,
                Some(&record),
            )
            .await?;
        }
        let result = AssignmentPublication {
            operation: id,
            request: record.request.clone(),
            pull_request: record.result.clone().ok_or(ServiceError::Conflict)?,
        };
        if !result.pull_request.open {
            return Err(ServiceError::Conflict.into());
        }
        self.complete_publication(claim, &record, &result, owner)
            .await?;
        Ok(Some(AssignmentProgress::Delivered(Box::new(result))))
    }
    async fn complete_publication(
        &self,
        claim: &DispatchLease,
        record: &PublicationRecord,
        result: &AssignmentPublication,
        owner: &owner_lease::OwnerLease,
    ) -> Result<(), ServiceError> {
        let mut batch = self.commit_batch(claim, &record.worker).await?;
        let mut run = publication_run(&mut batch, claim).await?;
        self.require_settled_publication_review(&mut batch, claim, &run, &record.review)
            .await?;
        let secret = self
            .require_publication_binding(&mut batch, &run, record)
            .await?;
        self.publication_authority(
            &mut batch,
            claim,
            &run,
            &record.worker,
            &record.binding.destination.credential_id,
        )
        .await?;
        owner.require_active()?;
        let transport = self.project_github.clone();
        let request = record.request.clone();
        let observed = tokio::task::spawn_blocking(move || {
            let client = Self::github_client(secret, transport)?;
            let branch = client
                .publication_branch(&request.repository, &request.branch)
                .map_err(|_| ServiceError::Unavailable)?;
            let pr = client
                .observe_publication(&request)
                .map_err(|_| ServiceError::Unavailable)?;
            Ok::<_, ServiceError>((branch, pr))
        })
        .await
        .map_err(|_| ServiceError::Unavailable)?
        .map_err(|_| ServiceError::Unavailable)?;
        if observed.0.as_ref() != Some(&record.request.commit)
            || observed.1.as_ref() != Some(&result.pull_request)
            || !result.pull_request.open
        {
            return Err(ServiceError::Conflict);
        }
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        if workspace
            .publication_head(&record.git.source_digest)
            .await
            .map_err(|_| ServiceError::Conflict)?
            != record.git.commit
        {
            return Err(ServiceError::Conflict);
        }
        let snapshot = stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        let previous = run.revision;
        run.revision = Counter::new(
            previous
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        run.state = ironloom_queue::factory::ExecutionState::Completed;
        batch
            .put(
                "assignment",
                &actor(run.assignment_id.as_str())?,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(previous.get()),
                &value(&run)?,
            )
            .await
            .map_err(database)?;
        self.persist_turn_state(&mut batch, &run).await?;
        let released = batch.finish_claim(claim).await.map_err(database)?;
        let mut changes = batch
            .dispatch_changes(&claim.assignment_id)
            .await
            .map_err(database)?;
        changes
            .push(released.change(ironloom_storage::postgres::changes::LeaseTransition::Released));
        batch.append_changes(&changes).await.map_err(database)?;
        // Append may wait. Validate the SAME captured destination and grants afterward; release is
        // checked separately because this transaction has already finished the dispatch.
        self.require_publication_binding(&mut batch, &run, record)
            .await?;
        self.role_authority(claim, &run).await?;
        self.require_worker(
            &run.operator_id,
            &record.worker,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        self.require_worker(
            &run.operator_id,
            record.review.target().worker(),
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        let approval = snapshot
            .approval
            .as_ref()
            .ok_or(ServiceError::ApprovalRequired)?;
        self.require(
            &approval.approved_by,
            Resource::new(ResourceData {
                kind: ResourceKind::Project,
                id: actor(run.project_id.as_str())?,
                project_id: Some(run.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Approve,
        )
        .await?;
        self.publication_credential_authority(
            &run,
            &record.worker,
            &record.binding.destination.credential_id,
        )
        .await?;
        owner.require_active()?;
        let mut next = (*snapshot).clone();
        next.execution_state = Some(run.state.clone());
        let message = ironloom_models::factory::InferenceMessage::new(
            ironloom_models::factory::InferenceMessageData {
                role: ironloom_models::factory::MessageRole::Assistant,
                text: Some(format!("Published {}", result.pull_request.url)),
                tool_calls: Vec::new(),
                tool_result: None,
            },
        )
        .map_err(ServiceError::Validation)?;
        let history = HistoryItem::new(HistoryItemData {
            item_id: ironloom_core::ItemId::new(format!(
                "publication:{}",
                result.operation.as_str()
            ))
            .map_err(|_| ServiceError::Unavailable)?,
            conversation_id: run.conversation_id.clone(),
            turn_id: run.turn_id.clone(),
            message,
        })
        .map_err(ServiceError::Validation)?;
        self.commit_conversation_change(
            batch,
            commands::ConversationChange {
                dispatch: Some(commands::DispatchCommit {
                    changes: Vec::new(),
                    session: Some(run.origin_session.clone()),
                    claim: None,
                    released: Some(released),
                }),
                command_id: CommandId::new(format!("publication:{}", result.operation.as_str()))
                    .map_err(|_| ServiceError::Unavailable)?,
                project_id: run.project_id.clone(),
                human_interaction: false,
                worker_event: None,
            },
            &snapshot,
            next,
            Some(history),
        )
        .await?;
        Ok(())
    }
    async fn require_publication_binding(
        &self,
        batch: &mut Batch,
        run: &AssignmentRun,
        record: &PublicationRecord,
    ) -> Result<Vec<u8>, ServiceError> {
        let (binding, secret) = self
            .publication_binding(batch, run)
            .await?
            .ok_or(ServiceError::ApprovalRequired)?;
        if binding != record.binding {
            return Err(ServiceError::Conflict);
        }
        Ok(secret)
    }
    async fn publication_continuation(
        &self,
        claim: &DispatchLease,
        record: &PublicationRecord,
        kind: &str,
        owner: &owner_lease::OwnerLease,
    ) -> Result<(Box<Batch>, Workspace, Vec<u8>), ServiceError> {
        let mut batch = self.commit_batch(claim, &record.worker).await?;
        let run = publication_run(&mut batch, claim).await?;
        let mutation = effect(&record.request.operation, kind)?;
        let inputs = if kind == BRANCH_PUBLICATION_OPERATION {
            publication_branch_inputs(record)?
        } else {
            publication_pr_inputs(record)?
        };
        self.require_publication_review(
            &mut batch,
            claim,
            &run,
            &record.review,
            (&mutation, &actor(kind)?, &inputs),
        )
        .await?;
        let secret = self
            .require_publication_binding(&mut batch, &run, record)
            .await?;
        let workspace = self
            .attach_recorded_workspace(&mut batch, &run, &claim.node_id)
            .await?;
        if workspace
            .publication_head(&record.git.source_digest)
            .await
            .map_err(|_| ServiceError::Conflict)?
            != record.git.commit
        {
            return Err(ServiceError::Conflict);
        }
        self.publication_authority(
            &mut batch,
            claim,
            &run,
            &record.worker,
            &record.binding.destination.credential_id,
        )
        .await?;
        owner.require_active()?;
        Ok((batch, workspace, secret))
    }
    async fn publication_observer(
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
                &serde_json::json!({"publication_observation":claim.assignment_id}),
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
    async fn save_publication_observation(
        &self,
        claim: &DispatchLease,
        record: &PublicationRecord,
    ) -> Result<(), ServiceError> {
        let mut batch = self.publication_observer(claim).await?;
        put_publication(&mut batch, claim, record).await?;
        let changes = batch
            .dispatch_changes(&claim.assignment_id)
            .await
            .map_err(database)?;
        batch.append_changes(&changes).await.map_err(database)?;
        (*batch).commit(&serde_json::json!({"publication":record.request.operation,"native_finished":record.native_finished})).await.map_err(database)?;
        Ok(())
    }
    async fn observe_publication_mutation(
        &self,
        claim: &DispatchLease,
        id: &ActorId,
        kind: &str,
        state: MutationState,
        record: Option<&PublicationRecord>,
    ) -> Result<(), ServiceError> {
        let mut batch = self.publication_observer(claim).await?;
        let changed = batch
            .observe_mutation(claim, &effect(id, kind)?, state)
            .await
            .map_err(database)?;
        if let Some(record) = record {
            put_publication(&mut batch, claim, record).await?;
        }
        if changed || record.is_some() {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        (*batch)
            .commit(&serde_json::json!({"publication":id,"observed":kind}))
            .await
            .map_err(database)?;
        Ok(())
    }
}
fn publication_branch_inputs(record: &PublicationRecord) -> Result<Value, ServiceError> {
    let mut original = record.clone();
    original.native_finished = false;
    original.branch_applied = false;
    original.result = None;
    value(&original)
}
fn publication_pr_inputs(record: &PublicationRecord) -> Result<Value, ServiceError> {
    Ok(
        serde_json::json!({"request":record.request,"binding":record.binding,"review":record.review,"worker":record.worker}),
    )
}

async fn publication_run(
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
async fn put_publication(
    batch: &mut Batch,
    claim: &DispatchLease,
    record: &PublicationRecord,
) -> Result<(), ServiceError> {
    let saved = batch
        .get(KIND, &record.request.operation)
        .await
        .map_err(database)?
        .ok_or(ServiceError::Conflict)?;
    if saved.project.as_ref() != Some(&claim.project_id)
        || saved.assignment.as_ref() != Some(&claim.assignment_id)
    {
        return Err(ServiceError::Conflict);
    }
    let original: PublicationRecord = read(saved.body)?;
    if publication_branch_inputs(&original)? != publication_branch_inputs(record)?
        || original.branch_applied && !record.branch_applied
        || original.native_finished && !record.native_finished
        || original
            .result
            .as_ref()
            .is_some_and(|result| Some(result) != record.result.as_ref())
    {
        return Err(ServiceError::Conflict);
    }
    batch
        .put(
            KIND,
            &record.request.operation,
            Some(&claim.project_id),
            Some(&actor(claim.assignment_id.as_str())?),
            Some(saved.revision),
            &value(record)?,
        )
        .await
        .map_err(database)?;
    Ok(())
}
