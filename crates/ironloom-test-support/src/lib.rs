//! Fresh PostgreSQL databases and OpenFGA servers for tests, removed again when the test ends.
//!
//! `scripts/with-test-services.sh` starts PostgreSQL and sets the two settings read here. A test
//! that needs a service fails when its setting is missing, so a missing service never looks like
//! a pass.
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, PgConnection, postgres::PgConnectOptions};
use std::{
    fs::File,
    future::Future,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::Path,
    process::{Child, Command, Stdio},
    str::FromStr,
    time::{Duration, Instant},
};

/// Address of the PostgreSQL server that holds the databases of all tests.
pub const DATABASE_SETTING: &str = "IRONLOOM_TEST_DATABASE_URL";
/// Path of the OpenFGA program that each test starts for itself.
pub const OPENFGA_SETTING: &str = "IRONLOOM_TEST_OPENFGA_PROGRAM";

const DATABASE_PREFIX: &str = "ironloom_test_";
const READER_PREFIX: &str = "ironloom_reader_";
const READER_PASSWORD: &str = "fixture-reader-only";
/// OpenFGA may open this many connections, out of the ones that all tests share.
const OPENFGA_CONNECTIONS: &str = "5";
const OPENFGA_START_LIMIT: Duration = Duration::from_secs(30);
const OPENFGA_POLL: Duration = Duration::from_millis(20);
/// Another program can take a free port before OpenFGA does; then a new port is chosen.
const OPENFGA_PORT_ATTEMPTS: usize = 5;
/// A store that exists only in this test's database, so an answer proves whose server it is.
const PROBE_STORE: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} is not set. Run the tests with `just test`, or through scripts/with-test-services.sh")
    })
}

/// One empty database of its own for one test.
#[derive(Debug)]
pub struct TestDatabase {
    name: String,
    server: String,
}

impl TestDatabase {
    /// Creates the database on the server that [`DATABASE_SETTING`] names.
    pub async fn create() -> Self {
        let database = Self {
            name: format!("{DATABASE_PREFIX}{}", uuid::Uuid::new_v4().simple()),
            server: setting(DATABASE_SETTING),
        };
        execute(
            &database.server,
            &format!("CREATE DATABASE {}", database.name),
        )
        .await
        .expect("the test server should create a database");
        database
    }

    /// Name of this database on the server.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Address of this database, as its owner.
    pub fn url(&self) -> String {
        let mut url = url::Url::parse(&self.server).expect("the server address should be a URL");
        url.set_path(&self.name);
        url.into()
    }

    /// Address of the server's own maintenance database, for work from outside this database.
    pub fn server_url(&self) -> &str {
        &self.server
    }

    /// Connection options for this database that keep statements out of the logs.
    pub fn options(&self) -> PgConnectOptions {
        PgConnectOptions::from_str(&self.url())
            .expect("the database address should parse")
            .disable_statement_logging()
    }

    /// Removes the database now, and fails when the code under test left a connection open.
    /// Without this call the database goes away with this value, open connections or not.
    pub async fn remove(self) {
        execute(&self.server, &format!("DROP DATABASE {}", self.name))
            .await
            .expect("every connection to the test database should be closed");
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        // FORCE also ends connections that a failed test left open.
        let statement = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        remove(&self.server, statement);
    }
}

/// Whether a new OpenFGA database already has the hook that reports grant changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrantHook {
    /// Installed, and the reader role may use it, as after an installation.
    Installed,
    /// Missing, for tests of the installation itself.
    Missing,
}

/// One OpenFGA server with a migrated database and a grant reader role of its own.
#[derive(Debug)]
pub struct TestOpenFga {
    // Fields drop in this order: the server ends before its database and role go away.
    server: Server,
    database: TestDatabase,
    reader: ReaderRole,
}

impl TestOpenFga {
    /// Starts the program that [`OPENFGA_SETTING`] names on free ports, against a new database.
    pub async fn start(hook: GrantHook) -> Self {
        let program = setting(OPENFGA_SETTING);
        let database = TestDatabase::create().await;
        let url = database.url();
        let reader = ReaderRole::create(&database).await;
        let migrated = Command::new(&program)
            .arg("migrate")
            .env("OPENFGA_DATASTORE_ENGINE", "postgres")
            .env("OPENFGA_DATASTORE_URI", &url)
            .output()
            .expect("the OpenFGA program should run");
        assert!(
            migrated.status.success(),
            "OpenFGA could not migrate its database: {}",
            String::from_utf8_lossy(&migrated.stderr)
        );
        if hook == GrantHook::Installed {
            ironloom_storage::grant_changes::install_grant_hook(&url)
                .await
                .expect("the grant hook should install");
            ironloom_storage::grant_changes::grant_reader_access(&url, &reader.url)
                .await
                .expect("the reader role should get access");
        }
        let server = Server::start(Path::new(&program), &url).await;
        Self {
            server,
            database,
            reader,
        }
    }

    /// Base address of the HTTP API, without a slash at the end.
    pub fn url(&self) -> String {
        format!("http://{}", self.server.address)
    }

    /// The database behind this server.
    pub fn database(&self) -> &TestDatabase {
        &self.database
    }

    /// Name of the grant reader role, which no other test uses.
    pub fn reader_role(&self) -> &str {
        &self.reader.name
    }

    /// Address of the OpenFGA database for the grant reader role.
    pub fn reader_url(&self) -> &str {
        &self.reader.url
    }
}

/// Roles belong to the whole server, so each test needs a name of its own.
#[derive(Debug)]
struct ReaderRole {
    name: String,
    url: String,
    server: String,
}

impl ReaderRole {
    async fn create(database: &TestDatabase) -> Self {
        let name = format!("{READER_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let mut url = url::Url::parse(&database.url()).expect("the address should be a URL");
        url.set_username(&name).expect("the address takes a user");
        url.set_password(Some(READER_PASSWORD))
            .expect("the address takes a password");
        execute(
            &database.server,
            &format!("CREATE ROLE {name} LOGIN PASSWORD '{READER_PASSWORD}'"),
        )
        .await
        .expect("the test server should create a role");
        Self {
            name,
            url: url.into(),
            server: database.server.clone(),
        }
    }
}

impl Drop for ReaderRole {
    fn drop(&mut self) {
        remove(&self.server, format!("DROP ROLE IF EXISTS {}", self.name));
    }
}

#[derive(Debug)]
struct Server {
    process: Child,
    address: SocketAddr,
}

impl Server {
    async fn start(program: &Path, database: &str) -> Self {
        let output = tempfile::NamedTempFile::new().expect("a temporary file for OpenFGA's output");
        let mut connection = PgConnection::connect(database)
            .await
            .expect("the OpenFGA database should accept a connection");
        sqlx::query(
            "INSERT INTO store(id,name,created_at,updated_at) VALUES($1,'probe',now(),now())",
        )
        .bind(PROBE_STORE)
        .execute(&mut connection)
        .await
        .expect("the probe store should be saved");
        for _ in 0..OPENFGA_PORT_ATTEMPTS {
            let mut server = Self::spawn(program, database, output.path());
            if server.answers_from_this_database().await {
                sqlx::query("DELETE FROM store WHERE id=$1")
                    .bind(PROBE_STORE)
                    .execute(&mut connection)
                    .await
                    .expect("the probe store should be removed");
                connection
                    .close()
                    .await
                    .expect("the connection should close");
                return server;
            }
        }
        let output = std::fs::read_to_string(output.path()).unwrap_or_default();
        panic!("OpenFGA did not start: {output}");
    }

    fn spawn(program: &Path, database: &str, output: &Path) -> Self {
        let [address, internal] = free_addresses();
        let output = File::create(output).expect("OpenFGA's output file should open");
        let errors = output
            .try_clone()
            .expect("the output file has one more handle");
        let process = Command::new(program)
            .arg("run")
            .env("OPENFGA_DATASTORE_ENGINE", "postgres")
            .env("OPENFGA_DATASTORE_URI", database)
            .env("OPENFGA_DATASTORE_MAX_OPEN_CONNS", OPENFGA_CONNECTIONS)
            .env("OPENFGA_HTTP_ADDR", address.to_string())
            .env("OPENFGA_GRPC_ADDR", internal.to_string())
            .env("OPENFGA_PLAYGROUND_ENABLED", "false")
            .env("OPENFGA_METRICS_ENABLED", "false")
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .spawn()
            .expect("the OpenFGA program should run");
        Self { process, address }
    }

    /// False when the program ended, which is what it does when another program has its port.
    async fn answers_from_this_database(&mut self) -> bool {
        let client = reqwest::Client::new();
        let probe = format!("http://{}/stores/{PROBE_STORE}", self.address);
        let started = Instant::now();
        while started.elapsed() < OPENFGA_START_LIMIT {
            if self.process.try_wait().expect("OpenFGA's state").is_some() {
                return false;
            }
            let answer = client.get(&probe).timeout(OPENFGA_START_LIMIT).send().await;
            if answer.is_ok_and(|answer| answer.status().is_success()) {
                return true;
            }
            tokio::time::sleep(OPENFGA_POLL).await;
        }
        false
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Both listeners stay open until both ports are known, so the two differ.
fn free_addresses() -> [SocketAddr; 2] {
    [(); 2]
        .map(|()| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port"))
        .map(|listener| listener.local_addr().expect("the port that was given"))
}

async fn execute(server: &str, statement: &str) -> Result<(), sqlx::Error> {
    let mut connection = PgConnectOptions::from_str(server)?
        .disable_statement_logging()
        .connect()
        .await?;
    // Every name in these statements is a fixed prefix and the hexadecimal digits of a UUID.
    sqlx::raw_sql(AssertSqlSafe(statement.to_owned()))
        .execute(&mut connection)
        .await?;
    connection.close().await
}

/// Runs during a drop, where the test's own runtime cannot wait, so it gets a thread of its own.
/// A failure to clean up fails the test, unless the test is already failing.
fn remove(server: &str, statement: String) {
    let server = server.to_owned();
    let removed = std::thread::spawn(move || block_on(execute(&server, &statement))).join();
    if !std::thread::panicking() {
        removed
            .expect("the cleanup should not panic")
            .expect("the test server should remove what the test made");
    }
}

fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a small runtime")
        .block_on(work)
}
