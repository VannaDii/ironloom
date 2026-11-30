//! One selected host observer task; internal state is pushed, external reads follow existing max-age.
use super::*;
use ironloom_models::devices::native::NativeDevices;
use ironloom_storage::postgres::{
    changes::{ChangeDelivery, ChangeSubscription, LeaseTransition},
    resource_observers::ObserverSnapshot,
};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

/// Service-owned selected host observer. Dropping its viewer signals stop, never aborts a read.
pub struct SharedResourceObserver {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<(), ServiceError>>>,
}
impl SharedResourceObserver {
    /// Ends future probes and joins the original bounded read and exact-owner cleanup.
    pub async fn shutdown(mut self) -> Result<(), ServiceError> {
        self.stop.send_replace(true);
        self.task
            .take()
            .ok_or(ServiceError::Unavailable)?
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }
}
impl Drop for SharedResourceObserver {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}
impl FactoryBackend {
    /// Composes one registered-host observer against its existing durable record and common lease.
    /// It starts no model operation. Only the explicitly supplied adapter performs metadata reads.
    /// Other contenders share observations and await exact owner events/deadlines, never probing.
    pub async fn spawn_shared_resource_observer(
        self: &Arc<Self>,
        devices: Arc<NativeDevices>,
        instance: ActorId,
    ) -> Result<SharedResourceObserver, ServiceError> {
        let changes = self
            .store
            .subscribe_current_changes(ChangeScope::ResourceObserver(
                devices.descriptor().host.clone(),
            ))
            .await
            .map_err(database)?;
        self.resource_observer_schedule(&devices, &instance, false)
            .await?;
        let started = Instant::now();
        let snapshot = self
            .store
            .resource_observer_snapshot(&devices.descriptor().host)
            .await
            .map_err(database)?;
        let (stop, receiver) = watch::channel(false);
        let service = self.clone();
        let task = tokio::spawn(async move {
            run(
                service, devices, instance, changes, snapshot, started, receiver,
            )
            .await
        });
        Ok(SharedResourceObserver {
            stop,
            task: Some(task),
        })
    }
}
async fn run(
    service: Arc<FactoryBackend>,
    devices: Arc<NativeDevices>,
    instance: ActorId,
    mut changes: ChangeSubscription,
    mut snapshot: ObserverSnapshot,
    mut anchor: Instant,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let mut acquire = true;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let expired = snapshot.owner.as_ref().is_none_or(|(claim, released)| {
            *released || deadline(&snapshot, anchor, claim.expires_at_ms) <= Instant::now()
        });
        if acquire && expired {
            match service.start_resource_observer(&devices, &instance).await {
                Ok(owner) => {
                    let outcome = drive(&service, &owner, &devices, &instance, &mut stop).await;
                    let finish = owner.finish(&service).await;
                    // This original owner is finished or lost. Its task never starts another
                    // probe/owner after loss; an independent registered contender may recover.
                    return outcome.and(finish);
                }
                Err(ServiceError::Conflict) => {
                    // A competing live/renewed owner has an already-registered durable fact.
                    // Recheck only the original selection, not another owner's current status.
                    service
                        .resource_observer_schedule(&devices, &instance, false)
                        .await?;
                    acquire = false;
                }
                Err(error) => return Err(error),
            }
        }
        enum Wake {
            Stop,
            Expiry,
            Fact(Box<Result<ChangeDelivery, DatabaseError>>),
        }
        let expiry = snapshot
            .owner
            .as_ref()
            .map(|(claim, _)| deadline(&snapshot, anchor, claim.expires_at_ms));
        let wake = tokio::select! {
            biased;
            _=stop.changed()=>Wake::Stop,
            fact=changes.next()=>Wake::Fact(Box::new(fact)),
            _=async {if let Some(expiry)=expiry {tokio::time::sleep_until(expiry).await}else{std::future::pending().await}},if acquire && !expired=>Wake::Expiry,
        };
        match wake {
            Wake::Stop => return Ok(()),
            Wake::Expiry => acquire = true,
            Wake::Fact(result) => match *result {
                Ok(ChangeDelivery::ResyncRequired(_)) => {
                    anchor = Instant::now();
                    snapshot = service
                        .store
                        .resource_observer_snapshot(&devices.descriptor().host)
                        .await
                        .map_err(database)?;
                    acquire = true;
                }
                Ok(ChangeDelivery::Change(event)) => {
                    if event.cursor.sequence <= snapshot.cursor.sequence {
                        continue;
                    }
                    if event.cursor.scope != snapshot.cursor.scope {
                        return Err(ServiceError::Conflict);
                    }
                    snapshot.cursor = event.cursor;
                    match event.change {
                        Change::ResourceObserverLease { claim, transition } => {
                            match transition {
                                LeaseTransition::Renewed => {
                                    let Some((original, released)) = &mut snapshot.owner else {
                                        return Err(ServiceError::Conflict);
                                    };
                                    if *released || !original.same_owner(&claim) {
                                        return Err(ServiceError::Conflict);
                                    }
                                    original.expires_at_ms = claim.expires_at_ms;
                                }
                                LeaseTransition::Claimed => snapshot.owner = Some((claim, false)),
                                LeaseTransition::Released | LeaseTransition::Expired => {
                                    snapshot.owner = Some((claim, true))
                                }
                            }
                            acquire = true;
                        }
                        Change::StateChanged {} => {
                            anchor = Instant::now();
                            snapshot = service
                                .store
                                .resource_observer_snapshot(&devices.descriptor().host)
                                .await
                                .map_err(database)?;
                            acquire = true;
                        }
                        _ => return Err(ServiceError::Conflict),
                    }
                }
                Err(error) => return Err(database(error)),
            },
        }
    }
}
fn deadline(snapshot: &ObserverSnapshot, anchor: Instant, expires: Counter) -> Instant {
    anchor
        .checked_add(std::time::Duration::from_millis(
            expires.get().saturating_sub(snapshot.database_now_ms.get()),
        ))
        .unwrap_or(anchor)
}
async fn drive(
    service: &FactoryBackend,
    owner: &ResourceObserverOwner,
    devices: &NativeDevices,
    instance: &ActorId,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let capture = service.refresh_owned_resource_catalog(owner, devices);
        tokio::pin!(capture);
        enum Capture {
            Finished(Result<(), ServiceError>),
            Stop,
            Lost,
        }
        let result = tokio::select! {
            biased;
            _=stop.changed()=>Capture::Stop,
            _=owner.lost()=>Capture::Lost,
            result=&mut capture=>Capture::Finished(result),
        };
        let received = match result {
            Capture::Stop => {
                let _ = capture.await;
                return Ok(());
            }
            Capture::Lost => {
                let _ = capture.await;
                return Ok(());
            }
            Capture::Finished(result) => result.is_ok(),
        };
        if *stop.borrow() {
            return Ok(());
        }
        let (binding, delay) = service
            .resource_observer_schedule(devices, instance, received)
            .await?;
        if binding != owner.claim().binding {
            return Err(ServiceError::Conflict);
        }
        tokio::select! {
            biased;
            _=stop.changed()=>return Ok(()),
            _=owner.lost()=>return Ok(()),
            _=tokio::time::sleep(delay)=>{},
        }
    }
}
