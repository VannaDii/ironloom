//! Private, service-owned llama.cpp helper. Construction never starts a process or probes hardware.
use super::runtime::{Artifact, Driver, EngineAuthority, HelperLaunch, Kernel, KernelState};
use crate::{
    factory::*,
    providers::{
        AdapterError, InferenceStream, Provider,
        http::{Capabilities, Credentials, Dialect, Endpoint, HttpProvider, Secret},
    },
};
use ironloom_core::{BoxFuture, Counter, InferenceId};
use ironloom_observability::factory::BillingMode;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::{Mutex, mpsc},
};
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const OUTPUT_CAPACITY: usize = 128;
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TEMPLATE_METADATA_BYTES: u64 = 4 * 1024 * 1024;
/// Official ggml-org/llama.cpp source revision required by this driver.
pub const REVISION: &str = "8e23278c7c36f4429fb237467d50e2935a91e655";
/// Explicit selected helper binary and its infrastructure-supplied SHA-256, never found through PATH.
pub struct LlamaDriver {
    authority: Arc<dyn EngineAuthority>,
    executable: PathBuf,
    sha256: [u8; 32],
    capabilities: EngineCapabilities,
}
impl LlamaDriver {
    /// Creates an inert integration for an explicitly selected compiled helper/backend.
    /// CUDA/Metal support here is source/fixture coverage, never hardware qualification.
    pub fn new(
        executable: PathBuf,
        sha256: [u8; 32],
        capabilities: EngineCapabilities,
        authority: Arc<dyn EngineAuthority>,
    ) -> Result<Self, AdapterError> {
        if !executable.is_absolute()
            || capabilities.engine.name.as_str() != "llama.cpp"
            || capabilities.engine.version.as_str() != REVISION
            || !matches!(
                capabilities.engine.backend.as_str(),
                "cpu" | "cuda" | "metal"
            )
            || capabilities.engine.backend.as_str() == "cuda" && !cfg!(target_os = "linux")
            || capabilities.engine.backend.as_str() == "metal" && !cfg!(target_os = "macos")
        {
            return Err(AdapterError::Unsupported);
        }
        Ok(Self {
            authority,
            executable,
            sha256,
            capabilities,
        })
    }
}
struct Key(String);
impl Credentials for Key {
    fn resolve<'a>(
        &'a self,
        _: &'a InferenceRequest,
    ) -> BoxFuture<'a, Result<Secret, AdapterError>> {
        Box::pin(async { Secret::new(self.0.clone()) })
    }
}
struct Facts {
    child: Child,
    active: Option<InferenceId>,
    last_used: Option<Counter>,
    stopped: bool,
}
struct Inner {
    authority: Arc<dyn EngineAuthority>,
    process_id: ironloom_core::ActorId,
    facts: Mutex<Facts>,
    providers: OnceLock<RequestProviders>,
    _key_file: tempfile::NamedTempFile,
    _executable_pins: Vec<std::fs::File>,
}
struct RequestProviders {
    default: Arc<HttpProvider>,
    tools: Arc<HttpProvider>,
}
struct LlamaKernel(Arc<Inner>);
impl Driver for LlamaDriver {
    fn capabilities(&self) -> EngineCapabilities {
        self.capabilities.clone()
    }
    fn load<'a>(
        &'a self,
        request: &'a EngineLoadRequest,
        artifact: Artifact,
        resident: ironloom_core::ResidentModelId,
    ) -> BoxFuture<'a, Result<Arc<dyn Kernel>, AdapterError>> {
        Box::pin(async move {
            if artifact.reasoning_efforts.is_some() {
                super::templates::require_effort(
                    request.selection.reasoning_effort.as_ref(),
                    artifact.reasoning_efforts.as_deref(),
                )?;
            }
            if request.selection.engine.as_ref() != Some(&self.capabilities.engine)
                || artifact.weights.len() != 1
                || artifact.tokenizer.is_some()
                || request.options.concurrency.get() != 1
            {
                return Err(AdapterError::Unsupported);
            }
            if !artifact.root.is_absolute() {
                return Err(AdapterError::Unsupported);
            }
            let placement = super::placement::helper(request, &artifact)?;
            let root = tokio::fs::canonicalize(&artifact.root)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            let weight = super::runtime::local_file(&root, &artifact.weights[0]).await?;
            if weight.extension().and_then(|v| v.to_str()) != Some("gguf") {
                return Err(AdapterError::Unsupported);
            }
            let verified = verified_selected(
                &artifact,
                &artifact.weights[0],
                tokio::fs::metadata(&weight)
                    .await
                    .map_err(|_| AdapterError::Unavailable)?
                    .len(),
            )
            .is_some();
            let metadata_path = weight.clone();
            let mut sources = tokio::task::spawn_blocking(move || {
                if verified {
                    super::gguf::template_sources(&metadata_path)
                } else {
                    super::gguf::single_file(&metadata_path)?;
                    Ok(super::gguf::TemplateSources::default())
                }
            })
            .await
            .map_err(|_| AdapterError::Unavailable)??;
            if let Some(template) = &artifact.template {
                sources = super::gguf::TemplateSources {
                    default: verified_template(&root, template, &artifact).await?,
                    tool_use: None,
                };
            }
            let file = tokio::fs::File::open(&self.executable)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            let mut bytes = Vec::new();
            file.take(MAX_BINARY_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            if bytes.len() as u64 > MAX_BINARY_BYTES
                || <[u8; 32]>::from(Sha256::digest(bytes)) != self.sha256
            {
                return Err(AdapterError::Unavailable);
            }
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .map_err(|_| AdapterError::Unavailable)?;
            let port = listener
                .local_addr()
                .map_err(|_| AdapterError::Unavailable)?
                .port();
            let key = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
            let mut key_file =
                tempfile::NamedTempFile::new().map_err(|_| AdapterError::Unavailable)?;
            key_file
                .write_all(key.as_bytes())
                .map_err(|_| AdapterError::Unavailable)?;
            let mut command = Command::new(&self.executable);
            command
                .env_clear()
                .current_dir(&root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .arg("--model")
                .arg(weight)
                .arg("--alias")
                .arg(request.selection.model_id.as_str())
                .args(["--host", "127.0.0.1", "--port"])
                .arg(port.to_string())
                .args([
                    "--device",
                    &placement.device,
                    "--n-gpu-layers",
                    placement.layers,
                ])
                .args([
                    "--split-mode",
                    "none",
                    "--fit",
                    "off",
                    "--offline",
                    "--no-warmup",
                    "--cache-ram",
                    "0",
                    "--jinja",
                    "--parallel",
                    "1",
                    "--ctx-size",
                ])
                .arg(request.options.context_tokens.get().to_string())
                .arg("--api-key-file")
                .arg(key_file.path());
            if let Some(uuid) = placement.cuda_uuid {
                command.env("CUDA_VISIBLE_DEVICES", uuid);
            }
            if let Some(template) = &artifact.template {
                command
                    .arg("--chat-template-file")
                    .arg(super::runtime::local_file(&root, template).await?);
            }
            drop(listener); // A collision fails startup; it never attaches to an existing service.
            let base = url::Url::parse(&format!("http://127.0.0.1:{port}/v1/"))
                .map_err(|_| AdapterError::Unavailable)?;
            let provider_id = request.selection.provider.clone();
            let capabilities = self.capabilities.clone();
            let owned = self
                .authority
                .spawn_helper(
                    request,
                    resident,
                    HelperLaunch {
                        command,
                        endpoint: base.clone(),
                        credential_file: key_file.path().to_owned(),
                    },
                )
                .await?;
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(METADATA_REQUEST_TIMEOUT)
                .connector_layer(super::llama_connection::Guard {
                    authority: self.authority.clone(),
                    process: owned.process_id.clone(),
                })
                .build()
                .map_err(|_| AdapterError::Unavailable)?;
            let inner = Arc::new(Inner {
                authority: self.authority.clone(),
                process_id: owned.process_id,
                facts: Mutex::new(Facts {
                    child: owned.child,
                    active: None,
                    last_used: None,
                    stopped: false,
                }),
                providers: OnceLock::new(),
                _key_file: key_file,
                _executable_pins: owned.executable_pins,
            });
            // This task owns partial startup even if the load caller disconnects.
            let startup = inner.clone();
            let (mut ready, waiting) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let startup_result = async {
                    tokio::time::timeout(STARTUP_TIMEOUT, async {
                        loop {
                            if startup
                                .facts
                                .lock()
                                .await
                                .child
                                .try_wait()
                                .map_err(|_| AdapterError::Unavailable)?
                                .is_some()
                            {
                                return Err(AdapterError::Unavailable);
                            }
                            if client
                                .get(base.join("models").map_err(|_| AdapterError::Unavailable)?)
                                .bearer_auth(&key)
                                .timeout(METADATA_REQUEST_TIMEOUT)
                                .send()
                                .await
                                .is_ok_and(|response| response.status().is_success())
                            {
                                let props = helper_properties(&client, &base, &key).await;
                                if startup
                                    .facts
                                    .lock()
                                    .await
                                    .child
                                    .try_wait()
                                    .map_err(|_| AdapterError::Unavailable)?
                                    .is_some()
                                {
                                    return Err(AdapterError::Unavailable);
                                }
                                return request_providers(
                                    (&client, &base),
                                    &key,
                                    &provider_id,
                                    &capabilities,
                                    &artifact,
                                    &sources,
                                    props.as_ref(),
                                );
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    })
                    .await
                    .map_err(|_| AdapterError::Unavailable)
                    .and_then(|v| v)
                };
                let result = tokio::select! { _ = ready.closed() => Err(AdapterError::Interrupted), result = startup_result => result };
                let result = match result {
                    Ok(providers) => {
                        if startup.providers.set(providers).is_err() {
                            Err(AdapterError::Unavailable)
                        } else {
                            Ok(Arc::new(LlamaKernel(startup.clone())) as Arc<dyn Kernel>)
                        }
                    }
                    Err(error) => {
                        let _ = stop(startup.clone()).await;
                        Err(error)
                    }
                };
                if ready.send(result).is_err() {
                    let _ = stop(startup).await;
                }
            });
            waiting.await.map_err(|_| AdapterError::Unavailable)?
        })
    }
}
fn verified_selected<'a>(
    artifact: &'a Artifact,
    path: &Path,
    bytes: u64,
) -> Option<&'a ModelFileMetadata> {
    let path = path.to_str()?;
    let mut selected = artifact
        .selected_files
        .iter()
        .filter(|file| file.path == path);
    let file = selected.next()?;
    if selected.next().is_some()
        || file.bytes?.get() != bytes
        || file.sha256.is_none()
        || !matches!(
            file.checksum_provenance,
            FileChecksumProvenance::Computed | FileChecksumProvenance::PublisherVerified
        )
    {
        return None;
    }
    Some(file)
}
async fn verified_template(
    root: &Path,
    path: &Path,
    artifact: &Artifact,
) -> Result<Option<String>, AdapterError> {
    let file = super::runtime::local_file(root, path).await?;
    let bytes = tokio::fs::metadata(&file)
        .await
        .map_err(|_| AdapterError::Unavailable)?
        .len();
    let Some(record) = verified_selected(artifact, path, bytes) else {
        return Ok(None);
    };
    if bytes > MAX_TEMPLATE_METADATA_BYTES {
        return Ok(None);
    }
    let mut input = tokio::fs::File::open(file)
        .await
        .map_err(|_| AdapterError::Unavailable)?;
    let mut source = Vec::new();
    (&mut input)
        .take(MAX_TEMPLATE_METADATA_BYTES + 1)
        .read_to_end(&mut source)
        .await
        .map_err(|_| AdapterError::Unavailable)?;
    if source.len() as u64 != bytes
        || !hex::encode(Sha256::digest(&source)).eq_ignore_ascii_case(
            record
                .sha256
                .as_ref()
                .ok_or(AdapterError::Unavailable)?
                .as_str(),
        )
    {
        return Ok(None);
    }
    Ok(String::from_utf8(source)
        .ok()
        .filter(|source| !source.contains('\0')))
}
async fn helper_properties(
    client: &reqwest::Client,
    base: &url::Url,
    key: &str,
) -> Option<serde_json::Value> {
    let mut response = client
        .get(base.join("../props").ok()?)
        .bearer_auth(key)
        .timeout(METADATA_REQUEST_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().checked_add(chunk.len())? > MAX_TEMPLATE_METADATA_BYTES as usize {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}
fn request_providers(
    transport: (&reqwest::Client, &url::Url),
    key: &str,
    provider: &ironloom_core::ActorId,
    capabilities: &EngineCapabilities,
    known: &Artifact,
    sources: &super::gguf::TemplateSources,
    props: Option<&serde_json::Value>,
) -> Result<RequestProviders, AdapterError> {
    use super::llama_props::{TemplateVariant, normalize};
    let (client, base) = transport;
    let facts = |source: Option<&str>, variant| {
        source.and_then(|source| normalize(props?, &capabilities.engine, source, variant))
    };
    let default = facts(sources.default.as_deref(), TemplateVariant::Default);
    let tools = if let Some(source) = sources.tool_use.as_deref() {
        facts(Some(source), TemplateVariant::ToolUse)
    } else {
        default.clone()
    };
    let build = |facts: Option<TemplateCapabilities>| {
        let tools = capabilities.tools
            && known.tools != CapabilitySupport::Unsupported
            && facts
                .as_ref()
                .is_some_and(|facts| facts.tools == CapabilitySupport::Supported);
        let reasoning_efforts = facts
            .as_ref()
            .and_then(|facts| facts.reasoning_efforts.as_ref())
            .map(|labels| {
                labels
                    .iter()
                    .map(|label| label.as_str().to_owned())
                    .filter(|label| {
                        known
                            .reasoning_efforts
                            .as_deref()
                            .is_none_or(|known| known.contains(label))
                    })
                    .collect()
            })
            .unwrap_or_default();
        HttpProvider::with_client(
            Endpoint {
                provider: provider.clone(),
                base: base.clone(),
                dialect: Dialect::ChatCompletions,
                billing: BillingMode::LocalEstimate,
                capabilities: Capabilities {
                    streaming: true,
                    tools,
                    reasoning_efforts,
                    stream_usage: true,
                },
            },
            Arc::new(Key(key.to_owned())),
            client.clone(),
        )
        .map(Arc::new)
    };
    Ok(RequestProviders {
        default: build(default)?,
        tools: build(tools)?,
    })
}
async fn stop(inner: Arc<Inner>) -> Result<(), AdapterError> {
    // Spawned ownership makes kill/reap survive cancellation of the caller's future.
    tokio::spawn(async move {
        let mut facts = inner.facts.lock().await;
        if facts.stopped {
            return Ok(());
        }
        if facts
            .child
            .try_wait()
            .map_err(|_| AdapterError::Unavailable)?
            .is_none()
        {
            facts
                .child
                .start_kill()
                .map_err(|_| AdapterError::Unavailable)?;
            tokio::time::timeout(STOP_TIMEOUT, facts.child.wait())
                .await
                .map_err(|_| AdapterError::Interrupted)?
                .map_err(|_| AdapterError::Unavailable)?;
        }
        inner
            .authority
            .helper_stopped(inner.process_id.clone())
            .await?;
        facts.stopped = true;
        facts.active = None;
        Ok(())
    })
    .await
    .map_err(|_| AdapterError::Unavailable)?
}
impl Provider for LlamaKernel {
    fn stream(
        &self,
        request: InferenceRequest,
    ) -> BoxFuture<'_, Result<InferenceStream, AdapterError>> {
        let inner = self.0.clone();
        Box::pin(async move {
            let providers = inner.providers.get().ok_or(AdapterError::Unavailable)?;
            let provider = if request.tools.is_empty() {
                providers.default.clone()
            } else {
                providers.tools.clone()
            };
            let provider = provider.local_request_provider(request.selection.provider.clone())?;
            provider.check(&request)?;
            let mut facts = inner.facts.lock().await;
            if facts.stopped
                || facts.active.is_some()
                || facts
                    .child
                    .try_wait()
                    .map_err(|_| AdapterError::Unavailable)?
                    .is_some()
            {
                return Err(AdapterError::Unavailable);
            }
            facts.active = Some(request.inference_id.clone());
            facts.last_used = Some(super::runtime::now()?);
            drop(facts);
            let (sender, receiver) = mpsc::channel(OUTPUT_CAPACITY);
            tokio::spawn(async move {
                let id = request.inference_id.clone();
                let mut completion = None;
                if let Ok(mut output) = provider.stream(request.clone()).await {
                    while let Some(event) = output.recv().await {
                        if event.kind == ironloom_workers::factory::StreamKind::Completed {
                            completion = Some(event);
                            continue;
                        }
                        // A slow service reader cannot prevent scoped helper cleanup indefinitely.
                        if tokio::time::timeout(STOP_TIMEOUT, sender.send(event))
                            .await
                            .is_err()
                        {
                            completion = None;
                            break;
                        }
                    }
                }
                if let Some(completion) = completion {
                    {
                        let mut facts = inner.facts.lock().await;
                        if facts.active.as_ref() == Some(&id) {
                            facts.active = None;
                        }
                    }
                    // Complete is published only after original output is drained and cached
                    // execution is idle. A stalled/closed viewer cannot delay this cleanup.
                    let _ = tokio::time::timeout(STOP_TIMEOUT, sender.send(completion)).await;
                } else {
                    if stop(inner).await.is_ok() {
                        let event = ironloom_workers::factory::WorkerEvent::new(
                            ironloom_workers::factory::WorkerEventData {
                                worker_id: request.worker_id.clone(),
                                turn_id: request.turn_id.clone(),
                                item_id: request.item_id.clone(),
                                assignment_id: request.assignment_id.clone(),
                                inference_id: Some(id),
                                tool_call_id: None,
                                kind: ironloom_workers::factory::StreamKind::TerminationConfirmed,
                                text: "Owned helper execution ended".into(),
                                usage: None,
                                state: Some(ironloom_queue::factory::ExecutionState::Terminated),
                            },
                        );
                        if let Ok(event) = event {
                            let _ = tokio::time::timeout(STOP_TIMEOUT, sender.send(event)).await;
                        }
                    }
                }
            });
            Ok(receiver)
        })
    }
    fn cancel(&self, id: InferenceId) -> BoxFuture<'_, Result<(), AdapterError>> {
        let inner = self.0.clone();
        Box::pin(async move {
            if inner.facts.lock().await.active.as_ref() != Some(&id) {
                return Err(AdapterError::Unavailable);
            }
            // One private helper, one request. Killing/reaping confirms only its own execution ended.
            stop(inner).await
        })
    }
}
impl Kernel for LlamaKernel {
    fn state(&self) -> BoxFuture<'_, Result<KernelState, AdapterError>> {
        Box::pin(async {
            let mut facts = self.0.facts.lock().await;
            let exited = facts
                .child
                .try_wait()
                .map_err(|_| AdapterError::Unavailable)?
                .is_some();
            if exited && !facts.stopped {
                self.0
                    .authority
                    .helper_stopped(self.0.process_id.clone())
                    .await?;
                facts.stopped = true;
                facts.active = None;
            }
            Ok(KernelState {
                alive: !facts.stopped,
                active: Some(facts.active.iter().cloned().collect()),
                cache_bytes: None,
                last_used_at_ms: facts.last_used,
            })
        })
    }
    fn stop(&self) -> BoxFuture<'_, Result<(), AdapterError>> {
        Box::pin(stop(self.0.clone()))
    }
}
