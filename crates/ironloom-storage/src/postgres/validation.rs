//! Assignment source freeze serialized with existing dispatch, mutation and affected-path ownership.
use super::{dispatch::DispatchLease, *};
use ironloom_core::{AssignmentId, Counter};
use serde::{Deserialize, Serialize};

const KIND: &str = "source_freeze";

/// Current source freeze token. Any resume changes its revision before editing is permitted.
/// This is storage state, not human, worker, review or delivery authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceFreeze {
    /// Original assignment whose source content is held.
    pub assignment_id: AssignmentId,
    /// Original live dispatch generation.
    pub dispatch_fence: Counter,
    /// Exact durable freeze revision; validation results must retain this value.
    pub revision: u64,
    /// Whether new source mutations are prohibited.
    pub frozen: bool,
    /// Whether all source mutation journals and source path owners are confirmed drained.
    /// Artifact-only/read-only-source processes are not source writers.
    pub drained: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    fence: Counter,
    frozen: bool,
}
impl Batch {
    /// Reads the serialized source revision before a freeze transition, without creating a token.
    pub async fn source_freeze_revision(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<Option<u64>, DatabaseError> {
        self.require_dispatch(claim).await?;
        Ok(self
            .source_freeze_record(claim)
            .await?
            .map(|(revision, _)| revision))
    }

    /// Stops new source admission immediately, even while old mutations are still draining.
    /// A newer reconciled live claim may establish a new frozen revision only after source drain.
    /// The caller separately establishes current human/worker and plan authority.
    pub async fn freeze_source(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_dispatch(claim).await?;
        let previous = self.source_freeze_record(claim).await?;
        let revision = if let Some((revision, body)) = &previous {
            if body.fence != claim.fence {
                // A real reconciled/reclaimed assignment gets a new frozen token, never old results
                // or automatically reopened writes. The dispatch row already proves this claim.
                if body.fence >= claim.fence
                    || !self
                        .source_freeze_status(claim, *revision, true)
                        .await?
                        .drained
                {
                    return Err(DatabaseError::Conflict);
                }
                self.write_source_freeze(claim, Some(*revision), true)
                    .await?
            } else if body.frozen {
                *revision
            } else {
                self.write_source_freeze(claim, Some(*revision), true)
                    .await?
            }
        } else {
            self.write_source_freeze(claim, None, true).await?
        };
        self.source_freeze_status(claim, revision, true).await
    }
    /// Rejects every new source write while frozen; old observation/release paths do not call this.
    pub async fn require_source_mutable(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<(), DatabaseError> {
        self.require_dispatch(claim).await?;
        if self
            .source_freeze_record(claim)
            .await?
            .is_some_and(|(_, body)| body.frozen || body.fence != claim.fence)
        {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Requires the same frozen revision and actual drained journals before inspecting content.
    /// Pending/uncertain execution is never interpreted as completion because its lease expired.
    pub async fn require_source_frozen(
        &mut self,
        claim: &DispatchLease,
        expected: u64,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_dispatch(claim).await?;
        let Some((revision, body)) = self.source_freeze_record(claim).await? else {
            return Err(DatabaseError::Conflict);
        };
        if revision != expected || !body.frozen || body.fence != claim.fence {
            return Err(DatabaseError::Conflict);
        }
        let status = self.source_freeze_status(claim, revision, true).await?;
        if !status.drained {
            return Err(DatabaseError::Conflict);
        }
        Ok(status)
    }
    /// Continues only a commit journal already verified by the fixed source-commit boundary.
    /// All other unresolved effects and every source path owner still block this frozen token.
    pub(super) async fn require_source_frozen_for_commit(
        &mut self,
        claim: &DispatchLease,
        expected: u64,
        commit: &ActorId,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_dispatch(claim).await?;
        let Some((revision, body)) = self.source_freeze_record(claim).await? else {
            return Err(DatabaseError::Conflict);
        };
        if revision != expected || !body.frozen || body.fence != claim.fence {
            return Err(DatabaseError::Conflict);
        }
        let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.external_mutations WHERE assignment_id=$1 AND mutation_id<>$2 AND state IN ('pending','uncertain')) OR EXISTS(SELECT 1 FROM ironloom.file_owners WHERE assignment_id=$1 AND area='workspace')")
            .bind(claim.assignment_id.as_str()).bind(commit.as_str()).fetch_one(&mut *self.tx).await?;
        if active {
            return Err(DatabaseError::Conflict);
        }
        Ok(SourceFreeze {
            assignment_id: claim.assignment_id.clone(),
            dispatch_fence: claim.fence,
            revision,
            frozen: true,
            drained: true,
        })
    }
    /// Reopens editing only for the same drained freeze, invalidating its result token atomically.
    /// Any stored gate/review result from the old revision must fail the frozen-token check.
    pub async fn resume_source(
        &mut self,
        claim: &DispatchLease,
        expected: u64,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_source_frozen(claim, expected).await?;
        let revision = self
            .write_source_freeze(claim, Some(expected), false)
            .await?;
        self.source_freeze_status(claim, revision, false).await
    }
    async fn source_freeze_record(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<Option<(u64, Body)>, DatabaseError> {
        let id = ActorId::new(claim.assignment_id.as_str()).map_err(|_| DatabaseError::Corrupt)?;
        let Some(record) = self.get(KIND, &id).await? else {
            return Ok(None);
        };
        let body: Body = serde_json::from_value(record.body).map_err(|_| DatabaseError::Corrupt)?;
        if record.project.as_ref() != Some(&claim.project_id)
            || record.assignment.as_ref() != Some(&claim.assignment_id)
        {
            return Err(DatabaseError::Conflict);
        }
        Ok(Some((record.revision, body)))
    }
    async fn write_source_freeze(
        &mut self,
        claim: &DispatchLease,
        expected: Option<u64>,
        frozen: bool,
    ) -> Result<u64, DatabaseError> {
        let id = ActorId::new(claim.assignment_id.as_str()).map_err(|_| DatabaseError::Corrupt)?;
        let body = serde_json::to_value(Body {
            fence: claim.fence,
            frozen,
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        self.put(
            KIND,
            &id,
            Some(&claim.project_id),
            Some(&id),
            expected,
            &body,
        )
        .await
    }
    async fn source_freeze_status(
        &mut self,
        claim: &DispatchLease,
        revision: u64,
        frozen: bool,
    ) -> Result<SourceFreeze, DatabaseError> {
        let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.external_mutations WHERE assignment_id=$1 AND state IN ('pending','uncertain')) OR EXISTS(SELECT 1 FROM ironloom.file_owners WHERE assignment_id=$1 AND area='workspace')")
            .bind(claim.assignment_id.as_str()).fetch_one(&mut *self.tx).await?;
        Ok(SourceFreeze {
            assignment_id: claim.assignment_id.clone(),
            dispatch_fence: claim.fence,
            revision,
            frozen,
            drained: !active,
        })
    }
}
