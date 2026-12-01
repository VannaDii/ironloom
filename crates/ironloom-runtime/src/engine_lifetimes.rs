//! Service-owned local residency and output lifetimes, independent of HTTP viewer lifetimes.
use crate::backend::{EngineCallbacks, EngineLoadAdmission, EngineRequestBinding, FactoryBackend};
use crate::backend::{InferenceAdmission, telemetry};
use futures_util::{FutureExt, future::Shared};
use ironloom_core::{BoxFuture, InferenceId};
use ironloom_models::{
    engines::{Engine, runtime::LocalEngine},
    factory::{InferenceRequest, Residency},
    providers::{AdapterError, InferenceStream, Provider},
};
use ironloom_workers::factory::{StreamKind, WorkerEvent};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex as TaskMutex, OnceLock},
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tracing::{Instrument, instrument::WithSubscriber};

const OUTPUT_CAPACITY: usize = 128;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
type LoadResult = Option<Result<Residency, AdapterError>>;
type OwnedTask = Shared<BoxFuture<'static, Result<(), AdapterError>>>;

#[derive(Default)]
struct Work {
    closed: bool,
    tasks: BTreeMap<u64, OwnedTask>,
    next_task: u64,
    failure: Option<AdapterError>,
    maintenance: Option<OwnedTask>,
    shutdown: Option<OwnedTask>,
}
fn retain(task: BoxFuture<'static, Result<(), AdapterError>>) -> OwnedTask {
    let original = tokio::spawn(task.in_current_span().with_current_subscriber());
    async move { original.await.map_err(|_| AdapterError::Unavailable)? }
        .boxed()
        .shared()
}

// Retirement waits for the actual original JoinHandle; it never guesses from status or EOF.
fn register(
    registry: &Arc<TaskMutex<Work>>,
    work: &mut Work,
    task: BoxFuture<'static, Result<(), AdapterError>>,
) -> Result<OwnedTask, AdapterError> {
    let id = work.next_task;
    work.next_task = id.checked_add(1).ok_or(AdapterError::Unavailable)?;
    let original = retain(task);
    work.tasks.insert(id, original.clone());
    let completion = original.clone();
    let registry = Arc::downgrade(registry);
    tokio::spawn(async move {
        let result = completion.await;
        if let Some(registry) = registry.upgrade()
            && let Ok(mut work) = registry.lock()
        {
            work.tasks.remove(&id);
            if let Err(error) = result {
                work.failure = Some(error);
            }
        }
    });
    Ok(original)
}

/// An original admitted resident's existing engine handle and owned maintenance tasks.
/// It introduces no allocator or durable registry. The service retains this handle for reuse;
/// caller/task loss does not stop loading, relinquish capacity or extend an assignment.
pub struct OwnedEngine {
    backend: Arc<FactoryBackend>,
    binding: EngineRequestBinding,
    admission: EngineLoadAdmission,
    engine: Arc<LocalEngine>,
    load: OnceLock<watch::Receiver<LoadResult>>,
    stopped: watch::Sender<bool>,
    work: Arc<TaskMutex<Work>>,
}
impl OwnedEngine {
    /// Captures an already admitted original binding and its existing engine without side effects.
    /// The engine must use that original admission's service callbacks and pinned driver.
    pub fn new(
        backend: Arc<FactoryBackend>,
        binding: EngineRequestBinding,
        admission: EngineLoadAdmission,
        engine: Arc<LocalEngine>,
    ) -> Arc<Self> {
        let (stopped, _) = watch::channel(false);
        Arc::new(Self {
            backend,
            binding,
            admission,
            engine,
            load: OnceLock::new(),
            stopped,
            work: Arc::new(TaskMutex::new(Work::default())),
        })
    }
    fn start_owned(
        &self,
        task: BoxFuture<'static, Result<(), AdapterError>>,
        original_stop: bool,
    ) -> Result<OwnedTask, AdapterError> {
        let mut work = self.work.lock().map_err(|_| AdapterError::Unavailable)?;
        if work.closed && !original_stop {
            return Err(AdapterError::Interrupted);
        }
        register(&self.work, &mut work, task)
    }

    /// Closes new load/open admissions without canceling any already owned physical work.
    pub(crate) fn close(&self) -> Result<(), AdapterError> {
        self.work
            .lock()
            .map_err(|_| AdapterError::Unavailable)?
            .closed = true;
        Ok(())
    }

    /// Joins the same original load/output/stop tasks, then stops idle original weights through
    /// the existing service eviction guard and joins renewal. Caller loss cannot abandon this
    /// shared shutdown; failed or unknown physical work retains its uncertain reservations.
    pub async fn shutdown(self: &Arc<Self>) -> Result<(), AdapterError> {
        let shutdown = {
            let mut work = self.work.lock().map_err(|_| AdapterError::Unavailable)?;
            work.closed = true;
            match &work.shutdown {
                Some(shutdown) => shutdown.clone(),
                None => {
                    let owner = self.clone();
                    let tasks = work.tasks.values().cloned().collect();
                    let failure = work.failure.clone();
                    let maintenance = work.maintenance.clone();
                    let shutdown = retain(Box::pin(async move {
                        owner.finish_shutdown(tasks, maintenance, failure).await
                    }));
                    work.shutdown = Some(shutdown.clone());
                    shutdown
                }
            }
        };
        shutdown.await
    }

    async fn finish_shutdown(
        self: &Arc<Self>,
        tasks: Vec<OwnedTask>,
        maintenance: Option<OwnedTask>,
        failure: Option<AdapterError>,
    ) -> Result<(), AdapterError> {
        let span = telemetry::worker_span(
            telemetry::ENGINE_CLEANUP,
            &self.binding.claim,
            &self.binding.worker_id,
            &self.binding.role_id,
        );
        async {
            self.backend.record_engine_context(&self.binding).await;
            let timing =
                ironloom_observability::telemetry::Operation::start(telemetry::ENGINE_CLEANUP);
            let result = async {
                let mut result = failure.map_or(Ok(()), Err);
                for original in tasks {
                    if let Err(error) = original.await {
                        result = Err(error);
                    }
                }
                if result.is_ok() && !*self.stopped.borrow() {
                    result = if self.load.get().is_none() {
                        // The closed registration gate proves this inert handle never started a load.
                        self.backend
                            .engine_unloaded(&self.admission)
                            .await
                            .map_err(|_| AdapterError::Unavailable)
                    } else {
                        self.stop_engine(self.binding.clone(), true, true).await
                    };
                }
                if result.is_err() {
                    let _ = self.backend.engine_uncertain(&self.admission).await;
                }
                let confirmed_stop = result.is_ok();
                self.stopped.send_replace(true);
                if let Some(maintenance) = maintenance
                    && let Err(error) = maintenance.await
                    && !confirmed_stop
                {
                    // A renewal racing a confirmed original stop cannot revive that allocation.
                    // Without stop proof its failure still preserves uncertainty, never release.
                    let _ = self.backend.engine_uncertain(&self.admission).await;
                    result = Err(error);
                }
                result
            }
            .await;
            telemetry::finish_adapter(timing, &result);
            result
        }
        .instrument(span)
        .await
    }

    async fn physical_load(self: &Arc<Self>) -> Result<Residency, AdapterError> {
        {
            let mut work = self.work.lock().map_err(|_| AdapterError::Unavailable)?;
            if work.closed {
                return Err(AdapterError::Interrupted);
            }
            if self.load.get().is_none() {
                let cadence = self
                    .backend
                    .engine_residency_renewal_interval()
                    .map_err(|_| AdapterError::Unavailable)?;
                let (sender, receiver) = watch::channel(None);
                self.load
                    .set(receiver)
                    .map_err(|_| AdapterError::Unavailable)?;
                let maintenance = self.clone();
                let mut stopped = self.stopped.subscribe();
                // The original renewal stays independent from held load/open/drain work.
                work.maintenance = Some(retain(Box::pin(async move {
                    let mut interval = tokio::time::interval(cadence);
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    interval.tick().await;
                    loop {
                        tokio::select! {
                            _ = stopped.changed() => return Ok(()),
                            _ = interval.tick() => {
                                if maintenance.backend.renew_engine_residency(&maintenance.admission).await.is_err() {
                                    let _ = maintenance.backend.engine_uncertain(&maintenance.admission).await;
                                    return Err(AdapterError::Unavailable);
                                }
                            }
                        }
                    }
                })));
                let owner = self.clone();
                let _original_load = register(
                    &self.work,
                    &mut work,
                    Box::pin(async move {
                        let span = telemetry::worker_span(
                            telemetry::ENGINE_LOAD,
                            &owner.binding.claim,
                            &owner.binding.worker_id,
                            &owner.binding.role_id,
                        );
                        async {
                            owner.backend.record_engine_context(&owner.binding).await;
                            let timing = ironloom_observability::telemetry::Operation::start(
                                telemetry::ENGINE_LOAD,
                            );
                            let observed = owner
                                .engine
                                .load(
                                    owner.binding.load.clone(),
                                    owner.admission.reservations.clone(),
                                )
                                .await;
                            let result = match observed {
                                Ok(resident) => owner
                                    .backend
                                    .engine_loaded(&owner.admission, &resident)
                                    .await
                                    .map(|()| resident)
                                    .map_err(|_| AdapterError::Unavailable),
                                Err(error) => {
                                    let _ = owner.backend.engine_uncertain(&owner.admission).await;
                                    Err(error)
                                }
                            };
                            telemetry::finish_adapter(timing, &result);
                            sender.send_replace(Some(result.clone()));
                            result.map(|_| ())
                        }
                        .instrument(span)
                        .await
                    }),
                )?;
            }
        }
        let mut receiver = self.load.get().ok_or(AdapterError::Unavailable)?.clone();
        loop {
            let observed = receiver.borrow_and_update().clone();
            if let Some(result) = observed {
                return result;
            }
            receiver
                .changed()
                .await
                .map_err(|_| AdapterError::Unavailable)?;
        }
    }
    /// Loads once under the original admission and persists physical facts before current delivery
    /// authority. A revoked original viewer cannot erase loaded weights or receive a fresh grant.
    pub async fn load(self: &Arc<Self>) -> Result<Residency, AdapterError> {
        let resident = self.physical_load().await?;
        self.backend
            .engine_load_owned(&self.binding, &self.admission)
            .await
            .map_err(|_| AdapterError::Interrupted)?;
        Ok(resident)
    }
    /// Captures a currently authorized role facade over these same weights and driver Arcs.
    /// Loading reservations cannot be borrowed; Ready reuse still needs its own exact binding.
    pub async fn provider(
        self: &Arc<Self>,
        binding: EngineRequestBinding,
    ) -> Result<Arc<OwnedEngineProvider>, AdapterError> {
        // A foreign or revoked facade must not start someone else's still-pending load.
        self.current_binding(&binding).await?;
        self.physical_load().await?;
        self.current_binding(&binding).await?;
        let authority = Arc::new(EngineCallbacks::new(
            self.backend.clone(),
            binding.clone(),
            self.admission.clone(),
        ));
        Ok(Arc::new(OwnedEngineProvider {
            owner: self.clone(),
            engine: Arc::new(self.engine.with_authority(authority)),
            requests: Arc::default(),
            opening: Arc::default(),
            binding,
        }))
    }
    async fn current_binding(&self, binding: &EngineRequestBinding) -> Result<(), AdapterError> {
        let resident = self
            .backend
            .engine_load_owned(binding, &self.admission)
            .await
            .map_err(|_| AdapterError::Interrupted)?;
        if resident != self.admission.resident_id {
            return Err(AdapterError::Interrupted);
        }
        Ok(())
    }
    async fn completed(
        &self,
        engine: &LocalEngine,
        inference: &InferenceId,
    ) -> Result<(), AdapterError> {
        let observed = engine.owned_execution(&self.admission.resident_id).await?;
        let active = observed.active.ok_or(AdapterError::Unavailable)?;
        if active.contains(inference) {
            return Err(AdapterError::Unavailable);
        }
        self.backend
            .engine_inference_completed(&self.admission, inference)
            .await
            .map_err(|_| AdapterError::Unavailable)?;
        if !observed.alive {
            if !active.is_empty() {
                return Err(AdapterError::Unavailable);
            }
            self.backend
                .engine_unloaded(&self.admission)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            let _ = self.stopped.send_replace(true);
        }
        Ok(())
    }
    /// Unloads through a separately current role facade; only confirmed stop ends renewal and
    /// releases reservations. A failed authority or physical stop keeps original ownership intact.
    pub async fn unload(
        self: &Arc<Self>,
        binding: EngineRequestBinding,
    ) -> Result<(), AdapterError> {
        if self.load.get().is_none() {
            return Err(AdapterError::Unavailable);
        }
        let facade = self.provider(binding).await?;
        self.stop_engine(facade.binding.clone(), false, false).await
    }

    /// Relinquishes only these original idle weights under the central service's eviction fence.
    /// It grants no inference permission and does not depend on the loading worker staying alive.
    /// Loading, expired, active or uncertain residency cannot be evicted by this operation.
    pub async fn evict(self: &Arc<Self>) -> Result<(), AdapterError> {
        let loaded = self
            .load
            .get()
            .is_some_and(|result| matches!(&*result.borrow(), Some(Ok(_))));
        if !loaded {
            return Err(AdapterError::Interrupted);
        }
        self.stop_engine(self.binding.clone(), true, false).await?;
        // Eviction may remove this handle from the service registry; join its renewal first.
        self.shutdown().await
    }

    async fn stop_engine(
        self: &Arc<Self>,
        binding: EngineRequestBinding,
        eviction: bool,
        shutdown: bool,
    ) -> Result<(), AdapterError> {
        let observed_binding = binding.clone();
        let admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let authority = EngineCallbacks::new(self.backend.clone(), binding, self.admission.clone())
            .with_stop_admission(admitted.clone());
        let authority = if eviction {
            authority.for_eviction()
        } else {
            authority
        };
        let engine = Arc::new(self.engine.with_authority(Arc::new(authority)));
        let owner = self.clone();
        let (sender, receiver) = oneshot::channel();
        let stop = self.start_owned(
            Box::pin(async move {
                let span = telemetry::worker_span(
                    if eviction {
                        telemetry::ENGINE_EVICTION
                    } else {
                        telemetry::ENGINE_STOP
                    },
                    &observed_binding.claim,
                    &observed_binding.worker_id,
                    &observed_binding.role_id,
                );
                async {
                    owner.backend.record_engine_context(&observed_binding).await;
                    let timing = ironloom_observability::telemetry::Operation::start(if eviction {
                        telemetry::ENGINE_EVICTION
                    } else {
                        telemetry::ENGINE_STOP
                    });
                    let stopped = match engine.unload(owner.admission.resident_id.clone()).await {
                        Ok(()) => owner
                            .backend
                            .engine_unloaded(&owner.admission)
                            .await
                            .map_err(|_| AdapterError::Unavailable),
                        Err(error) => Err(error),
                    };
                    if stopped.is_ok() {
                        let _ = owner.stopped.send_replace(true);
                    } else if admitted.load(std::sync::atomic::Ordering::Acquire) {
                        let _ = owner.backend.engine_uncertain(&owner.admission).await;
                    }
                    telemetry::finish_adapter(timing, &stopped);
                    // A disappearing eviction/unload caller cannot cancel an admitted physical stop.
                    let _ = sender.send(stopped.clone());
                    if stopped.is_err() && !admitted.load(std::sync::atomic::Ordering::Acquire) {
                        // A rejected pre-admission stop did not alter the original kernel.
                        Ok(())
                    } else {
                        stopped
                    }
                }
                .instrument(span)
                .await
            }),
            shutdown,
        )?;
        let result = receiver.await.map_err(|_| AdapterError::Unavailable)?;
        stop.await?;
        result
    }
}

/// A request-authorized facade with owned draining and original physical completion recording.
/// Output delivery is not execution ownership; disconnected viewers never cause redispatch.
pub struct OwnedEngineProvider {
    owner: Arc<OwnedEngine>,
    engine: Arc<LocalEngine>,
    requests: Arc<Mutex<BTreeSet<InferenceId>>>,
    opening: Arc<Mutex<BTreeSet<InferenceId>>>,
    binding: EngineRequestBinding,
}
impl Provider for OwnedEngineProvider {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        let owner = self.owner.clone();
        let engine = self.engine.clone();
        let requests = self.requests.clone();
        let opening = self.opening.clone();
        let binding = self.binding.clone();
        Box::pin(async move {
            if requests.lock().await.contains(&request.inference_id)
                || !opening.lock().await.insert(request.inference_id.clone())
            {
                return Err(AdapterError::Interrupted);
            }
            let (opened, waiting) = oneshot::channel();
            let opening_id = request.inference_id.clone();
            let opening_cleanup = opening.clone();
            let original = self.owner.start_owned(
                Box::pin(async move {
                    let admission = Arc::new(InferenceAdmission {
                        request: request.clone(),
                        admitted: std::sync::atomic::AtomicBool::new(false),
                        requests: requests.clone(),
                    });
                    let authority = EngineCallbacks::new(
                        owner.backend.clone(),
                        binding,
                        owner.admission.clone(),
                    )
                    .with_inference_admission(admission.clone());
                    let engine = engine.with_authority(Arc::new(authority));
                    let source = engine.stream(request.clone()).await;
                    opening.lock().await.remove(&request.inference_id);
                    let mut source = match source {
                        Ok(source) => source,
                        Err(error) => {
                            let admitted = admission
                                .admitted
                                .load(std::sync::atomic::Ordering::Acquire);
                            if admitted {
                                let _ = owner
                                    .backend
                                    .engine_inference_uncertain(
                                        &owner.admission,
                                        &request.inference_id,
                                    )
                                    .await;
                            }
                            let _ = opened.send(Err(error.clone()));
                            return if admitted { Err(error) } else { Ok(()) };
                        }
                    };
                    let (sender, receiver) = mpsc::channel(OUTPUT_CAPACITY);
                    let mut delivery = opened.send(Ok(receiver)).ok().map(|()| sender);
                    let mut completed = false;
                    while let Some(event) = source.recv().await {
                        if !original_event(&request, &event) {
                            delivery = None;
                            continue;
                        }
                        if matches!(
                            event.kind,
                            StreamKind::Completed | StreamKind::TerminationConfirmed
                        ) && !completed
                        {
                            if owner
                                .completed(&engine, &request.inference_id)
                                .await
                                .is_err()
                            {
                                delivery = None;
                                continue;
                            }
                            completed = true;
                        }
                        if let Some(sender) = &delivery
                            && !matches!(
                                tokio::time::timeout(DELIVERY_TIMEOUT, sender.send(event)).await,
                                Ok(Ok(()))
                            )
                        {
                            // Stop delivering to the failed/stalled viewer, but keep draining the
                            // original engine to its actual terminal fact. Never restart or infer EOF.
                            delivery = None;
                        }
                    }
                    if !completed {
                        let _ = owner
                            .backend
                            .engine_inference_uncertain(&owner.admission, &request.inference_id)
                            .await;
                    }
                    if completed {
                        requests.lock().await.remove(&request.inference_id);
                        Ok(())
                    } else {
                        Err(AdapterError::Unavailable)
                    }
                }),
                false,
            );
            let _original = match original {
                Ok(original) => original,
                Err(error) => {
                    opening_cleanup.lock().await.remove(&opening_id);
                    return Err(error);
                }
            };
            waiting.await.map_err(|_| AdapterError::Unavailable)?
        })
    }
    fn cancel(&self, request: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(async move {
            if !self.requests.lock().await.contains(&request) {
                return Err(AdapterError::Interrupted);
            }
            // The actual current control path authorizes cancellation before invoking this port.
            // Only this facade's original in-flight ID can reach the shared kernel's scoped port.
            self.engine.cancel(request).await
        })
    }
}
fn original_event(request: &InferenceRequest, event: &WorkerEvent) -> bool {
    event.worker_id == request.worker_id
        && event.turn_id == request.turn_id
        && event.item_id == request.item_id
        && event.assignment_id == request.assignment_id
        && event.inference_id.as_ref() == Some(&request.inference_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    const BOUND: Duration = Duration::from_secs(2);
    const REQUESTS: usize = 64;

    #[tokio::test]
    async fn actual_completion_retires_request_joins_and_latches_failure() {
        let registry = Arc::new(TaskMutex::new(Work::default()));
        for outcome in [Ok(()), Err(AdapterError::Unavailable)] {
            for _ in 0..REQUESTS {
                let (release, held) = oneshot::channel();
                let observed = outcome.clone();
                let original = {
                    let mut work = registry.lock().unwrap();
                    register(
                        &registry,
                        &mut work,
                        Box::pin(async move {
                            held.await.map_err(|_| AdapterError::Interrupted)?;
                            observed
                        }),
                    )
                    .unwrap()
                };
                assert_eq!(
                    registry.lock().unwrap().tasks.len(),
                    1,
                    "an original held task cannot retire before its actual join"
                );
                release.send(()).unwrap();
                assert_eq!(original.await, outcome);
                tokio::time::timeout(BOUND, async {
                    while !registry.lock().unwrap().tasks.is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }
            assert_eq!(
                registry.lock().unwrap().failure,
                outcome.err(),
                "completed errors survive retirement for shutdown's uncertainty result"
            );
        }
    }
}
