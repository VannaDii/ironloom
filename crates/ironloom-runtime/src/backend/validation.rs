//! Source freeze orchestration; gate, reviewer and delivery authority remain separate operations.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_gates::factory::{ValidationContent, ValidationContentData};
use ironloom_storage::postgres::{dispatch::DispatchLease, validation::SourceFreeze};

fn source_change(claim: &DispatchLease) -> ChangeInput {
    ChangeInput {
        scope: ChangeScope::Assignment(claim.assignment_id.clone()),
        change: Change::StateChanged {},
    }
}

const CONTENT_KIND: &str = "validation_content";

/// Exact inspected source content and the frozen revision that keeps it eligible for validation.
/// This is not a successful gate, review verdict, delivery permission or assignment completion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceValidationContent {
    /// Existing content identity, bound to the original assignment and mutation fence.
    pub content: ValidationContent,
    /// Exact durable source-freeze revision; resume or a newer claim invalidates this token.
    pub freeze_revision: u64,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentRecord {
    content: ValidationContent,
    freeze_revision: u64,
    valid: bool,
}
impl ContentRecord {
    fn matches(&self, expected: &SourceValidationContent) -> bool {
        self.valid
            && self.freeze_revision == expected.freeze_revision
            && self.content == expected.content
    }
}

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
        let previous = batch
            .source_freeze_revision(claim)
            .await
            .map_err(database)?;
        let frozen = batch.freeze_source(claim).await.map_err(database)?;
        if previous != Some(frozen.revision) {
            batch
                .append_changes(&[source_change(claim)])
                .await
                .map_err(database)?;
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        self.require_source_final_authority(&mut batch, claim, worker)
            .await?;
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
        batch
            .append_changes(&[source_change(claim)])
            .await
            .map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        self.require_source_final_authority(&mut batch, claim, worker)
            .await?;
        (*batch)
            .commit(&serde_json::json!({"revision":resumed.revision}))
            .await
            .map_err(database)?;
        Ok(resumed)
    }

    /// Captures exact dirty source only after the original source effects are confirmed drained.
    /// Source admission remains frozen while filesystem scanning releases database locks, allowing
    /// original observations and claim renewal. Rechecks current authority and the same revision
    /// before persistence. An observed content change invalidates the old record; resume/re-freeze
    /// is required before capturing corrected content. No gate/review/delivery success is inferred.
    pub async fn capture_assignment_validation_content(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        freeze_revision: u64,
    ) -> Result<SourceValidationContent, ServiceError> {
        let workspace = self.assignment_workspace(claim, worker).await?;
        let mut before = self.source_validation_batch(claim, worker).await?;
        before
            .require_source_frozen(claim, freeze_revision)
            .await
            .map_err(database)?;
        (*before)
            .commit(&serde_json::json!({"freeze_revision":freeze_revision}))
            .await
            .map_err(database)?;
        let token = match workspace.source_digest().await {
            Ok(digest) => Some(SourceValidationContent {
                content: ValidationContent::new(ValidationContentData {
                    assignment_id: claim.assignment_id.clone(),
                    source_digest: digest,
                    mutation_fence: claim.fence,
                    mutations_drained: true,
                })
                .map_err(ServiceError::Validation)?,
                freeze_revision,
            }),
            Err(_) => None,
        };
        let mut batch = self.source_validation_batch(claim, worker).await?;
        batch
            .require_source_frozen(claim, freeze_revision)
            .await
            .map_err(database)?;
        let id = actor(claim.assignment_id.as_str())?;
        let previous = batch.get(CONTENT_KIND, &id).await.map_err(database)?;
        let mut valid = token.is_some();
        let mut changed = false;
        if let Some(record) = &previous {
            let old = content_record(record, claim)?;
            if old.freeze_revision == freeze_revision
                && !token.as_ref().is_some_and(|token| old.matches(token))
            {
                valid = false;
                let invalid = ContentRecord {
                    valid: false,
                    ..old
                };
                batch
                    .put(
                        CONTENT_KIND,
                        &id,
                        Some(&claim.project_id),
                        Some(&id),
                        Some(record.revision),
                        &value(&invalid)?,
                    )
                    .await
                    .map_err(database)?;
                changed = true;
            }
        }
        if valid {
            let token = token.as_ref().ok_or(ServiceError::Unavailable)?;
            let body = ContentRecord {
                content: token.content.clone(),
                freeze_revision,
                valid: true,
            };
            batch
                .put(
                    CONTENT_KIND,
                    &id,
                    Some(&claim.project_id),
                    Some(&id),
                    previous.as_ref().map(|record| record.revision),
                    &value(&body)?,
                )
                .await
                .map_err(database)?;
            changed = true;
        }
        if changed {
            batch
                .append_changes(&[source_change(claim)])
                .await
                .map_err(database)?;
        }
        // Authorization awaits do not extend the lease/session beyond their database deadline.
        batch.require_dispatch(claim).await.map_err(database)?;
        self.require_source_final_authority(&mut batch, claim, worker)
            .await?;
        (*batch)
            .commit(&serde_json::json!({"content_valid":valid}))
            .await
            .map_err(database)?;
        if valid {
            token.ok_or(ServiceError::Unavailable)
        } else {
            Err(ServiceError::Conflict)
        }
    }

    /// Rechecks original authority, exact freeze/content identity and current inspected source.
    /// Call again before each consuming gate/review/commit boundary; a token never authorizes edits.
    /// Observed drift is durably invalidated, including content later restored to its former bytes.
    pub async fn require_assignment_validation_content(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &SourceValidationContent,
    ) -> Result<(), ServiceError> {
        if expected.content.assignment_id != claim.assignment_id
            || expected.content.mutation_fence != claim.fence
        {
            return Err(ServiceError::Conflict);
        }
        let workspace = self.assignment_workspace(claim, worker).await?;
        let id = actor(claim.assignment_id.as_str())?;
        let mut before = self.source_validation_batch(claim, worker).await?;
        before
            .require_source_frozen(claim, expected.freeze_revision)
            .await
            .map_err(database)?;
        let record = before
            .get(CONTENT_KIND, &id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if !content_record(&record, claim)?.matches(expected) {
            return Err(ServiceError::Conflict);
        }
        (*before)
            .commit(&serde_json::json!({"freeze_revision":expected.freeze_revision}))
            .await
            .map_err(database)?;
        let digest = workspace.source_digest().await;
        let mut batch = self.source_validation_batch(claim, worker).await?;
        batch
            .require_source_frozen(claim, expected.freeze_revision)
            .await
            .map_err(database)?;
        let record = batch
            .get(CONTENT_KIND, &id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let mut body = content_record(&record, claim)?;
        if !body.matches(expected) {
            return Err(ServiceError::Conflict);
        }
        let valid = digest
            .as_ref()
            .is_ok_and(|digest| *digest == expected.content.source_digest);
        if !valid {
            body.valid = false;
            batch
                .put(
                    CONTENT_KIND,
                    &id,
                    Some(&claim.project_id),
                    Some(&id),
                    Some(record.revision),
                    &value(&body)?,
                )
                .await
                .map_err(database)?;
        }
        if !valid {
            batch
                .append_changes(&[source_change(claim)])
                .await
                .map_err(database)?;
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        self.require_source_final_authority(&mut batch, claim, worker)
            .await?;
        (*batch)
            .commit(&serde_json::json!({"content_valid":valid}))
            .await
            .map_err(database)?;
        if valid {
            Ok(())
        } else {
            Err(ServiceError::Conflict)
        }
    }

    /// Invalidates only the exact original frozen content after a native source notification.
    /// Restoring bytes cannot turn an already observed mutation into a valid historical token.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn invalidate_observed_source(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        expected: &SourceValidationContent,
    ) -> Result<(), ServiceError> {
        let mut batch = self.source_validation_batch(claim, worker).await?;
        batch
            .require_source_frozen(claim, expected.freeze_revision)
            .await
            .map_err(database)?;
        let id = actor(claim.assignment_id.as_str())?;
        let record = batch
            .get(CONTENT_KIND, &id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let mut body = content_record(&record, claim)?;
        if body.matches(expected) {
            body.valid = false;
            batch
                .put(
                    CONTENT_KIND,
                    &id,
                    Some(&claim.project_id),
                    Some(&id),
                    Some(record.revision),
                    &value(&body)?,
                )
                .await
                .map_err(database)?;
            batch
                .append_changes(&[source_change(claim)])
                .await
                .map_err(database)?;
        } else if body.content != expected.content
            || body.freeze_revision != expected.freeze_revision
        {
            return Err(ServiceError::Conflict);
        }
        batch.require_dispatch(claim).await.map_err(database)?;
        self.require_source_final_authority(&mut batch, claim, worker)
            .await?;
        (*batch)
            .commit(&serde_json::json!({"content_valid":false}))
            .await
            .map_err(database)?;
        Ok(())
    }

    /// Checks the exact persisted content token and drained freeze under the caller's existing
    /// dispatch serialization. This does not scan source, authorize a caller or grant result use.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_validation_record(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &SourceValidationContent,
    ) -> Result<(), ServiceError> {
        if expected.content.assignment_id != claim.assignment_id
            || expected.content.mutation_fence != claim.fence
        {
            return Err(ServiceError::Conflict);
        }
        batch
            .require_source_frozen(claim, expected.freeze_revision)
            .await
            .map_err(database)?;
        self.require_content_record(batch, claim, expected).await
    }

    /// Checks the same durable content record for the fixed original commit continuation.
    /// The caller must first validate its exact pending frozen Git journal, not an ordinary bypass.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_source_commit_content(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &SourceValidationContent,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        batch
            .require_frozen_source_commit(claim, expected.freeze_revision, id, inputs)
            .await
            .map_err(database)?;
        self.require_content_record(batch, claim, expected).await
    }

    /// Rechecks the original publication journal and unchanged frozen content, without allowing replay.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_publication_content(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &SourceValidationContent,
        id: &ActorId,
        operation: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        batch
            .require_publication_source(claim, expected.freeze_revision, id, operation, inputs)
            .await
            .map_err(database)?;
        self.require_content_record(batch, claim, expected).await
    }

    /// Rechecks only the exact typed ordered-integration finalization journal; ordinary guards
    /// retain their complete source-drain requirement and accept no caller-selected exclusion.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn require_integration_commit_content(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &SourceValidationContent,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), ServiceError> {
        batch
            .require_frozen_integration_commit(claim, expected.freeze_revision, id, inputs)
            .await
            .map_err(database)?;
        self.require_content_record(batch, claim, expected).await
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn require_content_record(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        expected: &SourceValidationContent,
    ) -> Result<(), ServiceError> {
        if expected.content.assignment_id != claim.assignment_id
            || expected.content.mutation_fence != claim.fence
        {
            return Err(ServiceError::Conflict);
        }
        let record = batch
            .get(CONTENT_KIND, &actor(claim.assignment_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if !content_record(&record, claim)?.matches(expected) {
            return Err(ServiceError::Conflict);
        }
        Ok(())
    }

    async fn require_source_final_authority(
        &self,
        batch: &mut Batch,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<(), ServiceError> {
        let run = stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        // Event-head acquisition can wait. Recheck current human/worker grants afterward;
        // only then perform the final database owner/session checks before the same commit.
        self.workspace_authority(claim, worker, &run).await?;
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

fn content_record(
    record: &ironloom_storage::postgres::Record,
    claim: &DispatchLease,
) -> Result<ContentRecord, ServiceError> {
    if record.project.as_ref() != Some(&claim.project_id)
        || record.assignment.as_ref() != Some(&claim.assignment_id)
    {
        return Err(ServiceError::Unavailable);
    }
    let body: ContentRecord =
        serde_json::from_value(record.body.clone()).map_err(|_| ServiceError::Unavailable)?;
    if body.content.assignment_id != claim.assignment_id {
        return Err(ServiceError::Unavailable);
    }
    Ok(body)
}
