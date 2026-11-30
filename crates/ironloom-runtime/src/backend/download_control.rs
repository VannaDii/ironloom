//! Pushed control invalidations for an existing download attempt, without assignment leases.
use super::*;
use crate::downloads::DownloadAttempt;
use futures_util::future::select_all;
use ironloom_policy::live::AuthorityInvalidation;
use ironloom_storage::postgres::changes::{ChangeScope, ChangeSubscription};
use tokio::time::Instant;

pub(crate) struct DownloadControl {
    scopes: Vec<ChangeSubscription>,
    grants: Box<dyn AuthorityInvalidation>,
    deadline: Instant,
}
impl DownloadControl {
    pub(crate) async fn next(&mut self) -> Result<(), ServiceError> {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(self.deadline) => Err(ServiceError::Authentication(AuthenticationError::Unauthenticated)),
            result = self.grants.next() => result.map_err(|_| ServiceError::Unavailable),
            (result, _, _) = select_all(self.scopes.iter_mut().map(|scope| Box::pin(scope.next()))) => {
                // Both a committed change and explicit reconnect/resync require the same current
                // original-attempt snapshot. Neither authorizes a replacement or physical stop.
                result.map(|_| ()).map_err(database)
            },
        }
    }
}
impl FactoryBackend {
    pub(crate) async fn download_control(
        &self,
        session: &AuthenticatedSession,
        attempt: &DownloadAttempt,
    ) -> Result<DownloadControl, ServiceError> {
        let mut interests = vec![
            ChangeScope::Download(attempt.download_id.clone()),
            ChangeScope::Operator(session.operator_id.clone()),
            ChangeScope::Installation(
                InstallationId::new(self.installation.as_str())
                    .map_err(|_| ServiceError::Unavailable)?,
            ),
        ];
        if let Some(project) = &attempt.project {
            interests.push(ChangeScope::Project(project.clone()));
        }
        let mut scopes = Vec::new();
        for scope in interests {
            scopes.push(
                self.store
                    .subscribe_current_changes(scope)
                    .await
                    .map_err(database)?,
            );
        }
        let grants = self
            .authority
            .subscribe_invalidation()
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        let started = Instant::now();
        let remaining = self
            .store
            .session_valid_for(&session.session_id, &session.operator_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ))?;
        let deadline = started
            .checked_add(remaining)
            .ok_or(ServiceError::Unavailable)?;
        // Every listener is now registered. The caller reads the exact fenced attempt next.
        Ok(DownloadControl {
            scopes,
            grants,
            deadline,
        })
    }
}
