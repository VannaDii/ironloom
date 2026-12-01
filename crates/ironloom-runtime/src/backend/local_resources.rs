//! Server composition of installed drivers, current durable pool bindings and the existing observer.
use super::*;
use crate::local_engines::{LocalEngineInstallation, LocalEngineOwners};
use ironloom_models::devices::native::NativeDevices;
use ironloom_storage::postgres::changes::{ChangeDelivery, LeaseTransition};
use tokio::{sync::watch, task::JoinHandle};

/// Service-owned packaged adapter selection after the actual configured node is enrolled.
/// Implementations may materialize verified packaged bytes, but never choose a host or probe here.
pub trait LocalDeviceFactory: Send + Sync {
    /// Binds the exact authenticated enrollment; capture remains owned by the shared observer.
    fn bind(
        &self,
        enrollment: ironloom_storage::factory::NodeEnrollment,
    ) -> BoxFuture<'_, Result<Arc<NativeDevices>, ServiceError>>;
}

/// Retains the service's actual observer and engine owners until explicit shutdown has joined them.
/// Drop signals stop only; the already-owned task retains cleanup and makes no async-Drop promise.
pub struct LocalResourceComposition {
    backend: Arc<FactoryBackend>,
    owners: Arc<LocalEngineOwners>,
    stop: watch::Sender<bool>,
    observation: Option<JoinHandle<Result<(), ServiceError>>>,
}
impl LocalResourceComposition {
    /// Returns the same backend installed into HTTP and node dispatch, without another owner/cache.
    pub fn backend(&self) -> Arc<FactoryBackend> {
        self.backend.clone()
    }
    /// Stops metadata admission and joins the original observer and engine cleanup before teardown.
    /// Once called, cleanup remains owned even if its caller disappears. Original errors are retained.
    pub async fn finish(mut self) -> Result<(), ServiceError> {
        self.stop.send_replace(true);
        let observation = self.observation.take();
        let owners = self.owners.clone();
        tokio::spawn(async move {
            let observer = async move {
                match observation {
                    Some(original) => original
                        .await
                        .map_err(|_| ServiceError::Unavailable)
                        .and_then(|result| result),
                    None => Err(ServiceError::Unavailable),
                }
            };
            // Close engine admission while an existing observer read settles. Neither original
            // cleanup is skipped on error, and their storage stays alive through both joins.
            let (observed, stopped) = tokio::join!(observer, owners.shutdown());
            observed.and(stopped)
        })
        .await
        .map_err(|_| ServiceError::Unavailable)?
    }
}
impl Drop for LocalResourceComposition {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}
impl FactoryBackend {
    /// Composes existing inert installed drivers and an explicitly supplied native adapter.
    /// Missing packaged support remains unavailable. No constructor probes or initializes an SDK.
    /// Policy is read inside each existing resource transaction, not cached by this composition.
    /// Linux and macOS retain the same original SDK owners; helper containment remains Linux-only.
    pub async fn start_local_resources(
        self,
        models: PathBuf,
        installations: Vec<Arc<dyn LocalEngineInstallation>>,
        devices: Option<Arc<NativeDevices>>,
    ) -> Result<LocalResourceComposition, ServiceError> {
        self.start_resource_composition(models, installations, devices, None)
            .await
    }
    /// Keeps the existing resource composition subscribed while its configured node is unenrolled.
    /// The immutable adapter is selected once after authenticated enrollment; no status polling,
    /// unregistered fallback, new observer owner, hardware capture or SDK initialization is added.
    pub async fn start_local_resources_deferred(
        self,
        models: PathBuf,
        installations: Vec<Arc<dyn LocalEngineInstallation>>,
        factory: Arc<dyn LocalDeviceFactory>,
    ) -> Result<LocalResourceComposition, ServiceError> {
        self.start_resource_composition(models, installations, None, Some(factory))
            .await
    }
    async fn start_resource_composition(
        mut self,
        models: PathBuf,
        installations: Vec<Arc<dyn LocalEngineInstallation>>,
        devices: Option<Arc<NativeDevices>>,
        factory: Option<Arc<dyn LocalDeviceFactory>>,
    ) -> Result<LocalResourceComposition, ServiceError> {
        if factory.is_some() && self.local_resources.is_some() {
            return Err(ServiceError::Conflict);
        }
        self.deferred_resource_source = factory.is_some();
        let capabilities = installations
            .iter()
            .map(|installed| installed.capabilities())
            .collect::<Vec<_>>();
        for capability in &capabilities {
            self.infrastructure
                .providers
                .insert(capability.engine.name.clone());
            if !self.infrastructure.engines.contains(&capability.engine) {
                self.infrastructure.engines.push(capability.engine.clone());
            }
        }
        let owners = Arc::new(LocalEngineOwners::new(installations)?.with_registered_observer());
        if let Some(devices) = &devices {
            self = self.with_local_resources(Arc::new(LocalResources::registered(
                models.clone(),
                capabilities.clone(),
                devices.descriptor().clone(),
                Counter::new(
                    u64::try_from(super::owner_lease::OWNER_TTL.as_millis())
                        .map_err(|_| ServiceError::Unavailable)?,
                ),
            )?));
        }
        self = self.with_local_engines(&owners);
        let backend = Arc::new(self);
        let (stop, receiver) = watch::channel(false);
        // Register before initial discovery/policy publication or the first finite snapshot.
        let mut changes = Vec::new();
        if devices.is_some() || factory.is_some() {
            for scope in [
                ChangeScope::Installation(
                    InstallationId::new(backend.installation.as_str())
                        .map_err(|_| ServiceError::Unavailable)?,
                ),
                ChangeScope::Node(backend.infrastructure.node_id.clone()),
            ] {
                changes.push(
                    backend
                        .store
                        .subscribe_current_changes(scope)
                        .await
                        .map_err(database)?,
                );
            }
        }
        if let Some(devices) = &devices {
            changes.push(
                backend
                    .store
                    .subscribe_current_changes(ChangeScope::ResourceObserver(
                        devices.descriptor().host.clone(),
                    ))
                    .await
                    .map_err(database)?,
            );
        }
        let service = backend.clone();
        let observation = tokio::spawn(async move {
            match (devices, factory) {
                (Some(devices), None) => observe(service, devices, changes, receiver).await,
                (None, Some(factory)) => {
                    observe_after_enrollment(
                        service,
                        models,
                        capabilities,
                        factory,
                        changes,
                        receiver,
                    )
                    .await
                }
                (None, None) => Ok(()),
                (Some(_), Some(_)) => Err(ServiceError::Conflict),
            }
        });
        Ok(LocalResourceComposition {
            backend,
            owners,
            stop,
            observation: Some(observation),
        })
    }
}
async fn observe_after_enrollment(
    service: Arc<FactoryBackend>,
    models: PathBuf,
    capabilities: Vec<ironloom_models::factory::EngineCapabilities>,
    factory: Arc<dyn LocalDeviceFactory>,
    mut changes: Vec<ironloom_storage::postgres::changes::ChangeSubscription>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let enrollment = service
            .store
            .node_enrollment(&service.infrastructure.node_id)
            .await
            .map_err(database)?;
        if let Some(enrollment) = enrollment {
            if enrollment.node_id != service.infrastructure.node_id
                || enrollment.installation_id.as_str() != service.installation.as_str()
            {
                return Err(ServiceError::Conflict);
            }
            let host = enrollment.host_id.clone();
            let devices = factory.bind(enrollment).await?;
            if devices.descriptor().host != host {
                return Err(ServiceError::Conflict);
            }
            // Register the resolved host before selecting its immutable descriptor or discovery.
            changes.push(
                service
                    .store
                    .subscribe_current_changes(ChangeScope::ResourceObserver(host))
                    .await
                    .map_err(database)?,
            );
            if *stop.borrow() {
                return Ok(());
            }
            let selected = Arc::new(LocalResources::registered(
                models,
                capabilities,
                devices.descriptor().clone(),
                Counter::new(
                    u64::try_from(super::owner_lease::OWNER_TTL.as_millis())
                        .map_err(|_| ServiceError::Unavailable)?,
                ),
            )?);
            service
                .deferred_local_resources
                .set(selected)
                .map_err(|_| ServiceError::Conflict)?;
            return observe(service, devices, changes, stop).await;
        }
        if !wait_change(&mut changes, &mut stop).await? {
            return Ok(());
        }
    }
}

async fn observe(
    service: Arc<FactoryBackend>,
    devices: Arc<NativeDevices>,
    mut changes: Vec<ironloom_storage::postgres::changes::ChangeSubscription>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let instance = actor(&uuid::Uuid::new_v4().to_string())?;
    let mut completed = None;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        service.prepare_registered_resource_policies().await?;
        if *stop.borrow() {
            return Ok(());
        }
        let (binding, _) = service
            .resource_observer_schedule(&devices, &instance, false)
            .await?;
        if *stop.borrow() {
            return Ok(());
        }
        if completed.as_ref() == Some(&binding) {
            if !wait_change(&mut changes, &mut stop).await? {
                return Ok(());
            }
            continue;
        }
        let observer = service
            .spawn_shared_resource_observer_until(devices.clone(), instance.clone(), stop.clone())
            .await?;
        let signal = observer.stop_signal();
        let joined = observer.wait();
        tokio::pin!(joined);
        loop {
            tokio::select! {
                biased;
                result=&mut joined=>{result?;completed=Some(binding.clone());break;},
                changed=wait_change(&mut changes,&mut stop)=>{
                    match changed {
                        Ok(false)=>{signal.send_replace(true);return joined.await;},
                        Err(error)=>{signal.send_replace(true);let _=joined.await;return Err(error);},
                        Ok(true)=>{}
                    }
                    let update = async {
                        service.prepare_registered_resource_policies().await?;
                        service.resource_observer_schedule(&devices,&instance,false).await.map(|(binding,_)| binding)
                    };
                    tokio::pin!(update);
                    let current = tokio::select! {
                        biased;
                        _=stop.changed()=> {
                            signal.send_replace(true);
                            // Preserve the already-started metadata transaction as well as the
                            // physical read; stop propagation cannot wait behind a scope lock.
                            let _=update.await;
                            return joined.await;
                        },
                        result=&mut joined=> { let _=update.await; result?; completed=Some(binding.clone()); break; },
                        result=&mut update=>result,
                    };
                    let current = match current {
                        Ok(current) => current,
                        Err(error) => { signal.send_replace(true); let _=joined.await; return Err(error); }
                    };
                    if current!=binding {
                        signal.send_replace(true);
                        // A superseded readonly observation still settles before the next owner.
                        // Its old binding may reject publication; it grants no new pressure.
                        let _=joined.await;
                        completed=None;
                        break;
                    }
                }
            }
        }
    }
}
async fn wait_change(
    subscriptions: &mut [ironloom_storage::postgres::changes::ChangeSubscription],
    stop: &mut watch::Receiver<bool>,
) -> Result<bool, ServiceError> {
    loop {
        if *stop.borrow() {
            return Ok(false);
        }
        let events = subscriptions
            .iter_mut()
            .map(|stream| Box::pin(stream.next()))
            .collect::<Vec<_>>();
        let delivery = tokio::select! {biased;_=stop.changed()=>return Ok(false),event=futures_util::future::select_all(events)=>event.0.map_err(database)?};
        if let ChangeDelivery::Change(event) = &delivery
            && matches!(
                &event.change,
                ironloom_storage::postgres::changes::Change::ResourceObserverLease {
                    transition: LeaseTransition::Renewed,
                    ..
                } | ironloom_storage::postgres::changes::Change::LeaseChanged {
                    transition: LeaseTransition::Renewed,
                    ..
                }
            )
        {
            continue;
        }
        return Ok(true);
    }
}
