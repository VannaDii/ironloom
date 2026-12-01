//! Exact original publication-journal guards; these ports never permit replay or new dispatch.
use super::{dispatch::DispatchLease, validation::SourceFreeze, *};

/// Fixed non-force branch publication, distinct from source mutations or a base-branch merge.
pub const BRANCH_PUBLICATION_OPERATION: &str = "github.branch.publish";
/// Fixed PR creation; this operation never merges or deploys.
pub const PR_PUBLICATION_OPERATION: &str = "github.pr.create";

impl Batch {
    /// Journals one fixed remote publication without reopening or changing the reviewed source.
    /// False means the exact original already exists and MUST NOT be sent again, even if uncertain.
    pub async fn prepare_publication(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        operation: &ActorId,
        inputs: &Value,
    ) -> Result<bool, DatabaseError> {
        self.require_dispatch(claim).await?;
        if !matches!(
            operation.as_str(),
            BRANCH_PUBLICATION_OPERATION | PR_PUBLICATION_OPERATION
        ) || !inputs.is_object()
        {
            return Err(DatabaseError::Conflict);
        }
        let existing=sqlx::query("SELECT assignment_id,fence,operation,body FROM ironloom.external_mutations WHERE mutation_id=$1 FOR UPDATE")
            .bind(id.as_str()).fetch_optional(&mut *self.tx).await?;
        if let Some(row) = existing {
            if row.get::<String, _>("assignment_id") != claim.assignment_id.as_str()
                || row.get::<i64, _>("fence")
                    != i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?
                || row.get::<String, _>("operation") != operation.as_str()
                || row.get::<Value, _>("body") != *inputs
            {
                return Err(DatabaseError::Conflict);
            }
            return Ok(false);
        }
        self.require_source_frozen(claim, freeze_revision).await?;
        sqlx::query("INSERT INTO ironloom.external_mutations(mutation_id,assignment_id,fence,operation,state,body) VALUES($1,$2,$3,$4,'pending',$5)")
            .bind(id.as_str()).bind(claim.assignment_id.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?)
            .bind(operation.as_str()).bind(inputs).execute(&mut *self.tx).await?;
        Ok(true)
    }
    /// Holds the selected credential's existing scope through original publication admission/use.
    pub async fn lock_publication_credential(
        &mut self,
        credential: &ironloom_core::CredentialId,
    ) -> Result<(), DatabaseError> {
        scope_lock(&mut self.tx, &format!("credential:{}", credential.as_str())).await
    }
    /// Reads protected current material on the owning publication connection, after its use check.
    pub async fn publication_credential(
        &mut self,
        credential: &ironloom_core::CredentialId,
    ) -> Result<Option<ProtectedCredential>, DatabaseError> {
        let row=sqlx::query("SELECT owner_id,revision,protected_secret FROM ironloom.credentials WHERE credential_id=$1 AND deleted_at IS NULL FOR SHARE")
            .bind(credential.as_str()).fetch_optional(&mut *self.tx).await?;
        row.map(|row| {
            Ok(ProtectedCredential {
                owner: OperatorId::new(row.get::<String, _>("owner_id"))
                    .map_err(|_| DatabaseError::Corrupt)?,
                revision: u64::try_from(row.get::<i64, _>("revision"))
                    .map_err(|_| DatabaseError::Corrupt)?,
                ciphertext: row.get("protected_secret"),
            })
        })
        .transpose()
    }
    /// Rechecks only the exact already-admitted original publication journal while retaining the
    /// same source freeze. Every other pending/uncertain source effect remains a blocker. A caller
    /// must separately own its fresh admission continuation; this port never permits resending.
    pub async fn require_publication_source(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        operation: &ActorId,
        inputs: &Value,
    ) -> Result<SourceFreeze, DatabaseError> {
        if !matches!(
            operation.as_str(),
            BRANCH_PUBLICATION_OPERATION | PR_PUBLICATION_OPERATION
        ) {
            return Err(DatabaseError::Conflict);
        }
        let row = sqlx::query("SELECT assignment_id,fence,operation,state,body FROM ironloom.external_mutations WHERE mutation_id=$1 FOR UPDATE")
            .bind(id.as_str()).fetch_optional(&mut *self.tx).await?.ok_or(DatabaseError::Conflict)?;
        if row.get::<String, _>("assignment_id") != claim.assignment_id.as_str()
            || row.get::<i64, _>("fence")
                != i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?
            || row.get::<String, _>("operation") != operation.as_str()
            || row.get::<String, _>("state") != "pending"
            || row.get::<Value, _>("body") != *inputs
        {
            return Err(DatabaseError::Conflict);
        }
        self.require_source_frozen_for_commit(claim, freeze_revision, id)
            .await
    }
}
