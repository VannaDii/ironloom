//! Enrollment-scoped native transport transactions, without manufacturing workflow commands.
use super::*;
use ironloom_core::NodeId;

const MAX_NATIVE_PAGE: i64 = 100;

/// The common lock used by native connection commands and their transport state callbacks.
pub fn scope(operator: &OperatorId, node: &NodeId) -> Result<ActorId, DatabaseError> {
    ActorId::new(format!("native:{}:{}", operator.as_str(), node.as_str()))
        .map_err(|_| DatabaseError::Corrupt)
}
/// One current enrollment lock and its native transport state transaction.
pub struct NativeTransaction {
    tx: Transaction<'static, Postgres>,
    operator: OperatorId,
    node: Option<NodeId>,
}
impl Store {
    /// Locks one existing operator/node enrollment scope; it creates no session, account or command.
    pub async fn native_state(
        &self,
        operator: &OperatorId,
        node: &NodeId,
    ) -> Result<NativeTransaction, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        scope_lock(&mut tx, scope(operator, node)?.as_str()).await?;
        Ok(NativeTransaction {
            tx,
            operator: operator.clone(),
            node: Some(node.clone()),
        })
    }
}
impl Store {
    /// Locks one actual native command key before retaining its first shared command envelope.
    /// No command receipt is created; normal service execution still owns that command's outcome.
    pub async fn native_command_state(
        &self,
        operator: &OperatorId,
        command: &CommandId,
    ) -> Result<NativeTransaction, DatabaseError> {
        let mut tx = self.pool.begin().await?;
        scope_lock(
            &mut tx,
            &format!("command:{}:{}", operator.as_str(), command.as_str()),
        )
        .await?;
        Ok(NativeTransaction {
            tx,
            operator: operator.clone(),
            node: None,
        })
    }
}
impl NativeTransaction {
    /// Locks the command's original actual conversation scope after its retained envelope resolves it.
    pub async fn command_scope(
        &mut self,
        conversation: &ConversationId,
    ) -> Result<(), DatabaseError> {
        if self.node.is_some() {
            return Err(DatabaseError::Conflict);
        }
        scope_lock(
            &mut self.tx,
            &format!("conversation:{}", conversation.as_str()),
        )
        .await
    }
    /// Confirms that this transaction holds the exact current enrollment scope required by a callback.
    pub fn owns_scope(&self, operator: &OperatorId, node: &NodeId) -> bool {
        &self.operator == operator && self.node.as_ref() == Some(node)
    }

    /// Reads one current owning-crate payload under the enrollment lock.
    pub async fn get(&mut self, kind: &str, id: &ActorId) -> Result<Option<Record>, DatabaseError> {
        sqlx::query("SELECT revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND record_id=$2")
            .bind(kind).bind(id.as_str()).fetch_optional(&mut *self.tx).await?.map(record).transpose()
    }
    /// Reads a bounded stable page of current native records.
    pub async fn list(
        &mut self,
        kind: &str,
        after: Option<&ActorId>,
        limit: i64,
    ) -> Result<Vec<(ActorId, Record)>, DatabaseError> {
        let rows=sqlx::query("SELECT record_id,revision::text,project_id,assignment_id,body FROM ironloom.records WHERE kind=$1 AND ($2::text IS NULL OR record_id COLLATE \"C\">$2 COLLATE \"C\") ORDER BY record_id COLLATE \"C\" LIMIT $3")
            .bind(kind).bind(after.map(ActorId::as_str)).bind(limit.clamp(1,MAX_NATIVE_PAGE)).fetch_all(&mut *self.tx).await?;
        rows.into_iter()
            .map(|row| {
                let id = ActorId::new(row.get::<String, _>("record_id"))
                    .map_err(|_| DatabaseError::Corrupt)?;
                Ok((id, record(row)?))
            })
            .collect()
    }
    /// Compare-and-swaps enrollment/transport metadata; absent expectation requires an absent row.
    pub async fn put(
        &mut self,
        kind: &str,
        id: &ActorId,
        expected: Option<u64>,
        body: &Value,
    ) -> Result<u64, DatabaseError> {
        let next = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(DatabaseError::Conflict)?;
        let affected = if let Some(previous) = expected {
            sqlx::query("UPDATE ironloom.records SET body=$1,revision=$2::text::numeric,updated_at=now() WHERE kind=$3 AND record_id=$4 AND revision=$5::text::numeric AND project_id IS NULL AND assignment_id IS NULL")
                .bind(body).bind(next.to_string()).bind(kind).bind(id.as_str()).bind(previous.to_string()).execute(&mut *self.tx).await?.rows_affected()
        } else {
            sqlx::query("INSERT INTO ironloom.records(kind,record_id,revision,body) VALUES($1,$2,1,$3) ON CONFLICT DO NOTHING")
                .bind(kind).bind(id.as_str()).bind(body).execute(&mut *self.tx).await?.rows_affected()
        };
        if affected != 1 {
            return Err(DatabaseError::Conflict);
        }
        Ok(next)
    }
    /// Removes only an explicitly version-matched transport record; no installation identity reset.
    pub async fn delete(
        &mut self,
        kind: &str,
        id: &ActorId,
        expected: u64,
    ) -> Result<(), DatabaseError> {
        let affected=sqlx::query("DELETE FROM ironloom.records WHERE kind=$1 AND record_id=$2 AND revision=$3::text::numeric AND project_id IS NULL AND assignment_id IS NULL")
            .bind(kind).bind(id.as_str()).bind(expected.to_string()).execute(&mut *self.tx).await?.rows_affected();
        if affected != 1 {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Checks the same mapped human's unexpired, unrevoked service session while generation is locked.
    pub async fn session_active(&mut self, session: &ActorId) -> Result<bool, DatabaseError> {
        let active: Option<String> = sqlx::query_scalar("SELECT session_id FROM ironloom.sessions WHERE session_id=$1 AND operator_id=$2 AND revoked_at IS NULL AND expires_at>clock_timestamp() FOR SHARE")
            .bind(session.as_str()).bind(self.operator.as_str()).fetch_optional(&mut *self.tx).await?;
        Ok(active.is_some())
    }
    /// Records a nonsecret native operation under the mapped operator, independently of commands.
    pub async fn audit(&mut self, operation: &str, body: &Value) -> Result<(), DatabaseError> {
        sqlx::query("INSERT INTO ironloom.audit(operator_id,operation,body) VALUES($1,$2,$3)")
            .bind(self.operator.as_str())
            .bind(operation)
            .bind(body)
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
    /// Commits transport state only after the caller rechecks current enrollment/session authority.
    pub async fn commit(self) -> Result<(), DatabaseError> {
        self.tx.commit().await?;
        Ok(())
    }
}

impl Store {
    /// Returns the original persisted conversation creation time, without inferring it from activity.
    /// The caller must establish current conversation access before exposing this metadata.
    pub async fn conversation_created_ms(
        &self,
        conversation: &ConversationId,
    ) -> Result<u64, DatabaseError> {
        let value: String = sqlx::query_scalar("SELECT floor(extract(epoch FROM created_at)*1000)::text FROM ironloom.conversations WHERE conversation_id=$1")
            .bind(conversation.as_str()).fetch_optional(&self.pool).await?.ok_or(DatabaseError::NotFound)?;
        value.parse().map_err(|_| DatabaseError::Corrupt)
    }
}
