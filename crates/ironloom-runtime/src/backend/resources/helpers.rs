//! Original owned helper startup; durable identity precedes explicit pinned-executable release.
use super::state::{HelperIdentity, HelperPhase, HelperProcess};
use super::*;
use ironloom_models::engines::runtime::{HelperLaunch, OwnedHelper};
use ironloom_workers::process::{self, Identity};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    process::Stdio,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HASH_BUFFER_BYTES: usize = 8192;
const OUTPUT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Explicit trusted driver and service-guard executable selection, never obtained from a browser.
#[derive(Clone)]
pub struct EngineHelperPolicy {
    engine: EngineIdentity,
    executable: PathBuf,
    sha256: [u8; 32],
    guard: PathBuf,
}
impl EngineHelperPolicy {
    /// Constructs inert explicit pins; opening/hash checks occur only during authorized startup.
    pub fn new(
        engine: EngineIdentity,
        executable: PathBuf,
        sha256: [u8; 32],
        guard: PathBuf,
    ) -> Result<Self, ServiceError> {
        if !executable.is_absolute() || !guard.is_absolute() {
            return Err(ServiceError::Unavailable);
        }
        Ok(Self {
            engine,
            executable,
            sha256,
            guard,
        })
    }
}

impl FactoryBackend {
    /// Owns startup after caller loss, recording original intent and kernel identity before release.
    /// Only the original admitted driver may supply this command; no arbitrary execution API exists.
    pub async fn spawn_engine_helper(
        self: Arc<Self>,
        binding: EngineRequestBinding,
        admission: EngineLoadAdmission,
        policy: EngineHelperPolicy,
        launch: HelperLaunch,
    ) -> Result<OwnedHelper, ServiceError> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = self
                .start_engine_helper(&binding, &admission, &policy, launch)
                .await;
            if let Err(Ok(mut helper)) = sender.send(result) {
                let identity = self
                    .helper_snapshot(&admission, &helper.process_id)
                    .await
                    .ok()
                    .and_then(|helper| helper.child)
                    .and_then(|identity| observed_identity(&identity).ok());
                let stopped = stop_unreceived_helper(&mut helper.child, identity.as_ref()).await;
                if stopped {
                    let _ = self
                        .engine_helper_stopped(&admission, &helper.process_id)
                        .await;
                } else {
                    let _ = self.engine_uncertain(&admission).await;
                }
            }
        });
        receiver.await.map_err(|_| ServiceError::Unavailable)?
    }

    async fn start_engine_helper(
        &self,
        binding: &EngineRequestBinding,
        admission: &EngineLoadAdmission,
        policy: &EngineHelperPolicy,
        launch: HelperLaunch,
    ) -> Result<OwnedHelper, ServiceError> {
        if binding.load.selection.engine.as_ref() != Some(&policy.engine)
            || launch.command.as_std().get_program() != policy.executable.as_os_str()
        {
            return Err(ServiceError::Conflict);
        }
        let artifact = self.engine_artifact(binding).await?;
        if launch.command.as_std().get_current_dir() != Some(artifact.root.as_path()) {
            return Err(ServiceError::Conflict);
        }
        if self.engine_load_owned(binding, admission).await? != admission.resident_id {
            return Err(ServiceError::Conflict);
        }
        let executable = pinned_file(&policy.executable, &policy.sha256).await?;
        let guard = File::open(&policy.guard).map_err(|_| ServiceError::Unavailable)?;
        if !guard
            .metadata()
            .map_err(|_| ServiceError::Unavailable)?
            .is_file()
        {
            return Err(ServiceError::Unavailable);
        }
        let key = std::fs::symlink_metadata(&launch.credential_file)
            .map_err(|_| ServiceError::Unavailable)?;
        if !key.is_file() || key.mode() & 0o777 != 0o600 || key.nlink() != 1 {
            return Err(ServiceError::Unavailable);
        }
        let original =
            process::identity(std::process::id()).map_err(|_| ServiceError::Unavailable)?;
        let id = actor(&uuid::Uuid::new_v4().to_string())?;
        let args = launch
            .command
            .as_std()
            .get_args()
            .map(|value| {
                value
                    .to_str()
                    .map(str::to_owned)
                    .ok_or(ServiceError::Unavailable)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let environment = launch
            .command
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                Ok((
                    key.to_str().ok_or(ServiceError::Unavailable)?.to_owned(),
                    value
                        .map(|value| {
                            value
                                .to_str()
                                .map(str::to_owned)
                                .ok_or(ServiceError::Unavailable)
                        })
                        .transpose()?,
                ))
            })
            .collect::<Result<Vec<_>, ServiceError>>()?;
        let fingerprint = actor(&hex::encode(Sha256::digest(
            serde_json::to_vec(&(
                &policy.engine,
                &policy.executable,
                hex::encode(policy.sha256),
                &args,
                &environment,
                &artifact.root,
                launch.endpoint.as_str(),
                &launch.credential_file,
            ))
            .map_err(|_| ServiceError::Unavailable)?,
        )))?;
        let process = HelperProcess {
            id: id.clone(),
            parent: stored_identity(&original),
            child: None,
            executable: policy.executable.clone(),
            sha256: actor(&hex::encode(policy.sha256))?,
            launch_hash: fingerprint,
            endpoint: launch.endpoint.to_string(),
            credential_file: launch.credential_file.clone(),
            phase: HelperPhase::Intent,
        };
        self.helper_intent(admission, process).await?;
        let parent = std::process::id();
        let mut command =
            tokio::process::Command::new(format!("/proc/{parent}/fd/{}", guard.as_raw_fd()));
        command
            .arg(ironloom_core::SANDBOX_RELEASE_EXEC)
            .arg(parent.to_string())
            .arg(format!("/proc/{parent}/fd/{}", executable.as_raw_fd()))
            .args(args)
            .env_clear()
            .current_dir(&artifact.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in environment {
            if let Some(value) = value {
                command.env(key, value);
            }
        }
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                self.helper_aborted(admission, &id).await?;
                return Err(ServiceError::Unavailable);
            }
        };
        let identity = child
            .id()
            .and_then(|pid| process::child_identity(pid, &original).ok());
        let started = if let Some(identity) = &identity {
            self.helper_started(admission, &id, identity).await
        } else {
            Err(ServiceError::Unavailable)
        };
        let released = async {
            started?;
            self.engine_load_owned(binding, admission).await?;
            let mut input = child.stdin.take().ok_or(ServiceError::Unavailable)?;
            input
                .write_all(b"r")
                .await
                .map_err(|_| ServiceError::Unavailable)?;
            input
                .shutdown()
                .await
                .map_err(|_| ServiceError::Unavailable)
        }
        .await;
        if let Err(error) = released {
            let drained = stop_unreceived_helper(&mut child, identity.as_ref()).await;
            if drained {
                let _ = self.engine_helper_stopped(admission, &id).await;
            } else {
                let _ = self.engine_uncertain(admission).await;
            }
            return Err(error);
        }
        // Move original descriptors with the returned owner; their paths are never reopened.
        Ok(OwnedHelper {
            child,
            process_id: id,
            executable_pins: vec![guard, executable],
        })
    }

    /// Resolves the original saved child, then checks its exact connected peer outside the transaction.
    pub(super) async fn engine_helper_connection(
        &self,
        admission: &EngineLoadAdmission,
        id: &ActorId,
        local: std::net::SocketAddr,
        remote: std::net::SocketAddr,
    ) -> Result<(), ServiceError> {
        let helper = self.helper_snapshot(admission, id).await?;
        let endpoint = url::Url::parse(&helper.endpoint).map_err(|_| ServiceError::Unavailable)?;
        if helper.phase != HelperPhase::Running
            || endpoint.host_str() != Some("127.0.0.1")
            || endpoint.port_or_known_default() != Some(remote.port())
        {
            return Err(ServiceError::Conflict);
        }
        let original = observed_identity(helper.child.as_ref().ok_or(ServiceError::Conflict)?)?;
        process::verify_connection(&original, local, remote)
            .await
            .map_err(|_| ServiceError::Unavailable)
    }

    async fn helper_intent(
        &self,
        admission: &EngineLoadAdmission,
        helper: HelperProcess,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        super::lifecycle::original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let now = Counter::new(transaction.database_time_ms().await.map_err(database)?);
        let ledger = catalog
            .ledger
            .bind_helper(
                &admission.resident_id,
                &admission.owner,
                helper.id.clone(),
                now,
            )
            .map_err(|_| ServiceError::Conflict)?;
        let mut loads = catalog.loads.clone();
        let load = loads
            .iter_mut()
            .find(|load| load.resident_id == admission.resident_id)
            .ok_or(ServiceError::Conflict)?;
        if load.helper.is_some() {
            return Err(ServiceError::Conflict);
        }
        load.helper = Some(helper);
        let catalog = ResourceCatalog::new(ResourceCatalogData { ledger, loads })
            .map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }

    async fn helper_snapshot(
        &self,
        admission: &EngineLoadAdmission,
        id: &ActorId,
    ) -> Result<HelperProcess, ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (_, catalog) = resource_state(&mut transaction).await?;
        super::lifecycle::original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let helper = catalog
            .loads
            .iter()
            .find(|load| load.resident_id == admission.resident_id)
            .and_then(|load| load.helper.as_ref())
            .filter(|helper| &helper.id == id)
            .cloned()
            .ok_or(ServiceError::Conflict)?;
        transaction.commit().await.map_err(database)?;
        Ok(helper)
    }

    async fn helper_started(
        &self,
        admission: &EngineLoadAdmission,
        id: &ActorId,
        identity: &Identity,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        super::lifecycle::original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let mut loads = catalog.loads.clone();
        let helper = loads
            .iter_mut()
            .find(|load| load.resident_id == admission.resident_id)
            .and_then(|load| load.helper.as_mut())
            .filter(|helper| &helper.id == id)
            .ok_or(ServiceError::Conflict)?;
        if helper.phase != HelperPhase::Intent || helper.child.is_some() {
            return Err(ServiceError::Conflict);
        }
        helper.child = Some(stored_identity(identity));
        helper.phase = HelperPhase::Running;
        let catalog = ResourceCatalog::new(ResourceCatalogData {
            ledger: catalog.ledger.clone(),
            loads,
        })
        .map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }

    async fn helper_aborted(
        &self,
        admission: &EngineLoadAdmission,
        id: &ActorId,
    ) -> Result<(), ServiceError> {
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        super::lifecycle::original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let mut loads = catalog.loads.clone();
        let helper = loads
            .iter_mut()
            .find(|load| load.resident_id == admission.resident_id)
            .and_then(|load| load.helper.as_mut())
            .filter(|helper| &helper.id == id)
            .ok_or(ServiceError::Conflict)?;
        if helper.phase != HelperPhase::Intent || helper.child.is_some() {
            return Err(ServiceError::Conflict);
        }
        helper.phase = HelperPhase::Stopped;
        let ledger = catalog
            .ledger
            .stopped(&admission.resident_id, &admission.owner)
            .map_err(|_| ServiceError::Conflict)?;
        let catalog = ResourceCatalog::new(ResourceCatalogData { ledger, loads })
            .map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }

    /// Records original helper termination only after its reaped kernel identity has disappeared.
    /// Changed/reused PIDs or unavailable observation retain original capacity and active-use facts.
    pub async fn engine_helper_stopped(
        &self,
        admission: &EngineLoadAdmission,
        id: &ActorId,
    ) -> Result<(), ServiceError> {
        let original = self.helper_snapshot(admission, id).await?;
        if original.phase == HelperPhase::Stopped {
            return Ok(());
        }
        let identity = observed_identity(original.child.as_ref().ok_or(ServiceError::Conflict)?)?;
        if process::verify_gone(&identity).is_err() {
            self.engine_uncertain(admission).await?;
            return Err(ServiceError::Conflict);
        }
        let mut transaction = self.store.resource_observation().await.map_err(database)?;
        let (previous, catalog) = resource_state(&mut transaction).await?;
        super::lifecycle::original_resident(&catalog, admission, &self.infrastructure.node_id)?;
        let mut loads = catalog.loads.clone();
        let helper = loads
            .iter_mut()
            .find(|load| load.resident_id == admission.resident_id)
            .and_then(|load| load.helper.as_mut())
            .filter(|helper| &helper.id == id)
            .ok_or(ServiceError::Conflict)?;
        if helper.child != original.child || helper.parent != original.parent {
            return Err(ServiceError::Conflict);
        }
        helper.phase = HelperPhase::Stopped;
        let ledger = super::lifecycle::confirmed_stop(
            &catalog.ledger,
            &admission.resident_id,
            &admission.owner,
        )?;
        let catalog = ResourceCatalog::new(ResourceCatalogData { ledger, loads })
            .map_err(ServiceError::Validation)?;
        transaction
            .save(previous, &value(&catalog)?)
            .await
            .map_err(database)?;
        transaction.commit().await.map_err(database)
    }
}

async fn pinned_file(path: &PathBuf, expected: &[u8; 32]) -> Result<File, ServiceError> {
    let file = File::open(path).map_err(|_| ServiceError::Unavailable)?;
    if !file
        .metadata()
        .map_err(|_| ServiceError::Unavailable)?
        .is_file()
    {
        return Err(ServiceError::Unavailable);
    }
    let mut input =
        tokio::fs::File::from_std(file.try_clone().map_err(|_| ServiceError::Unavailable)?);
    let mut hash = Sha256::new();
    let mut bytes = [0_u8; HASH_BUFFER_BYTES];
    loop {
        let count = input
            .read(&mut bytes)
            .await
            .map_err(|_| ServiceError::Unavailable)?;
        if count == 0 {
            break;
        }
        hash.update(&bytes[..count]);
    }
    if hash.finalize().as_slice() != expected {
        return Err(ServiceError::Unavailable);
    }
    Ok(file)
}
fn stored_identity(identity: &Identity) -> HelperIdentity {
    HelperIdentity {
        boot: identity.boot.clone(),
        pid: Counter::new(u64::from(identity.pid)),
        start: identity.start,
    }
}
fn observed_identity(identity: &HelperIdentity) -> Result<Identity, ServiceError> {
    Ok(Identity {
        boot: identity.boot.clone(),
        pid: u32::try_from(identity.pid.get()).map_err(|_| ServiceError::Unavailable)?,
        start: identity.start,
    })
}

// Original sender-closed cleanup, before any pipe ownership has transferred to the driver.
async fn stop_unreceived_helper(
    child: &mut tokio::process::Child,
    identity: Option<&Identity>,
) -> bool {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // Start both original drains before stop. Dropping a failed/timed-out waiter detaches them;
    // it never turns missing identity, a reaped child, or an unclosed pipe into release proof.
    let drain = tokio::spawn(async move {
        let mut stdout = stdout.ok_or(ServiceError::Unavailable)?;
        let mut stderr = stderr.ok_or(ServiceError::Unavailable)?;
        let mut out_sink = tokio::io::sink();
        let mut err_sink = tokio::io::sink();
        tokio::try_join!(
            tokio::io::copy(&mut stdout, &mut out_sink),
            tokio::io::copy(&mut stderr, &mut err_sink),
        )
        .map_err(|_| ServiceError::Unavailable)?;
        Ok::<_, ServiceError>(())
    });
    let stopped = if let Some(identity) = identity {
        process::stop(child, identity).await.is_ok()
    } else {
        false
    };
    if !stopped {
        return false;
    }
    tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, drain)
        .await
        .is_ok_and(|result| matches!(result, Ok(Ok(()))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn canceled_helper_transfer_retains_ownership_until_descendant_pipe_eof() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("release.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        // No model/engine: the descendant holds BOTH inherited output pipes until explicit release.
        let mut child = tokio::process::Command::new("/usr/bin/python3")
            .args(["-c", "import os,socket,sys; pid=os.fork(); c=socket.socket(socket.AF_UNIX) if pid==0 else None; c.connect(sys.argv[1]) if c else None; c.sendall(b'r') if c else None; c.recv(1) if c else sys.stdin.buffer.read(1); os.close(1) if c else None; c.sendall(b'o') if c else None; c.recv(1) if c else None; os._exit(0)"])
            .arg(&socket).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let original = process::identity(child.id().unwrap()).unwrap();
        let (mut descendant, _) = listener.accept().await.unwrap();
        assert_eq!(descendant.read_u8().await.unwrap(), b'r');
        child.stdin.take().unwrap().write_all(b"x").await.unwrap();
        // Observe exit without reaping: the real canceled-transfer owner must perform the reap.
        let pid = original.pid;
        let exited = tokio::task::spawn_blocking(move || {
            nix::sys::wait::waitid(
                nix::sys::wait::Id::Pid(nix::unistd::Pid::from_raw(pid as i32)),
                nix::sys::wait::WaitPidFlag::WEXITED | nix::sys::wait::WaitPidFlag::WNOWAIT,
            )
            .unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(exited, nix::sys::wait::WaitStatus::Exited(_, 0)));
        let helper = OwnedHelper {
            child,
            process_id: actor("canceled-helper").unwrap(),
            executable_pins: Vec::new(),
        };
        let (sender, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        let mut original_helper = sender.send(helper).err().unwrap();
        let cleanup = stop_unreceived_helper(&mut original_helper.child, Some(&original));
        tokio::pin!(cleanup);
        let first =
            std::future::poll_fn(|cx| Poll::Ready(std::future::Future::poll(cleanup.as_mut(), cx)))
                .await;
        // Always release the real descendant, including the old-code negative control.
        descendant.write_all(b"x").await.unwrap();
        assert_eq!(descendant.read_u8().await.unwrap(), b'o');
        let second = if first.is_pending() {
            std::future::poll_fn(|cx| Poll::Ready(std::future::Future::poll(cleanup.as_mut(), cx)))
                .await
        } else {
            first
        };
        descendant.write_all(b"x").await.unwrap();
        let confirmed = match second {
            Poll::Ready(value) => value,
            Poll::Pending => tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, cleanup)
                .await
                .unwrap(),
        };
        assert!(
            first.is_pending(),
            "reaped original child cannot confirm cleanup while inherited pipes remain open"
        );
        assert!(
            second.is_pending(),
            "stdout EOF alone cannot confirm cleanup while original stderr remains open"
        );
        assert!(
            confirmed,
            "both original pipe EOFs eventually confirm cleanup"
        );
    }
}
