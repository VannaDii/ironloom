//! One finite bootstrap observer per exact managed owner; external actions never retry.
use super::*;
use ironloom_storage::managed::{ManagedProbe, ManagedProbeStatus};
use sha2::{Digest, Sha256};
use std::future::Future;

fn binding(
    url: &str,
    token: Option<&str>,
    process: &ManagedProcess,
) -> Result<String, DependencyError> {
    let original = serde_json::to_vec(&(url, token, process)).map_err(|_| DependencyError)?;
    Ok(hex::encode(Sha256::digest(original)))
}
async fn original(
    state: &ManagedState,
    service: ManagedService,
    material: &ManagedMaterial,
) -> Result<ManagedProcess, DependencyError> {
    let saved = state.process(service)?.ok_or(DependencyError)?;
    if saved.generation != material.generation
        || process::identity(saved.pid).await?.as_ref() != Some(&saved.identity)
    {
        return Err(DependencyError);
    }
    Ok(saved)
}
async fn require_original(expected: &ManagedProcess) -> Result<(), DependencyError> {
    if process::identity(expected.pid).await?.as_ref() != Some(&expected.identity) {
        return Err(DependencyError);
    }
    Ok(())
}
enum ProbeFailure {
    External,
    OriginalLost,
}
async fn observe<T, F, Fut>(
    mut probe: ManagedProbe,
    mut action: F,
) -> Result<(T, ManagedProbe), DependencyError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ProbeFailure>>,
{
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, action()).await {
            Ok(Ok(value)) => {
                probe.observe(ManagedProbeStatus::Ready, START_TIMEOUT)?;
                return Ok((value, probe));
            }
            Ok(Err(ProbeFailure::OriginalLost)) => {
                probe.observe(ManagedProbeStatus::Unavailable, Duration::ZERO)?;
                return Err(DependencyError);
            }
            Ok(Err(ProbeFailure::External)) => {
                probe.observe(ManagedProbeStatus::Unavailable, POLL_INTERVAL)?;
                if tokio::time::Instant::now() + POLL_INTERVAL >= deadline {
                    return Err(DependencyError);
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(_) => {
                probe.observe(ManagedProbeStatus::Unavailable, Duration::ZERO)?;
                return Err(DependencyError);
            }
        }
    }
}
pub(super) async fn database(
    state: &ManagedState,
    material: &ManagedMaterial,
    url: &str,
) -> Result<(ManagedDatabase, Option<ManagedProbe>), DependencyError> {
    let expected = original(state, ManagedService::Postgres, material).await?;
    if !state.is_owner() {
        let database = connect_database(url).await?;
        require_original(&expected).await?;
        return Ok((database, None));
    }
    let probe = state.begin_probe(ManagedService::Postgres, &binding(url, None, &expected)?)?;
    let (database, probe) = observe(probe, || async {
        require_original(&expected)
            .await
            .map_err(|_| ProbeFailure::OriginalLost)?;
        let database = ManagedDatabase::connect_primary(url)
            .await
            .map_err(|_| ProbeFailure::External)?;
        require_original(&expected)
            .await
            .map_err(|_| ProbeFailure::OriginalLost)?;
        Ok(database)
    })
    .await?;
    Ok((database, Some(probe)))
}
pub(super) async fn openfga(
    state: &ManagedState,
    material: &ManagedMaterial,
    url: &str,
    already_ready: bool,
) -> Result<Option<ManagedProbe>, DependencyError> {
    let expected = original(state, ManagedService::OpenFga, material).await?;
    if !state.is_owner() {
        // The one authenticated action was performed at the existing startup boundary.
        return if already_ready {
            Ok(None)
        } else {
            Err(DependencyError)
        };
    }
    let probe = state.begin_probe(
        ManagedService::OpenFga,
        &binding(url, Some(&material.openfga_token), &expected)?,
    )?;
    let (_, probe) = observe(probe, || async {
        require_original(&expected)
            .await
            .map_err(|_| ProbeFailure::OriginalLost)?;
        if !fga_ready(url, Some(&material.openfga_token)).await {
            return Err(ProbeFailure::External);
        }
        require_original(&expected)
            .await
            .map_err(|_| ProbeFailure::OriginalLost)
    })
    .await?;
    Ok(Some(probe))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    fn fixture(root: &Path) -> ManagedState {
        let state = ManagedState::open(root, &[23; 32], true).unwrap();
        state
            .initialize_material(&ManagedMaterial {
                generation: "scripted-bootstrap".into(),
                database_root: None,
                external_database_url: None,
                external_fga_datastore: None,
                postgres_port: Some(15432),
                openfga_port: Some(18080),
                postgres_password: "fixture-admin".into(),
                application_password: "fixture-app".into(),
                openfga_password: "fixture-store".into(),
                openfga_token: "fixture-token".into(),
            })
            .unwrap();
        state
    }
    #[tokio::test]
    async fn one_scripted_owner_retries_and_multiple_viewers_only_read_the_persisted_result() {
        let root = tempfile::tempdir().unwrap();
        let state = fixture(root.path());
        let process = ManagedProcess {
            generation: "scripted-bootstrap".into(),
            pid: 1,
            identity: "scripted-original".into(),
        };
        let key = binding("http://127.0.0.1:18080", Some("fixture-token"), &process).unwrap();
        let probe = state.begin_probe(ManagedService::OpenFga, &key).unwrap();
        let mut first = probe.subscribe();
        let mut second = probe.subscribe();
        let attempts = Arc::new(AtomicUsize::new(0));
        let calls = attempts.clone();
        let (value, probe) = observe(probe, || {
            let attempt = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Err(ProbeFailure::External)
                } else {
                    Ok("ready")
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(value, "ready");
        first.changed().await.unwrap();
        second.changed().await.unwrap();
        assert_eq!(*first.borrow(), *second.borrow());
        assert_eq!(probe.current(), *first.borrow());
        assert_eq!(probe.current().sequence, 3);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            state
                .probe_observation(ManagedService::OpenFga, &key)
                .unwrap(),
            Some(probe.current())
        );
    }
    #[test]
    fn binding_covers_exact_authentication_generation_and_original_process() {
        let mut process = ManagedProcess {
            generation: "original".into(),
            pid: 42,
            identity: "boot:start".into(),
        };
        let original = binding("http://127.0.0.1:18080", Some("first-secret"), &process).unwrap();
        assert_ne!(
            original,
            binding("http://127.0.0.1:18080", Some("second-secret"), &process).unwrap()
        );
        assert_ne!(
            original,
            binding("http://127.0.0.1:18081", Some("first-secret"), &process).unwrap()
        );
        process.identity = "boot:replacement".into();
        assert_ne!(
            original,
            binding("http://127.0.0.1:18080", Some("first-secret"), &process).unwrap()
        );
        assert!(!original.contains("secret"));
    }
    #[tokio::test]
    async fn original_child_exit_cannot_be_adopted_as_current_readiness() {
        let root = tempfile::tempdir().unwrap();
        let state = fixture(root.path());
        let material = state.material().unwrap().unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        record_child(&state, ManagedService::OpenFga, &material, &child)
            .await
            .unwrap();
        let saved = original(&state, ManagedService::OpenFga, &material)
            .await
            .unwrap();
        drop(child.stdin.take());
        child.wait().await.unwrap();
        let key = binding("http://127.0.0.1:18080", Some("fixture-token"), &saved).unwrap();
        let probe = state.begin_probe(ManagedService::OpenFga, &key).unwrap();
        let mut viewer = probe.subscribe();
        let calls = AtomicUsize::new(0);
        let result = observe(probe, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            require_original(&saved)
                .await
                .map_err(|_| ProbeFailure::OriginalLost)
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "proven child loss cannot recover through another probe"
        );
        viewer.changed().await.unwrap();
        let outcome = viewer.borrow_and_update();
        assert_eq!(outcome.status, ManagedProbeStatus::Unavailable);
        assert!(!outcome.within_freshness_window());
        assert!(require_original(&saved).await.is_err());
        assert!(
            original(&state, ManagedService::OpenFga, &material)
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    #[tokio::test]
    async fn caller_loss_leaves_the_original_observation_and_next_owner_fences_it() {
        let root = tempfile::tempdir().unwrap();
        let state = ManagedState::open(root.path(), &[29; 32], true).unwrap();
        state
            .initialize_material(&ManagedMaterial {
                generation: "canceled-original".into(),
                database_root: None,
                external_database_url: None,
                external_fga_datastore: None,
                postgres_port: Some(15432),
                openfga_port: Some(18080),
                postgres_password: "fixture-admin".into(),
                application_password: "fixture-app".into(),
                openfga_password: "fixture-store".into(),
                openfga_token: "fixture-api".into(),
            })
            .unwrap();
        let process = ManagedProcess {
            generation: "canceled-original".into(),
            pid: 1,
            identity: "scripted-original".into(),
        };
        let key = binding("http://127.0.0.1:18080", Some("fixture-api"), &process).unwrap();
        let probe = state.begin_probe(ManagedService::OpenFga, &key).unwrap();
        let mut reader = probe.subscribe();
        let task = tokio::spawn(observe(probe, || async {
            Err::<(), _>(ProbeFailure::External)
        }));
        reader.changed().await.unwrap();
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        let saved = state
            .probe_observation(ManagedService::OpenFga, &key)
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, ManagedProbeStatus::Unavailable);
        let replacement = state.begin_probe(ManagedService::OpenFga, &key).unwrap();
        assert_eq!(replacement.current().fence, saved.fence + 1);
        assert_eq!(replacement.current().sequence, saved.sequence + 1);
        assert_eq!(replacement.current().status, ManagedProbeStatus::Checking);
    }
}
