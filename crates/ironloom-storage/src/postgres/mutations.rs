//! Journaled filesystem/Git side effects. Pending or uncertain effects retain path ownership.
use super::{dispatch::DispatchLease, *};
use ironloom_core::{AssignmentId, Counter};

/// Observed state of one immutable external mutation, independent from desired cancellation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MutationState {
    /// The exact effect was committed before native dispatch; restart cannot assume no effect.
    Pending,
    /// Native dispatch or persistence was interrupted and its result remains unknown.
    Uncertain,
    /// The owned operation returned a confirmed successful result.
    Applied,
    /// The owner established that this operation did not apply.
    NotApplied,
}
impl MutationState {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Uncertain => "uncertain",
            Self::Applied => "applied",
            Self::NotApplied => "not_applied",
        }
    }
    fn decode(value: &str) -> Result<Self, DatabaseError> {
        match value {
            "pending" => Ok(Self::Pending),
            "uncertain" => Ok(Self::Uncertain),
            "applied" => Ok(Self::Applied),
            "not_applied" => Ok(Self::NotApplied),
            _ => Err(DatabaseError::Corrupt),
        }
    }
    fn permits(self, next: Self) -> bool {
        self == next || matches!(self, Self::Pending | Self::Uncertain) && next != Self::Pending
    }
}
/// Original mutation identity and observation; replay alone never authorizes native dispatch.
pub struct MutationRecord {
    /// Immutable assignment scope.
    pub assignment_id: AssignmentId,
    /// Original executor fence.
    pub fence: Counter,
    /// Owning operation identifier.
    pub operation: ActorId,
    /// Exact service-resolved arguments and worker identity.
    pub body: Value,
    /// Confirmed or uncertain native observation.
    pub state: MutationState,
}
fn record(row: sqlx::postgres::PgRow) -> Result<MutationRecord, DatabaseError> {
    Ok(MutationRecord {
        assignment_id: AssignmentId::new(row.get::<String, _>("assignment_id"))
            .map_err(|_| DatabaseError::Corrupt)?,
        fence: Counter::new(
            u64::try_from(row.get::<i64, _>("fence")).map_err(|_| DatabaseError::Corrupt)?,
        ),
        operation: ActorId::new(row.get::<String, _>("operation"))
            .map_err(|_| DatabaseError::Corrupt)?,
        body: row.get("body"),
        state: MutationState::decode(&row.get::<String, _>("state"))?,
    })
}
impl Store {
    /// Reads a retained mutation after the caller establishes its assignment authority.
    pub async fn mutation(&self, id: &ActorId) -> Result<Option<MutationRecord>, DatabaseError> {
        sqlx::query("SELECT assignment_id,fence,operation,state,body FROM ironloom.external_mutations WHERE mutation_id=$1")
            .bind(id.as_str()).fetch_optional(&self.pool).await?.map(record).transpose()
    }
}
impl Batch {
    /// Journals an exact effect before dispatch. Existing identities are never reset or retried.
    /// Returns true only for a new pending operation; the same request returns false for recovery.
    pub async fn prepare_mutation(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        operation: &ActorId,
        body: &Value,
    ) -> Result<bool, DatabaseError> {
        self.require_source_mutable(claim).await?;
        if !body.is_object() {
            return Err(DatabaseError::Conflict);
        }
        let existing = sqlx::query("SELECT assignment_id,fence,operation,state,body FROM ironloom.external_mutations WHERE mutation_id=$1 FOR UPDATE")
            .bind(id.as_str()).fetch_optional(&mut *self.tx).await?.map(record).transpose()?;
        if let Some(existing) = existing {
            if existing.assignment_id != claim.assignment_id
                || existing.fence != claim.fence
                || existing.operation != *operation
                || existing.body != *body
            {
                return Err(DatabaseError::Conflict);
            }
            return Ok(false);
        }
        sqlx::query("INSERT INTO ironloom.external_mutations(mutation_id,assignment_id,fence,operation,state,body) VALUES($1,$2,$3,$4,'pending',$5)")
            .bind(id.as_str()).bind(claim.assignment_id.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?).bind(operation.as_str()).bind(body).execute(&mut *self.tx).await?;
        Ok(true)
    }
    /// Locks the exact retained owner/fence for observation only, including expired/uncertain claims.
    /// This never permits new dispatch, lease renewal, mutation preparation or path acquisition.
    pub async fn require_mutation_observer(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<(), DatabaseError> {
        let owned: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.dispatch WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' FOR UPDATE)")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str()).bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?).fetch_one(&mut *self.tx).await?;
        if !owned {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Records this exact owner's observation even after expiry; expiry never proves an effect ended.
    /// Only an observed terminal state permits the existing affected-path ledger to be released.
    /// Returns whether the locked original observation actually changed.
    pub async fn observe_mutation(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        next: MutationState,
    ) -> Result<bool, DatabaseError> {
        self.require_mutation_observer(claim).await?;
        let previous: String = sqlx::query_scalar("SELECT state FROM ironloom.external_mutations WHERE mutation_id=$1 AND assignment_id=$2 AND fence=$3 FOR UPDATE")
            .bind(id.as_str()).bind(claim.assignment_id.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?).fetch_optional(&mut *self.tx).await?.ok_or(DatabaseError::Conflict)?;
        if !MutationState::decode(&previous)?.permits(next) {
            return Err(DatabaseError::Conflict);
        }
        if previous == next.name() {
            return Ok(false);
        }
        sqlx::query("UPDATE ironloom.external_mutations SET state=$1 WHERE mutation_id=$2")
            .bind(next.name())
            .bind(id.as_str())
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::MutationState::*;
    #[test]
    fn uncertainty_never_becomes_pending_and_terminal_observations_never_change() {
        assert!(Pending.permits(Uncertain));
        assert!(Uncertain.permits(Applied));
        assert!(Uncertain.permits(NotApplied));
        assert!(!Uncertain.permits(Pending));
        assert!(!Applied.permits(NotApplied));
        assert!(!NotApplied.permits(Applied));
        assert!(Applied.permits(Applied));
    }
}
