//! Short atomic resource decisions; no transaction is held across helper or network work.
use super::{dispatch::DispatchLease, *};

const RESOURCE_SCOPE: &str = "resource-authority";
const RESOURCE_KIND: &str = "resource_authority";

/// One current installation authority record under its shared PostgreSQL lock.
/// Runtime validates the owning payload; observation alone cannot establish new admission.
pub struct ResourceTransaction {
    pub(super) tx: Transaction<'static, Postgres>,
    installation: ActorId,
    claim: Option<DispatchLease>,
    session: Option<(OperatorId, ActorId)>,
}
impl Store {
    /// Locks the installation resource catalog for reconciliation or original-owner observations.
    /// This carries no dispatch authority and must never be used to admit new execution.
    pub async fn resource_observation(&self) -> Result<ResourceTransaction, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        scope_lock(&mut tx, RESOURCE_SCOPE).await?;
        resource_transaction(tx, None).await
    }
    /// Locks current configuration before the resource catalog for explicit identity/policy changes.
    /// The owning runtime must check current operator management grants before saving.
    pub async fn resource_configuration(&self) -> Result<ResourceTransaction, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        scope_lock(&mut tx, ironloom_core::CONFIGURATION_SCOPE).await?;
        scope_lock(&mut tx, RESOURCE_SCOPE).await?;
        resource_transaction(tx, None).await
    }
    /// Locks the existing conversation and current configuration before dispatch and resource state.
    /// No user command, session, claim or replacement owner is created by this operation.
    pub async fn resource_admission(
        &self,
        conversation: &ConversationId,
        claim: &DispatchLease,
    ) -> Result<ResourceTransaction, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        scope_lock(&mut tx, &format!("conversation:{}", conversation.as_str())).await?;
        scope_lock(&mut tx, ironloom_core::CONFIGURATION_SCOPE).await?;
        // Controls take these domain rows before dispatch; retain the same order here.
        for (kind, id) in [
            ("conversation", conversation.as_str()),
            ("assignment", claim.assignment_id.as_str()),
        ] {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT record_id FROM ironloom.records WHERE kind=$1 AND record_id=$2 FOR SHARE",
            )
            .bind(kind)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if found.is_none() {
                return Err(DatabaseError::NotFound);
            }
        }
        let found: Option<String> = sqlx::query_scalar(
            "SELECT assignment_id FROM ironloom.dispatch WHERE assignment_id=$1 FOR SHARE",
        )
        .bind(claim.assignment_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        if found.is_none() {
            return Err(DatabaseError::NotFound);
        }
        scope_lock(&mut tx, RESOURCE_SCOPE).await?;
        let mut transaction = resource_transaction(tx, Some(claim.clone())).await?;
        transaction.require_live().await?;
        Ok(transaction)
    }
}
async fn resource_transaction(
    mut tx: Transaction<'static, Postgres>,
    claim: Option<DispatchLease>,
) -> Result<ResourceTransaction, DatabaseError> {
    let installation: String =
        sqlx::query_scalar("SELECT installation_id FROM ironloom.installation WHERE singleton")
            .fetch_one(&mut *tx)
            .await?;
    Ok(ResourceTransaction {
        tx,
        installation: ActorId::new(installation).map_err(|_| DatabaseError::Corrupt)?,
        claim,
        session: None,
    })
}
impl ResourceTransaction {
    /// Reads exact enrolled-node metadata on this existing resource transaction's connection.
    /// Runtime retains installation/host binding checks; this port grants no capture authority.
    pub async fn node_enrollment(
        &mut self,
        node: &ironloom_core::NodeId,
    ) -> Result<Option<crate::factory::NodeEnrollment>, DatabaseError> {
        let body: Option<Value> =
            sqlx::query_scalar("SELECT enrollment FROM ironloom.nodes WHERE node_id=$1")
                .bind(node.as_str())
                .fetch_optional(&mut *self.tx)
                .await?;
        decode_enrollment(body, node)
    }
    /// Reads saved operator configuration on this same owning connection.
    /// Runtime selects the already-authorized installation/project key. This fixed-kind metadata
    /// port grants no worker admission; generic domain reads retain their dispatch-claim guard.
    pub async fn configuration_record(
        &mut self,
        key: &ActorId,
    ) -> Result<Option<Record>, DatabaseError> {
        sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2")
            .bind(ironloom_core::CONFIGURATION_KIND).bind(key.as_str())
            .fetch_optional(&mut *self.tx).await?.map(record).transpose()
    }
    /// Reads the original admitted inference under the existing dispatch and resource locks.
    /// Observation transactions cannot grant a request or borrow another assignment's identity.
    pub async fn inference_record(
        &mut self,
        inference: &ironloom_core::InferenceId,
    ) -> Result<super::requests::InferenceRecord, DatabaseError> {
        let claim = self.claim.as_ref().ok_or(DatabaseError::Conflict)?;
        let record = sqlx::query("SELECT * FROM ironloom.inference_requests WHERE inference_id=$1 AND assignment_id=$2 FOR SHARE")
            .bind(inference.as_str()).bind(claim.assignment_id.as_str())
            .fetch_optional(&mut *self.tx).await?
            .ok_or(DatabaseError::NotFound)?;
        super::requests::row(record)
    }
    /// Existing installation identity, never a node or container identity.
    pub fn installation(&self) -> &ActorId {
        &self.installation
    }
    /// Exact original dispatch claim captured before the shared authority lock, if any.
    pub fn claim(&self) -> Option<&DispatchLease> {
        self.claim.as_ref()
    }
    /// Rechecks the actual database clock after awaited authorization before admitting work.
    /// Observation/configuration transactions deliberately fail this check.
    pub async fn require_live(&mut self) -> Result<(), DatabaseError> {
        let claim = self.claim.as_ref().ok_or(DatabaseError::Conflict)?;
        let found: Option<String> = sqlx::query_scalar("SELECT assignment_id FROM ironloom.dispatch WHERE assignment_id=$1 AND project_id=$2 AND owner_node_id=$3 AND claim_node_id=$3 AND claim_instance=$4 AND fence=$5 AND state='claimed' AND NOT suspended AND NOT cancellation_requested AND NOT requires_reconciliation AND lease_expires_at>clock_timestamp()")
            .bind(claim.assignment_id.as_str()).bind(claim.project_id.as_str()).bind(claim.node_id.as_str())
            .bind(claim.instance.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?)
            .fetch_optional(&mut *self.tx).await?;
        if found.is_none() {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Holds the original current human session row until this short decision commits.
    pub async fn session_active(
        &mut self,
        operator: &OperatorId,
        session: &ActorId,
    ) -> Result<bool, DatabaseError> {
        if self
            .session
            .as_ref()
            .is_some_and(|(original_operator, original_session)| {
                original_operator != operator || original_session != session
            })
        {
            return Err(DatabaseError::Conflict);
        }
        let active: Option<String> = sqlx::query_scalar("SELECT session_id FROM ironloom.sessions WHERE session_id=$1 AND operator_id=$2 AND revoked_at IS NULL AND expires_at>clock_timestamp() FOR SHARE")
            .bind(session.as_str()).bind(operator.as_str()).fetch_optional(&mut *self.tx).await?;
        if active.is_some() {
            self.session = Some((operator.clone(), session.clone()));
        }
        Ok(active.is_some())
    }
    /// Reads owning current domain metadata; admission already holds its control/configuration scope.
    /// Observation callers must use only the authority state and original stored ownership facts.
    pub async fn get(&mut self, kind: &str, id: &ActorId) -> Result<Option<Record>, DatabaseError> {
        if self.claim.is_none() {
            return Err(DatabaseError::Conflict);
        }
        sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2 FOR SHARE")
            .bind(kind).bind(id.as_str()).fetch_optional(&mut *self.tx).await?.map(record).transpose()
    }
    /// Reads the single current authority snapshot; absence is explicit fresh resource state.
    pub async fn state(&mut self) -> Result<Option<Record>, DatabaseError> {
        sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2")
            .bind(RESOURCE_KIND).bind(self.installation.as_str()).fetch_optional(&mut *self.tx).await?.map(record).transpose()
    }
    /// Compare-and-swaps the validated owning authority payload, without a command receipt.
    /// Original-owner observations may retain or reconcile facts but cannot grant new execution.
    pub async fn save(
        &mut self,
        expected: Option<u64>,
        body: &Value,
    ) -> Result<u64, DatabaseError> {
        if !body.is_object() {
            return Err(DatabaseError::Conflict);
        }
        let next = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(DatabaseError::Conflict)?;
        let changed = if let Some(previous) = expected {
            sqlx::query("UPDATE ironloom.records SET revision=$1::text::numeric,body=$2,updated_at=clock_timestamp() WHERE kind=$3 AND record_id=$4 AND revision=$5::text::numeric AND project_id IS NULL AND assignment_id IS NULL")
                .bind(next.to_string()).bind(body).bind(RESOURCE_KIND).bind(self.installation.as_str()).bind(previous.to_string())
                .execute(&mut *self.tx).await?.rows_affected()
        } else {
            sqlx::query("INSERT INTO ironloom.records(kind,record_id,revision,body) VALUES($1,$2,1,$3) ON CONFLICT DO NOTHING")
                .bind(RESOURCE_KIND).bind(self.installation.as_str()).bind(body).execute(&mut *self.tx).await?.rows_affected()
        };
        if changed != 1 {
            return Err(DatabaseError::Conflict);
        }
        Ok(next)
    }
    /// Current database time for resource ownership and observation deadlines.
    pub async fn database_time_ms(&mut self) -> Result<u64, DatabaseError> {
        let value: String =
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::text")
                .fetch_one(&mut *self.tx)
                .await?;
        value.parse().map_err(|_| DatabaseError::Corrupt)
    }
    /// Commits a short decision only. Helper startup, allocation and unload happen after commit.
    pub async fn commit(self) -> Result<(), DatabaseError> {
        self.commit_with_changes(&[]).await
    }
    /// Appends the complete scope set before the caller's final current-authority checks.
    /// The owning transaction retains catalog/session/claim locks until its original commit.
    pub async fn append_changes(
        &mut self,
        changes: &[changes::ChangeInput],
    ) -> Result<(), DatabaseError> {
        changes::append(&mut self.tx, changes).await
    }
    /// Appends all scoped changes, then rechecks the retained live session/claim before commit.
    pub async fn commit_with_changes(
        mut self,
        changes: &[changes::ChangeInput],
    ) -> Result<(), DatabaseError> {
        self.append_changes(changes).await?;
        if self.claim.is_some() && self.session.is_none() {
            return Err(DatabaseError::Conflict);
        }
        if let Some((operator, session)) = self.session.clone()
            && !self.session_active(&operator, &session).await?
        {
            return Err(DatabaseError::Conflict);
        }
        if self.claim.is_some() {
            self.require_live().await?;
        }
        self.tx.commit().await?;
        Ok(())
    }
}

impl Batch {
    /// Reads canonical resource metadata on this configuration command's existing connection.
    /// Acquire after configuration scope and before event heads; the resource lock is retained
    /// through final command authority/session checks and commit. This never changes the catalog.
    pub async fn resource_catalog(&mut self) -> Result<Option<Record>, DatabaseError> {
        scope_lock(&mut self.tx, RESOURCE_SCOPE).await?;
        sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=(SELECT installation_id FROM ironloom.installation WHERE singleton)")
            .bind(RESOURCE_KIND).fetch_optional(&mut *self.tx).await?.map(record).transpose()
    }
}
