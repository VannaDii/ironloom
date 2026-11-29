//! Original project repository admission. Started means possibly executed, never confirmed stop.
use super::*;
use ironloom_core::{Counter, NodeId};
use serde::{Deserialize, Serialize};

const KIND: &str = "project_native";
const MAX_LEASE_MS: u64 = 300_000;

/// Immutable original project creation identity; no assignment authority is manufactured.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectNativeIdentity {
    /// Original service-assigned project.
    pub project: ProjectId,
    /// Original creator command.
    pub command: CommandId,
    /// Original native operation.
    pub operation: ActorId,
    /// Original enrolled workspace node.
    pub node: NodeId,
}
/// Exact native admission claim. Expiry never authorizes repeating admitted work.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectNativeClaim {
    /// Service-owned original attempt, never supplied by a worker.
    pub attempt: ActorId,
    /// Monotonic original admission fence.
    pub fence: Counter,
    /// Database-owned expiry for admission, not physical termination proof.
    pub expires_at_ms: Counter,
}
/// Durable physical admission distinction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectNativePhase {
    /// No native operation has been admitted.
    NeverStarted,
    /// Native operation was admitted and may have executed, even when its path is absent.
    Started,
    /// Exact original initialized repository was positively observed.
    Observed,
}
/// One original native operation retained through caller loss and delivery-authority changes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectNativeState {
    /// Immutable creation binding.
    pub identity: ProjectNativeIdentity,
    /// Durable admission/observation phase.
    pub phase: ProjectNativePhase,
    /// Original admission owner, retained after observation or expiry.
    pub claim: Option<ProjectNativeClaim>,
}
fn key(identity: &ProjectNativeIdentity) -> Result<ActorId, DatabaseError> {
    ActorId::new(identity.project.as_str()).map_err(|_| DatabaseError::Corrupt)
}
fn decode(
    record: Record,
    identity: &ProjectNativeIdentity,
) -> Result<ProjectNativeState, DatabaseError> {
    let state: ProjectNativeState =
        serde_json::from_value(record.body).map_err(|_| DatabaseError::Corrupt)?;
    if &state.identity != identity
        || record.project.as_ref() != Some(&identity.project)
        || record.assignment.is_some()
        || (state.phase == ProjectNativePhase::NeverStarted) != state.claim.is_none()
    {
        return Err(DatabaseError::Conflict);
    }
    Ok(state)
}
fn same_owner(stored: Option<&ProjectNativeClaim>, original: &ProjectNativeClaim) -> bool {
    stored
        .is_some_and(|stored| stored.attempt == original.attempt && stored.fence == original.fence)
}
async fn database_time(tx: &mut Transaction<'_, Postgres>) -> Result<u64, DatabaseError> {
    let now: String =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::text")
            .fetch_one(&mut **tx)
            .await?;
    now.parse().map_err(|_| DatabaseError::Corrupt)
}
async fn locked_record(
    tx: &mut Transaction<'_, Postgres>,
    identity: &ProjectNativeIdentity,
) -> Result<Record, DatabaseError> {
    let row = sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2 FOR UPDATE")
        .bind(KIND).bind(identity.project.as_str()).fetch_optional(&mut **tx).await?.ok_or(DatabaseError::NotFound)?;
    record(row)
}
impl Store {
    /// Renews only the live original admitted owner by row, independently of the I/O project lock.
    /// Event-head waits precede the final old-deadline check; expiry is never resurrected.
    pub async fn renew_project_native_claim(
        &self,
        identity: &ProjectNativeIdentity,
        original: &ProjectNativeClaim,
        duration: Duration,
    ) -> Result<(), DatabaseError> {
        let ttl = u64::try_from(duration.as_millis()).map_err(|_| DatabaseError::Conflict)?;
        if ttl == 0 || ttl > MAX_LEASE_MS {
            return Err(DatabaseError::Conflict);
        }
        let mut tx = self.pool.begin().await?;
        let mut state = decode(locked_record(&mut tx, identity).await?, identity)?;
        if state.phase != ProjectNativePhase::Started || !same_owner(state.claim.as_ref(), original)
        {
            return Err(DatabaseError::Conflict);
        }
        let claim = state.claim.as_mut().ok_or(DatabaseError::Corrupt)?;
        let previous_deadline = claim.expires_at_ms.get();
        let now = database_time(&mut tx).await?;
        if now >= previous_deadline {
            return Err(DatabaseError::Conflict);
        }
        let renewed_deadline = now.checked_add(ttl).ok_or(DatabaseError::Conflict)?;
        claim.expires_at_ms = Counter::new(renewed_deadline);
        sqlx::query("UPDATE ironloom.records SET body=$1,revision=revision+1,updated_at=clock_timestamp() WHERE kind=$2 AND record_id=$3")
            .bind(serde_json::to_value(&state).map_err(|_| DatabaseError::Corrupt)?).bind(KIND).bind(identity.project.as_str()).execute(&mut *tx).await?;
        changes::append(
            &mut tx,
            &[changes::ChangeInput {
                scope: changes::ChangeScope::Project(identity.project.clone()),
                change: changes::Change::StateChanged {},
            }],
        )
        .await?;
        let committed_at = database_time(&mut tx).await?;
        if committed_at >= previous_deadline || committed_at >= renewed_deadline {
            return Err(DatabaseError::Conflict);
        }
        tx.commit().await?;
        Ok(())
    }
    /// Reads only the exact original operation; absence is not permission to create or retry.
    pub async fn project_native_state(
        &self,
        identity: &ProjectNativeIdentity,
    ) -> Result<ProjectNativeState, DatabaseError> {
        decode(
            self.get(KIND, &key(identity)?)
                .await?
                .ok_or(DatabaseError::NotFound)?,
            identity,
        )
    }
}
impl Batch {
    /// Records positive non-admission atomically with original project metadata and receipt.
    pub async fn prepare_project_native(
        &mut self,
        identity: &ProjectNativeIdentity,
    ) -> Result<(), DatabaseError> {
        let state = ProjectNativeState {
            identity: identity.clone(),
            phase: ProjectNativePhase::NeverStarted,
            claim: None,
        };
        self.insert_record(
            KIND,
            &key(identity)?,
            Some(&identity.project),
            None,
            1,
            &serde_json::to_value(state).map_err(|_| DatabaseError::Corrupt)?,
        )
        .await
    }
    /// Admits only positively never-started work under the existing project scope. Commit before I/O.
    pub async fn start_project_native(
        &mut self,
        identity: &ProjectNativeIdentity,
        attempt: ActorId,
        duration: Duration,
    ) -> Result<ProjectNativeClaim, DatabaseError> {
        let id = key(identity)?;
        let record = self.get(KIND, &id).await?.ok_or(DatabaseError::NotFound)?;
        let revision = record.revision;
        let mut state = decode(record, identity)?;
        if state.phase != ProjectNativePhase::NeverStarted {
            return Err(DatabaseError::Conflict);
        }
        let ttl = u64::try_from(duration.as_millis()).map_err(|_| DatabaseError::Conflict)?;
        if ttl == 0 || ttl > MAX_LEASE_MS {
            return Err(DatabaseError::Conflict);
        }
        let claim = ProjectNativeClaim {
            attempt,
            fence: Counter::new(revision),
            expires_at_ms: Counter::new(
                self.database_time_ms()
                    .await?
                    .checked_add(ttl)
                    .ok_or(DatabaseError::Conflict)?,
            ),
        };
        state.phase = ProjectNativePhase::Started;
        state.claim = Some(claim.clone());
        self.put(
            KIND,
            &id,
            Some(&identity.project),
            None,
            Some(revision),
            &serde_json::to_value(state).map_err(|_| DatabaseError::Corrupt)?,
        )
        .await?;
        Ok(claim)
    }
    /// Rechecks exact live admission after all event-head waits and immediately before commit.
    pub async fn require_project_native_claim(
        &mut self,
        identity: &ProjectNativeIdentity,
        claim: &ProjectNativeClaim,
    ) -> Result<(), DatabaseError> {
        let state = decode(
            self.get(KIND, &key(identity)?)
                .await?
                .ok_or(DatabaseError::NotFound)?,
            identity,
        )?;
        if state.phase != ProjectNativePhase::Started
            || !same_owner(state.claim.as_ref(), claim)
            || self.database_time_ms().await?
                >= state
                    .claim
                    .as_ref()
                    .ok_or(DatabaseError::Corrupt)?
                    .expires_at_ms
                    .get()
        {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Records confirmed original physical observation; it grants no current delivery authority.
    pub async fn observe_project_native(
        &mut self,
        identity: &ProjectNativeIdentity,
        claim: &ProjectNativeClaim,
    ) -> Result<(), DatabaseError> {
        let id = key(identity)?;
        let record = locked_record(&mut self.tx, identity).await?;
        let revision = record.revision;
        let mut state = decode(record, identity)?;
        if state.phase != ProjectNativePhase::Started || !same_owner(state.claim.as_ref(), claim) {
            return Err(DatabaseError::Conflict);
        }
        state.phase = ProjectNativePhase::Observed;
        self.put(
            KIND,
            &id,
            Some(&identity.project),
            None,
            Some(revision),
            &serde_json::to_value(state).map_err(|_| DatabaseError::Corrupt)?,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_admission_cannot_be_rebound_or_described_as_never_started() {
        let identity = ProjectNativeIdentity {
            project: ProjectId::new("project").unwrap(),
            command: CommandId::new("create").unwrap(),
            operation: ActorId::new("original").unwrap(),
            node: NodeId::new("node").unwrap(),
        };
        let mut state = ProjectNativeState {
            identity: identity.clone(),
            phase: ProjectNativePhase::Started,
            claim: Some(ProjectNativeClaim {
                attempt: ActorId::new("attempt").unwrap(),
                fence: Counter::new(1),
                expires_at_ms: Counter::new(1),
            }),
        };
        let record = |state: &ProjectNativeState| Record {
            revision: 2,
            project: Some(identity.project.clone()),
            assignment: None,
            body: serde_json::to_value(state).unwrap(),
        };
        assert_eq!(decode(record(&state), &identity).unwrap(), state);
        let mut other = identity.clone();
        other.operation = ActorId::new("replacement").unwrap();
        assert!(decode(record(&state), &other).is_err());
        state.phase = ProjectNativePhase::NeverStarted;
        assert!(decode(record(&state), &identity).is_err());
        state.phase = ProjectNativePhase::Started;
        state.claim = None;
        assert!(decode(record(&state), &identity).is_err());
    }
}
