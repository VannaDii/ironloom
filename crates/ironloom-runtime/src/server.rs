//! Deployable Tokio/Axum composition. Opening configured storage never initializes or replaces it.
use crate::{
    authentication::{AuthenticationBackend, OidcConnection},
    authorization::LiveAuthority,
    backend::{BackendInfrastructure, FactoryBackend},
    dependencies::{DependencyMode, DependencyServices},
    http::auth::{AuthTransport, router},
};
use ironloom_core::{ActorId, DATABASE_URL_ENV as DATABASE_ENV, OPENFGA_DATABASE_URL_ENV};
use ironloom_policy::live::OpenFga;
use ironloom_service::factory::SecretInput;
use ironloom_storage::{postgres::Store, secrets::SecretCipher};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};

const OIDC_ENV: &str = "IRONLOOM_OIDC_CONNECTIONS";
// The runtime image installs Alpine's bubblewrap package at this absolute path.
// Selecting the adapter does not establish namespace/seccomp availability.
#[cfg(target_os = "linux")]
const PACKAGED_BUBBLEWRAP: &str = "/usr/bin/bwrap";
#[cfg(target_os = "macos")]
const SYSTEM_SEATBELT: &str = "/usr/bin/sandbox-exec";
/// Redacted configuration/dependency failure. Never print connection strings, keys or issuer responses.
#[derive(Debug, thiserror::Error)]
#[error("factory service configuration or dependency unavailable")]
pub struct StartupError;
/// Redacted service teardown failure retaining original observations not committed to storage.
/// Started execution joins finish before this reaches the caller; incomplete pre-helper
/// allocations remain explicitly owned here rather than becoming fictitious process reports.
pub struct ServiceTeardown {
    startup: Option<StartupError>,
    pending: Vec<crate::backend::PendingCommandReport>,
    #[cfg(target_os = "linux")]
    allocations: Vec<ironloom_workers::sandbox::PartialAllocation>,
}
impl ServiceTeardown {
    /// Borrows original reports without granting workflow or resource-release authority.
    pub fn pending_reports(&self) -> &[crate::backend::PendingCommandReport] {
        &self.pending
    }
    /// Transfers uncommitted reports while retaining any other owned startup cleanup.
    pub fn take_pending_reports(&mut self) -> Vec<crate::backend::PendingCommandReport> {
        std::mem::take(&mut self.pending)
    }
    /// Transfers actual unfinished startup allocations without granting cleanup authority elsewhere.
    #[cfg(target_os = "linux")]
    pub fn take_allocations(&mut self) -> Vec<ironloom_workers::sandbox::PartialAllocation> {
        std::mem::take(&mut self.allocations)
    }
    #[cfg(target_os = "linux")]
    fn allocation(allocation: ironloom_workers::sandbox::PartialAllocation) -> Self {
        Self {
            startup: None,
            pending: Vec::new(),
            allocations: vec![allocation],
        }
    }
}
impl From<StartupError> for ServiceTeardown {
    fn from(error: StartupError) -> Self {
        Self {
            startup: Some(error),
            pending: Vec::new(),
            #[cfg(target_os = "linux")]
            allocations: Vec::new(),
        }
    }
}
impl std::fmt::Debug for ServiceTeardown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut summary = formatter.debug_struct("ServiceTeardown");
        #[cfg(target_os = "linux")]
        summary.field("unfinished_allocations", &self.allocations.len());
        summary
            .field("uncommitted_reports", &self.pending.len())
            .finish_non_exhaustive()
    }
}
impl std::fmt::Display for ServiceTeardown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(cause) = &self.startup {
            write!(formatter, "{cause}; ")?;
        }
        #[cfg(target_os = "linux")]
        return write!(
            formatter,
            "factory service unavailable; {} original reports and {} startup allocations remain unsettled",
            self.pending.len(),
            self.allocations.len()
        );
        #[cfg(not(target_os = "linux"))]
        write!(
            formatter,
            "factory service unavailable; {} original execution reports remain uncommitted",
            self.pending.len()
        )
    }
}
impl std::error::Error for ServiceTeardown {}

fn merge_teardown(
    left: Result<(), ServiceTeardown>,
    right: Result<(), ServiceTeardown>,
) -> Result<(), ServiceTeardown> {
    match (left, right) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(mut left), Err(right)) => {
            left.startup = left.startup.or(right.startup);
            left.pending.extend(right.pending);
            #[cfg(target_os = "linux")]
            left.allocations.extend(right.allocations);
            Err(left)
        }
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dispatch_teardown(joined: crate::backend::DispatchTeardown) -> Result<(), ServiceTeardown> {
    if joined.result.is_err() || !joined.pending.is_empty() {
        Err(ServiceTeardown {
            startup: None,
            pending: joined.pending,
            #[cfg(target_os = "linux")]
            allocations: Vec::new(),
        })
    } else {
        Ok(())
    }
}

fn required(name: &str) -> Result<String, StartupError> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(StartupError)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OidcConfig {
    id: ActorId,
    issuer: String,
    client_id: String,
    client_secret: Option<SecretInput>,
    redirects: BTreeMap<ActorId, String>,
}
fn connections() -> Result<BTreeMap<ActorId, OidcConnection>, StartupError> {
    let Some(json) = std::env::var(OIDC_ENV).ok() else {
        return Ok(BTreeMap::new());
    };
    let configs: Vec<OidcConfig> = serde_json::from_str(&json).map_err(|_| StartupError)?;
    let mut result = BTreeMap::new();
    for config in configs {
        let connection = OidcConnection::new(
            config.issuer,
            config.client_id,
            config.client_secret,
            config.redirects,
        )
        .map_err(|_| StartupError)?;
        if result.insert(config.id, connection).is_some() {
            return Err(StartupError);
        }
    }
    Ok(result)
}
fn initialization_configuration(
    values: &BTreeMap<String, String>,
) -> Result<
    (
        ironloom_config::infrastructure::DependencyConfiguration,
        DependencyMode,
    ),
    StartupError,
> {
    // Database-only container initialization keeps its existing minimal external inputs. Native
    // initialization additionally owns selected managed authorization storage, never a fallback.
    if !values.contains_key(DATABASE_ENV) || values.contains_key(OPENFGA_DATABASE_URL_ENV) {
        Ok((
            ironloom_config::infrastructure::dependency_configuration(values)
                .map_err(|_| StartupError)?,
            DependencyMode::Initialize,
        ))
    } else {
        Ok((
            ironloom_config::infrastructure::database_initialization_configuration(values)
                .map_err(|_| StartupError)?,
            DependencyMode::InitializeDatabase,
        ))
    }
}
/// Explicit fresh-schema initialization on the selected PostgreSQL connection only.
/// Native managed dependencies initialize only through this command; existing schemas are rejected.
pub async fn initialize_selected_database() -> Result<(), StartupError> {
    let values = std::env::vars().collect();
    let token = required(ironloom_config::IRONLOOM_INSTALLER_TOKEN_ENV)?;
    let (configuration, mode) = initialization_configuration(&values)?;
    let dependencies = DependencyServices::open(&configuration, mode)
        .await
        .map_err(|_| StartupError)?;
    let result = async {
        let store = Store::connect(dependencies.database_url())
            .await
            .map_err(|_| StartupError)?;
        let installation =
            ActorId::new(uuid::Uuid::new_v4().to_string()).map_err(|_| StartupError)?;
        let result = store
            .initialize(&installation, token.as_bytes())
            .await
            .map_err(|_| StartupError);
        store.close().await;
        result
    }
    .await;
    let shutdown = dependencies.shutdown().await.map_err(|_| StartupError);
    result.and(shutdown)
}
/// Installs the fresh-only grant metadata hook after the pinned upstream schema initializer.
/// This command never migrates, changes existing tuples or initializes application storage.
pub async fn initialize_grant_events() -> Result<(), StartupError> {
    use ironloom_storage::grant_changes::{grant_reader_access, install_grant_hook};
    let owner = required(OPENFGA_DATABASE_URL_ENV)?;
    let reader = required(ironloom_core::OPENFGA_GRANT_READER_URL_ENV)?;
    install_grant_hook(&owner).await.map_err(|_| StartupError)?;
    grant_reader_access(&owner, &reader)
        .await
        .map_err(|_| StartupError)?;
    check_grant_events().await
}
/// Verifies an existing committed-grant reader without installing or repairing anything.
pub async fn check_grant_events() -> Result<(), StartupError> {
    let url = required(ironloom_core::OPENFGA_GRANT_READER_URL_ENV)?;
    let reader = ironloom_storage::grant_changes::GrantChangeReader::connect(&url)
        .await
        .map_err(|_| StartupError)?;
    reader.close().await;
    Ok(())
}
/// Starts the authenticated service against the selected existing installation.
/// Existing managed dependencies may start or attach; Serve never initializes storage or falls back.
pub async fn serve(bind: &str) -> Result<(), ServiceTeardown> {
    let telemetry =
        ironloom_observability::telemetry::Telemetry::from_env().map_err(|_| StartupError)?;
    telemetry.install().map_err(|_| StartupError)?;
    let result = serve_inner(
        bind,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        reported_local_installations()?,
    )
    .await;
    // Blocking exporter settlement is separate from runtime/physical ownership cleanup.
    let telemetry_result = tokio::task::spawn_blocking(move || telemetry.shutdown())
        .await
        .map_err(|_| ServiceTeardown::from(StartupError));
    merge_teardown(result, telemetry_result)
}
async fn serve_inner(
    bind: &str,
    #[cfg(any(target_os = "linux", target_os = "macos"))] installations: LocalInstallations,
) -> Result<(), ServiceTeardown> {
    let values = std::env::vars().collect();
    let node =
        ironloom_config::infrastructure::node_configuration(&values).map_err(|_| StartupError)?;
    let configuration = ironloom_config::infrastructure::dependency_configuration(&values)
        .map_err(|_| StartupError)?;
    let private = [
        configuration.state_root.as_deref(),
        configuration.managed_root.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    ironloom_storage::roots::validate_private_roots(
        &private,
        &[
            std::path::Path::new(&node.roots.projects),
            std::path::Path::new(&node.roots.models),
        ],
    )
    .map_err(|_| StartupError)?;
    let dependencies = DependencyServices::open(&configuration, DependencyMode::Serve)
        .await
        .map_err(|_| StartupError)?;
    let result = async {
        let store = Store::connect(dependencies.database_url())
            .await
            .map_err(|_| StartupError)?;
        let result = serve_selected(
            bind,
            &store,
            &dependencies,
            node,
            configuration.state_root.as_deref(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            installations,
        )
        .await;
        // Inner transport/background tasks and their pool clones have dropped before native shutdown.
        store.close().await;
        result
    }
    .await;
    let shutdown = dependencies.shutdown().await.map_err(|_| StartupError);
    merge_teardown(result, shutdown.map_err(Into::into))
}
async fn serve_selected(
    bind: &str,
    store: &Store,
    dependencies: &DependencyServices,
    node: ironloom_config::infrastructure::NodeConfiguration,
    _state_root: Option<&std::path::Path>,
    #[cfg(any(target_os = "linux", target_os = "macos"))] installations: LocalInstallations,
) -> Result<(), ServiceTeardown> {
    use base64::Engine;
    store.installation().await.map_err(|_| StartupError)?;
    let client = OpenFga::new(
        dependencies.openfga_url().ok_or(StartupError)?.to_owned(),
        dependencies.openfga_token().map(str::to_owned),
    )
    .map_err(|_| StartupError)?;
    let authority = Arc::new(
        LiveAuthority::open(store.clone(), client)
            .await
            .map_err(|_| StartupError)?
            .with_grant_reader(dependencies.grant_reader_url().ok_or(StartupError)?)
            .await
            .map_err(|_| StartupError)?,
    );
    let encoded = required(ironloom_config::IRONLOOM_CONFIG_KEY_ENV)?;
    let key: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| StartupError)?
        .try_into()
        .map_err(|_| StartupError)?;
    let auth = Arc::new(
        AuthenticationBackend::new(
            store.clone(),
            authority.clone(),
            SecretCipher::new(&key),
            connections()?,
        )
        .await
        .map_err(|_| StartupError)?,
    );
    let public_url = required(ironloom_config::IRONLOOM_PUBLIC_URL_ENV)?;
    let backend = FactoryBackend::new(
        store.clone(),
        auth.clone(),
        authority.clone(),
        BackendInfrastructure {
            node_id: node.node_id.clone(),
            projects_root: node.roots.projects.clone().into(),
            providers: Default::default(),
            engines: vec![],
            devices: vec![],
            sandbox_available: false,
        },
    )
    .await
    .map_err(|_| StartupError)?
    .with_remote_http();
    #[cfg(target_os = "linux")]
    let command_runner = match (
        crate::command_supervision::delegated_root(&std::env::vars().collect()).await,
        std::env::current_exe(),
    ) {
        (Some(root), Ok(helper)) => {
            ironloom_workers::sandbox::Runner::new(helper, PACKAGED_BUBBLEWRAP.into(), root).ok()
        }
        _ => None,
    };
    #[cfg(target_os = "macos")]
    let command_runner = std::env::current_exe().ok().and_then(|helper| {
        ironloom_workers::sandbox::Runner::new(helper, SYSTEM_SEATBELT.into()).ok()
    });
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let backend = match command_runner {
        Some(runner) => {
            match backend
                .with_qualified_command_runner(Arc::new(runner))
                .await
            {
                Ok(backend) => backend,
                Err(error) => {
                    authority.close_grant_reader().await;
                    #[cfg(target_os = "linux")]
                    return Err(ServiceTeardown::allocation(error.allocation));
                    #[cfg(target_os = "macos")]
                    {
                        let _ = error;
                        return Err(StartupError.into());
                    }
                }
            }
        }
        None => backend,
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let local = match packaged_device_factory(_state_root) {
        Some(factory) => {
            backend
                .start_local_resources_deferred(
                    node.roots.models.clone().into(),
                    installations,
                    factory,
                )
                .await
        }
        None => {
            backend
                .start_local_resources(node.roots.models.clone().into(), installations, None)
                .await
        }
    }
    .map_err(|_| StartupError)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let backend = local.backend();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let backend = Arc::new(backend);
    let serving = async {
        let transport = AuthTransport::new(auth, &public_url).map_err(|_| StartupError)?;
        let limits = crate::configured_download_limits().map_err(|_| StartupError)?;
        let downloads = Arc::new(
            crate::source_downloads::SourceDownloads::new(
                store.clone(),
                backend.clone(),
                node.roots.models.clone().into(),
                ironloom_models::sources::downloads::DownloadLimits {
                    per_file_bytes: limits.per_file_bytes.get(),
                    transfer_bytes: limits.per_transfer_bytes.get(),
                },
                Arc::new(crate::source_downloads::OfficialSourceCatalogs),
            )
            .map_err(|_| StartupError)?,
        );
        let app = axum::Router::new()
            .route("/healthz", axum::routing::get(|| async { "ok" }))
            .merge(crate::http::readiness_router(authority.clone()));
        let prefix = url::Url::parse(&public_url)
            .map_err(|_| StartupError)?
            .path()
            .trim_end_matches('/')
            .to_owned();
        let routes = router(transport.clone()).merge(crate::http::factory::router(
            crate::http::factory::FactoryTransport::new(backend.clone(), transport)
                .with_downloads(downloads.clone()),
        ));
        let routes = match ironloom_config::infrastructure::operator_assets_root(
            &std::env::vars().collect(),
        )
        .map_err(|_| StartupError)?
        {
            Some(root) => routes.merge(
                crate::http::operator_assets::router(root, &prefix)
                    .await
                    .map_err(|_| StartupError)?,
            ),
            None => routes,
        };
        let app = if prefix.is_empty() {
            app.merge(routes)
        } else {
            app.nest_service(&prefix, routes)
        };
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .map_err(|_| StartupError)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let dispatch = backend
            .start_node_dispatch()
            .await
            .map_err(|_| StartupError)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let dispatch_stop = dispatch.stop_signal();
        let maintenance = backend.start_maintenance().await;
        if maintenance.is_err() {
            backend.close_subscriptions();
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (maintenance, dispatch) =
            settle_maintenance_registration(maintenance, dispatch).await?;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let maintenance = maintenance.map_err(|_| StartupError)?;
        let native = backend
            .clone()
            .start_native_connections(_state_root.map(std::path::Path::to_path_buf), downloads)
            .await;
        if native.is_err() {
            backend.close_subscriptions();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let dispatch_result = dispatch_teardown(dispatch.finish().await);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let dispatch_result = Ok(());
            let maintenance_result = maintenance
                .await
                .map_err(|_| ServiceTeardown::from(StartupError))
                .and_then(|result| result.map_err(|_| ServiceTeardown::from(StartupError)));
            return merge_teardown(
                merge_teardown(Err(StartupError.into()), dispatch_result),
                maintenance_result,
            );
        }
        let native = native.map_err(|_| StartupError)?;
        let transport_backend = backend.clone();
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                shutdown().await;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                dispatch_stop.send_replace(true);
                transport_backend.close_subscriptions();
            })
            .await
            .map_err(|_| StartupError);
        // A serve error can finish before its shutdown future runs. Stop new recovery admission on
        // both exits, then keep all owning pools alive while the actual current work settles.
        backend.close_subscriptions();
        // Keep the backend and store alive until the same admitted enrollment/socket work settles.
        let native_result = native
            .finish()
            .await
            .map_err(|_| ServiceTeardown::from(StartupError));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let dispatch_result = dispatch_teardown(dispatch.finish().await);
        let maintenance_result = maintenance
            .await
            .map_err(|_| ServiceTeardown::from(StartupError))
            .and_then(|result| result.map_err(|_| ServiceTeardown::from(StartupError)));
        let result = merge_teardown(
            merge_teardown(result.map_err(Into::into), native_result),
            maintenance_result,
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let result = merge_teardown(result, dispatch_result);
        result
    }
    .await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let serving = merge_teardown(
        serving,
        local
            .finish()
            .await
            .map_err(|_| ServiceTeardown::from(StartupError)),
    );
    authority.close_grant_reader().await;
    serving
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn packaged_device_factory(
    state_root: Option<&std::path::Path>,
) -> Option<Arc<dyn crate::backend::LocalDeviceFactory>> {
    let bytes = ironloom_models::devices::native::packaged_metal_helper()?;
    Some(Arc::new(PackagedDevices {
        root: state_root?.to_path_buf(),
        bytes,
    }))
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PackagedDevices {
    root: std::path::PathBuf,
    bytes: &'static [u8],
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl crate::backend::LocalDeviceFactory for PackagedDevices {
    fn bind(
        &self,
        enrollment: ironloom_storage::factory::NodeEnrollment,
    ) -> ironloom_core::BoxFuture<
        '_,
        Result<
            Arc<ironloom_models::devices::native::NativeDevices>,
            ironloom_service::factory::ServiceError,
        >,
    > {
        Box::pin(async move {
            use ironloom_models::devices::native::{NativeDevices, Probe};
            use ironloom_service::factory::ServiceError;
            let root = self.root.clone();
            let bytes = self.bytes;
            let runner =
                tokio::task::spawn_blocking(move || materialized_metal_runner(&root, bytes))
                    .await
                    .map_err(|_| ServiceError::Unavailable)?
                    .map_err(|_| ServiceError::Unavailable)?;
            Ok(Arc::new(NativeDevices::new(
                enrollment.host_id.clone(),
                Probe::Metal,
                Arc::new(runner),
            )))
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn materialized_metal_runner(
    state_root: &std::path::Path,
    bytes: &[u8],
) -> Result<ironloom_models::devices::native::ProcessRunner, StartupError> {
    let executable = ironloom_storage::managed::materialize_executable(state_root, bytes)
        .map_err(|_| StartupError)?;
    ironloom_models::devices::native::ProcessRunner::packaged_metal(
        executable.path().to_path_buf(),
        executable.sha256(),
    )
    .map_err(|_| StartupError)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type LocalInstallations = Vec<Arc<dyn crate::local_engines::LocalEngineInstallation>>;

/// Says which engines this build contains and returns the same list for registration.
/// It is a build fact: it does not say that a device is present or that a model can load.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn reported_local_installations() -> Result<LocalInstallations, StartupError> {
    use std::io::Write;
    let installations = compiled_local_installations()?;
    let report = local_engine_report(&installations);
    tracing::info!(target: ironloom_observability::telemetry::TARGET, "{report}");
    // A closed console must not stop the service.
    let _ = writeln!(std::io::stdout(), "{report}");
    Ok(installations)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local_engine_report(
    installations: &[Arc<dyn crate::local_engines::LocalEngineInstallation>],
) -> String {
    if installations.is_empty() {
        return "this build has no local engine".to_owned();
    }
    let engines: Vec<_> = installations
        .iter()
        .map(|installation| {
            let capabilities = installation.capabilities();
            let engine = &capabilities.engine;
            format!(
                "{} {} for {}",
                engine.name.as_str(),
                engine.version.as_str(),
                engine.backend.as_str()
            )
        })
        .collect();
    format!("local engines built in: {}", engines.join(", "))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn compiled_local_installations() -> Result<LocalInstallations, StartupError> {
    let profiles = [
        ironloom_models::engines::compiled_mistral_capabilities(),
        ironloom_models::engines::compiled_mistral_metal_capabilities(),
    ];
    let mut installations: LocalInstallations = Vec::new();
    for profile in profiles {
        if let Some(capabilities) = profile.map_err(|_| StartupError)? {
            installations.push(Arc::new(
                crate::local_engines::PinnedMistralInstallation::new(capabilities)
                    .map_err(|_| StartupError)?,
            ));
        }
    }
    Ok(installations)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
type MaintenanceTask = tokio::task::JoinHandle<Result<(), ironloom_service::factory::ServiceError>>;

/// Retains and joins original dispatch work before a failed maintenance registration can trigger
/// dependency teardown. Success returns the same owned handles for the normal shutdown sequence.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn settle_maintenance_registration(
    maintenance: Result<MaintenanceTask, ironloom_service::factory::ServiceError>,
    dispatch: crate::backend::NodeDispatch,
) -> Result<(MaintenanceTask, crate::backend::NodeDispatch), ServiceTeardown> {
    match maintenance {
        Ok(maintenance) => Ok((maintenance, dispatch)),
        Err(_) => {
            // Stop admission and join actual fencing/drain work while all owning pools stay open.
            let mut error = ServiceTeardown::from(StartupError);
            if let Err(joined) = dispatch_teardown(dispatch.finish().await) {
                error.pending.extend(joined.pending);
            }
            Err(error)
        }
    }
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {_=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{}}
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn earlier_service_failure_preserves_all_final_dispatch_reports_without_logging_payloads() {
        use crate::backend::{DispatchTeardown, PendingCommandReport};
        use ironloom_core::{
            CommandCleanupReceipt, CommandExecutionFacts, CommandProcessIdentity, Counter,
        };
        use ironloom_storage::postgres::dispatch::DispatchLease;
        const PRIVATE_OUTPUT: &[u8] = b"private captured command output";
        let root = CommandProcessIdentity::Linux {
            boot: ActorId::new("test-boot").unwrap(),
            pid: 41,
            start: Counter::new(7),
        };
        let stage = CommandProcessIdentity::Linux {
            boot: ActorId::new("test-boot").unwrap(),
            pid: 42,
            start: Counter::new(8),
        };
        let claim = DispatchLease {
            assignment_id: ironloom_core::AssignmentId::new("test-assignment").unwrap(),
            project_id: ironloom_core::ProjectId::new("test-project").unwrap(),
            node_id: ironloom_core::NodeId::new("test-node").unwrap(),
            instance: ActorId::new("test-instance").unwrap(),
            fence: Counter::new(3),
            expires_at_ms: Counter::new(11),
            body: serde_json::json!({}),
        };
        let mut facts = CommandExecutionFacts::empty();
        let scope = ironloom_core::LinuxCommandScope {
            boot: ActorId::new("test-boot").unwrap(),
            operation: ActorId::new("original-operation").unwrap(),
            kernel_id: Counter::new(9),
        };
        facts.closure = Some(CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: scope.clone(),
        });
        facts.stdout.captured = PRIVATE_OUTPUT.to_vec();
        facts.stdout.total_bytes = Counter::new(PRIVATE_OUTPUT.len() as u64);
        facts.stdout.state = ironloom_core::CommandStreamState::Complete;
        facts.stderr.state = ironloom_core::CommandStreamState::Failed {
            error: ironloom_core::CommandStreamError::Read,
        };
        let operation = ActorId::new("original-operation").unwrap();
        let report = PendingCommandReport {
            #[cfg(target_os = "linux")]
            allocation: None,
            operation: operation.clone(),
            scope: Some(scope),
            not_started: false,
            claim: claim.clone(),
            root: Some(root.clone()),
            stage: Some(stage.clone()),
            release_acknowledged: true,
            facts: facts.clone(),
        };
        let dispatch = dispatch_teardown(DispatchTeardown {
            result: Err(ironloom_service::factory::ServiceError::Unavailable),
            pending: vec![report],
        });
        let mut error = merge_teardown(Err(StartupError.into()), dispatch).unwrap_err();
        assert_eq!(error.pending_reports().len(), 1);
        assert!(error.to_string().starts_with(&StartupError.to_string()));
        assert!(error.to_string().contains("; 1 original"));
        let redacted = format!("{error:?} {error}");
        assert!(!redacted.contains(std::str::from_utf8(PRIVATE_OUTPUT).unwrap()));
        assert!(!redacted.contains(operation.as_str()));
        let mut reports = error.take_pending_reports();
        let original = reports.pop().unwrap();
        assert!(
            reports.is_empty(),
            "the exact original report transfers only once"
        );
        assert_eq!(original.operation, operation);
        assert_eq!(original.root, Some(root));
        assert_eq!(original.stage, Some(stage));
        assert_eq!(original.claim.assignment_id, claim.assignment_id);
        assert_eq!(original.claim.instance, claim.instance);
        assert_eq!(original.claim.fence, claim.fence);
        assert!(!original.not_started);
        assert!(original.release_acknowledged);
        assert_eq!(original.facts, facts);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn engine_report_names_every_engine_with_its_version_and_backend() {
        use ironloom_core::ActorId;
        use ironloom_models::{
            engines::runtime::{Driver, EngineAuthority},
            factory::{
                CapabilitySupport, EngineCapabilities, EngineCapabilitiesData, EngineIdentity,
                EngineIdentityData,
            },
            providers::AdapterError,
        };
        struct Listed(EngineCapabilities);
        impl crate::local_engines::LocalEngineInstallation for Listed {
            fn capabilities(&self) -> EngineCapabilities {
                self.0.clone()
            }
            fn driver(&self, _: Arc<dyn EngineAuthority>) -> Result<Arc<dyn Driver>, AdapterError> {
                panic!("a report must not build a driver")
            }
            #[cfg(target_os = "linux")]
            fn helper(&self) -> Option<crate::backend::EngineHelperPolicy> {
                panic!("a report must not select a helper")
            }
        }
        let listed = |name, version, backend| {
            let id = |text: &str| ActorId::new(text).unwrap();
            let engine = EngineIdentity::new(EngineIdentityData {
                name: id(name),
                version: id(version),
                backend: id(backend),
                configuration_hash: id("fixture-hash"),
            })
            .unwrap();
            let capabilities = EngineCapabilities::new(EngineCapabilitiesData {
                engine,
                architectures: vec![],
                formats: vec![id("safetensors")],
                quantizations: vec![],
                streaming: true,
                tools: false,
                draft_models: CapabilitySupport::Unknown,
                context_cache: CapabilitySupport::Unknown,
                batching: CapabilitySupport::Unknown,
                multi_gpu: CapabilitySupport::Unsupported,
                accelerators: vec![],
                max_context_tokens: None,
            })
            .unwrap();
            Arc::new(Listed(capabilities)) as Arc<dyn crate::local_engines::LocalEngineInstallation>
        };
        assert_eq!(local_engine_report(&[]), "this build has no local engine");
        assert_eq!(
            local_engine_report(&[listed("first", "1", "cpu"), listed("second", "2", "metal")]),
            "local engines built in: first 1 for cpu, second 2 for metal"
        );
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn startup_cause_survives_either_merge_order_and_is_never_claimed_by_other_failures() {
        use crate::backend::DispatchTeardown;
        let cause = StartupError.to_string();
        let dispatch = || {
            dispatch_teardown(DispatchTeardown {
                result: Err(ironloom_service::factory::ServiceError::Unavailable),
                pending: vec![],
            })
        };
        let startup = || Err(ServiceTeardown::from(StartupError));
        for (left, right, claimed) in [
            (startup(), Ok(()), true),
            (Ok(()), startup(), true),
            (startup(), dispatch(), true),
            (dispatch(), startup(), true),
            (dispatch(), Ok(()), false),
            (dispatch(), dispatch(), false),
        ] {
            let message = merge_teardown(left, right).unwrap_err().to_string();
            assert_eq!(message.contains(&cause), claimed, "{message}");
            assert!(message.contains("0 original"), "{message}");
        }
        assert!(merge_teardown(Ok(()), Ok(())).is_ok());
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn packaged_metadata_constructor_materializes_verified_bytes_without_execution() {
        use ironloom_models::devices::native::{Probe, ProbeRunner};
        use std::os::unix::fs::PermissionsExt;
        const INERT_ARTIFACT: &[u8] = b"inert packaged artifact; not an executable program";
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let first = materialized_metal_runner(root.path(), INERT_ARTIFACT).unwrap();
        let second = materialized_metal_runner(root.path(), INERT_ARTIFACT).unwrap();
        assert_eq!(
            first.configuration_binding(Probe::Metal),
            second.configuration_binding(Probe::Metal),
            "same verified publication retains its immutable observer descriptor"
        );
        assert!(materialized_metal_runner(&root.path().join("missing"), INERT_ARTIFACT).is_err());
        // Invalid executable bytes still construct: neither materialization nor construction runs it.
    }
    #[test]
    fn external_database_initializer_keeps_minimal_inputs_and_invalid_explicit_values_fail() {
        let mut values = BTreeMap::from([(
            DATABASE_ENV.to_owned(),
            "postgres://operator@localhost/application".to_owned(),
        )]);
        let (selected, mode) = initialization_configuration(&values).unwrap();
        assert!(mode == DependencyMode::InitializeDatabase);
        assert!(selected.openfga_url.is_none());
        assert!(selected.state_root.is_none());
        assert!(selected.config_key.is_none());
        values.insert(DATABASE_ENV.to_owned(), String::new());
        assert!(initialization_configuration(&values).is_err());
        values.insert(
            DATABASE_ENV.to_owned(),
            "https://localhost/database".to_owned(),
        );
        assert!(initialization_configuration(&values).is_err());
    }
    #[test]
    fn native_initializer_requires_explicit_private_configuration_without_node_or_worker_roots() {
        let mut values = BTreeMap::new();
        assert!(initialization_configuration(&values).is_err());
        values.insert(
            ironloom_config::IRONLOOM_STATE_ROOT_ENV.to_owned(),
            "/private/service".to_owned(),
        );
        values.insert(
            ironloom_config::infrastructure::MANAGED_DATABASE_ROOT_ENV.to_owned(),
            "/private/database".to_owned(),
        );
        values.insert(
            ironloom_config::IRONLOOM_CONFIG_KEY_ENV.to_owned(),
            "CwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCwsLCws=".to_owned(),
        );
        let (selected, mode) = initialization_configuration(&values).unwrap();
        assert!(mode == DependencyMode::Initialize);
        assert!(selected.database_url.is_none());
        assert!(selected.openfga_url.is_none());
    }
}
