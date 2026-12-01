//! Private current-format managed-service records and cross-process ownership locks.
//! Dropping a lock never terminates a service or resets its persistent data.
use crate::secrets::SecretCipher;
mod executables;
pub use executables::{ManagedExecutable, materialize_executable};
mod probes;
pub use probes::{ManagedProbe, ManagedProbeSnapshot, ManagedProbeStatus};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

const DIRECTORY: &str = "dependencies";
const MATERIAL: &str = "material.enc";
const MATERIAL_CONTEXT: &str = "ironloom-managed-dependencies-v1";
const CONTROL: &str = "control.lock";
const OWNER: &str = "owner.lock";
const CONSUMERS: &str = "consumers.lock";
const MAX_RECORD_BYTES: u64 = 65536;
const OPENFGA_SCHEMA_REVISION: i64 = 6;
const CONSUMER_LOCK: i64 = 0x6972_6f6e_6c6f_6f6d;

/// Redacted private-state failure. Existing state is never replaced after an error.
#[derive(Debug, thiserror::Error)]
#[error("managed dependency state unavailable")]
pub struct ManagedError;

/// Current installation-private connection material. Intentionally has no Debug implementation.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedMaterial {
    /// Stable generation created only on explicit fresh initialization.
    pub generation: String,
    /// Exact managed PostgreSQL persistence directory, if this installation owns one.
    pub database_root: Option<PathBuf>,
    /// Exact external application connection captured for a partially managed installation.
    pub external_database_url: Option<String>,
    /// Exact selected external authorization datastore, including its schema options.
    pub external_fga_datastore: Option<String>,
    /// Private loopback PostgreSQL port, if managed.
    pub postgres_port: Option<u16>,
    /// Private loopback OpenFGA port, if managed.
    pub openfga_port: Option<u16>,
    /// PostgreSQL superuser password, never exposed to workers or wire contracts.
    pub postgres_password: String,
    /// Ironloom application role password.
    pub application_password: String,
    /// Separately owned OpenFGA role password.
    pub openfga_password: String,
    /// OpenFGA preshared service token.
    pub openfga_token: String,
}

/// Serialized startup/control transition, one designated owner and a shared consumer lease.
pub struct ManagedState {
    root: PathBuf,
    cipher: SecretCipher,
    control: Option<File>,
    owner: Option<File>,
    consumer: Option<File>,
    probes: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<ManagedService, u64>>>,
}
impl ManagedState {
    /// Opens existing private state; only explicit initialization may create its directory/locks.
    /// The exclusive transition lock is held until `ready`, serializing startup and shutdown.
    pub fn open(root: &Path, key: &[u8; 32], initialize: bool) -> Result<Self, ManagedError> {
        if !root.is_absolute() {
            return Err(ManagedError);
        }
        let root = root.join(DIRECTORY);
        if initialize && !root.exists() {
            private_directory(&root)?;
        }
        require_private_directory(&root)?;
        let control = lock_file(&root.join(CONTROL), initialize)?;
        control.lock().map_err(|_| ManagedError)?;
        let owner_file = lock_file(&root.join(OWNER), initialize)?;
        let owner = match owner_file.try_lock() {
            Ok(()) => Some(owner_file),
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(_) => return Err(ManagedError),
        };
        let consumer = lock_file(&root.join(CONSUMERS), initialize)?;
        consumer.lock_shared().map_err(|_| ManagedError)?;
        Ok(Self {
            root,
            cipher: SecretCipher::new(key),
            control: Some(control),
            owner,
            consumer: Some(consumer),
            probes: Default::default(),
        })
    }
    /// Whether this process holds the designated local ownership lease; not proof of child identity.
    pub fn is_owner(&self) -> bool {
        self.owner.is_some()
    }
    /// Releases startup serialization after selected services are authenticated and ready.
    pub fn ready(&mut self) {
        self.control.take();
    }
    /// Loads existing authenticated material. Wrong key, corrupt data or symlinks fail closed.
    pub fn material(&self) -> Result<Option<ManagedMaterial>, ManagedError> {
        let path = self.root.join(MATERIAL);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(ManagedError),
            Ok(_) => {}
        }
        let mut file = existing_private_file(&path)?;
        if file.metadata().map_err(|_| ManagedError)?.len() > MAX_RECORD_BYTES {
            return Err(ManagedError);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|_| ManagedError)?;
        let clear = self
            .cipher
            .open(MATERIAL_CONTEXT, &bytes)
            .map_err(|_| ManagedError)?;
        serde_json::from_slice(&clear)
            .map(Some)
            .map_err(|_| ManagedError)
    }
    /// Creates material once, before any subprocess side effect. Existing material is never rewritten.
    pub fn initialize_material(&self, material: &ManagedMaterial) -> Result<(), ManagedError> {
        if !self.is_owner() || self.control.is_none() {
            return Err(ManagedError);
        }
        let clear = serde_json::to_vec(material).map_err(|_| ManagedError)?;
        let encrypted = self
            .cipher
            .seal(MATERIAL_CONTEXT, &clear)
            .map_err(|_| ManagedError)?;
        let temporary = self
            .root
            .join(format!("material-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut file = new_private_file(&temporary)?;
            file.write_all(&encrypted).map_err(|_| ManagedError)?;
            file.sync_all().map_err(|_| ManagedError)?;
            // Link publishes a complete file atomically without replacing an existing identity.
            fs::hard_link(&temporary, self.root.join(MATERIAL)).map_err(|_| ManagedError)?;
            File::open(&self.root)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| ManagedError)
        })();
        let _ = fs::remove_file(temporary);
        result
    }
    /// Obtains exclusive shutdown serialization and proves no other local lifetime handles remain.
    /// False preserves services; it is never permission to terminate recovered or uncertain children.
    pub fn exclusive_shutdown(&mut self) -> Result<bool, ManagedError> {
        if !self.is_owner() {
            return Ok(false);
        }
        if self.control.is_none() {
            let control = lock_file(&self.root.join(CONTROL), false)?;
            control.lock().map_err(|_| ManagedError)?;
            self.control = Some(control);
        }
        self.consumer.take();
        let consumers = lock_file(&self.root.join(CONSUMERS), false)?;
        match consumers.try_lock() {
            Ok(()) => {
                self.consumer = Some(consumers);
                Ok(true)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(_) => Err(ManagedError),
        }
    }
    /// Creates a scoped owner-only password file for initdb; dropping it removes only this file.
    pub fn password_file(&self, password: &str) -> Result<PrivateFile, ManagedError> {
        if !self.is_owner() || self.control.is_none() {
            return Err(ManagedError);
        }
        let path = self.root.join(format!("password-{}", uuid::Uuid::new_v4()));
        let mut file = new_private_file(&path)?;
        file.write_all(password.as_bytes())
            .map_err(|_| ManagedError)?;
        file.sync_all().map_err(|_| ManagedError)?;
        Ok(PrivateFile(path))
    }
}
/// Current exact process observation; credentials and command lines are never persisted here.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedProcess {
    /// Material generation this process serves.
    pub generation: String,
    /// Exact OS process identifier, never sufficient alone to signal a process.
    pub pid: u32,
    /// OS boot/start identity observed after spawning the owned child.
    pub identity: String,
}
/// The only two supported managed process records.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ManagedService {
    /// The selected PostgreSQL 18 cluster.
    Postgres,
    /// The pinned OpenFGA service.
    OpenFga,
}
impl ManagedService {
    fn record(self) -> &'static str {
        match self {
            Self::Postgres => "postgres.process",
            Self::OpenFga => "openfga.process",
        }
    }
}
impl ManagedState {
    /// Reads an exact current-generation process record without treating absence as stop proof.
    pub fn process(&self, service: ManagedService) -> Result<Option<ManagedProcess>, ManagedError> {
        let path = self.root.join(service.record());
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
    /// Records an observed child under startup serialization; publication is atomic and durable.
    pub fn record_process(
        &self,
        service: ManagedService,
        record: &ManagedProcess,
    ) -> Result<(), ManagedError> {
        if !self.is_owner() || self.control.is_none() {
            return Err(ManagedError);
        }
        let temporary = self
            .root
            .join(format!("process-{}.tmp", uuid::Uuid::new_v4()));
        let mut file = new_private_file(&temporary)?;
        let result = (|| {
            serde_json::to_writer(&mut file, record).map_err(|_| ManagedError)?;
            file.sync_all().map_err(|_| ManagedError)?;
            fs::rename(&temporary, self.root.join(service.record())).map_err(|_| ManagedError)?;
            File::open(&self.root)
                .and_then(|directory| directory.sync_all())
                .map_err(|_| ManagedError)
        })();
        let _ = fs::remove_file(temporary);
        result
    }
}
/// Storage-owned managed PostgreSQL layout. Processes receive paths but runtime never inspects files.
pub struct ManagedCluster {
    root: PathBuf,
    data: PathBuf,
}
impl ManagedCluster {
    /// Opens the designated private cluster root, creating it only for explicit initialization.
    pub fn open(root: &Path, initialize: bool) -> Result<Self, ManagedError> {
        if !root.is_absolute() {
            return Err(ManagedError);
        }
        if initialize && !root.exists() {
            private_directory(root)?;
        }
        require_private_directory(root)?;
        let result = Self {
            root: root.to_owned(),
            data: root.join("postgres"),
        };
        if result
            .root
            .read_dir()
            .map_err(|_| ManagedError)?
            .any(|entry| entry.map_or(true, |entry| entry.file_name() != "postgres"))
        {
            return Err(ManagedError);
        }
        Ok(result)
    }
    /// Exact data directory supplied only to selected PostgreSQL subprocesses.
    pub fn data_path(&self) -> &Path {
        &self.data
    }
    /// Verifies the existing current major. Missing/partial/wrong-major clusters are never adopted.
    pub fn initialized(&self) -> Result<bool, ManagedError> {
        match fs::symlink_metadata(&self.data) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(ManagedError),
            Ok(_) => {}
        }
        require_private_directory(&self.data)?;
        let version = fs::read_to_string(self.data.join("PG_VERSION")).map_err(|_| ManagedError)?;
        if version.trim() != "18" {
            return Err(ManagedError);
        }
        Ok(true)
    }
}
/// Authenticated PostgreSQL lifecycle queries; no organizational schema is initialized here.
pub struct ManagedDatabase {
    pool: sqlx::PgPool,
}
impl ManagedDatabase {
    /// Authenticates only against the selected endpoint and verifies PostgreSQL major 18.
    pub async fn connect(url: &str) -> Result<Self, ManagedError> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect(url)
            .await
            .map_err(|_| ManagedError)?;
        let version: i32 =
            sqlx::query_scalar("SELECT current_setting('server_version_num')::integer")
                .fetch_one(&pool)
                .await
                .map_err(|_| ManagedError)?;
        if version / 10000 != 18 {
            pool.close().await;
            return Err(ManagedError);
        }
        Ok(Self { pool })
    }
    /// Authenticates the exact selected PostgreSQL 18 writable primary, not hot standby.
    pub async fn connect_primary(url: &str) -> Result<Self, ManagedError> {
        let database = Self::connect(url).await?;
        let writable: bool = sqlx::query_scalar(
            "SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only') = 'off'",
        )
        .fetch_one(&database.pool)
        .await
        .map_err(|_| ManagedError)?;
        if !writable {
            database.close().await;
            return Err(ManagedError);
        }
        Ok(database)
    }
    /// Creates separate roles/databases only on a pristine managed cluster; no existing role is altered.
    pub async fn provision(&self, material: &ManagedMaterial) -> Result<(), ManagedError> {
        let existing:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname IN ('ironloom','openfga')) OR EXISTS(SELECT 1 FROM pg_database WHERE datname IN ('ironloom','openfga'))").fetch_one(&self.pool).await.map_err(|_|ManagedError)?;
        if existing {
            return Err(ManagedError);
        }
        for (role, password) in [
            ("ironloom", &material.application_password),
            ("openfga", &material.openfga_password),
        ] {
            if password.len() != 64 || !password.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ManagedError);
            }
            // DDL cannot bind a password parameter: roles above are fixed literals and the password is exactly 64 hex digits.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE ROLE {role} LOGIN PASSWORD '{password}'"
            )))
            .execute(&self.pool)
            .await
            .map_err(|_| ManagedError)?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE DATABASE {role} OWNER {role}"
            )))
            .execute(&self.pool)
            .await
            .map_err(|_| ManagedError)?;
        }
        Ok(())
    }
    async fn selected_namespace(&self) -> Result<String, ManagedError> {
        let schemas: Vec<String> = sqlx::query_scalar("SELECT current_schemas(false)::text[]")
            .fetch_one(&self.pool)
            .await
            .map_err(|_| ManagedError)?;
        let [schema] = schemas.as_slice() else {
            return Err(ManagedError);
        };
        if schema == "ironloom" || schema == "information_schema" || schema.starts_with("pg_") {
            return Err(ManagedError);
        }
        Ok(schema.clone())
    }
    /// Requires a single effective writable namespace distinct from Ironloom/system schemas.
    /// Only that selected schema must be pristine; another owned schema may share the database.
    pub async fn require_empty(&self) -> Result<(), ManagedError> {
        let schema = self.selected_namespace().await?;
        let pristine:bool=sqlx::query_scalar("SELECT has_schema_privilege(current_user,$1,'USAGE') AND has_schema_privilege(current_user,$1,'CREATE') AND NOT EXISTS(SELECT 1 FROM pg_class WHERE relnamespace=(SELECT oid FROM pg_namespace WHERE nspname=$1)) AND NOT EXISTS(SELECT 1 FROM pg_proc WHERE pronamespace=(SELECT oid FROM pg_namespace WHERE nspname=$1)) AND NOT EXISTS(SELECT 1 FROM pg_type WHERE typnamespace=(SELECT oid FROM pg_namespace WHERE nspname=$1))")
            .bind(schema).fetch_one(&self.pool).await.map_err(|_|ManagedError)?;
        if pristine { Ok(()) } else { Err(ManagedError) }
    }
    /// Read-only startup guard for the exact pinned OpenFGA schema, before upstream readiness runs.
    /// Goose readiness itself creates a version table if absent; Serve must reject first.
    pub async fn require_initialized(&self) -> Result<(), ManagedError> {
        let schema = self.selected_namespace().await?;
        let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class WHERE relname='goose_db_version' AND relkind='r' AND relnamespace=(SELECT oid FROM pg_namespace WHERE nspname=$1))").bind(schema).fetch_one(&self.pool).await.map_err(|_|ManagedError)?;
        if !exists {
            return Err(ManagedError);
        }
        let revision: Option<(i64, bool)> = sqlx::query_as(
            "SELECT version_id,is_applied FROM goose_db_version ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| ManagedError)?;
        if revision == Some((OPENFGA_SCHEMA_REVISION, true)) {
            Ok(())
        } else {
            Err(ManagedError)
        }
    }
    /// Stops are forbidden while any client other than this observer and the exact owned FGA pool exists.
    pub async fn has_other_clients(
        &self,
        owned_fga_application: &str,
        lifetime_pid: i32,
    ) -> Result<bool, ManagedError> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE backend_type='client backend' AND pid<>pg_backend_pid() AND pid<>$2 AND ($1='' OR application_name IS DISTINCT FROM $1))").bind(owned_fga_application).bind(lifetime_pid).fetch_one(&self.pool).await.map_err(|_|ManagedError)
    }
    /// Closes the lifecycle observer before terminating an owned PostgreSQL child.
    pub async fn close(&self) {
        self.pool.close().await;
    }
}
/// Cross-node current-service lifetime on the actual selected PostgreSQL database.
/// Connection loss releases the lock; no schema, identity, grant or persistent marker is created.
pub struct ManagedConsumer {
    connection: sqlx::PgConnection,
    pid: i32,
}
impl ManagedConsumer {
    /// Admits a selected service only while no owner has exclusive shutdown admission.
    pub async fn open(url: &str) -> Result<Self, ManagedError> {
        use sqlx::Connection;
        let mut connection = sqlx::PgConnection::connect(url)
            .await
            .map_err(|_| ManagedError)?;
        let admitted: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
            .bind(CONSUMER_LOCK)
            .fetch_one(&mut connection)
            .await
            .map_err(|_| ManagedError)?;
        if !admitted {
            return Err(ManagedError);
        }
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut connection)
            .await
            .map_err(|_| ManagedError)?;
        Ok(Self { connection, pid })
    }
    /// Releases this caller's shared lease and tries to exclude all other admitted service instances.
    /// None preserves services. Retain the returned connection until owned process shutdown finishes.
    pub async fn exclusive_shutdown(mut self) -> Result<Option<Self>, ManagedError> {
        let released: bool = sqlx::query_scalar("SELECT pg_advisory_unlock_shared($1)")
            .bind(CONSUMER_LOCK)
            .fetch_one(&mut self.connection)
            .await
            .map_err(|_| ManagedError)?;
        if !released {
            return Err(ManagedError);
        }
        let exclusive: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(CONSUMER_LOCK)
            .fetch_one(&mut self.connection)
            .await
            .map_err(|_| ManagedError)?;
        if exclusive { Ok(Some(self)) } else { Ok(None) }
    }
    /// Exact observer process excluded from the owner's remaining raw-client check.
    pub fn backend_pid(&self) -> i32 {
        self.pid
    }
}
/// Scoped private subprocess input. No content or path is included in Debug/errors.
pub struct PrivateFile(PathBuf);
impl PrivateFile {
    /// Returns only the trusted subprocess input path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for PrivateFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn private_directory(path: &Path) -> Result<(), ManagedError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| ManagedError)?;
    }
    #[cfg(not(unix))]
    {
        return Err(ManagedError);
    }
    Ok(())
}
fn require_private_directory(path: &Path) -> Result<(), ManagedError> {
    let meta = fs::symlink_metadata(path).map_err(|_| ManagedError)?;
    if !meta.is_dir() {
        return Err(ManagedError);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(ManagedError);
        }
    }
    Ok(())
}
fn new_private_file(path: &Path) -> Result<File, ManagedError> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|_| ManagedError)
}
fn existing_private_file(path: &Path) -> Result<File, ManagedError> {
    let before = fs::symlink_metadata(path).map_err(|_| ManagedError)?;
    if !before.is_file() {
        return Err(ManagedError);
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|_| ManagedError)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let after = file.metadata().map_err(|_| ManagedError)?;
        if before.ino() != after.ino() || before.dev() != after.dev() || after.mode() & 0o077 != 0 {
            return Err(ManagedError);
        }
    }
    Ok(file)
}
fn lock_file(path: &Path, create: bool) -> Result<File, ManagedError> {
    if create && !path.try_exists().map_err(|_| ManagedError)? {
        match new_private_file(path) {
            Ok(file) => return Ok(file),
            Err(_) if path.exists() => {}
            Err(error) => return Err(error),
        }
    }
    existing_private_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material() -> ManagedMaterial {
        ManagedMaterial {
            generation: "fixture".into(),
            database_root: None,
            external_database_url: None,
            external_fga_datastore: None,
            postgres_port: None,
            openfga_port: Some(18080),
            postgres_password: "private-admin".into(),
            application_password: "private-app".into(),
            openfga_password: "private-fga".into(),
            openfga_token: "private-token".into(),
        }
    }
    #[test]
    fn credentials_survive_restart_and_wrong_key_never_replaces_them() {
        let root = tempfile::tempdir().unwrap();
        assert!(ManagedState::open(root.path(), &[1; 32], false).is_err());
        let mut state = ManagedState::open(root.path(), &[1; 32], true).unwrap();
        state.initialize_material(&material()).unwrap();
        assert!(state.initialize_material(&material()).is_err());
        state.ready();
        drop(state);
        let mut wrong = ManagedState::open(root.path(), &[2; 32], false).unwrap();
        assert!(wrong.material().is_err());
        wrong.ready();
        drop(wrong);
        let current = ManagedState::open(root.path(), &[1; 32], false).unwrap();
        assert_eq!(current.material().unwrap().unwrap().generation, "fixture");
        let bytes = fs::read(root.path().join(DIRECTORY).join(MATERIAL)).unwrap();
        assert!(
            !bytes
                .windows(b"private-token".len())
                .any(|part| part == b"private-token")
        );
    }
    #[test]
    fn attachers_cannot_own_or_stop_and_active_consumers_prevent_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let mut owner = ManagedState::open(root.path(), &[1; 32], true).unwrap();
        assert!(owner.is_owner());
        owner.ready();
        let mut attached = ManagedState::open(root.path(), &[1; 32], false).unwrap();
        assert!(!attached.is_owner());
        attached.ready();
        assert!(!attached.exclusive_shutdown().unwrap());
        assert!(!owner.exclusive_shutdown().unwrap());
        drop(attached);
        assert!(owner.exclusive_shutdown().unwrap());
    }
    #[cfg(unix)]
    #[test]
    fn private_inputs_are_removed_and_symlinked_records_rejected() {
        let root = tempfile::tempdir().unwrap();
        let state = ManagedState::open(root.path(), &[1; 32], true).unwrap();
        let file = state.password_file("fixture-password").unwrap();
        let path = file.path().to_owned();
        assert!(path.exists());
        drop(file);
        assert!(!path.exists());
        std::os::unix::fs::symlink(
            root.path().join("missing"),
            root.path().join(DIRECTORY).join(MATERIAL),
        )
        .unwrap();
        assert!(state.material().is_err());
    }
}
