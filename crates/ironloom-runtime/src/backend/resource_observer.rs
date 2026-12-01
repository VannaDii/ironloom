//! One selected host observer task; internal state is pushed, external reads follow existing max-age.
use super::*;
use ironloom_models::devices::native::NativeDevices;
use ironloom_storage::postgres::{
    changes::{ChangeDelivery, ChangeSubscription, LeaseTransition},
    resource_observers::{ObserverSnapshot, ObserverTarget},
};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

/// Service-owned selected host observer. Dropping this owner handle signals stop, never aborts a read.
pub struct SharedResourceObserver {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<(), ServiceError>>>,
}
impl SharedResourceObserver {
    /// Lets the owning composition signal the same original task without dropping its join.
    pub(super) fn stop_signal(&self) -> watch::Sender<bool> {
        self.stop.clone()
    }
    /// Joins natural completion/error of this exact task without requesting shutdown.
    /// Cancellation retains the original task; Drop signals stop and never aborts a read.
    pub async fn wait(mut self) -> Result<(), ServiceError> {
        self.task
            .take()
            .ok_or(ServiceError::Unavailable)?
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }
    /// Ends future probes and joins the original bounded read and exact-owner cleanup.
    pub async fn shutdown(self) -> Result<(), ServiceError> {
        self.stop.send_replace(true);
        self.wait().await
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
        self.spawn_shared_resource_observer_owned(devices, instance, None)
            .await
    }
    /// Binds this same original observer task to the composition's existing stop signal.
    /// Registration may await storage; a stop received there prevents a new claim/read from starting.
    pub(super) async fn spawn_shared_resource_observer_until(
        self: &Arc<Self>,
        devices: Arc<NativeDevices>,
        instance: ActorId,
        stop: watch::Receiver<bool>,
    ) -> Result<SharedResourceObserver, ServiceError> {
        self.spawn_shared_resource_observer_owned(devices, instance, Some(stop))
            .await
    }
    async fn spawn_shared_resource_observer_owned(
        self: &Arc<Self>,
        devices: Arc<NativeDevices>,
        instance: ActorId,
        parent: Option<watch::Receiver<bool>>,
    ) -> Result<SharedResourceObserver, ServiceError> {
        let changes = self
            .store
            .subscribe_current_changes(ChangeScope::ResourceObserver(
                devices.descriptor().host.clone(),
            ))
            .await
            .map_err(database)?;
        let (binding, _) = self
            .resource_observer_schedule(&devices, &instance, false)
            .await?;
        let mut configuration = Vec::new();
        let mut scopes = binding
            .target
            .pools()
            .iter()
            .cloned()
            .map(ChangeScope::ResourcePool)
            .collect::<BTreeSet<_>>();
        scopes.insert(ChangeScope::Node(binding.node_id.clone()));
        scopes.insert(ChangeScope::Installation(
            InstallationId::new(self.installation.as_str())
                .map_err(|_| ServiceError::Unavailable)?,
        ));
        for scope in scopes {
            configuration.push(
                self.store
                    .subscribe_current_changes(scope)
                    .await
                    .map_err(database)?,
            );
        }
        // Pool discovery above selects interests only. All actual binding/owner snapshots
        // happen after every relevant source is registered, without retargeting selection.
        let (current, _) = self
            .resource_observer_schedule(&devices, &instance, false)
            .await?;
        if current != binding {
            return Err(ServiceError::Conflict);
        }
        let started = Instant::now();
        let snapshot = self
            .store
            .resource_observer_snapshot(&devices.descriptor().host)
            .await
            .map_err(database)?;
        let (stop, receiver) = watch::channel(false);
        let service = self.clone();
        let child_stop = stop.clone();
        let task = tokio::spawn(async move {
            let work = run(
                service,
                devices,
                instance,
                (changes, configuration),
                snapshot,
                started,
                receiver,
            );
            let Some(mut parent) = parent else {
                return work.await;
            };
            if *parent.borrow() {
                return Ok(());
            }
            tokio::pin!(work);
            tokio::select! {
                biased;
                _=parent.changed()=> {
                    child_stop.send_replace(true);
                    // Already-started acquisition/capture/release work settles under its original
                    // identity; forwarding stop is neither abort nor proof of completion.
                    work.await
                },
                result=&mut work=>result,
            }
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
    subscriptions: (ChangeSubscription, Vec<ChangeSubscription>),
    mut snapshot: ObserverSnapshot,
    mut anchor: Instant,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let (mut changes, mut configuration) = subscriptions;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let expired = snapshot.owner.as_ref().is_none_or(|(claim, released)| {
            *released || deadline(&snapshot, anchor, claim.expires_at_ms) <= Instant::now()
        });
        if expired {
            match service.start_resource_observer(&devices, &instance).await {
                Ok(owner) => {
                    let outcome = drive(
                        &service,
                        &owner,
                        &devices,
                        &instance,
                        &mut configuration,
                        &mut stop,
                    )
                    .await;
                    let finish = owner.finish(&service).await;
                    // This original owner is finished or lost. Its task never starts another
                    // probe/owner after loss; an independent registered contender may recover.
                    return outcome.and(finish);
                }
                Err(ServiceError::Conflict) => {
                    // Conflict is not proof that a competitor committed: this original claim
                    // may have expired/rolled back while appending its fact. Reconcile once at
                    // this failed-action boundary; never silently await a nonexistent fact.
                    anchor = Instant::now();
                    snapshot = service
                        .store
                        .resource_observer_snapshot(&devices.descriptor().host)
                        .await
                        .map_err(database)?;
                    require_live_competitor(&snapshot, anchor, &instance)?;
                    service
                        .resource_observer_schedule(&devices, &instance, false)
                        .await?;
                    // Recompute the proven competitor's deadline from this reconciled snapshot.
                    continue;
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
            _=async {if let Some(expiry)=expiry {tokio::time::sleep_until(expiry).await}else{std::future::pending().await}},if !expired=>Wake::Expiry,
        };
        match wake {
            Wake::Stop => return Ok(()),
            Wake::Expiry => {}
            Wake::Fact(result) => match *result {
                Ok(ChangeDelivery::ResyncRequired(_)) => {
                    anchor = Instant::now();
                    snapshot = service
                        .store
                        .resource_observer_snapshot(&devices.descriptor().host)
                        .await
                        .map_err(database)?;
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
                        Change::ResourceObserverLease { claim, transition } => match transition {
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
                        },
                        Change::StateChanged {} => {
                            anchor = Instant::now();
                            snapshot = service
                                .store
                                .resource_observer_snapshot(&devices.descriptor().host)
                                .await
                                .map_err(database)?;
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
    configuration: &mut [ChangeSubscription],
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
        if owner.claim().binding.target == ObserverTarget::Discovery {
            // No configured pool policy supplies a cadence. One actual discovery is enough;
            // normal mapped composition registers pool interests before any refresh schedule.
            return if received {
                Ok(())
            } else {
                Err(ServiceError::Unavailable)
            };
        }
        let (binding, delay) = service
            .resource_observer_schedule(devices, instance, received)
            .await?;
        if binding != owner.claim().binding {
            return Err(ServiceError::Conflict);
        }
        let due = Instant::now()
            .checked_add(delay.ok_or(ServiceError::Unavailable)?)
            .ok_or(ServiceError::Unavailable)?;
        loop {
            let events = configuration
                .iter_mut()
                .map(|stream| Box::pin(stream.next()))
                .collect::<Vec<_>>();
            tokio::select! {
                biased;
                _=stop.changed()=>return Ok(()),
                _=owner.lost()=>return Ok(()),
                event=futures_util::future::select_all(events)=>{
                    event.0.map_err(database)?;
                    // A real catalog/configuration event supersedes the old policy wait. It
                    // neither starts a probe nor rebases the existing external deadline.
                    let (current,_)=service.resource_observer_schedule(devices,instance,false).await?;
                    if current!=owner.claim().binding {return Err(ServiceError::Conflict);}
                },
                _=tokio::time::sleep_until(due)=>break,
            }
        }
    }
}

fn require_live_competitor(
    snapshot: &ObserverSnapshot,
    anchor: Instant,
    instance: &ActorId,
) -> Result<(), ServiceError> {
    match &snapshot.owner {
        Some((claim, false))
            if claim.binding.instance != *instance
                && deadline(snapshot, anchor, claim.expires_at_ms) > Instant::now() =>
        {
            Ok(())
        }
        _ => Err(ServiceError::Conflict),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const WAIT: std::time::Duration = std::time::Duration::from_secs(1);
    #[tokio::test]
    async fn natural_join_preserves_stop_sender_and_exact_original_error() {
        let (stop, receiver) = watch::channel(false);
        let task = tokio::spawn(async move {
            assert!(
                !*receiver.borrow(),
                "a natural join must not request shutdown"
            );
            Err(ServiceError::Conflict)
        });
        let observer = SharedResourceObserver {
            stop,
            task: Some(task),
        };
        assert!(matches!(observer.wait().await, Err(ServiceError::Conflict)));
    }
    #[tokio::test]
    async fn canceled_join_signals_stop_and_retains_original_drain() {
        let (stop, mut receiver) = watch::channel(false);
        let (stopping, stopped) = tokio::sync::oneshot::channel();
        let (release, drain) = tokio::sync::oneshot::channel();
        let (completed, mut completion) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            receiver.changed().await.unwrap();
            assert!(*receiver.borrow());
            stopping.send(()).unwrap();
            drain.await.unwrap();
            completed.send(()).unwrap();
            Ok(())
        });
        let observer = SharedResourceObserver {
            stop,
            task: Some(task),
        };
        let viewer = tokio::spawn(observer.wait());
        tokio::task::yield_now().await;
        viewer.abort();
        tokio::time::timeout(WAIT, stopped).await.unwrap().unwrap();
        assert!(
            matches!(
                completion.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "caller loss is not completion proof"
        );
        release.send(()).unwrap();
        tokio::time::timeout(WAIT, completion)
            .await
            .unwrap()
            .unwrap();
    }
}
