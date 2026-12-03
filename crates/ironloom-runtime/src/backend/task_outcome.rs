//! Owned task failures retain unpersisted original observations through service teardown.
use super::ServiceError;
use ironloom_core::{ActorId, CommandExecutionFacts, CommandProcessIdentity, LinuxCommandScope};
use ironloom_storage::postgres::dispatch::DispatchLease;
use std::fmt;

/// Final original command observations that could not be committed before storage shut down.
/// This value grants no authority, never releases paths and is not a durable receipt.
pub struct PendingCommandReport {
    /// Exact original operation identity.
    pub operation: ActorId,
    /// Original node, instance, assignment and fence, independent of current authority.
    pub claim: DispatchLease,
    /// True only when the original launch never created a Child or execution scope.
    /// This is not a no-scope-after-helper-reap receipt.
    pub not_started: bool,
    /// Original Linux cgroup retained even when helper creation never occurred.
    pub scope: Option<LinuxCommandScope>,
    /// Captured original helper identity, independently absent when capture failed or no helper
    /// was created. Final cleanup still requires its exact retained platform receipt; never a live owner.
    pub root: Option<CommandProcessIdentity>,
    /// Captured original blocked payload/namespace, independently absent when capture failed.
    pub stage: Option<CommandProcessIdentity>,
    /// Actual trusted original release acknowledgement not yet committed; never resend permission.
    pub release_acknowledged: bool,
    /// Final retained facts after physical closure and original collection/control joins.
    pub facts: CommandExecutionFacts,
}
impl fmt::Debug for PendingCommandReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PendingCommandReport { original observations redacted }")
    }
}

/// Internal execution failure plus reports still owned by the containing task.
/// The existing public service error/wire representation is unchanged.
pub struct OwnedTaskFailure {
    source: ServiceError,
    pending: Vec<PendingCommandReport>,
}
impl OwnedTaskFailure {
    /// Retains one final original report without claiming that it was durably committed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pending(source: ServiceError, report: PendingCommandReport) -> Self {
        Self {
            source,
            pending: vec![report],
        }
    }
    /// Combines all reports drained by the same containing task without copying their ownership.
    pub(super) fn from_parts(source: ServiceError, pending: Vec<PendingCommandReport>) -> Self {
        Self { source, pending }
    }
    /// Reports whether original observations still require transfer to the containing owner.
    pub(super) fn has_pending_reports(&self) -> bool {
        !self.pending.is_empty()
    }
    /// Returns only the existing redacted domain/infrastructure cause.
    pub fn source_error(&self) -> &ServiceError {
        &self.source
    }
    /// Transfers every pending observation to the same containing lifecycle owner.
    pub fn into_parts(self) -> (ServiceError, Vec<PendingCommandReport>) {
        (self.source, self.pending)
    }
}
impl From<ServiceError> for OwnedTaskFailure {
    fn from(source: ServiceError) -> Self {
        Self {
            source,
            pending: Vec::new(),
        }
    }
}
impl fmt::Debug for OwnedTaskFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OwnedTaskFailure")
            .field("pending_reports", &self.pending.len())
            .finish_non_exhaustive()
    }
}
impl fmt::Display for OwnedTaskFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "owned execution failed; {} original reports remain uncommitted",
            self.pending.len()
        )
    }
}
impl std::error::Error for OwnedTaskFailure {}

/// Result of an existing owned task; errors preserve original pending observations.
pub type OwnedTaskResult<T> = Result<T, OwnedTaskFailure>;
