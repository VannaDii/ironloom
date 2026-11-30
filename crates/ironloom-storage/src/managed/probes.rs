//! Durable bounded bootstrap observations under the existing private managed owner.
use super::*;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

const POSTGRES_PROBE: &str = "postgres.probe";
const OPENFGA_PROBE: &str = "openfga.probe";

/// A probe result is operational information, never service lifecycle authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedProbeStatus {
    /// No observation by the current fenced owner yet.
    Checking,
    /// The exact authenticated readiness action succeeded.
    Ready,
    /// The last exact authenticated readiness action failed.
    Unavailable,
}
/// Current persisted observation; recovered or expired values are historical only.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedProbeSnapshot {
    /// Original managed material generation.
    pub generation: String,
    /// Monotonic owner attempt fence, retained across restarts.
    pub fence: u64,
    /// Monotonic observation cursor, retained across owner attempts.
    pub sequence: u64,
    /// Unix milliseconds at the original observation.
    pub observed_at_ms: u64,
    /// Unix milliseconds after which the observation is historical.
    pub valid_until_ms: u64,
    /// Observed operational result, not permission to mutate a service.
    pub status: ManagedProbeStatus,
}
impl ManagedProbeSnapshot {
    /// Temporal freshness only; a recovered record is not confirmation by its current owner.
    pub fn within_freshness_window(&self) -> bool {
        now_ms().is_ok_and(|now| now >= self.observed_at_ms && now < self.valid_until_ms)
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    binding: String,
    snapshot: ManagedProbeSnapshot,
}
/// One locally exclusive bootstrap observer retaining the original managed owner lock.
/// Only the owner writes observations; subscribers never execute probe actions.
pub struct ManagedProbe {
    root: PathBuf,
    service: ManagedService,
    _owner: File,
    active: Arc<Mutex<BTreeMap<ManagedService, u64>>>,
    record: Record,
    updates: watch::Sender<ManagedProbeSnapshot>,
    failed: bool,
}
impl ManagedState {
    /// Starts one exact-bound bootstrap observation cycle under startup serialization.
    /// Binding is an opaque digest of the complete selected endpoint/authentication inputs.
    pub fn begin_probe(
        &self,
        service: ManagedService,
        binding: &str,
    ) -> Result<ManagedProbe, ManagedError> {
        if self.control.is_none()
            || binding.len() != 64
            || !binding.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ManagedError);
        }
        let owner = self
            .owner
            .as_ref()
            .ok_or(ManagedError)?
            .try_clone()
            .map_err(|_| ManagedError)?;
        let material = self.material()?.ok_or(ManagedError)?;
        let mut active = self.probes.lock().map_err(|_| ManagedError)?;
        if active.contains_key(&service) {
            return Err(ManagedError);
        }
        let previous = read_record(&self.root, service)?;
        if previous
            .as_ref()
            .is_some_and(|value| value.snapshot.generation != material.generation)
        {
            return Err(ManagedError);
        }
        let fence = previous
            .as_ref()
            .map_or(0, |r| r.snapshot.fence)
            .checked_add(1)
            .ok_or(ManagedError)?;
        let sequence = previous
            .as_ref()
            .map_or(0, |r| r.snapshot.sequence)
            .checked_add(1)
            .ok_or(ManagedError)?;
        let now = now_ms()?;
        let snapshot = ManagedProbeSnapshot {
            generation: material.generation,
            fence,
            sequence,
            observed_at_ms: now,
            valid_until_ms: now,
            status: ManagedProbeStatus::Checking,
        };
        let record = Record {
            binding: binding.into(),
            snapshot: snapshot.clone(),
        };
        // Publish under the same critical section as cursor derivation. No handle
        // exists on failure, so its Drop cannot remove a later attempt's owner.
        write_record(&self.root, service, &record)?;
        active.insert(service, fence);
        let (updates, _) = watch::channel(snapshot);
        drop(active);
        Ok(ManagedProbe {
            root: self.root.clone(),
            service,
            _owner: owner,
            active: self.probes.clone(),
            record,
            updates,
            failed: false,
        })
    }
    /// Reads durable historical state without granting freshness or monitor ownership.
    pub fn probe_observation(
        &self,
        service: ManagedService,
        binding: &str,
    ) -> Result<Option<ManagedProbeSnapshot>, ManagedError> {
        let generation = self.material()?.ok_or(ManagedError)?.generation;
        Ok(read_record(&self.root, service)?
            .filter(|r| r.binding == binding && r.snapshot.generation == generation)
            .map(|r| r.snapshot))
    }
}
impl ManagedProbe {
    /// Returns the original service selected for this observer.
    pub fn service(&self) -> ManagedService {
        self.service
    }
    /// Reads this owner's current persisted observation without another readiness action.
    pub fn current(&self) -> ManagedProbeSnapshot {
        self.updates.borrow().clone()
    }
    /// Subscribes to persisted current observations; coalescing retains the actual cursor.
    pub fn subscribe(&self) -> watch::Receiver<ManagedProbeSnapshot> {
        self.updates.subscribe()
    }
    /// Publishes one actual probe outcome durably before notifying local readers.
    pub fn observe(
        &mut self,
        status: ManagedProbeStatus,
        freshness: Duration,
    ) -> Result<(), ManagedError> {
        if self.failed {
            return Err(ManagedError);
        }
        let active = self.active.lock().map_err(|_| ManagedError)?;
        if active.get(&self.service) != Some(&self.record.snapshot.fence) {
            return Err(ManagedError);
        }
        let stored = read_record(&self.root, self.service)?.ok_or(ManagedError)?;
        if stored.binding != self.record.binding || stored.snapshot != self.record.snapshot {
            return Err(ManagedError);
        }
        let now = now_ms()?;
        self.record.snapshot.sequence = self
            .record
            .snapshot
            .sequence
            .checked_add(1)
            .ok_or(ManagedError)?;
        self.record.snapshot.observed_at_ms = now;
        self.record.snapshot.valid_until_ms = now
            .checked_add(freshness.as_millis().try_into().map_err(|_| ManagedError)?)
            .ok_or(ManagedError)?;
        self.record.snapshot.status = status;
        if self.write().is_err() {
            self.failed = true;
            return Err(ManagedError);
        }
        self.updates.send_replace(self.record.snapshot.clone());
        Ok(())
    }
    fn write(&self) -> Result<(), ManagedError> {
        write_record(&self.root, self.service, &self.record)
    }
}
fn write_record(root: &Path, service: ManagedService, record: &Record) -> Result<(), ManagedError> {
    let temporary = root.join(format!("probe-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = new_private_file(&temporary)?;
        serde_json::to_writer(&mut file, record).map_err(|_| ManagedError)?;
        file.sync_all().map_err(|_| ManagedError)?;
        fs::rename(&temporary, root.join(filename(service))).map_err(|_| ManagedError)?;
        File::open(root)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| ManagedError)
    })();
    let _ = fs::remove_file(temporary);
    result
}

impl Drop for ManagedProbe {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock()
            && active.get(&self.service) == Some(&self.record.snapshot.fence)
        {
            active.remove(&self.service);
        }
    }
}
fn filename(service: ManagedService) -> &'static str {
    match service {
        ManagedService::Postgres => POSTGRES_PROBE,
        ManagedService::OpenFga => OPENFGA_PROBE,
    }
}
fn read_record(root: &Path, service: ManagedService) -> Result<Option<Record>, ManagedError> {
    let path = root.join(filename(service));
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ManagedError),
        Ok(_) => {}
    }
    let file = existing_private_file(&path)?;
    serde_json::from_reader(file.take(MAX_RECORD_BYTES))
        .map(Some)
        .map_err(|_| ManagedError)
}
fn now_ms() -> Result<u64, ManagedError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ManagedError)?
        .as_millis()
        .try_into()
        .map_err(|_| ManagedError)
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    fn owner(root: &Path) -> ManagedState {
        let state = ManagedState::open(root, &[19; 32], true).unwrap();
        state
            .initialize_material(&ManagedMaterial {
                generation: "original-generation".into(),
                database_root: None,
                external_database_url: None,
                external_fga_datastore: None,
                postgres_port: Some(15432),
                openfga_port: Some(18080),
                postgres_password: "original-admin".into(),
                application_password: "original-app".into(),
                openfga_password: "original-datastore".into(),
                openfga_token: "original-api".into(),
            })
            .unwrap();
        state
    }
    #[tokio::test]
    async fn one_owner_publishes_durable_current_state_before_subscriber_wakes() {
        let root = tempfile::tempdir().unwrap();
        let state = owner(root.path());
        let mut probe = state.begin_probe(ManagedService::Postgres, FIRST).unwrap();
        assert!(state.begin_probe(ManagedService::Postgres, FIRST).is_err());
        let mut viewer = probe.subscribe();
        assert_eq!(viewer.borrow().status, ManagedProbeStatus::Checking);
        probe
            .observe(ManagedProbeStatus::Ready, Duration::from_secs(30))
            .unwrap();
        viewer.changed().await.unwrap();
        let snapshot = viewer.borrow_and_update().clone();
        assert_eq!(
            state
                .probe_observation(ManagedService::Postgres, FIRST)
                .unwrap(),
            Some(snapshot.clone())
        );
        assert_eq!(snapshot.sequence, 2);
        assert!(snapshot.within_freshness_window());
        assert!(
            state
                .probe_observation(ManagedService::Postgres, SECOND)
                .unwrap()
                .is_none()
        );
        probe
            .observe(ManagedProbeStatus::Unavailable, Duration::ZERO)
            .unwrap();
        assert!(!probe.current().within_freshness_window());
    }
    #[test]
    fn concurrent_attempts_never_reuse_or_regress_committed_fences() {
        use std::sync::{
            Barrier,
            atomic::{AtomicU64, Ordering},
        };
        const THREADS: usize = 4;
        const ROUNDS: usize = 64;
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(owner(root.path()));
        let barrier = Arc::new(Barrier::new(THREADS));
        let admitted = Arc::new(AtomicU64::new(0));
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let state = state.clone();
                let barrier = barrier.clone();
                let admitted = admitted.clone();
                scope.spawn(move || {
                    for _ in 0..ROUNDS {
                        barrier.wait();
                        if let Ok(probe) = state.begin_probe(ManagedService::Postgres, FIRST) {
                            admitted.fetch_add(1, Ordering::SeqCst);
                            drop(probe);
                        }
                        barrier.wait();
                    }
                });
            }
        });
        let saved = state
            .probe_observation(ManagedService::Postgres, FIRST)
            .unwrap()
            .unwrap();
        assert!(admitted.load(Ordering::SeqCst) >= ROUNDS as u64);
        assert_eq!(saved.fence, admitted.load(Ordering::SeqCst));
        assert_eq!(saved.sequence, saved.fence);
    }
    #[test]
    fn crash_recovery_fences_old_ready_and_retains_the_monotonic_cursor() {
        let root = tempfile::tempdir().unwrap();
        let mut state = owner(root.path());
        let mut first = state.begin_probe(ManagedService::Postgres, FIRST).unwrap();
        first
            .observe(ManagedProbeStatus::Ready, Duration::from_secs(30))
            .unwrap();
        let old = first.current();
        state.ready();
        drop(state);
        let mut attached = ManagedState::open(root.path(), &[19; 32], false).unwrap();
        assert!(
            !attached.is_owner(),
            "the observer retains the original owner lock"
        );
        assert!(
            attached
                .begin_probe(ManagedService::Postgres, FIRST)
                .is_err()
        );
        attached.ready();
        drop(attached);
        drop(first);
        let recovered = ManagedState::open(root.path(), &[19; 32], false).unwrap();
        assert_eq!(
            recovered
                .probe_observation(ManagedService::Postgres, FIRST)
                .unwrap(),
            Some(old.clone())
        );
        let current = recovered
            .begin_probe(ManagedService::Postgres, FIRST)
            .unwrap();
        assert_eq!(current.current().fence, old.fence + 1);
        assert_eq!(current.current().sequence, old.sequence + 1);
        assert_eq!(current.current().status, ManagedProbeStatus::Checking);
        assert!(
            !current.current().within_freshness_window(),
            "recovered Ready is not a new observation"
        );
    }
    #[test]
    fn exact_binding_change_preserves_fence_and_rejects_corrupt_or_symlinked_state() {
        let root = tempfile::tempdir().unwrap();
        let state = owner(root.path());
        let first = state.begin_probe(ManagedService::OpenFga, FIRST).unwrap();
        let fence = first.current().fence;
        drop(first);
        let next = state.begin_probe(ManagedService::OpenFga, SECOND).unwrap();
        assert_eq!(next.current().fence, fence + 1);
        drop(next);
        let path = root.path().join(DIRECTORY).join(OPENFGA_PROBE);
        fs::write(&path, b"partial").unwrap();
        assert!(state.begin_probe(ManagedService::OpenFga, SECOND).is_err());
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(root.path().join("missing"), path).unwrap();
            assert!(state.begin_probe(ManagedService::OpenFga, SECOND).is_err());
        }
    }
}
