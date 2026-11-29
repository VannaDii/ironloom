//! Download-scoped state transactions; callbacks create no session, command receipt or conversation.
use super::*;
use ironloom_core::CONFIGURATION_SCOPE;

/// PostgreSQL wake-up channel; consumers reread the authorized durable row after every notification.
pub const DOWNLOAD_CHANGED_CHANNEL: &str = "ironloom_download_changed";

/// One original actor/download lock, optionally holding current source configuration/credential locks.
pub struct DownloadTransaction {
    tx: Transaction<'static, Postgres>,
    operator: OperatorId,
    download: ActorId,
}
impl Store {
    /// Locks one existing download scope without creating a replacement download or identity.
    /// Admission, cancellation, writer replacement and observer callbacks share this exact scope.
    pub async fn download_state(
        &self,
        operator: &OperatorId,
        download: &ActorId,
    ) -> Result<DownloadTransaction, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        scope_lock(&mut tx, &format!("download:{}", download.as_str())).await?;
        Ok(DownloadTransaction {
            tx,
            operator: operator.clone(),
            download: download.clone(),
        })
    }
}
impl DownloadTransaction {
    /// Confirms the original actual operator/download scope captured by this transaction.
    pub fn owns_scope(&self, operator: &OperatorId, download: &ActorId) -> bool {
        &self.operator == operator && &self.download == download
    }
    /// Confirms publication uses the exact download scope locked by this transaction.
    pub fn owns_download(&self, download: &ActorId) -> bool {
        &self.download == download
    }
    /// Serializes source-account selection with existing installation/project configuration changes.
    pub async fn lock_configuration(&mut self) -> Result<(), DatabaseError> {
        scope_lock(&mut self.tx, CONFIGURATION_SCOPE).await
    }
    /// Holds the exact current credential mutation/projection scope after source selection resolves it.
    pub async fn lock_credential(
        &mut self,
        credential: &ironloom_core::CredentialId,
    ) -> Result<(), DatabaseError> {
        scope_lock(&mut self.tx, &format!("credential:{}", credential.as_str())).await
    }
    /// Holds the mapped session row through commit, using the current database clock after lock waits.
    pub async fn session_active(&mut self, session: &ActorId) -> Result<bool, DatabaseError> {
        let active: Option<String> = sqlx::query_scalar("SELECT session_id FROM ironloom.sessions WHERE session_id=$1 AND operator_id=$2 AND revoked_at IS NULL AND expires_at>clock_timestamp() FOR SHARE")
            .bind(session.as_str()).bind(self.operator.as_str()).fetch_optional(&mut *self.tx).await?;
        Ok(active.is_some())
    }
    /// Reads current owning download/inventory metadata under the same callback transaction.
    pub async fn get(&mut self, kind: &str, id: &ActorId) -> Result<Option<Record>, DatabaseError> {
        sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2")
            .bind(kind).bind(id.as_str()).fetch_optional(&mut *self.tx).await?.map(record).transpose()
    }
    /// Compare-and-swaps download or inventory metadata without an assignment or command envelope.
    pub async fn put(
        &mut self,
        kind: &str,
        id: &ActorId,
        project: Option<&ProjectId>,
        expected: Option<u64>,
        body: &Value,
    ) -> Result<u64, DatabaseError> {
        let next = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(DatabaseError::Conflict)?;
        if !body.is_object() {
            return Err(DatabaseError::Conflict);
        }
        let affected = if let Some(previous) = expected {
            sqlx::query("UPDATE ironloom.records SET body=$1,revision=$2::text::numeric,updated_at=clock_timestamp() WHERE kind=$3 AND record_id=$4 AND revision=$5::text::numeric AND project_id IS NOT DISTINCT FROM $6 AND assignment_id IS NULL")
                .bind(body).bind(next.to_string()).bind(kind).bind(id.as_str()).bind(previous.to_string()).bind(project.map(ProjectId::as_str)).execute(&mut *self.tx).await?.rows_affected()
        } else {
            sqlx::query("INSERT INTO ironloom.records(kind,record_id,revision,project_id,body) VALUES($1,$2,1,$3,$4) ON CONFLICT DO NOTHING")
                .bind(kind).bind(id.as_str()).bind(project.map(ProjectId::as_str)).bind(body).execute(&mut *self.tx).await?.rows_affected()
        };
        if affected != 1 {
            return Err(DatabaseError::Conflict);
        }
        Ok(next)
    }
    /// Uses the database's current time for successful verification provenance.
    pub async fn database_time_ms(&mut self) -> Result<u64, DatabaseError> {
        let value: String =
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp())*1000)::text")
                .fetch_one(&mut *self.tx)
                .await?;
        value.parse().map_err(|_| DatabaseError::Corrupt)
    }
    /// Emits only a nonsecret identity/revision wake-up when this transaction commits.
    /// Notifications never replace durable status or authorize access to the download.
    pub async fn notify(&mut self, revision: u64) -> Result<(), DatabaseError> {
        let payload =
            serde_json::json!({"download_id":self.download,"revision":revision.to_string()})
                .to_string();
        sqlx::query("SELECT pg_notify($1,$2)")
            .bind(DOWNLOAD_CHANGED_CHANNEL)
            .bind(payload)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }
    /// Appends the complete scope set once after owning writes, before final caller checks.
    /// Retain these locks through current authority/session validation and the original commit.
    pub async fn append_changes(
        &mut self,
        changes: &[changes::ChangeInput],
    ) -> Result<(), DatabaseError> {
        changes::append(&mut self.tx, changes).await
    }
    /// Commits only after current source/identity grants and the immutable writer fence are checked.
    pub async fn commit(self) -> Result<(), DatabaseError> {
        self.tx.commit().await?;
        Ok(())
    }
}
