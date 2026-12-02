//! Atomic node/instance claims. Expiration fences dispatch but never proves process termination.
use super::changes::{Change, ChangeInput, ChangeScope, LeaseTransition};
use super::*;
use ironloom_core::{AssignmentId, Counter, NodeId};

const MAX_LEASE_MS: u64 = 300_000;
/// Durable dispatch ownership, separate from the domain's worker execution state.
#[derive(Clone, Debug)]
pub struct DispatchLease {
    /// Claimed assignment; tools remain on this assignment's workspace node.
    pub assignment_id: AssignmentId,
    /// Immutable project scope.
    pub project_id: ProjectId,
    /// Workspace-owning enrolled node.
    pub node_id: NodeId,
    /// Exact service-process instance, independent from shared persistent node identity.
    pub instance: ActorId,
    /// Monotonic fence checked before each dispatch and fenced commit.
    pub fence: Counter,
    /// Database-owned deadline; expiration is not termination confirmation.
    pub expires_at_ms: Counter,
    /// Owning runtime's validated durable job; decode before dispatch.
    pub body: Value,
}
/// One statement's original-owner deadline, database clock and committed assignment watermark.
/// Register change delivery before this snapshot; facts at or below its cursor are historical.
#[derive(Clone, Debug)]
pub struct ClaimObservation {
    /// Actual current original owner, including its database deadline.
    pub claim: DispatchLease,
    /// Conservatively rounded-up database clock used to schedule the known deadline.
    pub database_now_ms: Counter,
    /// Assignment watermark read in the same statement snapshot as the owner.
    pub cursor: changes::ChangeCursor,
}
impl DispatchLease {
    /// Exact assignment deadline fact; renewal facts never notify unrelated resource/queue scopes.
    pub fn change(&self, transition: LeaseTransition) -> ChangeInput {
        ChangeInput {
            scope: ChangeScope::Assignment(self.assignment_id.clone()),
            change: Change::LeaseChanged {
                claim: self.into(),
                transition,
            },
        }
    }
}
fn node_change(node: &NodeId) -> ChangeInput {
    ChangeInput {
        scope: ChangeScope::Node(node.clone()),
        change: Change::StateChanged {},
    }
}
async fn require_deadline(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    claim: &DispatchLease,
) -> Result<(), DatabaseError> {
    let live: bool = sqlx::query_scalar(
        "SELECT clock_timestamp() < 'epoch'::timestamptz + $1::numeric * interval '1 millisecond'",
    )
    .bind(claim.expires_at_ms.get().to_string())
    .fetch_one(&mut **tx)
    .await?;
    if live {
        Ok(())
    } else {
        Err(DatabaseError::Conflict)
    }
}
fn ttl(duration: Duration) -> Result<i64, DatabaseError> {
    let value = u64::try_from(duration.as_millis()).map_err(|_| DatabaseError::Conflict)?;
    if value == 0 || value > MAX_LEASE_MS {
        return Err(DatabaseError::Conflict);
    }
    i64::try_from(value).map_err(|_| DatabaseError::Conflict)
}
fn lease(row: sqlx::postgres::PgRow) -> Result<DispatchLease, DatabaseError> {
    Ok(DispatchLease {
        assignment_id: AssignmentId::new(row.get::<String, _>("assignment_id"))
            .map_err(|_| DatabaseError::Corrupt)?,
        project_id: ProjectId::new(row.get::<String, _>("project_id"))
            .map_err(|_| DatabaseError::Corrupt)?,
        node_id: NodeId::new(row.get::<String, _>("owner_node_id"))
            .map_err(|_| DatabaseError::Corrupt)?,
        instance: ActorId::new(row.get::<String, _>("claim_instance"))
            .map_err(|_| DatabaseError::Corrupt)?,
        fence: Counter::new(
            u64::try_from(row.get::<i64, _>("fence")).map_err(|_| DatabaseError::Corrupt)?,
        ),
        expires_at_ms: Counter::new(
            row.get::<String, _>("expires_ms")
                .parse()
                .map_err(|_| DatabaseError::Corrupt)?,
        ),
        body: row.get("body"),
    })
}
async fn locked_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    claim: &DispatchLease,
) -> Result<DispatchLease, DatabaseError> {
    sqlx::query("SELECT *,floor(extract(epoch from lease_expires_at)*1000)::text AS expires_ms FROM ironloom.dispatch WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' FOR UPDATE")
        .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str()).bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).fetch_optional(&mut **tx).await?.ok_or(DatabaseError::Conflict).and_then(lease)
}
impl Store {
    /// Reads the current exact live owner and its watermark once after listener registration.
    /// A replacement, suspended or reconciling owner is never adopted by this observation.
    pub async fn observe_claim(
        &self,
        claim: &DispatchLease,
    ) -> Result<ClaimObservation, DatabaseError> {
        let scope = ChangeScope::Assignment(claim.assignment_id.clone());
        let key = serde_json::to_string(&scope).map_err(|_| DatabaseError::Corrupt)?;
        let row = sqlx::query("SELECT d.*,floor(extract(epoch from d.lease_expires_at)*1000)::text AS expires_ms,ceil(extract(epoch from clock_timestamp())*1000)::text AS database_now_ms,COALESCE((SELECT sequence FROM ironloom.change_heads WHERE scope=$6),0)::text AS change_sequence FROM ironloom.dispatch d WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' AND NOT suspended AND NOT requires_reconciliation AND lease_expires_at>clock_timestamp()")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str())
            .bind(claim.node_id.as_str()).bind(claim.instance.as_str())
            .bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?)
            .bind(key).fetch_optional(&self.pool).await?.ok_or(DatabaseError::Conflict)?;
        let database_now_ms = Counter::new(
            row.get::<String, _>("database_now_ms")
                .parse()
                .map_err(|_| DatabaseError::Corrupt)?,
        );
        let sequence = row
            .get::<String, _>("change_sequence")
            .parse()
            .map_err(|_| DatabaseError::Corrupt)?;
        Ok(ClaimObservation {
            claim: lease(row)?,
            database_now_ms,
            cursor: changes::ChangeCursor { scope, sequence },
        })
    }
    /// Atomically claims one queued job on the selected owning node. Concurrent instances use
    /// SKIP LOCKED; a leased or expired-but-unreconciled job is never silently stolen or retried.
    pub async fn claim_next(
        &self,
        node: &NodeId,
        instance: &ActorId,
        duration: Duration,
    ) -> Result<Option<DispatchLease>, DatabaseError> {
        let ttl = ttl(duration)?;
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query("WITH candidate AS (SELECT assignment_id FROM ironloom.dispatch WHERE owner_node_id=$1 AND state='queued' AND NOT suspended AND NOT requires_reconciliation AND claim_node_id IS NULL ORDER BY queued_at,assignment_id FOR UPDATE SKIP LOCKED LIMIT 1) UPDATE ironloom.dispatch d SET claim_node_id=$1,claim_instance=$2,fence=fence+1,lease_expires_at=clock_timestamp()+$3::bigint*interval '1 millisecond',state='claimed' FROM candidate c WHERE d.assignment_id=c.assignment_id AND d.fence<9223372036854775807 RETURNING d.*,floor(extract(epoch from lease_expires_at)*1000)::text AS expires_ms")
            .bind(node.as_str()).bind(instance.as_str()).bind(ttl).fetch_optional(&mut *tx).await?.map(lease).transpose()?;
        if let Some(claim) = &claimed {
            changes::append(
                &mut tx,
                &[claim.change(LeaseTransition::Claimed), node_change(node)],
            )
            .await?;
            require_deadline(&mut tx, claim).await?;
        }
        tx.commit().await?;
        Ok(claimed)
    }
    /// Renews only a still-live exact instance/fence. Feed locks precede the final deadline check;
    /// an expired claim cannot revive itself or publish a successful renewal.
    pub async fn renew_claim(
        &self,
        claim: &DispatchLease,
        duration: Duration,
    ) -> Result<DispatchLease, DatabaseError> {
        Ok(self.renew_claim_observed(claim, duration).await?.claim)
    }
    /// Renews the existing exact owner and returns its database clock and committed watermark
    /// from the same transaction. Callers capture monotonic time BEFORE invoking this write.
    pub async fn renew_claim_observed(
        &self,
        claim: &DispatchLease,
        duration: Duration,
    ) -> Result<ClaimObservation, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("UPDATE ironloom.dispatch SET lease_expires_at=clock_timestamp()+$5::bigint*interval '1 millisecond' WHERE assignment_id=$1 AND claim_node_id=$2 AND claim_instance=$3 AND fence=$4 AND state='claimed' AND NOT requires_reconciliation AND lease_expires_at>clock_timestamp() RETURNING *,floor(extract(epoch from lease_expires_at)*1000)::text AS expires_ms,floor(extract(epoch from old.lease_expires_at)*1000)::text AS prior_expires_ms,ceil(extract(epoch from clock_timestamp())*1000)::text AS database_now_ms")
            .bind(claim.assignment_id.as_str()).bind(claim.node_id.as_str()).bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).bind(ttl(duration)?).fetch_optional(&mut *tx).await?.ok_or(DatabaseError::Conflict)?;
        let previous_deadline: String = row.get("prior_expires_ms");
        let database_now_ms = Counter::new(
            row.get::<String, _>("database_now_ms")
                .parse()
                .map_err(|_| DatabaseError::Corrupt)?,
        );
        let renewed = lease(row)?;
        let mut original = renewed.clone();
        original.expires_at_ms = Counter::new(
            previous_deadline
                .parse()
                .map_err(|_| DatabaseError::Corrupt)?,
        );
        changes::append(&mut tx, &[renewed.change(LeaseTransition::Renewed)]).await?;
        // A blocked append must not extend ownership beyond the original still-live deadline.
        require_deadline(&mut tx, &original).await?;
        require_deadline(&mut tx, &renewed).await?;
        let scope = ChangeScope::Assignment(claim.assignment_id.clone());
        let sequence: String =
            sqlx::query_scalar("SELECT sequence::text FROM ironloom.change_heads WHERE scope=$1")
                .bind(serde_json::to_string(&scope).map_err(|_| DatabaseError::Corrupt)?)
                .fetch_one(&mut *tx)
                .await?;
        let cursor = changes::ChangeCursor {
            scope,
            sequence: sequence.parse().map_err(|_| DatabaseError::Corrupt)?,
        };
        tx.commit().await?;
        Ok(ClaimObservation {
            claim: renewed,
            database_now_ms,
            cursor,
        })
    }
    /// Records an exact known deadline once, fencing it for existing reconciliation. A stale
    /// deadline/fence or already-fenced owner changes nothing; expiry never releases effects.
    pub async fn expire_claim(&self, claim: &DispatchLease) -> Result<bool, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        let expired = sqlx::query("UPDATE ironloom.dispatch SET requires_reconciliation=true WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' AND NOT requires_reconciliation AND floor(extract(epoch from lease_expires_at)*1000)::numeric=$6::numeric AND lease_expires_at<=clock_timestamp() RETURNING *,floor(extract(epoch from lease_expires_at)*1000)::text AS expires_ms")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str()).bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).bind(claim.expires_at_ms.get().to_string()).fetch_optional(&mut *tx).await?.map(lease).transpose()?;
        if let Some(expired) = &expired {
            changes::append(
                &mut tx,
                &[
                    expired.change(LeaseTransition::Expired),
                    node_change(&expired.node_id),
                ],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(expired.is_some())
    }

    /// Returns the selected node's uncertain/expired owned jobs for process and external-mutation
    /// reconciliation. Merely reading this list does not release ownership, workspaces or resources.
    pub async fn uncertain_claims(
        &self,
        node: &NodeId,
        after: Option<&AssignmentId>,
    ) -> Result<Vec<DispatchLease>, DatabaseError> {
        sqlx::query("SELECT *,floor(extract(epoch from lease_expires_at)*1000)::text AS expires_ms FROM ironloom.dispatch WHERE owner_node_id=$1 AND state='claimed' AND (requires_reconciliation OR lease_expires_at<=clock_timestamp()) AND ($2::text IS NULL OR assignment_id COLLATE \"C\">$2 COLLATE \"C\") ORDER BY assignment_id COLLATE \"C\" LIMIT 100")
            .bind(node.as_str()).bind(after.map(AssignmentId::as_str)).fetch_all(&self.pool).await?.into_iter().map(lease).collect()
    }
    /// Fences one exact owner's job after catchable shutdown/failure, without asserting termination.
    /// This remains legal after expiry, so a stale executor can record its own uncertainty safely.
    pub async fn uncertain_claim(&self, claim: &DispatchLease) -> Result<(), DatabaseError> {
        let mut tx = self.pool.begin().await?;
        let original = locked_lease(&mut tx, claim).await?;
        let changed=sqlx::query("UPDATE ironloom.dispatch SET requires_reconciliation=true WHERE assignment_id=$1 AND NOT requires_reconciliation")
            .bind(claim.assignment_id.as_str()).execute(&mut *tx).await?.rows_affected();
        if changed == 1 {
            changes::append(
                &mut tx,
                &[
                    ChangeInput {
                        scope: ChangeScope::Assignment(original.assignment_id.clone()),
                        change: Change::StateChanged {},
                    },
                    node_change(&original.node_id),
                ],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
impl Batch {
    /// Enqueues the owning runtime's validated assignment atomically with command/state/events.
    /// Only the persisted workspace node can claim it; identity sharing does not share local files.
    pub async fn enqueue_dispatch(
        &mut self,
        assignment: &AssignmentId,
        project: &ProjectId,
        node: &NodeId,
        body: &Value,
    ) -> Result<(), DatabaseError> {
        sqlx::query("INSERT INTO ironloom.dispatch(assignment_id,project_id,owner_node_id,state,body) VALUES($1,$2,$3,'queued',$4)")
            .bind(assignment.as_str()).bind(project.as_str()).bind(node.as_str()).bind(body).execute(&mut *self.tx).await?;
        Ok(())
    }
    /// Builds affected assignment/owning-node metadata from this transaction's actual dispatch row.
    /// Append the complete scope set once near commit, before final caller-owned live checks.
    pub async fn dispatch_changes(
        &mut self,
        assignment: &AssignmentId,
    ) -> Result<Vec<ChangeInput>, DatabaseError> {
        let node: String = sqlx::query_scalar(
            "SELECT owner_node_id FROM ironloom.dispatch WHERE assignment_id=$1 FOR UPDATE",
        )
        .bind(assignment.as_str())
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(DatabaseError::Conflict)?;
        Ok(vec![
            ChangeInput {
                scope: ChangeScope::Assignment(assignment.clone()),
                change: Change::StateChanged {},
            },
            node_change(&NodeId::new(node).map_err(|_| DatabaseError::Corrupt)?),
        ])
    }
    /// Rechecks an explicitly released original lease after feed locks, without restoring it.
    /// Its fence remains locked; elapsed ownership cannot commit a new release/domain result.
    pub async fn require_released_claim(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<(), DatabaseError> {
        let matches: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.dispatch WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND fence=$4 AND state IN ('queued','finished'))")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).fetch_one(&mut *self.tx).await?;
        if !matches {
            return Err(DatabaseError::Conflict);
        }
        require_deadline(&mut self.tx, claim).await
    }
    /// Locks and verifies live dispatch ownership before committing worker decisions/tool starts.
    /// Database serialization prevents an explicit recovery from racing a fenced decision commit.
    pub async fn require_claim(&mut self, claim: &DispatchLease) -> Result<(), DatabaseError> {
        let found:Option<String>=sqlx::query_scalar("SELECT assignment_id FROM ironloom.dispatch WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' AND NOT requires_reconciliation AND lease_expires_at>clock_timestamp() FOR UPDATE")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str()).bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).fetch_optional(&mut *self.tx).await?;
        if found.is_none() {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Checks both ownership and current pause/cancellation before starting external work.
    /// Observational terminal writes use require_claim/owned request identity instead.
    pub async fn require_dispatch(&mut self, claim: &DispatchLease) -> Result<(), DatabaseError> {
        self.require_claim(claim).await?;
        let allowed:bool=sqlx::query_scalar("SELECT NOT suspended AND NOT cancellation_requested FROM ironloom.dispatch WHERE assignment_id=$1")
            .bind(claim.assignment_id.as_str()).fetch_one(&mut *self.tx).await?;
        if !allowed {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Persists pause/cancellation under the same row lock as all fenced starts. Cancellation
    /// is monotonic. Returns true only for an unclaimed queued job with quiescent ledgers.
    /// An existing executor must acknowledge and yield its own claim, even before it starts I/O.
    pub async fn set_dispatch_control(
        &mut self,
        assignment: &AssignmentId,
        project: &ProjectId,
        suspended: bool,
        cancel: bool,
    ) -> Result<bool, DatabaseError> {
        if suspended && cancel {
            return Err(DatabaseError::Conflict);
        }
        let previous=sqlx::query("SELECT cancellation_requested,(claim_node_id IS NULL AND state='queued') AS unclaimed FROM ironloom.dispatch WHERE assignment_id=$1 AND project_id=$2 AND state<>'finished' FOR UPDATE")
            .bind(assignment.as_str()).bind(project.as_str()).fetch_optional(&mut *self.tx).await?;
        let previous = previous.ok_or(DatabaseError::Conflict)?;
        if previous.get::<bool, _>("cancellation_requested") && !cancel {
            return Err(DatabaseError::Conflict);
        }
        sqlx::query("UPDATE ironloom.dispatch SET suspended=$2,cancellation_requested=cancellation_requested OR $3 WHERE assignment_id=$1")
            .bind(assignment.as_str()).bind(suspended).bind(cancel).execute(&mut *self.tx).await?;
        if !previous.get::<bool, _>("unclaimed") {
            return Ok(false);
        }
        match self.require_quiescent(assignment).await {
            Ok(()) => Ok(true),
            Err(DatabaseError::Conflict) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Returns whether this exact live owner has confirmed quiescent execution ledgers.
    pub async fn claim_quiescent(&mut self, claim: &DispatchLease) -> Result<bool, DatabaseError> {
        self.require_claim(claim).await?;
        match self.require_quiescent(&claim.assignment_id).await {
            Ok(()) => Ok(true),
            Err(DatabaseError::Conflict) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Yields only a suspended quiescent assignment. Human/tool waits do not retain an executor
    /// claim or pin model residency; resuming acquires a new monotonic dispatch fence.
    /// Append the returned actual lease release with the complete scope set before final checks.
    pub async fn yield_suspended_claim(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<DispatchLease, DatabaseError> {
        self.require_claim(claim).await?;
        let released = locked_lease(&mut self.tx, claim).await?;
        self.require_quiescent(&claim.assignment_id).await?;
        let changed=sqlx::query("UPDATE ironloom.dispatch SET state='queued',claim_node_id=NULL,claim_instance=NULL,lease_expires_at=NULL WHERE assignment_id=$1 AND suspended AND NOT cancellation_requested")
            .bind(claim.assignment_id.as_str()).execute(&mut *self.tx).await?.rows_affected();
        if changed != 1 {
            return Err(DatabaseError::Conflict);
        }
        Ok(released)
    }
    /// Finishes a still-live exact claim in the same transaction as its terminal domain event.
    /// The runtime must already have confirmed owned execution stopped and reconciled mutations.
    /// Append the returned actual lease release with the complete scope set before final checks.
    pub async fn finish_claim(
        &mut self,
        claim: &DispatchLease,
    ) -> Result<DispatchLease, DatabaseError> {
        self.require_claim(claim).await?;
        let released = locked_lease(&mut self.tx, claim).await?;
        self.require_quiescent(&claim.assignment_id).await?;
        sqlx::query("UPDATE ironloom.dispatch SET state='finished' WHERE assignment_id=$1")
            .bind(claim.assignment_id.as_str())
            .execute(&mut *self.tx)
            .await?;
        Ok(released)
    }
    /// Explicitly releases an uncertain/expired fence only after the runtime has persisted actual
    /// process-termination and external-mutation reconciliation outcomes. The old fence is retained
    /// and incremented on the next claim; lease expiration alone never calls this operation.
    /// Append the returned original lease release with the complete scope set before commit.
    pub async fn reconcile_claim(
        &mut self,
        claim: &DispatchLease,
        retry: bool,
    ) -> Result<DispatchLease, DatabaseError> {
        // Lock the dispatch row before inspecting child ledgers. A competing start also needs
        // this row via require_claim, so no process/mutation can race the quiescence decision.
        let released = locked_lease(&mut self.tx, claim).await?;
        self.require_quiescent(&claim.assignment_id).await?;
        let changed=sqlx::query("UPDATE ironloom.dispatch SET state=CASE WHEN $6 THEN 'queued' ELSE 'finished' END,claim_node_id=NULL,claim_instance=NULL,lease_expires_at=NULL,requires_reconciliation=false WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' AND (requires_reconciliation OR lease_expires_at<=clock_timestamp())")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str()).bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).bind(retry).execute(&mut *self.tx).await?.rows_affected();
        if changed != 1 {
            return Err(DatabaseError::Conflict);
        }
        Ok(released)
    }
    async fn require_quiescent(&mut self, assignment: &AssignmentId) -> Result<(), DatabaseError> {
        let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom.processes WHERE assignment_id=$1 AND (state NOT IN ('stopped','not_started') OR state='stopped' AND (COALESCE(body #>> '{facts,stdout,state,type}','pending') NOT IN ('complete','failed') OR COALESCE(body #>> '{facts,stderr,state,type}','pending') NOT IN ('complete','failed')))) OR EXISTS(SELECT 1 FROM ironloom.external_mutations WHERE assignment_id=$1 AND state IN ('pending','uncertain')) OR EXISTS(SELECT 1 FROM ironloom.file_owners WHERE assignment_id=$1) OR EXISTS(SELECT 1 FROM ironloom.inference_requests WHERE assignment_id=$1 AND state NOT IN ('completed','termination_confirmed','not_started'))")
            .bind(assignment.as_str()).fetch_one(&mut *self.tx).await?;
        if blocked {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
}
