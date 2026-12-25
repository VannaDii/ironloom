//! Sits between a store and PostgreSQL and holds back the answer to one chosen COMMIT.
//!
//! The database has committed, others see the change, and the service still waits for the answer.
//! That puts work of another task into this gap every time, without a hook in the service.
use crate::TestDatabase;
use sqlx::postgres::PgConnectOptions;
use std::{
    collections::HashMap,
    fmt::Debug,
    io,
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::watch,
    task::AbortHandle,
};

/// How long an answer is held for something that never comes. Reaching it fails the test.
const HOLD_LIMIT: Duration = Duration::from_secs(120);
const LENGTH_BYTES: usize = 4;
const ENCRYPTION_REQUEST: i32 = 80_877_103;
const READ_BYTES: usize = 16 * 1024;

/// The claim of one owner, as the service names it in its statements.
#[derive(Clone, Debug)]
pub struct ClaimKey {
    /// The claimed assignment.
    pub assignment: String,
    /// The program instance that owns it.
    pub instance: String,
    /// The number of this claim, which grows with each new owner.
    pub fence: i64,
}
impl ClaimKey {
    /// The service locks exactly this claim, to give it up or to mark it as uncertain.
    fn locked_by(&self, statement: &Statement<'_>) -> bool {
        statement
            .sql
            .contains("AND fence=$5 AND state='claimed' FOR UPDATE")
            && statement.values.len() == 5
            && statement.is(0, self.assignment.as_bytes())
            && statement.is(3, self.instance.as_bytes())
            && statement.is(4, &self.fence.to_be_bytes())
    }
    /// The owner itself gives the claim up. Reconciliation by someone else uses another statement.
    fn released_by(&self, statement: &Statement<'_>) -> bool {
        ["queued", "finished"].iter().any(|state| {
            statement
                .sql
                .starts_with(&format!("UPDATE ironloom.dispatch SET state='{state}'"))
        }) && statement.is(0, self.assignment.as_bytes())
    }
}

/// One statement with its values, on its way to the database.
struct Statement<'a> {
    sql: &'a str,
    values: Vec<Option<&'a [u8]>>,
}
impl Statement<'_> {
    fn is(&self, position: usize, value: &[u8]) -> bool {
        self.values.get(position).copied().flatten() == Some(value)
    }
}

type Matches = Box<dyn Fn(&Statement<'_>) -> bool + Send + Sync>;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Waiting,
    Held,
    Answered,
    TimedOut,
}
struct Rule {
    /// All of these must run in one transaction. The answer to its COMMIT is then held.
    transaction: Vec<Matches>,
    /// A later statement on another connection that lets the answer go.
    until: Option<Matches>,
    stage: watch::Sender<Stage>,
    /// The connection whose answer is held.
    held: Mutex<Option<Arc<Connection>>>,
}
impl Rule {
    fn answer(&self, stage: Stage) {
        let held = self.held.lock().unwrap().take();
        if let Some(connection) = held {
            self.stage.send_replace(stage);
            connection.held.send_replace(false);
        }
    }
}
struct Connection {
    held: watch::Sender<bool>,
}
#[derive(Default)]
struct Rules(Mutex<Vec<Arc<Rule>>>);

/// A relay in front of one test database.
pub struct CommitRelay {
    url: String,
    rules: Arc<Rules>,
    accept: AbortHandle,
}
impl CommitRelay {
    /// Starts a relay that passes everything through until a commit is chosen.
    pub async fn start(database: &TestDatabase) -> Self {
        let mut url = url::Url::parse(&database.url()).expect("the database address is a URL");
        let options = PgConnectOptions::from_str(url.as_str()).expect("the address should parse");
        let target = (options.get_host().to_owned(), options.get_port());
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("the relay should get a port");
        let port = listener.local_addr().expect("the relay has a port").port();
        url.set_host(Some("127.0.0.1"))
            .expect("the relay's host fits the address");
        url.set_port(Some(port))
            .expect("the relay's port fits the address");
        let rules = Arc::new(Rules::default());
        let shared = rules.clone();
        let accept = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (rules, target) = (shared.clone(), target.clone());
                tokio::spawn(async move {
                    if let Ok(server) = TcpStream::connect(target).await {
                        relay(client, server, rules).await;
                    }
                });
            }
        })
        .abort_handle();
        Self {
            url: url.into(),
            rules,
            accept,
        }
    }

    /// Address of the database through this relay.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Holds the answer when the owner gives up `claim`, until that owner has noticed the loss.
    ///
    /// The owner marks itself lost first and then tries to mark the claim as uncertain. Seeing
    /// that attempt on another connection proves that the loss came before the answer.
    pub fn hold_release(&self, claim: ClaimKey) -> HeldCommit {
        let (locked, released) = (claim.clone(), claim.clone());
        self.hold(
            format!("the release of {claim:?}"),
            vec![
                Box::new(move |statement| locked.locked_by(statement)),
                Box::new(move |statement| released.released_by(statement)),
            ],
            Some(Box::new(move |statement| claim.locked_by(statement))),
        )
    }

    /// Holds the answer to the next commit that adds a record of this kind to the assignment,
    /// until the test calls [`HeldCommit::release`].
    pub fn hold_record(&self, kind: &str, assignment: &str) -> HeldCommit {
        let (value, owner) = (kind.to_owned(), assignment.to_owned());
        self.hold(
            format!("the commit of a new {kind} record"),
            vec![Box::new(move |statement| {
                statement.sql.starts_with("INSERT INTO ironloom.records")
                    && statement.is(0, value.as_bytes())
                    && statement.is(3, owner.as_bytes())
            })],
            None,
        )
    }

    fn hold(&self, name: String, transaction: Vec<Matches>, until: Option<Matches>) -> HeldCommit {
        let rule = Arc::new(Rule {
            transaction,
            until,
            stage: watch::channel(Stage::Waiting).0,
            held: Mutex::new(None),
        });
        self.rules.0.lock().unwrap().push(rule.clone());
        HeldCommit { name, rule }
    }
}
impl Drop for CommitRelay {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// One chosen commit. A test must end it with [`HeldCommit::finish`].
#[must_use = "finish() proves that the commit was really held"]
pub struct HeldCommit {
    name: String,
    rule: Arc<Rule>,
}
impl HeldCommit {
    /// Waits until the answer to the commit is being held. The caller bounds this wait.
    pub async fn reached(&self) {
        let mut stage = self.rule.stage.subscribe();
        stage
            .wait_for(|stage| *stage != Stage::Waiting)
            .await
            .expect("the rule outlives its wait");
    }

    /// Lets the held answer go.
    pub fn release(&self) {
        self.rule.answer(Stage::Answered);
    }

    /// Fails unless the answer was held, and what it waited for really came. `ended` says how the
    /// work ended, for the message.
    pub fn finish(self, ended: impl Debug) {
        let stage = *self.rule.stage.borrow();
        match stage {
            Stage::Answered => {}
            Stage::Waiting => panic!(
                "the relay never saw {}. The work ended with {ended:?}",
                self.name
            ),
            Stage::Held => panic!(
                "the answer to {} is still held. The work ended with {ended:?}",
                self.name
            ),
            Stage::TimedOut => panic!(
                "the relay held the answer to {}, and what should follow never came. The work ended with {ended:?}",
                self.name
            ),
        }
    }
}

async fn relay(client: TcpStream, server: TcpStream, rules: Arc<Rules>) {
    // Without this, small messages wait for each other and every statement takes far longer.
    if client.set_nodelay(true).is_err() || server.set_nodelay(true).is_err() {
        return;
    }
    let (client_reads, client_writes) = client.into_split();
    let (server_reads, server_writes) = server.into_split();
    let connection = Arc::new(Connection {
        held: watch::channel(false).0,
    });
    // Either side closing ends both directions.
    tokio::select! {
        _ = requests(client_reads, server_writes, &rules, &connection) => {}
        _ = answers(server_reads, client_writes, &connection) => {}
    }
}

async fn answers(
    mut server: OwnedReadHalf,
    mut client: OwnedWriteHalf,
    connection: &Connection,
) -> io::Result<()> {
    let mut held = connection.held.subscribe();
    let mut bytes = vec![0; READ_BYTES];
    loop {
        let count = server.read(&mut bytes).await?;
        if count == 0 {
            return Ok(());
        }
        held.wait_for(|held| !held)
            .await
            .map_err(io::Error::other)?;
        client.write_all(&bytes[..count]).await?;
    }
}

async fn requests(
    mut client: OwnedReadHalf,
    mut server: OwnedWriteHalf,
    rules: &Rules,
    connection: &Arc<Connection>,
) -> io::Result<()> {
    // Before the session starts, messages have a length but no type.
    loop {
        let length = client.read_i32().await?;
        let body = body(&mut client, length).await?;
        server.write_i32(length).await?;
        server.write_all(&body).await?;
        if body.get(..LENGTH_BYTES) != Some(&ENCRYPTION_REQUEST.to_be_bytes()) {
            break;
        }
    }
    let mut session = Session::default();
    loop {
        let kind = client.read_u8().await?;
        let length = client.read_i32().await?;
        let body = body(&mut client, length).await?;
        session.observe(kind, &body, rules, connection);
        let mut message = vec![kind];
        message.extend(length.to_be_bytes());
        message.extend(body);
        server.write_all(&message).await?;
    }
}

async fn body(client: &mut OwnedReadHalf, length: i32) -> io::Result<Vec<u8>> {
    let length = usize::try_from(length)
        .ok()
        .and_then(|length| length.checked_sub(LENGTH_BYTES))
        .ok_or_else(|| io::Error::other("a message is shorter than its own length"))?;
    let mut body = vec![0; length];
    client.read_exact(&mut body).await?;
    Ok(body)
}

/// What one connection has prepared, and which rules its open transaction has met so far.
#[derive(Default)]
struct Session {
    prepared: HashMap<Vec<u8>, String>,
    met: Vec<(Arc<Rule>, Vec<bool>)>,
}
impl Session {
    fn observe(&mut self, kind: u8, body: &[u8], rules: &Rules, connection: &Arc<Connection>) {
        let mut message = Message(body);
        match kind {
            b'P' => {
                let name = message.text().to_vec();
                let sql = String::from_utf8_lossy(message.text()).into_owned();
                self.prepared.insert(name, sql);
            }
            b'B' => {
                message.text();
                if let Some(sql) = self.prepared.get(message.text()) {
                    let statement = Statement {
                        sql,
                        values: message.values(),
                    };
                    bound(&mut self.met, &statement, rules, connection);
                }
            }
            b'Q' => {
                let sql = message.text();
                if sql.starts_with(b"COMMIT") {
                    for (rule, met) in self.met.drain(..) {
                        if met.iter().all(|met| *met) {
                            hold(&rule, connection);
                        }
                    }
                } else if sql.starts_with(b"BEGIN") || sql.starts_with(b"ROLLBACK") {
                    self.met.clear();
                }
            }
            _ => {}
        }
    }
}

fn bound(
    met: &mut Vec<(Arc<Rule>, Vec<bool>)>,
    statement: &Statement<'_>,
    rules: &Rules,
    connection: &Arc<Connection>,
) {
    for rule in rules.0.lock().unwrap().iter() {
        let stage = *rule.stage.borrow();
        if stage == Stage::Waiting {
            for (at, matches) in rule.transaction.iter().enumerate() {
                if matches(statement) {
                    let known = met.iter().position(|(known, _)| Arc::ptr_eq(known, rule));
                    let known = known.unwrap_or_else(|| {
                        met.push((rule.clone(), vec![false; rule.transaction.len()]));
                        met.len() - 1
                    });
                    met[known].1[at] = true;
                }
            }
        }
        let elsewhere = rule
            .held
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|held| !Arc::ptr_eq(held, connection));
        if elsewhere && rule.until.as_ref().is_some_and(|until| until(statement)) {
            rule.answer(Stage::Answered);
        }
    }
}

fn hold(rule: &Arc<Rule>, connection: &Arc<Connection>) {
    if *rule.stage.borrow() != Stage::Waiting {
        return;
    }
    connection.held.send_replace(true);
    *rule.held.lock().unwrap() = Some(connection.clone());
    rule.stage.send_replace(Stage::Held);
    let rule = rule.clone();
    tokio::spawn(async move {
        tokio::time::sleep(HOLD_LIMIT).await;
        rule.answer(Stage::TimedOut);
    });
}

/// Reads the fields of one message in order.
struct Message<'a>(&'a [u8]);
impl<'a> Message<'a> {
    fn take(&mut self, count: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(count.min(self.0.len()));
        self.0 = rest;
        taken
    }
    /// Text up to its closing zero.
    fn text(&mut self) -> &'a [u8] {
        let end = self.0.iter().position(|byte| *byte == 0);
        let text = self.take(end.unwrap_or(self.0.len()));
        self.take(1);
        text
    }
    fn count(&mut self) -> usize {
        self.take(2)
            .iter()
            .fold(0, |count, byte| count << 8 | usize::from(*byte))
    }
    fn values(&mut self) -> Vec<Option<&'a [u8]>> {
        let formats = self.count();
        self.take(formats * 2);
        (0..self.count())
            .map(|_| {
                let length = self.take(LENGTH_BYTES).try_into().map(i32::from_be_bytes);
                // A missing value has the length -1.
                usize::try_from(length.unwrap_or(-1))
                    .ok()
                    .map(|length| self.take(length))
            })
            .collect()
    }
}
