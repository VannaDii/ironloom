//! Retained native relay tasks use existing generation records, sessions and committed node wakes.
use super::*;
use ironloom_native::{
    enrollment::{EnrollmentError, NativeControl, Registration, RegistrationStore},
    relay::RelayError,
};
use native_support::{NATIVE_CONNECTION_KIND, NativeConnectionRecord};
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};
use tracing::{Instrument, instrument::WithSubscriber};

const NATIVE_PAGE: i64 = 100;
// Pinned upstream enrollment refresh margin; this is not an internal status polling interval.
const CONTROL_REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
// Exact transport bounds from the approved upstream e2e7dab websocket loop.
const RECONNECT_INITIAL: Duration = Duration::from_secs(5);
const RECONNECT_CAP: Duration = Duration::from_secs(30);
const RECONNECT_RESET_AFTER: Duration = Duration::from_secs(60);
const JITTER_SCALE: u64 = 1000;
const JITTER_MIN: u64 = JITTER_SCALE / 2;

/// Retains the original native coordinator and all of its admitted connection/enrollment work.
/// Dropping the caller requests stop; it never aborts or proves settlement of an external effect.
pub struct NativeConnections {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<(), ServiceError>>>,
}
impl NativeConnections {
    /// Stops new native work and joins the same coordinator, including any original enrollment.
    pub async fn finish(mut self) -> Result<(), ServiceError> {
        self.stop.send_replace(true);
        self.task
            .take()
            .ok_or(ServiceError::Unavailable)?
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }
}
impl Drop for NativeConnections {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}
struct Active {
    generation: Counter,
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), ServiceError>>,
}
impl FactoryBackend {
    /// Registers before the initial native snapshot, then owns generation-bound tasks until joined.
    /// Missing metadata root only disables native connection work; it never creates another root.
    pub async fn start_native_connections(
        self: Arc<Self>,
        home: Option<PathBuf>,
        downloads: Arc<crate::source_downloads::SourceDownloads>,
    ) -> Result<NativeConnections, ServiceError> {
        let feed = self
            .store
            .subscribe_current_changes(ChangeScope::Node(self.infrastructure.node_id.clone()))
            .await
            .map_err(database)?;
        let (stop, receiver) = watch::channel(false);
        let task = tokio::spawn(
            run(self, home, downloads, feed, receiver)
                .in_current_span()
                .with_current_subscriber(),
        );
        Ok(NativeConnections {
            stop,
            task: Some(task),
        })
    }
    async fn native_bindings(&self) -> Result<Vec<NativeConnectionRecord>, ServiceError> {
        let mut after = None;
        let mut result = Vec::new();
        loop {
            let page = self
                .store
                .list(NATIVE_CONNECTION_KIND, None, after.as_ref(), NATIVE_PAGE)
                .await
                .map_err(database)?;
            let finished = page.len() < NATIVE_PAGE as usize;
            for (id, row) in page {
                after = Some(id.clone());
                let binding: NativeConnectionRecord =
                    serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
                if id
                    != ironloom_storage::postgres::native::scope(
                        &binding.operator_id,
                        &binding.node_id,
                    )
                    .map_err(database)?
                    || row.project.is_some()
                    || row.assignment.is_some()
                    || binding.session.operator_id != binding.operator_id
                    || binding.state.generation != binding.generation
                    || binding.state.node_id != binding.node_id
                {
                    return Err(ServiceError::Unavailable);
                }
                if binding.node_id == self.infrastructure.node_id {
                    result.push(binding);
                }
            }
            if finished {
                return Ok(result);
            }
        }
    }
    async fn native_binding_current(
        &self,
        binding: &NativeConnectionRecord,
    ) -> Result<bool, ServiceError> {
        let id = ironloom_storage::postgres::native::scope(&binding.operator_id, &binding.node_id)
            .map_err(database)?;
        let mut tx = self
            .store
            .native_state(&binding.operator_id, &binding.node_id)
            .await
            .map_err(database)?;
        let row = tx
            .get(NATIVE_CONNECTION_KIND, &id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let current: NativeConnectionRecord =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        let valid = current.generation == binding.generation
            && current.session == binding.session
            && current.registration_id == binding.registration_id
            && current.enabled
            && tx
                .session_active(&binding.session.session_id)
                .await
                .map_err(database)?;
        tx.commit().await.map_err(database)?;
        Ok(valid)
    }
    async fn native_failed(&self, binding: &NativeConnectionRecord) -> Result<(), ServiceError> {
        let id = ironloom_storage::postgres::native::scope(&binding.operator_id, &binding.node_id)
            .map_err(database)?;
        let mut tx = self
            .store
            .native_state(&binding.operator_id, &binding.node_id)
            .await
            .map_err(database)?;
        let row = tx
            .get(NATIVE_CONNECTION_KIND, &id)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let mut current: NativeConnectionRecord =
            serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable)?;
        if current.generation != binding.generation
            || current.session != binding.session
            || !current.enabled
        {
            return Ok(());
        }
        let mut state = (*current.state).clone();
        state.status = NativeConnectionStatus::Failed;
        current.state = NativeConnectionState::new(state).map_err(ServiceError::Validation)?;
        tx.put(
            NATIVE_CONNECTION_KIND,
            &id,
            Some(row.revision),
            &value(&current)?,
        )
        .await
        .map_err(database)?;
        tx.commit().await.map_err(database)
    }
}
async fn run(
    backend: Arc<FactoryBackend>,
    home: Option<PathBuf>,
    downloads: Arc<crate::source_downloads::SourceDownloads>,
    mut feed: ironloom_storage::postgres::changes::ChangeSubscription,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let mut active = BTreeMap::<OperatorId, Active>::new();
    let mut retired = Ok(());
    let result = async {
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            let bindings = backend.native_bindings().await?;
            for binding in bindings {
                if *stop.borrow() {
                    return Ok(());
                }
                if active
                    .get(&binding.operator_id)
                    .is_some_and(|old| old.generation == binding.generation)
                {
                    continue;
                }
                if let Some(old) = active.remove(&binding.operator_id) {
                    old.stop.send_replace(true);
                    let joined = old
                        .task
                        .await
                        .map_err(|_| ServiceError::Unavailable)
                        .and_then(|result| result);
                    if retired.is_ok() {
                        retired = joined;
                    }
                }
                if !binding.enabled
                    || backend
                        .store
                        .node_enrollment(&binding.node_id)
                        .await
                        .map_err(database)?
                        .is_none()
                {
                    continue;
                }
                let (cancel, receiver) = watch::channel(false);
                let service = backend.clone();
                let selected_home = home.clone();
                let downloads = downloads.clone();
                let original = binding.clone();
                let task =
                    tokio::spawn(
                        async move {
                            drive(service, original, selected_home, downloads, receiver).await
                        }
                        .in_current_span()
                        .with_current_subscriber(),
                    );
                active.insert(
                    binding.operator_id,
                    Active {
                        generation: binding.generation,
                        stop: cancel,
                        task,
                    },
                );
            }
            tokio::select! {
                _=stop.changed()=>return Ok(()),
                event=feed.next()=>{event.map_err(database)?;},
            }
        }
    }
    .await;
    for original in active.values() {
        original.stop.send_replace(true);
    }
    let mut cleanup = Ok(());
    for (_, original) in active {
        let joined = original
            .task
            .await
            .map_err(|_| ServiceError::Unavailable)
            .and_then(|value| value);
        if cleanup.is_ok() {
            cleanup = joined;
        }
    }
    result.and(retired).and(cleanup)
}
async fn drive(
    backend: Arc<FactoryBackend>,
    binding: NativeConnectionRecord,
    home: Option<PathBuf>,
    downloads: Arc<crate::source_downloads::SourceDownloads>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    if *stop.borrow() {
        return Ok(());
    }
    // Register logout/session changes before snapshotting the exact captured session deadline.
    let mut sessions = backend
        .store
        .subscribe_current_changes(ChangeScope::Operator(binding.operator_id.clone()))
        .await
        .map_err(database)?;
    let started = tokio::time::Instant::now();
    let remaining = backend
        .store
        .session_valid_for(&binding.session.session_id, &binding.operator_id)
        .await
        .map_err(database)?
        .ok_or(ServiceError::Unavailable)?;
    let deadline = started
        .checked_add(remaining)
        .ok_or(ServiceError::Unavailable)?;
    if !backend.native_binding_current(&binding).await? {
        return Err(ServiceError::Unavailable);
    }
    let (work_stop, receiver) = watch::channel(*stop.borrow());
    let work = drive_original(backend.clone(), binding.clone(), home, downloads, receiver);
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = stop.changed() => {
                work_stop.send_replace(true);
                return work.await;
            },
            _ = tokio::time::sleep_until(deadline) => {
                work_stop.send_replace(true);
                work.await?;
                return Err(ServiceError::Unavailable);
            },
            changed = sessions.next() => {
                let current = async {
                    changed.map_err(database)?;
                    backend.native_binding_current(&binding).await
                };
                tokio::pin!(current);
                let valid = tokio::select! {
                    result = &mut work => return result,
                    _ = stop.changed() => false,
                    _ = tokio::time::sleep_until(deadline) => false,
                    result = &mut current => result.unwrap_or(false),
                };
                if !valid {
                    work_stop.send_replace(true);
                    work.await?;
                    return Err(ServiceError::Unavailable);
                }
            }
        }
    }
}
async fn drive_original(
    backend: Arc<FactoryBackend>,
    binding: NativeConnectionRecord,
    home: Option<PathBuf>,
    downloads: Arc<crate::source_downloads::SourceDownloads>,
    mut stop: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let mut owns_original = false;
    let result = async {
    if *stop.borrow() {
        return Ok(());
    }
    let home = home.ok_or(ServiceError::Unavailable)?;
    // Enrollment metadata is provisioned explicitly; relay imports cannot enroll an arbitrary node.
    if backend
        .store
        .node_enrollment(&binding.node_id)
        .await
        .map_err(database)?
        .is_none()
    {
        return Err(ServiceError::Unavailable);
    }
    let control = NativeControl::new(Arc::new(StoppedRegistration {
        backend: backend.clone(),
        stop: stop.clone(),
    }))
    .map_err(enrollment_error)?;
    let mut enrollment = match &binding.state.enrollment {
        Some(current) => { owns_original = true; current.clone() },
        None => {
            let registration = binding
                .registration_id
                .clone()
                .ok_or(ServiceError::Unavailable)?;
            backend
                .admit_native_enrollment(registration.clone(), binding.generation)
                .await
                .map_err(enrollment_error)?;
            owns_original = true;
            control
                .enroll(
                    &backend.native_target()?,
                    InstallationId::new(backend.installation.as_str())
                        .map_err(|_| ServiceError::Unavailable)?,
                    registration,
                    binding.generation,
                    binding.node_id.as_str(),
                )
                .await
                .map_err(enrollment_error)?
        }
    };
    let mut reconnect_attempt = 0_u32;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let remaining = backend
            .native_control_remaining(&enrollment)
            .await
            .map_err(enrollment_error)?;
        // Short-lived tokens retain their actual expiry rather than creating a zero-delay retry loop.
        let refresh_after = remaining
            .checked_sub(CONTROL_REFRESH_MARGIN)
            .filter(|v| !v.is_zero())
            .unwrap_or(remaining);
        let refresh_deadline = tokio::time::Instant::now().checked_add(refresh_after)
            .ok_or(ServiceError::Unavailable)?;
        let runtime = Arc::new(crate::native::NativeRuntime::new(
            backend.store.clone(),
            backend.clone(),
            enrollment.clone(),
            binding.session.clone(),
            home.clone(),
            backend.infrastructure.projects_root.clone(),
        )?);
        let socket = runtime
            .socket(downloads.clone(), binding.node_id.as_str().to_owned())
            .map_err(relay_error)?;
        let (socket_stop, receiver) = watch::channel(false);
        let connection = socket.connect(enrollment.clone(), receiver);
        tokio::pin!(connection);
        tokio::select! {
            result=&mut connection=>match result {
                Err(RelayError::ConnectionLost { connected_for }) => {
                    if *stop.borrow() { return Ok(()); }
                    if !backend.native_binding_current(&binding).await? { return Err(ServiceError::Unavailable); }
                    if connected_for >= RECONNECT_RESET_AFTER { reconnect_attempt = 0; }
                    let jitter = u64::try_from(uuid::Uuid::new_v4().as_u128() % u128::from(JITTER_MIN + 1))
                        .map_err(|_| ServiceError::Unavailable)?;
                    let delay = reconnect_delay(reconnect_attempt, jitter);
                    #[cfg(test)]
                    let delay = backend.native_test_reconnect_delay.unwrap_or(delay);
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    if !wait_reconnect(&mut stop, delay, refresh_deadline).await { return Ok(()); }
                    if tokio::time::Instant::now() >= refresh_deadline {
                        enrollment = control.refresh(enrollment).await.map_err(enrollment_error)?;
                    }
                },
                other => return other.map_err(relay_error),
            },
            _=stop.changed()=>{socket_stop.send_replace(true);return connection.await.map_err(relay_error);},
            _=tokio::time::sleep(refresh_after)=>{
                socket_stop.send_replace(true);connection.await.map_err(relay_error)?;
                if *stop.borrow() {return Ok(());}
                enrollment=control.refresh(enrollment).await.map_err(enrollment_error)?;
            }
        }
    }
    }.await;
    // A losing contender never labels another coordinator's confirmed connection as failed.
    if result.is_err() && owns_original {
        backend.native_failed(&binding).await?;
    }
    result
}

fn reconnect_delay(attempt: u32, jitter: u64) -> Duration {
    let backoff = RECONNECT_INITIAL
        .saturating_mul(2_u32.saturating_pow(attempt))
        .min(RECONNECT_CAP);
    let millis = u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(millis.saturating_mul(JITTER_MIN + jitter.min(JITTER_MIN)) / JITTER_SCALE)
}
async fn wait_reconnect(
    stop: &mut watch::Receiver<bool>,
    delay: Duration,
    refresh_deadline: tokio::time::Instant,
) -> bool {
    if *stop.borrow() {
        return false;
    }
    let reconnect = tokio::time::Instant::now()
        .checked_add(delay)
        .unwrap_or(refresh_deadline);
    tokio::select! {
        biased;
        _ = stop.changed() => false,
        _ = tokio::time::sleep_until(reconnect.min(refresh_deadline)) => !*stop.borrow(),
    }
}
fn enrollment_error(_: EnrollmentError) -> ServiceError {
    ServiceError::Unavailable
}
fn relay_error(_: RelayError) -> ServiceError {
    ServiceError::Unavailable
}

// Stop can reject a new send after asynchronous authorization, but never discards a confirmed
// original response. The existing callback alone decides whether that receipt is still current.
struct StoppedRegistration {
    backend: Arc<FactoryBackend>,
    stop: watch::Receiver<bool>,
}
impl RegistrationStore for StoppedRegistration {
    fn account_request(
        &self,
        registration: CredentialId,
        generation: Counter,
        request: reqwest::RequestBuilder,
        recover: bool,
    ) -> BoxFuture<'_, Result<reqwest::RequestBuilder, EnrollmentError>> {
        Box::pin(async move {
            if *self.stop.borrow() {
                return Err(EnrollmentError::Unavailable);
            }
            let request = self
                .backend
                .native_account_request(registration, generation, request, recover)
                .await?;
            if *self.stop.borrow() {
                return Err(EnrollmentError::Unavailable);
            }
            Ok(request)
        })
    }
    fn control_request(
        &self,
        enrollment: NativeEnrollment,
        request: reqwest::RequestBuilder,
    ) -> BoxFuture<'_, Result<reqwest::RequestBuilder, EnrollmentError>> {
        Box::pin(async move {
            if *self.stop.borrow() {
                return Err(EnrollmentError::Unavailable);
            }
            let request = self
                .backend
                .native_control_request(enrollment, request)
                .await?;
            if *self.stop.borrow() {
                return Err(EnrollmentError::Unavailable);
            }
            Ok(request)
        })
    }
    fn commit(
        &self,
        registration: CredentialId,
        generation: Counter,
        response: Registration,
    ) -> BoxFuture<'_, Result<NativeEnrollment, EnrollmentError>> {
        Box::pin(
            self.backend
                .native_registration_commit(registration, generation, response),
        )
    }
}

#[cfg(test)]
mod tests;
