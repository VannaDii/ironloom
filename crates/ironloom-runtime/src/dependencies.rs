//! Managed native dependency composition. External failures never select a replacement service.
//! Only storage handles private files; loss of this handle never kills uncertain/recovered children.
use ironloom_config::infrastructure::DependencyConfiguration;
use ironloom_storage::managed::{
    ManagedCluster, ManagedConsumer, ManagedDatabase, ManagedMaterial, ManagedProcess,
    ManagedService, ManagedState,
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};
mod process;
mod readiness;
const START_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const POSTGRES_MAJOR: &str = "18";
const OPENFGA_VERSION: &str = "1.23.0";
const APPLICATION_ROLE: &str = "ironloom";
const FGA_ROLE: &str = "openfga";
const ADMIN_ROLE: &str = "ironloom_admin";
const LOOPBACK: &str = "127.0.0.1";

/// Explicit lifecycle purpose. Serve never initializes either service's schema.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum DependencyMode {
    /// Start/attach existing initialized native dependencies only.
    Serve,
    /// Explicit fresh native initialization, including separately owned authorization storage.
    Initialize,
    /// Existing database-only initializer, without selecting or managing OpenFGA.
    InitializeDatabase,
}
/// Redacted lifecycle failure; connection strings, credentials and command output are never included.
#[derive(Debug, thiserror::Error)]
#[error("selected dependency unavailable")]
pub struct DependencyError;
impl From<ironloom_storage::managed::ManagedError> for DependencyError {
    fn from(_: ironloom_storage::managed::ManagedError) -> Self {
        Self
    }
}

/// Selected authenticated endpoints and current local consumer/owner lifetime.
/// Dropping preserves child services. Call `shutdown` only after service connection pools close.
pub struct DependencyServices {
    database_url: String,
    openfga_url: Option<String>,
    openfga_token: Option<String>,
    grant_reader_url: Option<String>,
    state: Option<ManagedState>,
    consumer: Option<ManagedConsumer>,
    postgres: Option<Child>,
    openfga: Option<Child>,
    postgres_admin: Option<String>,
    postgres_bin: PathBuf,
    cluster: Option<ManagedCluster>,
    fga_application: String,
    probes: Vec<ironloom_storage::managed::ManagedProbe>,
}
impl DependencyServices {
    /// Current local managed bootstrap observation; never service lifecycle authority.
    pub fn managed_observation(
        &self,
        service: ManagedService,
    ) -> Option<ironloom_storage::managed::ManagedProbeSnapshot> {
        self.probes
            .iter()
            .find(|probe| probe.service() == service)
            .map(|probe| probe.current())
    }
    /// Shares persisted current bootstrap state without starting another probe loop.
    pub fn subscribe_managed(
        &self,
        service: ManagedService,
    ) -> Option<tokio::sync::watch::Receiver<ironloom_storage::managed::ManagedProbeSnapshot>> {
        self.probes
            .iter()
            .find(|probe| probe.service() == service)
            .map(|probe| probe.subscribe())
    }
    /// Resolves explicit external endpoints or starts/attaches the designated native services.
    /// No configured external failure falls back to managed storage; no mode initializes Ironloom.
    pub async fn open(
        config: &DependencyConfiguration,
        mode: DependencyMode,
    ) -> Result<Self, DependencyError> {
        let manage_pg = config.database_url.is_none();
        let manage_fga = mode != DependencyMode::InitializeDatabase && config.openfga_url.is_none();
        let managed = manage_pg || manage_fga;
        let mut state = if managed {
            let root = config.state_root.clone().ok_or(DependencyError)?;
            let key = config.config_key.ok_or(DependencyError)?;
            Some(
                tokio::task::spawn_blocking(move || {
                    ManagedState::open(&root, &key, mode != DependencyMode::Serve)
                })
                .await
                .map_err(|_| DependencyError)??,
            )
        } else {
            None
        };
        let mut fresh = false;
        let material = if let Some(state) = &state {
            match state.material()? {
                Some(material) => Some(material),
                None if mode != DependencyMode::Serve && state.is_owner() => {
                    // Fresh credentials never authorize starting/adopting an existing cluster.
                    if manage_pg {
                        let cluster = ManagedCluster::open(
                            config.managed_root.as_ref().ok_or(DependencyError)?,
                            true,
                        )?;
                        if cluster.initialized()? {
                            return Err(DependencyError);
                        }
                    }
                    fresh = true;
                    let (postgres_port, openfga_port) = free_ports(manage_pg, manage_fga)?;
                    let material = ManagedMaterial {
                        generation: uuid::Uuid::new_v4().to_string(),
                        database_root: if manage_pg {
                            config.managed_root.clone()
                        } else {
                            None
                        },
                        external_database_url: if !manage_pg && manage_fga {
                            config.database_url.clone()
                        } else {
                            None
                        },
                        external_fga_datastore: if !manage_pg && manage_fga {
                            config.openfga_database_url.clone()
                        } else {
                            None
                        },
                        postgres_port,
                        openfga_port,
                        postgres_password: secret(),
                        application_password: secret(),
                        openfga_password: secret(),
                        openfga_token: secret(),
                    };
                    state.initialize_material(&material)?;
                    Some(material)
                }
                None => return Err(DependencyError),
            }
        } else {
            None
        };
        if let Some(material) = &material
            && (material.database_root.as_ref()
                != if manage_pg {
                    config.managed_root.as_ref()
                } else {
                    None
                }
                || (!manage_pg
                    && manage_fga
                    && (material.external_database_url != config.database_url
                        || material.external_fga_datastore != config.openfga_database_url)))
        {
            return Err(DependencyError);
        }
        let mut result = Self {
            database_url: config.database_url.clone().unwrap_or_default(),
            openfga_url: if mode == DependencyMode::InitializeDatabase {
                None
            } else {
                config.openfga_url.clone()
            },
            grant_reader_url: config.openfga_grant_reader_url.clone(),
            openfga_token: if mode == DependencyMode::InitializeDatabase {
                None
            } else {
                config.openfga_token.clone()
            },
            state: None,
            consumer: None,
            postgres: None,
            openfga: None,
            postgres_admin: None,
            postgres_bin: binary(config, "pg_ctl"),
            cluster: None,
            fga_application: String::new(),
            probes: Vec::new(),
        };
        if manage_pg {
            let material = material.as_ref().ok_or(DependencyError)?;
            let root = config.managed_root.as_ref().ok_or(DependencyError)?;
            if material.database_root.as_ref() != Some(root) {
                return Err(DependencyError);
            }
            let cluster = ManagedCluster::open(root, mode != DependencyMode::Serve)?;
            let initialized = cluster.initialized()?;
            if fresh && initialized || !initialized && (!fresh || mode == DependencyMode::Serve) {
                return Err(DependencyError);
            }
            version(&binary(config, "postgres"), POSTGRES_MAJOR, true).await?;
            version(&binary(config, "initdb"), POSTGRES_MAJOR, true).await?;
            version(&binary(config, "pg_ctl"), POSTGRES_MAJOR, true).await?;
            let state_ref = state.as_ref().ok_or(DependencyError)?;
            if !initialized {
                if !state_ref.is_owner() {
                    return Err(DependencyError);
                }
                let password = state_ref.password_file(&material.postgres_password)?;
                run(Command::new(binary(config, "initdb"))
                    .arg("-D")
                    .arg(cluster.data_path())
                    .arg("-U")
                    .arg(ADMIN_ROLE)
                    .arg("--pwfile")
                    .arg(password.path())
                    .arg("--auth-local=scram-sha-256")
                    .arg("--auth-host=scram-sha-256")
                    .arg("--no-locale")
                    .arg("--encoding=UTF8"))
                .await?;
            }
            let port = material.postgres_port.ok_or(DependencyError)?;
            let admin = database_url(
                port,
                ADMIN_ROLE,
                &material.postgres_password,
                "postgres",
                None,
            )?;
            let status = Command::new(binary(config, "pg_ctl"))
                .arg("status")
                .arg("-D")
                .arg(cluster.data_path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .map_err(|_| DependencyError)?;
            if !status.success() {
                if status.code() != Some(3) || !state_ref.is_owner() {
                    return Err(DependencyError);
                }
                require_previous_stopped(state_ref, ManagedService::Postgres, material).await?;
                let child = spawn(
                    Command::new(binary(config, "postgres"))
                        .arg("-D")
                        .arg(cluster.data_path())
                        .arg("-h")
                        .arg(LOOPBACK)
                        .arg("-p")
                        .arg(port.to_string())
                        .arg("-k")
                        .arg("")
                        .arg("-c")
                        .arg("password_encryption=scram-sha-256"),
                )
                .await?;
                record_child(state_ref, ManagedService::Postgres, material, &child).await?;
                result.postgres = Some(child);
            }
            let (database, probe) = readiness::database(state_ref, material, &admin).await?;
            if let Some(probe) = probe {
                result.probes.push(probe);
            }
            if !initialized {
                database.provision(material).await?;
            }
            database.close().await;
            result.database_url = database_url(
                port,
                APPLICATION_ROLE,
                &material.application_password,
                APPLICATION_ROLE,
                None,
            )?;
            result.postgres_admin = Some(admin);
            result.cluster = Some(cluster);
        }
        // External and managed selected application connections authenticate before returning.
        let database = connect_database(&result.database_url).await?;
        database.close().await;
        if manage_fga {
            let state_ref = state.as_ref().ok_or(DependencyError)?;
            let material = material.as_ref().ok_or(DependencyError)?;
            let port = material.openfga_port.ok_or(DependencyError)?;
            result.fga_application = format!("ironloom-managed-openfga-{}", material.generation);
            let datastore = if manage_pg {
                database_url(
                    material.postgres_port.ok_or(DependencyError)?,
                    FGA_ROLE,
                    &material.openfga_password,
                    FGA_ROLE,
                    Some(&result.fga_application),
                )?
            } else {
                config.openfga_database_url.clone().ok_or(DependencyError)?
            };
            let datastore = normalize_datastore_selector(&datastore)?;
            if manage_pg {
                result.grant_reader_url = Some(database_url(
                    material.postgres_port.ok_or(DependencyError)?,
                    APPLICATION_ROLE,
                    &material.application_password,
                    FGA_ROLE,
                    None,
                )?);
            }
            let reader_url = result.grant_reader_url.as_deref().ok_or(DependencyError)?;

            let endpoint = format!("http://{LOOPBACK}:{port}/");
            version(&config.openfga_bin, OPENFGA_VERSION, false).await?;
            if !fresh {
                let database = connect_database(&datastore).await?;
                database.require_initialized().await?;
                database.close().await;
                ironloom_storage::grant_changes::require_grant_hook(&datastore)
                    .await
                    .map_err(|_| DependencyError)?;
            }
            let already_ready = fga_ready(&endpoint, Some(&material.openfga_token)).await;
            if !already_ready
                && previous_running(state_ref, ManagedService::OpenFga, material).await?
            {
                // A live recovered FGA may need to reconnect after PostgreSQL restarts.
                // Wait for the same authenticated service; never launch a second process.
                // The single shared bounded probe below waits for this original process.
            } else if !already_ready {
                if !state_ref.is_owner() {
                    return Err(DependencyError);
                }
                require_previous_stopped(state_ref, ManagedService::OpenFga, material).await?;
                if mode != DependencyMode::Serve && fresh {
                    let database = connect_database(&datastore).await?;
                    database.require_empty().await?;
                    database.close().await;
                    run(Command::new(&config.openfga_bin)
                        .arg("migrate")
                        .env("OPENFGA_DATASTORE_ENGINE", "postgres")
                        .env("OPENFGA_DATASTORE_URI", &datastore))
                    .await?;
                } else if fresh {
                    return Err(DependencyError);
                }
                let database = connect_database(&datastore).await?;
                database.require_initialized().await?;
                database.close().await;
                if fresh {
                    ironloom_storage::grant_changes::install_grant_hook(&datastore)
                        .await
                        .map_err(|_| DependencyError)?;
                    ironloom_storage::grant_changes::grant_reader_access(&datastore, reader_url)
                        .await
                        .map_err(|_| DependencyError)?;
                }
                ironloom_storage::grant_changes::require_grant_hook(&datastore)
                    .await
                    .map_err(|_| DependencyError)?;
                let child = spawn(
                    Command::new(&config.openfga_bin)
                        .arg("run")
                        .env("OPENFGA_DATASTORE_ENGINE", "postgres")
                        .env("OPENFGA_DATASTORE_URI", &datastore)
                        .env("OPENFGA_HTTP_ADDR", format!("{LOOPBACK}:{port}"))
                        .env("OPENFGA_GRPC_ADDR", format!("{LOOPBACK}:0"))
                        .env("OPENFGA_AUTHN_METHOD", "preshared")
                        .env("OPENFGA_AUTHN_PRESHARED_KEYS", &material.openfga_token)
                        .env("OPENFGA_PLAYGROUND_ENABLED", "false")
                        .env("OPENFGA_METRICS_ENABLED", "false"),
                )
                .await?;
                record_child(state_ref, ManagedService::OpenFga, material, &child).await?;
                result.openfga = Some(child);
            }
            ironloom_storage::grant_changes::require_grant_hook(&datastore)
                .await
                .map_err(|_| DependencyError)?;
            let probe = readiness::openfga(state_ref, material, &endpoint, already_ready).await?;
            if let Some(probe) = probe {
                result.probes.push(probe);
            }
            result.openfga_url = Some(endpoint);
            result.openfga_token = Some(material.openfga_token.clone());
        } else if let Some(endpoint) = &result.openfga_url
            && !fga_ready(endpoint, result.openfga_token.as_deref()).await
        {
            return Err(DependencyError);
        }
        result.consumer = Some(ManagedConsumer::open(&result.database_url).await?);
        if let Some(state) = &mut state {
            state.ready();
        }
        result.state = state;
        Ok(result)
    }
    /// Selected PostgreSQL connection, trusted composition only; never send to a worker/browser.
    pub fn database_url(&self) -> &str {
        &self.database_url
    }
    /// Selected authorization endpoint, absent only for explicit database-only initialization.
    pub fn openfga_url(&self) -> Option<&str> {
        self.openfga_url.as_deref()
    }
    /// Explicit selected grant metadata reader; absent only for database-only initialization.
    pub fn grant_reader_url(&self) -> Option<&str> {
        self.grant_reader_url.as_deref()
    }
    /// Selected service token, trusted composition only.
    pub fn openfga_token(&self) -> Option<&str> {
        self.openfga_token.as_deref()
    }
    /// Stops only exact children spawned by this handle after other service pools close.
    /// Attachers, active/uncertain consumers and recovered children are preserved.
    pub async fn shutdown(mut self) -> Result<(), DependencyError> {
        let Some(mut state) = self.state.take() else {
            return Ok(());
        };
        let (state, exclusive) = tokio::task::spawn_blocking(move || {
            let exclusive = state.exclusive_shutdown();
            (state, exclusive)
        })
        .await
        .map_err(|_| DependencyError)?;
        let _guard = state;
        if !exclusive? {
            return Ok(());
        }
        let Some(consumer) = self
            .consumer
            .take()
            .ok_or(DependencyError)?
            .exclusive_shutdown()
            .await?
        else {
            return Ok(());
        };
        // A recovered authorization process is itself an uncertain consumer of managed PostgreSQL.
        if !self.fga_application.is_empty() && self.openfga.is_none() {
            return Ok(());
        }
        let database = if let Some(url) = &self.postgres_admin {
            Some(ManagedDatabase::connect(url).await?)
        } else {
            None
        };
        if let Some(database) = &database
            && database
                .has_other_clients(&self.fga_application, consumer.backend_pid())
                .await?
        {
            database.close().await;
            return Ok(());
        }
        if let Some(child) = &mut self.openfga {
            process::terminate(child).await?;
        }
        if let Some(database) = &database {
            database.close().await;
        }
        if let Some(child) = &mut self.postgres
            && child.try_wait().map_err(|_| DependencyError)?.is_none()
        {
            run(Command::new(&self.postgres_bin)
                .arg("stop")
                .arg("-D")
                .arg(self.cluster.as_ref().ok_or(DependencyError)?.data_path())
                .arg("--mode=fast")
                .arg("--wait")
                .arg("--timeout=30"))
            .await?;
            tokio::time::timeout(START_TIMEOUT, child.wait())
                .await
                .map_err(|_| DependencyError)?
                .map_err(|_| DependencyError)?;
        }
        Ok(())
    }
}
fn binary(config: &DependencyConfiguration, name: &str) -> PathBuf {
    config
        .postgres_bin
        .as_ref()
        .map_or_else(|| PathBuf::from(name), |root| root.join(name))
}
fn secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
fn free_ports(
    postgres: bool,
    openfga: bool,
) -> Result<(Option<u16>, Option<u16>), DependencyError> {
    let listener = |enabled| {
        if enabled {
            std::net::TcpListener::bind((LOOPBACK, 0))
                .map(Some)
                .map_err(|_| DependencyError)
        } else {
            Ok(None)
        }
    };
    let postgres = listener(postgres)?;
    let openfga = listener(openfga)?;
    let port = |listener: Option<std::net::TcpListener>| {
        listener
            .map(|listener| {
                listener
                    .local_addr()
                    .map(|address| address.port())
                    .map_err(|_| DependencyError)
            })
            .transpose()
    };
    Ok((port(postgres)?, port(openfga)?))
}
fn database_url(
    port: u16,
    user: &str,
    password: &str,
    database: &str,
    application: Option<&str>,
) -> Result<String, DependencyError> {
    let mut url = url::Url::parse(&format!("postgresql://{LOOPBACK}:{port}/{database}"))
        .map_err(|_| DependencyError)?;
    url.set_username(user).map_err(|_| DependencyError)?;
    url.set_password(Some(password))
        .map_err(|_| DependencyError)?;
    if let Some(application) = application {
        url.query_pairs_mut()
            .append_pair("application_name", application);
    }
    Ok(url.into())
}
async fn run(command: &mut Command) -> Result<(), DependencyError> {
    let status = tokio::time::timeout(
        START_TIMEOUT,
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .map_err(|_| DependencyError)?
    .map_err(|_| DependencyError)?;
    if status.success() {
        Ok(())
    } else {
        Err(DependencyError)
    }
}
async fn spawn(command: &mut Command) -> Result<Child, DependencyError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .map_err(|_| DependencyError)
}
async fn version(binary: &Path, expected: &str, postgres: bool) -> Result<(), DependencyError> {
    let output = tokio::time::timeout(
        START_TIMEOUT,
        Command::new(binary)
            .arg(if postgres { "--version" } else { "version" })
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| DependencyError)?
    .map_err(|_| DependencyError)?;
    if !output.status.success() {
        return Err(DependencyError);
    }
    let version = format!(
        "{} {}",
        String::from_utf8(output.stdout).map_err(|_| DependencyError)?,
        String::from_utf8(output.stderr).map_err(|_| DependencyError)?
    );
    let valid = version_matches(&version, expected, postgres);
    if valid { Ok(()) } else { Err(DependencyError) }
}
async fn connect_database(url: &str) -> Result<ManagedDatabase, DependencyError> {
    Ok(
        tokio::time::timeout(START_TIMEOUT, ManagedDatabase::connect_primary(url))
            .await
            .map_err(|_| DependencyError)??,
    )
}
async fn fga_ready(endpoint: &str, token: Option<&str>) -> bool {
    let Ok(mut url) = url::Url::parse(endpoint) else {
        return false;
    };
    if !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.scheme(), "http" | "https")
    {
        return false;
    }
    url.set_path(&format!("{}/stores", url.path().trim_end_matches('/')));
    url.set_query(Some("page_size=1"));
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}
async fn previous_running(
    state: &ManagedState,
    service: ManagedService,
    material: &ManagedMaterial,
) -> Result<bool, DependencyError> {
    let Some(previous) = state.process(service)? else {
        return Ok(false);
    };
    if previous.generation != material.generation {
        return Err(DependencyError);
    }
    Ok(process::identity(previous.pid)
        .await?
        .is_some_and(|identity| identity == previous.identity))
}
async fn require_previous_stopped(
    state: &ManagedState,
    service: ManagedService,
    material: &ManagedMaterial,
) -> Result<(), DependencyError> {
    if previous_running(state, service, material).await? {
        Err(DependencyError)
    } else {
        Ok(())
    }
}
async fn record_child(
    state: &ManagedState,
    service: ManagedService,
    material: &ManagedMaterial,
    child: &Child,
) -> Result<(), DependencyError> {
    let pid = child.id().ok_or(DependencyError)?;
    let identity = process::identity(pid).await?.ok_or(DependencyError)?;
    state.record_process(
        service,
        &ManagedProcess {
            generation: material.generation.clone(),
            pid,
            identity,
        },
    )?;
    Ok(())
}

fn version_matches(output: &str, expected: &str, postgres: bool) -> bool {
    if postgres {
        output
            .split_once("(PostgreSQL) ")
            .and_then(|(_, version)| version.split_whitespace().next())
            .and_then(|version| version.split('.').next())
            == Some(expected)
    } else {
        output.split_whitespace().any(|token| {
            token
                .trim_matches(['`', '\'', '"', ','])
                .trim_start_matches('v')
                == expected
        })
    }
}
fn normalize_datastore_selector(datastore: &str) -> Result<String, DependencyError> {
    let mut url = url::Url::parse(datastore).map_err(|_| DependencyError)?;
    // pgx treats unknown query keys as server runtime parameters, while SQLx ignores them.
    // The common libpq options parameter selects the exact same namespace in both clients.
    if url
        .query_pairs()
        .any(|(key, _)| key == "search_path" || key == "schema" || key.starts_with("options["))
    {
        return Err(DependencyError);
    }
    // Form URL builders encode spaces as '+', which the pinned initializer passes literally.
    // Canonical percent-encoded spaces keep its selected namespace identical to SQLx.
    if let Some(query) = url.query() {
        let query = query.replace('+', "%20");
        url.set_query(Some(&query));
    }
    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selected_versions_accept_maintenance_builds_and_reject_other_engines() {
        assert!(version_matches(
            "postgres (PostgreSQL) 18.7 (Debian 18.7-1.pgdg13+5)",
            "18",
            true
        ));
        assert!(version_matches("pg_ctl (PostgreSQL) 18.7", "18", true));
        assert!(!version_matches("postgres (PostgreSQL) 17.9", "18", true));
        assert!(!version_matches("unrelated 18.7", "18", true));
        assert!(version_matches(
            "2026/11/29 OpenFGA version `v1.23.0` build from `fixture`",
            "1.23.0",
            false
        ));
        assert!(!version_matches(
            "OpenFGA version `v1.24.0`",
            "1.23.0",
            false
        ));
    }
    #[test]
    fn common_datastore_options_preserve_scope_and_reject_ignored_selectors() {
        let normalized = normalize_datastore_selector(
            "postgresql://selected/db?options=-c+search_path%3Dgrants",
        )
        .unwrap();
        assert!(normalized.contains("-c%20search_path%3Dgrants"));
        let literal=normalize_datastore_selector("postgresql://fixture:pass+literal@selected/db?options=-c+search_path%3Dgrants+-c+application_name%3Downer%2Bcopy").unwrap();
        let parsed = url::Url::parse(&literal).unwrap();
        assert_eq!(parsed.password(), Some("pass+literal"));
        assert!(literal.contains("owner%2Bcopy"));
        assert_eq!(
            parsed
                .query_pairs()
                .find(|(key, _)| key == "options")
                .unwrap()
                .1,
            "-c search_path=grants -c application_name=owner+copy"
        );
        for query in [
            "search_path=grants",
            "schema=grants",
            "options[search_path]=grants",
        ] {
            assert!(
                normalize_datastore_selector(&format!("postgresql://selected/db?{query}")).is_err()
            );
        }
    }
    #[test]
    fn selected_connection_material_is_encoded_and_generation_specific() {
        let url = database_url(
            15432,
            APPLICATION_ROLE,
            "private@test",
            APPLICATION_ROLE,
            Some("fga-generation"),
        )
        .unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some(LOOPBACK));
        assert!(url.contains("private%40test"));
        assert_eq!(parsed.path(), "/ironloom");
        assert!(
            parsed
                .query_pairs()
                .any(|(key, value)| key == "application_name" && value == "fga-generation")
        );
        let generated = secret();
        assert_eq!(generated.len(), 64);
        assert!(generated.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
