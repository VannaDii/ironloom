//! Selected native device utilities. Construction performs no device discovery or execution.
use super::Devices;
use crate::{
    factory::{
        DeviceIdentity, DeviceIdentityData, DeviceResourceObservation,
        DeviceResourceObservationData,
    },
    providers::AdapterError,
};
use ironloom_core::{ActorId, BoxFuture, Counter, DeviceId, HostId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncReadExt;

/// Exact target-built Metal helper packaged inside the service, absent on other platforms.
/// Reading these bytes never executes the helper or discovers devices.
pub fn packaged_metal_helper() -> Option<&'static [u8]> {
    #[cfg(target_os = "macos")]
    {
        Some(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/ironloom-metal-probe"
        )))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

const MAX_OUTPUT: usize = 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MIB: u64 = 1024 * 1024;
const HOST_MEMORY_KEY: &str = "host-memory";
/// Explicitly selected platform mechanism; unavailable utilities never trigger a fallback probe.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Probe {
    /// Linux/Alpine NVIDIA metadata utility; hardware execution remains unqualified.
    Nvidia,
    /// Service-built Metal helper, authored separately and compiled only on the Mac.
    Metal,
}
/// Trusted execution boundary. Tests inject scripted output and never invoke hardware utilities.
pub trait ProbeRunner: Send + Sync {
    /// Immutable selected executable/configuration identity; this reads no hardware or file bytes.
    /// Pressure/result values are not configuration and must not change this binding.
    fn configuration_binding(&self, probe: Probe) -> ActorId;
    /// Executes only the selected metadata mechanism, without a model load or inference probe.
    fn read(&self, probe: Probe) -> BoxFuture<'_, Result<Vec<u8>, AdapterError>>;
}
/// Bounded utility runner using deployment-selected absolute executable paths.
pub struct ProcessRunner {
    nvidia: Option<PathBuf>,
    metal: Option<PathBuf>,
    metal_digest: Option<[u8; 32]>,
}
impl ProcessRunner {
    /// Does not search PATH, start a process, discover hardware or choose a backend.
    pub fn new(nvidia: Option<PathBuf>, metal: Option<PathBuf>) -> Result<Self, AdapterError> {
        if [&nvidia, &metal]
            .into_iter()
            .flatten()
            .any(|p| !p.is_absolute())
        {
            return Err(AdapterError::Unsupported);
        }
        Ok(Self {
            nvidia,
            metal,
            metal_digest: None,
        })
    }
    /// Selects only a storage-materialized target-built Metal executable and its exact byte digest.
    /// No file read, process launch or device observation occurs during construction.
    pub fn packaged_metal(path: PathBuf, digest: [u8; 32]) -> Result<Self, AdapterError> {
        let mut runner = Self::new(None, Some(path))?;
        runner.metal_digest = Some(digest);
        Ok(runner)
    }
    async fn verify(&self, probe: Probe, path: &std::path::Path) -> Result<(), AdapterError> {
        if probe == Probe::Metal
            && let Some(expected) = self.metal_digest
        {
            let metadata = tokio::fs::symlink_metadata(path)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            if !metadata.is_file() {
                return Err(AdapterError::Unsupported);
            }
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            if <[u8; 32]>::from(Sha256::digest(&bytes)) != expected {
                return Err(AdapterError::Unsupported);
            }
        }
        Ok(())
    }
}
impl ProbeRunner for ProcessRunner {
    fn configuration_binding(&self, probe: Probe) -> ActorId {
        let mut hash = Sha256::new();
        let (name, path) = match probe {
            Probe::Nvidia => (b"nvidia".as_slice(), &self.nvidia),
            Probe::Metal => (b"metal".as_slice(), &self.metal),
        };
        hash.update(name);
        match path {
            Some(path) => {
                hash.update([1]);
                hash.update(path.as_os_str().as_encoded_bytes());
            }
            None => hash.update([0]),
        }
        if probe == Probe::Metal
            && let Some(digest) = self.metal_digest
        {
            hash.update(digest);
        }
        ActorId::new(hex::encode(hash.finalize())).expect("hexadecimal configuration digest")
    }
    fn read(&self, probe: Probe) -> BoxFuture<'_, Result<Vec<u8>, AdapterError>> {
        Box::pin(async move {
            let path = match probe {
                Probe::Nvidia => self.nvidia.as_ref(),
                Probe::Metal => self.metal.as_ref(),
            }
            .ok_or(AdapterError::Unsupported)?;
            self.verify(probe, path).await?;
            let mut command = tokio::process::Command::new(path);
            if probe == Probe::Nvidia {
                command.args([
                    "--query-gpu=uuid,memory.total,memory.used",
                    "--format=csv,noheader,nounits",
                ]);
            }
            let mut child = command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| AdapterError::Unavailable)?;
            let result = tokio::time::timeout(PROBE_TIMEOUT, async {
                let mut output = Vec::new();
                child
                    .stdout
                    .take()
                    .ok_or(AdapterError::Unavailable)?
                    .take((MAX_OUTPUT + 1) as u64)
                    .read_to_end(&mut output)
                    .await
                    .map_err(|_| AdapterError::Unavailable)?;
                if output.len() > MAX_OUTPUT {
                    return Err(AdapterError::Unavailable);
                }
                if !child
                    .wait()
                    .await
                    .map_err(|_| AdapterError::Unavailable)?
                    .success()
                {
                    return Err(AdapterError::Unavailable);
                }
                Ok(output)
            })
            .await
            .unwrap_or(Err(AdapterError::Unavailable));
            if result.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            result
        })
    }
}
/// Backend address from trusted native metadata, separate from canonical identity reconciliation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeAddress {
    /// Observation-only physical host RAM shared by unified-memory devices; never executable.
    HostMemory,
    /// CUDA visibility can select this exact vendor UUID without exposing other devices.
    Cuda {
        /// Native GPU/MIG UUID, not an ordinal or a comma-separated group.
        uuid: String,
    },
    /// Metal ordinal is valid only for this metadata snapshot and registry identity.
    Metal {
        /// Exact registry ID retained losslessly as a browser-safe counter.
        registry_id: Counter,
        /// SDK ordinal in the same MTLCopyAllDevices result.
        ordinal: Counter,
        /// Whether the native helper's system-default Metal device matches this identity.
        system_default: bool,
    },
}
impl NativeAddress {
    /// Exact trusted hardware key for this address, independent of observed pressure.
    pub fn hardware_key(&self) -> Result<ActorId, AdapterError> {
        let key = match self {
            Self::HostMemory => HOST_MEMORY_KEY.to_owned(),
            Self::Cuda { uuid } => format!("nvidia:{uuid}"),
            Self::Metal { registry_id, .. } => format!("metal-registry:{}", registry_id.get()),
        };
        ActorId::new(key).map_err(|_| AdapterError::Unavailable)
    }
}
/// Stable observation-only RAM root for one enrolled physical host; not an execution device.
pub fn host_memory_device_id(host: &HostId) -> Result<DeviceId, AdapterError> {
    device_id(host, HOST_MEMORY_KEY)
}
fn device_id(host: &HostId, key: &str) -> Result<DeviceId, AdapterError> {
    DeviceId::new(hex::encode(Sha256::digest(format!(
        "{}\0{key}",
        host.as_str()
    ))))
    .map_err(|_| AdapterError::Unavailable)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetalReport {
    devices: Vec<MetalDeviceReport>,
    host_memory: Option<HostMemoryReport>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetalDeviceReport {
    registry_id: Counter,
    ordinal: Counter,
    system_default: bool,
    has_unified_memory: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostMemoryReport {
    total_bytes: Counter,
    free_bytes: Counter,
}
/// Unqualified hardware view plus resource observations; central policy reconciles physical identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceView {
    /// Host-scoped UUID/registry identity, always unreconciled until service reconciliation.
    pub identity: DeviceIdentity,
    /// Native handle from this observation; the service must recheck identity before binding it.
    pub address: NativeAddress,
    /// Observed pressure only, with unknown external attribution retained as None.
    pub resources: DeviceResourceObservation,
}
/// Immutable nonsecret selection for one enrolled host's explicitly installed metadata adapter.
/// This is a configuration binding, not hardware discovery or qualification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeObserverDescriptor {
    /// Canonical physical enrollment identity, never a container/node alias.
    pub host: HostId,
    /// One explicitly selected mechanism; no discovery fallback.
    pub probe: Probe,
    /// Exact runner configuration captured before any metadata read.
    pub runner_binding: ActorId,
}
/// Native metadata adapter selected explicitly by infrastructure/configuration.
pub struct NativeDevices {
    host: HostId,
    probe: Probe,
    runner: Arc<dyn ProbeRunner>,
    descriptor: NativeObserverDescriptor,
}
impl NativeDevices {
    /// No constructor-side probing. The physical host ID must be supplied by enrollment/configuration.
    pub fn new(host: HostId, probe: Probe, runner: Arc<dyn ProbeRunner>) -> Self {
        let descriptor = NativeObserverDescriptor {
            host: host.clone(),
            probe,
            runner_binding: runner.configuration_binding(probe),
        };
        Self {
            host,
            probe,
            runner,
            descriptor,
        }
    }
    /// Returns only the originally selected immutable adapter binding, without a device read.
    pub fn descriptor(&self) -> &NativeObserverDescriptor {
        &self.descriptor
    }
    /// Reads selected metadata; tests use a scripted runner. This never qualifies a backend.
    pub async fn observe(&self) -> Result<Vec<DeviceView>, AdapterError> {
        if self.runner.configuration_binding(self.probe) != self.descriptor.runner_binding {
            return Err(AdapterError::Unsupported);
        }
        let bytes = self.runner.read(self.probe).await?;
        if self.runner.configuration_binding(self.probe) != self.descriptor.runner_binding {
            return Err(AdapterError::Unsupported);
        }
        let now = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| AdapterError::Unavailable)?
                .as_millis(),
        )
        .map_err(|_| AdapterError::Unavailable)?;
        self.decode(&bytes, Counter::new(now))
    }
    /// Decodes deterministic native output without executing any discovery utility.
    pub fn decode(&self, bytes: &[u8], observed: Counter) -> Result<Vec<DeviceView>, AdapterError> {
        if bytes.len() > MAX_OUTPUT {
            return Err(AdapterError::Unavailable);
        }
        let mut result = Vec::new();
        match self.probe {
            Probe::Nvidia => {
                let text = std::str::from_utf8(bytes).map_err(|_| AdapterError::Unavailable)?;
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    let parts = line.split(',').map(str::trim).collect::<Vec<_>>();
                    if parts.len() != 3
                        || parts[0].is_empty()
                        || parts[0] == "N/A"
                        || parts[0].len() > 256
                    {
                        return Err(AdapterError::Unavailable);
                    }
                    result.push(self.view(
                        &format!("nvidia:{}", parts[0]),
                        NativeAddress::Cuda {
                            uuid: parts[0].into(),
                        },
                        mib(parts[1])?,
                        mib(parts[2])?,
                        observed,
                    )?);
                }
            }
            Probe::Metal => {
                let report: MetalReport =
                    serde_json::from_slice(bytes).map_err(|_| AdapterError::Unavailable)?;
                let unified = report
                    .devices
                    .iter()
                    .any(|device| device.has_unified_memory);
                if !unified && report.host_memory.is_some() {
                    return Err(AdapterError::Unavailable);
                }
                let parent = if unified {
                    let (total, used) = match report.host_memory {
                        Some(memory) if memory.total_bytes.get() > 0 => {
                            let used = memory
                                .total_bytes
                                .get()
                                .checked_sub(memory.free_bytes.get())
                                .ok_or(AdapterError::Unavailable)?;
                            (Some(memory.total_bytes.get()), Some(used))
                        }
                        Some(_) => return Err(AdapterError::Unavailable),
                        None => (None, None),
                    };
                    let root = self.view(
                        HOST_MEMORY_KEY,
                        NativeAddress::HostMemory,
                        total,
                        used,
                        observed,
                    )?;
                    let id = root.identity.device_id.clone();
                    result.push(root);
                    Some(id)
                } else {
                    None
                };
                for device in report.devices {
                    if device.registry_id.get() == 0 {
                        return Err(AdapterError::Unavailable);
                    }
                    let mut view = self.view(
                        &format!("metal-registry:{}", device.registry_id.get()),
                        NativeAddress::Metal {
                            registry_id: device.registry_id,
                            ordinal: device.ordinal,
                            system_default: device.system_default,
                        },
                        None,
                        None,
                        observed,
                    )?;
                    if device.has_unified_memory {
                        let mut identity = (*view.identity).clone();
                        identity.parent_id = parent.clone();
                        view.identity =
                            DeviceIdentity::new(identity).map_err(|_| AdapterError::Unavailable)?;
                    }
                    result.push(view);
                }
            }
        }
        let mut ordinals = std::collections::BTreeSet::new();
        let mut defaults = 0;
        for view in &result {
            if let NativeAddress::Metal {
                ordinal,
                system_default,
                ..
            } = &view.address
            {
                if !ordinals.insert(ordinal.get()) {
                    return Err(AdapterError::Unavailable);
                }
                defaults += usize::from(*system_default);
            }
        }
        if defaults > 1 {
            return Err(AdapterError::Unavailable);
        }
        let mut unique = std::collections::BTreeSet::new();
        if result
            .iter()
            .any(|v| !unique.insert(v.identity.device_id.clone()))
        {
            return Err(AdapterError::Unavailable);
        }
        Ok(result)
    }
    fn view(
        &self,
        key: &str,
        address: NativeAddress,
        total: Option<u64>,
        used: Option<u64>,
        observed: Counter,
    ) -> Result<DeviceView, AdapterError> {
        let id = device_id(&self.host, key)?;
        let identity = DeviceIdentity::new(DeviceIdentityData {
            device_id: id.clone(),
            host_id: self.host.clone(),
            parent_id: None,
            hardware_key: ActorId::new(key).map_err(|_| AdapterError::Unavailable)?,
            reconciled: false,
        })
        .map_err(|_| AdapterError::Unavailable)?;
        let resources = DeviceResourceObservation::new(DeviceResourceObservationData {
            device_id: id,
            total_bytes: total.map(Counter::new),
            used_bytes: used.map(Counter::new),
            external_used_bytes: None,
            observed_at_ms: observed,
        })
        .map_err(|_| AdapterError::Unavailable)?;
        Ok(DeviceView {
            identity,
            address,
            resources,
        })
    }
}
impl Devices for NativeDevices {
    fn discover(&self) -> BoxFuture<'_, Result<Vec<DeviceIdentity>, AdapterError>> {
        Box::pin(async {
            Ok(self
                .observe()
                .await?
                .into_iter()
                .map(|view| view.identity)
                .collect())
        })
    }
}
fn mib(value: &str) -> Result<Option<u64>, AdapterError> {
    if value == "N/A" || value == "[Not Supported]" {
        return Ok(None);
    }
    value
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(MIB))
        .map(Some)
        .ok_or(AdapterError::Unavailable)
}

#[cfg(test)]
mod packaged_tests {
    use super::*;
    #[tokio::test]
    async fn exact_digest_is_bound_and_tampering_fails_verification() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("inert");
        tokio::fs::write(&path, b"original").await.unwrap();
        let digest = Sha256::digest(b"original").into();
        let runner = ProcessRunner::packaged_metal(path.clone(), digest).unwrap();
        runner.verify(Probe::Metal, &path).await.unwrap();
        let other =
            ProcessRunner::packaged_metal(path.clone(), Sha256::digest(b"different").into())
                .unwrap();
        assert_ne!(
            runner.configuration_binding(Probe::Metal),
            other.configuration_binding(Probe::Metal)
        );
        assert!(matches!(
            other.verify(Probe::Metal, &path).await,
            Err(AdapterError::Unsupported)
        ));
        tokio::fs::write(&path, b"modified").await.unwrap();
        assert!(matches!(
            runner.verify(Probe::Metal, &path).await,
            Err(AdapterError::Unsupported)
        ));
        #[cfg(unix)]
        {
            tokio::fs::remove_file(&path).await.unwrap();
            std::os::unix::fs::symlink(root.path().join("foreign"), &path).unwrap();
            assert!(runner.verify(Probe::Metal, &path).await.is_err());
        }
    }
    #[test]
    fn packaged_bytes_follow_actual_build_target_only() {
        assert_eq!(packaged_metal_helper().is_some(), cfg!(target_os = "macos"));
        if let Some(bytes) = packaged_metal_helper() {
            assert!(!bytes.is_empty());
        }
        assert!(ProcessRunner::packaged_metal("relative".into(), [0; 32]).is_err());
    }
}
