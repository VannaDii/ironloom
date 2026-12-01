//! Server composition of installed drivers, current durable pool bindings and the existing observer.
use super::*;
#[cfg(target_os = "linux")]
use crate::local_engines::{LocalEngineInstallation, LocalEngineOwners};
use ironloom_models::devices::native::NativeDevices;
use ironloom_storage::postgres::changes::{ChangeDelivery, LeaseTransition};
use tokio::{sync::watch, task::JoinHandle};

/// Retains the service's actual observer and engine owners until explicit shutdown has joined them.
/// Drop signals stop only; the already-owned task retains cleanup and makes no async-Drop promise.
pub struct LocalResourceComposition {
    backend: Arc<FactoryBackend>,
    #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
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
            #[cfg(target_os = "linux")]
            {
                let (observed, stopped) = tokio::join!(observer, owners.shutdown());
                observed.and(stopped)
            }
            #[cfg(not(target_os = "linux"))]
            observer.await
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
    /// Linux retains its physical engine owners; macOS currently composes metadata only.
    pub async fn start_local_resources(
        mut self,
        models: PathBuf,
        #[cfg(target_os = "linux")] installations: Vec<Arc<dyn LocalEngineInstallation>>,
        devices: Option<Arc<NativeDevices>>,
    ) -> Result<LocalResourceComposition, ServiceError> {
        #[cfg(target_os = "linux")]
        let capabilities = installations
            .iter()
            .map(|installed| installed.capabilities())
            .collect::<Vec<_>>();
        #[cfg(not(target_os = "linux"))]
        let capabilities: Vec<ironloom_models::factory::EngineCapabilities> = Vec::new();
        for capability in &capabilities {
            self.infrastructure
                .providers
                .insert(capability.engine.name.clone());
            if !self.infrastructure.engines.contains(&capability.engine) {
                self.infrastructure.engines.push(capability.engine.clone());
            }
        }
        #[cfg(target_os = "linux")]
        let owners = Arc::new(LocalEngineOwners::new(installations)?.with_registered_observer());
        if let Some(devices) = &devices {
            self = self.with_local_resources(Arc::new(LocalResources::registered(
                models,
                capabilities,
                devices.descriptor().clone(),
                Counter::new(
                    u64::try_from(super::owner_lease::OWNER_TTL.as_millis())
                        .map_err(|_| ServiceError::Unavailable)?,
                ),
            )?));
        }
        #[cfg(target_os = "linux")]
        {
            self = self.with_local_engines(&owners);
        }
        let backend = Arc::new(self);
        let (stop, receiver) = watch::channel(false);
        // Register before initial discovery/policy publication or the first finite snapshot.
        let mut changes = Vec::new();
        if let Some(devices) = &devices {
            for scope in [
                ChangeScope::Installation(
                    InstallationId::new(backend.installation.as_str())
                        .map_err(|_| ServiceError::Unavailable)?,
                ),
                ChangeScope::Node(backend.infrastructure.node_id.clone()),
                ChangeScope::ResourceObserver(devices.descriptor().host.clone()),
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
        let service = backend.clone();
        let observation = tokio::spawn(async move {
            match devices {
                Some(devices) => observe(service, devices, changes, receiver).await,
                None => Ok(()),
            }
        });
        Ok(LocalResourceComposition {
            backend,
            #[cfg(target_os = "linux")]
            owners,
            stop,
            observation: Some(observation),
        })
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
