//! Registered durable invalidations and exact known deadlines for one existing physical owner.
use super::*;
use assignments::AssignmentRun;
use futures_util::future::select_all;
use ironloom_policy::live::AuthorityInvalidation;
use ironloom_storage::postgres::{
    changes::{Change, ChangeDelivery, ChangeScope, ChangeSubscription, LeaseTransition},
    dispatch::{ClaimObservation, DispatchLease},
};
use std::time::Duration;
use tokio::time::Instant;

pub(super) enum OwnerWake {
    Recheck,
    Stop,
    Expired(DispatchLease),
}

pub(super) struct OwnedControl {
    scopes: Vec<ChangeSubscription>,
    grants: Box<dyn AuthorityInvalidation>,
    lease: DispatchLease,
    observed: Instant,
    database_now_ms: u64,
    assignment_sequence: u64,
    session_deadline: Instant,
    lease_deadline: Instant,
    stopped: bool,
}
impl OwnedControl {
    pub(super) async fn register(
        service: &FactoryBackend,
        claim: &DispatchLease,
        run: &AssignmentRun,
    ) -> Result<Self, ServiceError> {
        let mut scopes = Vec::new();
        for scope in [
            ChangeScope::Assignment(run.assignment_id.clone()),
            ChangeScope::Installation(
                InstallationId::new(service.installation.as_str())
                    .map_err(|_| ServiceError::Unavailable)?,
            ),
            ChangeScope::Project(run.project_id.clone()),
            ChangeScope::Operator(run.operator_id.clone()),
        ] {
            scopes.push(
                service
                    .store
                    .subscribe_current_changes(scope)
                    .await
                    .map_err(database)?,
            );
        }
        let grants = service
            .authority
            .subscribe_invalidation()
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        // Register every source first. Queued events racing these one-shot snapshots stay pending.
        let session_started = Instant::now();
        let remaining = service
            .store
            .session_valid_for(&run.origin_session.session_id, &run.operator_id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ))?;
        let session_deadline = session_started
            .checked_add(remaining)
            .ok_or(ServiceError::Unavailable)?;
        let observed = Instant::now();
        let ClaimObservation {
            claim,
            database_now_ms,
            cursor,
        } = service.store.observe_claim(claim).await.map_err(database)?;
        let lease_deadline = observed
            .checked_add(Duration::from_millis(
                claim
                    .expires_at_ms
                    .get()
                    .saturating_sub(database_now_ms.get()),
            ))
            .ok_or(ServiceError::Unavailable)?;
        Ok(Self {
            scopes,
            grants,
            lease: claim,
            observed,
            database_now_ms: database_now_ms.get(),
            assignment_sequence: cursor.sequence,
            session_deadline,
            lease_deadline,
            stopped: false,
        })
    }
    pub(super) async fn next(&mut self) -> OwnerWake {
        loop {
            if self.stopped {
                return std::future::pending().await;
            }
            let changed = {
                let changes = self
                    .scopes
                    .iter_mut()
                    .map(|scope| Box::pin(scope.next()))
                    .collect::<Vec<_>>();
                tokio::select! {
                    _ = tokio::time::sleep_until(self.session_deadline) => { self.stopped=true; return OwnerWake::Stop; },
                    _ = tokio::time::sleep_until(self.lease_deadline) => { self.stopped=true; return OwnerWake::Expired(self.lease.clone()); },
                    change = self.grants.next() => {
                        if change.is_err() { self.stopped=true; return OwnerWake::Stop; }
                        return OwnerWake::Recheck;
                    },
                    (change,_,_) = select_all(changes) => change,
                }
            };
            let event = match changed {
                Ok(ChangeDelivery::Change(event)) => event,
                Ok(ChangeDelivery::ResyncRequired(_)) | Err(_) => {
                    self.stopped = true;
                    return OwnerWake::Stop;
                }
            };
            if event.cursor.scope == ChangeScope::Assignment(self.lease.assignment_id.clone()) {
                if event.cursor.sequence <= self.assignment_sequence {
                    continue;
                }
                self.assignment_sequence = event.cursor.sequence;
                if let Change::LeaseChanged {
                    claim,
                    transition: LeaseTransition::Renewed,
                } = &event.change
                    && claim.assignment_id == self.lease.assignment_id
                    && claim.project_id == self.lease.project_id
                    && claim.node_id == self.lease.node_id
                    && claim.instance == self.lease.instance
                    && claim.fence == self.lease.fence
                {
                    self.lease.expires_at_ms = claim.expires_at_ms;
                    let Some(deadline) = self.observed.checked_add(Duration::from_millis(
                        claim
                            .expires_at_ms
                            .get()
                            .saturating_sub(self.database_now_ms),
                    )) else {
                        self.stopped = true;
                        return OwnerWake::Stop;
                    };
                    self.lease_deadline = deadline;
                    continue;
                }
            }
            if matches!(event.change, Change::GrantIntentChanged { .. }) {
                continue;
            }
            // A real owner transition is already a committed stop fact, including a different
            // fence. Never wait behind a pending permission read to stop the original process.
            if matches!(event.change, Change::LeaseChanged { .. }) {
                self.stopped = true;
                return OwnerWake::Stop;
            }
            return OwnerWake::Recheck;
        }
    }
}
