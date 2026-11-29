//! Exact two-parent integration finalization never permits source writes through a freeze.
use super::{dispatch::DispatchLease, source_commits::FixedGitCommit, validation::SourceFreeze, *};
impl Batch {
    /// Journals only the original exact reviewed two-parent finalization before native staging.
    /// False requires original observation, never blind replay; ordinary frozen guards remain strict.
    pub async fn prepare_integration_commit(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<bool, DatabaseError> {
        self.prepare_fixed_git_commit(
            FixedGitCommit::Integration,
            claim,
            freeze_revision,
            id,
            inputs,
        )
        .await
    }
    /// Requires this exact pending two-parent metadata journal; source mutations and foreign
    /// journals never gain a drain exception. Expired/uncertain claims cannot continue native work.
    pub async fn require_frozen_integration_commit(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<SourceFreeze, DatabaseError> {
        self.require_frozen_git_commit(
            FixedGitCommit::Integration,
            claim,
            freeze_revision,
            id,
            inputs,
        )
        .await
    }
    /// Verifies only original integration finalization provenance for read-only reconciliation.
    /// A positive exact native result must be observed before releasing uncertainty.
    pub async fn require_integration_commit_observer(
        &mut self,
        claim: &DispatchLease,
        freeze_revision: u64,
        id: &ActorId,
        inputs: &Value,
    ) -> Result<(), DatabaseError> {
        self.require_fixed_git_observer(
            FixedGitCommit::Integration,
            claim,
            freeze_revision,
            id,
            inputs,
        )
        .await
    }
}
