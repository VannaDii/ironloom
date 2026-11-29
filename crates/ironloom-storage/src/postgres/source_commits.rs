//! Fixed Git metadata operations may continue their own journal without reopening frozen source.
use super::{dispatch::DispatchLease, validation::SourceFreeze, *};

/// Exact fixed single-parent source commit journal operation.
pub const SOURCE_COMMIT_OPERATION: &str = "source.commit";
const INTEGRATION_COMMIT_OPERATION: &str = "source.integration.commit";

/// The two fixed metadata operations; callers cannot supply an arbitrary excluded journal kind.
#[derive(Clone, Copy)]
pub(super) enum FixedGitCommit {
    /// Existing single-parent reviewed source commit.
    Source,
    /// Exact two-parent reviewed ordered integration commit.
    Integration,
}
impl FixedGitCommit {
    fn operation(self) -> &'static str {
        match self {
            Self::Source => SOURCE_COMMIT_OPERATION,
            Self::Integration => INTEGRATION_COMMIT_OPERATION,
        }
    }
}

fn body(revision: u64, inputs: &Value) -> Result<Value, DatabaseError> {
    if revision == 0 || !inputs.is_object() {
        return Err(DatabaseError::Conflict);
    }
    Ok(serde_json::json!({"freeze_revision":revision, "inputs":inputs}))
}
impl Batch {
    /// Takes the existing project Git scope after conversation serialization, before configuration
    /// and dispatch locks. This serializes only the fixed original source-commit continuation.
    pub async fn lock_source_commit_scope(&mut self, scope: &ActorId) -> Result<(), DatabaseError> {
        scope_lock(&mut self.tx, scope.as_str()).await
    }

    /// Records one exact fixed source-commit operation before staging or native commit effects.
    /// This never authorizes source edits. False means observe the original operation, not retry it.
    /// Current human/task/plan/content/review authority remains the runtime caller's responsibility.
    pub async fn prepare_source_commit(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<bool, DatabaseError> {
        self.prepare_fixed_git_commit(FixedGitCommit::Source, claim, freeze_revision, id, inputs)
            .await
    }

    /// Shared implementation for only the two typed fixed Git metadata operations.
    pub(super) async fn prepare_fixed_git_commit(
        &mut self,
        kind: FixedGitCommit,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<bool, DatabaseError> {
        self.require_dispatch(claim).await?;
        let expected = body(freeze_revision, inputs)?;
        let existing = sqlx::query("SELECT assignment_id,fence,operation,state,body FROM ironloom.external_mutations WHERE mutation_id=$1 FOR UPDATE")
            .bind(id.as_str()).fetch_optional(&mut *self.tx).await?;
        if let Some(existing) = existing {
            matches_original(&existing, kind, claim, &expected)?;
            match existing.get::<String, _>("state").as_str() {
                "pending" => {
                    self.require_source_frozen_for_commit(claim, freeze_revision, id)
                        .await?;
                }
                "applied" | "not_applied" => {
                    self.require_source_frozen(claim, freeze_revision).await?;
                }
                // Uncertainty cannot permit a new native effect or silently reopen the source.
                "uncertain" => return Err(DatabaseError::Conflict),
                _ => return Err(DatabaseError::Corrupt),
            }
            return Ok(false);
        }
        self.require_source_frozen(claim, freeze_revision).await?;
        sqlx::query("INSERT INTO ironloom.external_mutations(mutation_id,assignment_id,fence,operation,state,body) VALUES($1,$2,$3,$4,'pending',$5)")
            .bind(id.as_str()).bind(claim.assignment_id.as_str())
            .bind(i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?)
            .bind(kind.operation()).bind(expected).execute(&mut *self.tx).await?;
        Ok(true)
    }
    /// Locks and verifies only the exact original metadata journal for native observation.
    /// Expiry never grants dispatch or proves a negative result; a confirmed exact native result
    /// must still be observed before the caller records Applied.
    pub async fn require_source_commit_observer(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), DatabaseError> {
        self.require_fixed_git_observer(FixedGitCommit::Source, claim, freeze_revision, id, inputs)
            .await
    }

    /// Shared implementation for only the two typed fixed Git metadata operations.
    pub(super) async fn require_fixed_git_observer(
        &mut self,
        kind: FixedGitCommit,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), DatabaseError> {
        self.require_mutation_observer(claim).await?;
        let expected = body(freeze_revision, inputs)?;
        let original = sqlx::query("SELECT assignment_id,fence,operation,state,body FROM ironloom.external_mutations WHERE mutation_id=$1 FOR UPDATE")
            .bind(id.as_str()).fetch_optional(&mut *self.tx).await?.ok_or(DatabaseError::Conflict)?;
        matches_original(&original, kind, claim, &expected)?;
        if !matches!(
            original.get::<String, _>("state").as_str(),
            "pending" | "uncertain" | "applied"
        ) {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }

    /// Rechecks the exact pending original metadata operation and frozen source before continuation.
    /// Only that verified journal is excluded from drain. Ordinary validation and resume exclude none.
    /// An uncertain, foreign, changed or expired operation never gains continuation permission.
    pub async fn require_frozen_source_commit(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_frozen_git_commit(FixedGitCommit::Source, claim, freeze_revision, id, inputs)
            .await
    }

    /// Shared implementation for only the two typed fixed Git metadata operations.
    pub(super) async fn require_frozen_git_commit(
        &mut self,
        kind: FixedGitCommit,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_dispatch(claim).await?;
        let expected = body(freeze_revision, inputs)?;
        let original = sqlx::query("SELECT assignment_id,fence,operation,state,body FROM ironloom.external_mutations WHERE mutation_id=$1 FOR UPDATE")
            .bind(id.as_str()).fetch_optional(&mut *self.tx).await?.ok_or(DatabaseError::Conflict)?;
        matches_original(&original, kind, claim, &expected)?;
        if original.get::<String, _>("state") != "pending" {
            return Err(DatabaseError::Conflict);
        }
        self.require_source_frozen_for_commit(claim, freeze_revision, id)
            .await
    }
}
fn matches_original(
    original: &sqlx::postgres::PgRow,
    kind: FixedGitCommit,
    claim: &DispatchLease,
    expected: &Value,
) -> Result<(), DatabaseError> {
    if original.get::<String, _>("assignment_id") != claim.assignment_id.as_str()
        || original.get::<i64, _>("fence")
            != i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?
        || original.get::<String, _>("operation") != kind.operation()
        || original.get::<Value, _>("body") != *expected
    {
        return Err(DatabaseError::Conflict);
    }
    Ok(())
}
