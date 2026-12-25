//! One renewable dispatch owner shared by its actual owned tasks, never by viewers or inert handles.
use super::*;
use ironloom_storage::postgres::{
    changes::{
        Change, ChangeDelivery, ChangeScope, ChangeSubscription, LeaseTransition, StateChange,
    },
    dispatch::{ClaimObservation, DispatchLease},
    resource_observers::{ObserverDeadline, ObserverObservation},
};
use std::{
    sync::{
        Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
    time::Instant,
};

/// Canonical assignment claim duration, shared by admission and owner renewal writes.
pub(super) const OWNER_TTL: Duration = Duration::from_secs(90);
const RENEW_BEFORE: Duration = Duration::from_secs(45);
/// The common owner duration; observer acquisition uses this same policy without another timer.
pub(super) fn observer_ttl() -> Duration {
    OWNER_TTL
}
const CONFIRM_BEFORE: Duration = Duration::from_secs(30);
#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum OwnerKey {
    Assignment(AssignmentId, ProjectId, NodeId, ActorId, Counter),
    Observer(ironloom_core::HostId, NodeId, ActorId, Counter),
}
#[derive(Clone)]
enum LeaseObservation {
    Assignment(ClaimObservation),
    Observer(ObserverObservation),
}
impl From<ClaimObservation> for LeaseObservation {
    fn from(value: ClaimObservation) -> Self {
        Self::Assignment(value)
    }
}
impl From<ObserverObservation> for LeaseObservation {
    fn from(value: ObserverObservation) -> Self {
        Self::Observer(value)
    }
}
impl LeaseObservation {
    fn cursor(&self) -> &ironloom_storage::postgres::changes::ChangeCursor {
        match self {
            Self::Assignment(value) => &value.cursor,
            Self::Observer(value) => &value.cursor,
        }
    }
    fn cursor_mut(&mut self) -> &mut ironloom_storage::postgres::changes::ChangeCursor {
        match self {
            Self::Assignment(value) => &mut value.cursor,
            Self::Observer(value) => &mut value.cursor,
        }
    }
    fn expires(&self) -> Counter {
        match self {
            Self::Assignment(value) => value.claim.expires_at_ms,
            Self::Observer(value) => value.claim.expires_at_ms,
        }
    }
    fn now(&self) -> Counter {
        match self {
            Self::Assignment(value) => value.database_now_ms,
            Self::Observer(value) => value.database_now_ms,
        }
    }
    async fn renew(self, store: &Store) -> Result<Self, ServiceError> {
        match self {
            Self::Assignment(value) => Ok(store
                .renew_claim_observed(&value.claim, OWNER_TTL)
                .await
                .map_err(database)?
                .into()),
            Self::Observer(value) => Ok(store
                .renew_resource_observer(&value.claim, OWNER_TTL)
                .await
                .map_err(database)?
                .into()),
        }
    }
    async fn fence_lost(&self, store: &Store) {
        match self {
            Self::Assignment(value) => {
                let _ = store.uncertain_claim(&value.claim).await;
            }
            Self::Observer(value) => {
                let _ = store.release_resource_observer(&value.claim).await;
            }
        }
    }
}

impl From<&DispatchLease> for OwnerKey {
    fn from(claim: &DispatchLease) -> Self {
        Self::Assignment(
            claim.assignment_id.clone(),
            claim.project_id.clone(),
            claim.node_id.clone(),
            claim.instance.clone(),
            claim.fence,
        )
    }
}
#[derive(Clone, Default)]
pub(super) struct OwnerLeases(Arc<Mutex<BTreeMap<OwnerKey, Weak<Owner>>>>);
#[derive(Clone)]
struct Deadline {
    observation: LeaseObservation,
    started: Instant,
    expires: Instant,
}
impl Deadline {
    fn new(
        observation: impl Into<LeaseObservation>,
        started: Instant,
    ) -> Result<Self, ServiceError> {
        let observation = observation.into();
        let remaining = observation
            .expires()
            .get()
            .saturating_sub(observation.now().get());
        let expires = started
            .checked_add(Duration::from_millis(remaining))
            .ok_or(ServiceError::Unavailable)?;
        Ok(Self {
            observation,
            started,
            expires,
        })
    }
    fn cutoff(&self) -> Instant {
        self.expires
            .checked_sub(CONFIRM_BEFORE)
            .unwrap_or(self.started)
    }
}
struct Owner {
    deadline: watch::Sender<Deadline>,
    lost: watch::Sender<bool>,
    /// This owner's own transaction gave the claim up, so losing it is no conflict.
    released: AtomicBool,
    stop: watch::Sender<bool>,
    users: AtomicUsize,
    task: Mutex<Option<JoinHandle<()>>>,
}
/// Participation in actual owned execution. Dropping a JoinHandle does not drop this task's value.
pub(super) struct OwnerLease {
    owner: Arc<Owner>,
    finished: bool,
}
impl OwnerLeases {
    /// Records that this process gave up exactly this claim. Call it only after that commit.
    ///
    /// The owner may already count as lost, because it can see the release before the commit's
    /// caller does. Unlike `acquire`, this must still find it.
    pub(super) async fn record_release(&self, claim: &DispatchLease) {
        let owners = self.0.lock().await;
        if let Some(owner) = owners.get(&OwnerKey::from(claim)).and_then(Weak::upgrade) {
            owner.released.store(true, Ordering::Release);
        }
    }
    pub(super) async fn acquire(
        &self,
        store: &Store,
        claim: &DispatchLease,
    ) -> Result<OwnerLease, ServiceError> {
        let key = OwnerKey::from(claim);
        let mut owners = self.0.lock().await;
        owners.retain(|_, owner| owner.strong_count() > 0);
        if let Some(owner) = owners.get(&key).and_then(Weak::upgrade) {
            if *owner.lost.borrow()
                || *owner.stop.borrow()
                || Instant::now() >= owner.deadline.borrow().cutoff()
                || owner
                    .users
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                        if count == 0 {
                            None
                        } else {
                            count.checked_add(1)
                        }
                    })
                    .is_err()
            {
                return Err(ServiceError::Conflict);
            }
            return Ok(OwnerLease {
                owner,
                finished: false,
            });
        }
        // Listen first. A shorter existing claim must confirm the canonical duration before any
        // participant is returned to work admission; the initial budget is its actual DB deadline.
        let changes = store
            .subscribe_current_changes(ChangeScope::Assignment(claim.assignment_id.clone()))
            .await
            .map_err(database)?;
        let started = Instant::now();
        let current = Deadline::new(store.observe_claim(claim).await.map_err(database)?, started)?;
        let started = Instant::now();
        let renewal = tokio::select! {
            biased;
            _=tokio::time::sleep_until(current.expires)=>return Err(ServiceError::Conflict),
            result=current.observation.clone().renew(store)=>result?,
        };
        let deadline = Deadline::new(renewal, started)?;
        if Instant::now() >= deadline.cutoff() {
            return Err(ServiceError::Conflict);
        }
        let owner = Arc::new(Owner {
            deadline: watch::channel(deadline).0,
            lost: watch::channel(false).0,
            released: AtomicBool::new(false),
            stop: watch::channel(false).0,
            users: AtomicUsize::new(1),
            task: Mutex::new(None),
        });
        let task = tokio::spawn(run_owner(store.clone(), owner.clone(), changes));
        *owner.task.lock().await = Some(task);
        owners.insert(key, Arc::downgrade(&owner));
        Ok(OwnerLease {
            owner,
            finished: false,
        })
    }
    /// Participates only in the exact live host observer; historical captures cannot revive it.
    pub(super) async fn acquire_observer(
        &self,
        store: &Store,
        claim: &ObserverDeadline,
    ) -> Result<OwnerLease, ServiceError> {
        let key = OwnerKey::Observer(
            claim.host_id.clone(),
            claim.binding.node_id.clone(),
            claim.binding.instance.clone(),
            claim.fence,
        );
        let mut owners = self.0.lock().await;
        owners.retain(|_, owner| owner.strong_count() > 0);
        if let Some(owner) = owners.get(&key).and_then(Weak::upgrade) {
            if *owner.lost.borrow()
                || *owner.stop.borrow()
                || Instant::now() >= owner.deadline.borrow().cutoff()
                || owner
                    .users
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                        if count == 0 {
                            None
                        } else {
                            count.checked_add(1)
                        }
                    })
                    .is_err()
            {
                return Err(ServiceError::Conflict);
            }
            return Ok(OwnerLease {
                owner,
                finished: false,
            });
        }
        let changes = store
            .subscribe_current_changes(ChangeScope::ResourceObserver(claim.host_id.clone()))
            .await
            .map_err(database)?;
        let started = Instant::now();
        let current = Deadline::new(
            store
                .observe_resource_observer(claim)
                .await
                .map_err(database)?,
            started,
        )?;
        let started = Instant::now();
        let renewed = tokio::select! {
            biased;
            _=tokio::time::sleep_until(current.expires)=>return Err(ServiceError::Conflict),
            result=current.observation.clone().renew(store)=>result?,
        };
        let deadline = Deadline::new(renewed, started)?;
        if Instant::now() >= deadline.cutoff() {
            return Err(ServiceError::Conflict);
        }
        let owner = Arc::new(Owner {
            deadline: watch::channel(deadline).0,
            lost: watch::channel(false).0,
            released: AtomicBool::new(false),
            stop: watch::channel(false).0,
            users: AtomicUsize::new(1),
            task: Mutex::new(None),
        });
        *owner.task.lock().await = Some(tokio::spawn(run_owner(
            store.clone(),
            owner.clone(),
            changes,
        )));
        owners.insert(key, Arc::downgrade(&owner));
        Ok(OwnerLease {
            owner,
            finished: false,
        })
    }
}
#[derive(Clone)]
pub(super) struct LeaseWatch(Arc<Owner>);
impl OwnerLease {
    pub(super) fn watch(&self) -> LeaseWatch {
        LeaseWatch(self.owner.clone())
    }
    pub(super) fn require_active(&self) -> Result<(), ServiceError> {
        self.watch().require_active()
    }
    /// Whether this owner gave its claim up itself. A claim that someone else took is not.
    pub(super) fn released(&self) -> bool {
        self.owner.released.load(Ordering::Acquire)
    }
    pub(super) async fn lost(&self) {
        self.watch().lost().await
    }
}
impl LeaseWatch {
    pub(super) fn require_active(&self) -> Result<(), ServiceError> {
        if *self.0.lost.borrow()
            || *self.0.stop.borrow()
            || Instant::now() >= self.0.deadline.borrow().cutoff()
        {
            Err(ServiceError::Conflict)
        } else {
            Ok(())
        }
    }
    pub(super) async fn lost(&self) {
        let mut loss = self.0.lost.subscribe();
        let mut stop = self.0.stop.subscribe();
        let mut deadline = self.0.deadline.subscribe();
        loop {
            if self.require_active().is_err() {
                return;
            }
            let cutoff = deadline.borrow_and_update().cutoff();
            tokio::select! {
                _=loss.changed()=>{},
                _=stop.changed()=>{},
                _=deadline.changed()=>{},
                _=tokio::time::sleep_until(cutoff)=>{},
            }
        }
    }
}
impl OwnerLease {
    /// Ends participation only after cleanup and durable outcomes. It never releases another
    /// participant's assignment or substitutes for the existing proven finish/yield transaction.
    pub(super) async fn finish(mut self) {
        self.finished = true;
        if self.owner.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.owner.stop.send_replace(true);
            if let Some(task) = self.owner.task.lock().await.take() {
                let _ = task.await;
            }
        }
    }
}
impl Drop for OwnerLease {
    fn drop(&mut self) {
        if !self.finished {
            // No async Drop promise. Unexpected task loss stops this owner; admitted uncertainty
            // remains in its original durable journals for reconciliation, never automatic reuse.
            self.owner.lost.send_replace(true);
            self.owner.stop.send_replace(true);
            self.owner.users.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
fn observe_fact(owner: &Owner, event: StateChange) -> Result<bool, ServiceError> {
    let previous = owner.deadline.borrow().clone();
    if event.cursor.scope != previous.observation.cursor().scope {
        return Err(ServiceError::Conflict);
    }
    if event.cursor.sequence <= previous.observation.cursor().sequence {
        return Ok(false);
    }
    let mut next = previous.clone();
    *next.observation.cursor_mut() = event.cursor;
    match (&mut next.observation, event.change) {
        (LeaseObservation::Assignment(original), Change::LeaseChanged { claim, transition }) => {
            if transition != LeaseTransition::Renewed
                || claim.assignment_id != original.claim.assignment_id
                || claim.project_id != original.claim.project_id
                || claim.node_id != original.claim.node_id
                || claim.instance != original.claim.instance
                || claim.fence != original.claim.fence
            {
                return Err(ServiceError::Conflict);
            }
            original.claim.expires_at_ms = claim.expires_at_ms;
        }
        (
            LeaseObservation::Observer(original),
            Change::ResourceObserverLease { claim, transition },
        ) => {
            if transition != LeaseTransition::Renewed || !claim.same_owner(&original.claim) {
                return Err(ServiceError::Conflict);
            }
            original.claim.expires_at_ms = claim.expires_at_ms;
        }
        (_, Change::StateChanged {}) => {
            owner.deadline.send_replace(next);
            return Ok(false);
        }
        _ => return Err(ServiceError::Conflict),
    }
    let next = Deadline::new(next.observation, previous.started)?;
    if Instant::now() >= next.cutoff() {
        return Err(ServiceError::Conflict);
    }
    owner.deadline.send_replace(next);
    Ok(true)
}

async fn run_owner(store: Store, owner: Arc<Owner>, mut changes: ChangeSubscription) {
    let mut stop = owner.stop.subscribe();
    let mut lost = owner.lost.subscribe();
    let mut pending: Option<BoxFuture<'static, Result<Deadline, ServiceError>>> = None;
    loop {
        if *stop.borrow() || *lost.borrow() {
            break;
        }
        let current = owner.deadline.borrow().clone();
        enum Event {
            Stop,
            Lost,
            Renew,
            Fact(Result<ChangeDelivery, DatabaseError>),
            Confirmed(Result<Deadline, ServiceError>),
        }
        let event = tokio::select! {
            biased;
            _=stop.changed()=>Event::Stop,
            _=lost.changed()=>Event::Lost,
            _=tokio::time::sleep_until(current.cutoff())=>Event::Lost,
            fact=changes.next()=>Event::Fact(fact),
            _=tokio::time::sleep_until(current.expires-RENEW_BEFORE), if pending.is_none()=>Event::Renew,
            result=async {match &mut pending {Some(renewal)=>renewal.await,None=>std::future::pending().await}}=>Event::Confirmed(result),
        };
        match event {
            Event::Stop => break,
            Event::Lost => {
                owner.lost.send_replace(true);
                break;
            }
            Event::Renew => {
                let store = store.clone();
                let observation = current.observation;
                pending = Some(Box::pin(async move {
                    let started = Instant::now();
                    Deadline::new(observation.renew(&store).await?, started)
                }));
            }
            Event::Confirmed(Ok(deadline)) => {
                pending = None;
                if *owner.lost.borrow() || Instant::now() >= current.cutoff() {
                    owner.lost.send_replace(true);
                    break;
                }
                if deadline.observation.cursor().sequence
                    >= owner.deadline.borrow().observation.cursor().sequence
                {
                    owner.deadline.send_replace(deadline);
                }
            }
            Event::Fact(Ok(ChangeDelivery::Change(event))) => match observe_fact(&owner, event) {
                Ok(true) => {
                    pending = None;
                }
                Ok(false) => {}
                Err(_) => {
                    owner.lost.send_replace(true);
                    break;
                }
            },
            Event::Fact(Ok(ChangeDelivery::ResyncRequired(_)) | Err(_))
            | Event::Confirmed(Err(_)) => {
                owner.lost.send_replace(true);
                break;
            }
        }
    }
    // Cancel an unfinished renewal before recording uncertainty. A late response cannot reset
    // the latched loss. The one exact fencing attempt is bounded by the last known DB deadline.
    drop(pending);
    if *owner.lost.borrow() {
        let current = owner.deadline.borrow().clone();
        tokio::select! {
            _=tokio::time::sleep_until(current.expires)=>{},
            _=current.observation.fence_lost(&store)=>{},
        }
    }
}

#[cfg(test)]
#[path = "owner_lease_tests.rs"]
mod tests;
