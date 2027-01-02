//! The one place PostgreSQL unit tests open backends and turn on the plaintext opt-out
//! (restact#1164, restact#1166). `tests/pg_test_isolation_guards.rs` fails any other test code that does.
//!
//! The tests share one process and one server whose `max_connections` is the stock 100, so every
//! backend is built with small pools and holds a [`Budget`] of connection units for as long as it
//! lives. A test reserves everything it will open in ONE call; reserving in pieces lets tests that
//! each hold part of their need wait on each other forever.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use sqlx::Connection;

use super::{EventLogBounds, PgBackend, PgBackends, PoolSizes};

const PLAINTEXT_VAR: &str = "RESTACT_PG_ALLOW_PLAINTEXT";

/// Cap on each pool of a test backend: a query still gets a connection beside a held advisory lock.
pub(crate) const TEST_POOL_MAX_CONNECTIONS: u32 = 4;
/// Query, lock and listener pools.
pub(crate) const BACKEND_POOLS: u32 = 3;
/// Single connections (raw `PgConnection`s, lock holders) one backend's test may open beside its pools.
pub(crate) const MAX_EXTRA_LOCKERS: u32 = 4;
/// Backends that may be live at once.
pub(crate) const TEST_CONN_PERMITS: u32 = 5;

/// Units a backend's pools take.
pub(crate) const POOLS_WEIGHT: u32 = BACKEND_POOLS * TEST_POOL_MAX_CONNECTIONS;
/// Units a default backend reserves: its pools plus the locker allowance.
pub(crate) const BACKEND_WEIGHT: u32 = POOLS_WEIGHT + MAX_EXTRA_LOCKERS;
/// All units: under the server's 100 slots with room for its reserved slots, the CI leg's own
/// control connections and spawned child hosts.
pub(crate) const TOTAL_UNITS: u32 = TEST_CONN_PERMITS * BACKEND_WEIGHT;

/// A first-come first-served pool of connection units. Fairness keeps a large request from starving
/// behind a stream of small ones.
struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
    total: u32,
    wait: Duration,
}

struct GateState {
    free: u32,
    next_ticket: u64,
    serving: u64,
    /// Tickets of waiters that timed out before being served; `serving` skips them.
    abandoned: Vec<u64>,
    last_release: Option<Instant>,
}

impl GateState {
    fn skip_abandoned(&mut self) {
        while let Some(i) = self.abandoned.iter().position(|t| *t == self.serving) {
            self.abandoned.swap_remove(i);
            self.serving += 1;
        }
    }
}

impl Gate {
    const fn new(total: u32) -> Self {
        Self::with_wait(total, GATE_WAIT)
    }

    const fn with_wait(total: u32, wait: Duration) -> Self {
        Self {
            state: Mutex::new(GateState {
                free: total,
                next_ticket: 0,
                serving: 0,
                abandoned: Vec::new(),
                last_release: None,
            }),
            cv: Condvar::new(),
            total,
            wait,
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn acquire(&'static self, units: u32) -> Budget {
        assert!(
            units <= self.total,
            "a PG test asked for {units} connection units but the whole budget is {}",
            self.total
        );
        let mut st = self.lock();
        let ticket = st.next_ticket;
        st.next_ticket += 1;
        let queued = Instant::now();
        while st.serving != ticket || st.free < units {
            // From the last release: the wait of a queued test is the sum of the holds ahead of it.
            let since = st.last_release.map_or(queued, |r| r.max(queued));
            let left = (since + self.wait).saturating_duration_since(Instant::now());
            if left.is_zero() {
                let (free, serving) = (st.free, st.serving);
                // Give the ticket up so the tests queued behind it are not stalled by this panic.
                st.abandoned.push(ticket);
                st.skip_abandoned();
                self.cv.notify_all();
                drop(st);
                panic!(
                    "a PG test waited {:?} for {units} connection units, the last {:?} with none released: {free} free of {}, \
                     ticket {ticket} with {serving} being served; some test holds units it is not releasing",
                    queued.elapsed(), self.wait, self.total
                );
            }
            st = self.cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.free -= units;
        st.serving += 1;
        st.skip_abandoned();
        self.cv.notify_all();
        Budget { gate: self, held: units, spent: 0 }
    }

    fn release(&self, units: u32) {
        let mut st = self.lock();
        st.free += units;
        st.last_release = Some(Instant::now());
        drop(st);
        self.cv.notify_all();
    }
}

/// How long a waiter goes on with no units released. Longer than any test holds a backend, so only a leak or a
/// hold-and-wait reaches it.
const GATE_WAIT: Duration = Duration::from_secs(300);

static GATE: Gate = Gate::new(TOTAL_UNITS);

/// Connection units held for a test, released on drop.
pub(crate) struct Budget {
    gate: &'static Gate,
    held: u32,
    spent: u32,
}

impl Drop for Budget {
    fn drop(&mut self) {
        self.gate.release(self.held);
    }
}

impl Budget {
    pub(crate) fn units(&self) -> u32 {
        self.held
    }

    /// Move `units` of this budget into a new one, for one more backend of the same test.
    pub(crate) fn split(&mut self, units: u32) -> Budget {
        assert!(
            self.held - self.spent >= units,
            "this PG test reserved too few connection units: needs {units} more, has {}",
            self.held - self.spent
        );
        self.held -= units;
        Budget { gate: self.gate, held: units, spent: 0 }
    }

    /// Count one raw connection against the units still unspent.
    fn spend_one(&mut self) {
        assert!(self.spent < self.held, "this PG test opened more raw connections than it reserved units for");
        self.spent += 1;
    }
}

thread_local! {
    /// The budget a test reserved up front for everything it opens on its thread (see [`scope`]).
    static AMBIENT: std::cell::RefCell<Option<Budget>> = const { std::cell::RefCell::new(None) };
}

/// Clears the thread's ambient budget on drop.
pub(crate) struct Scope(());

impl Drop for Scope {
    fn drop(&mut self) {
        AMBIENT.with(|a| a.borrow_mut().take());
    }
}

/// Make `budget` the thread's: the builders and [`raw_connect`] below draw from it instead of
/// reserving their own, so a test that opens several backends and raw connections reserves the whole
/// set at once. A test body runs on its own thread, so this holds across its `.await`s.
pub(crate) fn scope(budget: Budget) -> Scope {
    AMBIENT.with(|a| {
        assert!(a.borrow_mut().replace(budget).is_none(), "a PG test scope is already open on this thread");
    });
    Scope(())
}

/// Take the thread's open scope out, to hand to the thread that runs the test body (see [`scope`]).
pub(crate) fn detach_scope() -> Option<Budget> {
    AMBIENT.with(|a| a.borrow_mut().take())
}

/// Units for one default backend: from the thread's scope when open, else a fresh reservation.
fn backend_budget() -> Budget {
    AMBIENT.with(|a| match a.borrow_mut().as_mut() {
        Some(b) => b.split(POOLS_WEIGHT),
        None => reserve(BACKEND_WEIGHT),
    })
}

/// Wait for `units` and hold them until the returned budget drops. A request above the whole budget
/// panics instead of waiting forever.
pub(crate) fn reserve(units: u32) -> Budget {
    GATE.acquire(units)
}

fn test_sizes() -> PoolSizes {
    PoolSizes { query: TEST_POOL_MAX_CONNECTIONS, lock: TEST_POOL_MAX_CONNECTIONS, listener: TEST_POOL_MAX_CONNECTIONS }
}

/// Hold the environment lock with the plaintext opt-out on, setting it only when unset: a test that
/// parks its own value there (the connect-audit test) keeps it, and the caller waits that test out
/// instead of overwriting it. Hold the guard across the connect.
pub(crate) fn allow_plaintext() -> MutexGuard<'static, ()> {
    let guard = env_when("unset or true", |v| v.is_none() || v == Some(Ok(true)));
    if std::env::var_os(PLAINTEXT_VAR).is_none() {
        std::env::set_var(PLAINTEXT_VAR, "1");
    }
    guard
}

/// The environment lock, taken once the opt-out variable (`None` when unset, else as parsed) is as `ready` wants it.
fn env_when(want: &str, ready: impl Fn(Option<Result<bool, ()>>) -> bool) -> MutexGuard<'static, ()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let guard = super::tests::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let v = std::env::var_os(PLAINTEXT_VAR);
        let parsed = v.as_ref().map(|v| v.to_str().and_then(|v| crate::parse_switch(PLAINTEXT_VAR, v).ok()).ok_or(()));
        if ready(parsed) {
            return guard;
        }
        assert!(Instant::now() < deadline, "{PLAINTEXT_VAR}={v:?} never became {want}, which a PG test needs");
        drop(guard);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn open(
    _env: &MutexGuard<'static, ()>,
    budget: Budget,
    url: &str,
    bounds: Option<EventLogBounds>,
) -> io::Result<PgBackends> {
    let bounds = match bounds {
        Some(b) => b,
        None => super::event_log_bounds_from_env()?,
    };
    let pg = super::connect_inner(url, None, None, bounds, test_sizes())?;
    pg.event_transport.backend().attach_budget(budget);
    Ok(pg)
}

/// A backend set on `url` with the budget of one default backend.
pub(crate) fn connect(url: &str) -> io::Result<PgBackends> {
    connect_in(backend_budget(), url)
}

/// [`connect`] over units the test already reserved.
pub(crate) fn connect_in(budget: Budget, url: &str) -> io::Result<PgBackends> {
    let env = allow_plaintext();
    open(&env, budget, url, None)
}

/// [`connect`] with explicit event-log bounds (several calls on one URL are several nodes).
pub(crate) fn connect_with_bounds(url: &str, bounds: EventLogBounds) -> io::Result<PgBackends> {
    let budget = backend_budget();
    let env = allow_plaintext();
    open(&env, budget, url, Some(bounds))
}

/// [`connect`] with environment variables set around the connect, restored after it, all under the
/// environment lock: for tests that set a variable the connect reads.
pub(crate) fn connect_with_env(url: &str, vars: &[(&str, &str)]) -> io::Result<PgBackends> {
    connect_with_env_and_bounds(backend_budget(), url, vars, None)
}

/// The limits for a test that queues more writers than a test pool holds. A writer's acquire wait counts
/// the others' appends ahead of it, and a loaded machine can stretch that past the production 10 s default
/// (statement below op, as in the host).
pub(crate) const PATIENT_LIMITS: &[(&str, &str)] = &[
    ("RESTACT_PG_OP_TIMEOUT_MS", "120000"),
    ("RESTACT_PG_STATEMENT_TIMEOUT_MS", "115000"),
    ("RESTACT_PG_ACQUIRE_TIMEOUT_MS", "110000"),
];

/// [`connect_with_bounds`] under [`PATIENT_LIMITS`].
pub(crate) fn connect_patient_with_bounds(url: &str, bounds: EventLogBounds) -> io::Result<PgBackends> {
    connect_with_env_and_bounds(backend_budget(), url, PATIENT_LIMITS, Some(bounds))
}

/// [`connect_in`] under [`PATIENT_LIMITS`].
pub(crate) fn connect_patient_in(budget: Budget, url: &str) -> io::Result<PgBackends> {
    connect_with_env_and_bounds(budget, url, PATIENT_LIMITS, None)
}

fn connect_with_env_and_bounds(
    budget: Budget,
    url: &str,
    vars: &[(&str, &str)],
    bounds: Option<EventLogBounds>,
) -> io::Result<PgBackends> {
    let env = allow_plaintext();
    let saved: Vec<_> = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
    for (k, v) in vars {
        std::env::set_var(k, v);
    }
    let r = open(&env, budget, url, bounds);
    for (k, old) in saved {
        match old {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    r
}

/// One bare backend (no store or coordinator on top) with the budget of one default backend.
pub(crate) fn backend(url: &str) -> io::Result<Arc<PgBackend>> {
    backend_in(backend_budget(), url)
}

/// [`backend`] over units the test already reserved.
pub(crate) fn backend_in(budget: Budget, url: &str) -> io::Result<Arc<PgBackend>> {
    let _env = allow_plaintext();
    let b = PgBackend::connect_sized(url, test_sizes())?;
    b.attach_budget(budget);
    Ok(b)
}

/// A worker's backends on an address where nothing listens. Its pools connect on first use, so a test that never uses
/// them opens no connection and needs no budget.
pub(crate) fn unconnected_worker() -> super::PgWorkerBackends {
    // Any valid value will do, since the URL asks for TLS; a value that is no switch, as another test
    // parks, is waited out.
    let _env = env_when("unset or a switch", |v| v != Some(Err(())));
    super::connect_worker("postgres://nobody@127.0.0.1:1/none?sslmode=require", None, None)
        .expect("a lazy pool opens nothing")
}

/// A raw connection to `url`, counted against the thread's scope (a test's locker allowance). A connection
/// outlives this call, so units reserved here would be released too early: open a [`scope`] first.
pub(crate) async fn raw_connect(url: &str) -> sqlx::Result<sqlx::PgConnection> {
    AMBIENT.with(|a| match a.borrow_mut().as_mut() {
        Some(b) => b.spend_one(),
        None => panic!("a raw PG connection needs a test_support::scope reserved up front"),
    });
    sqlx::PgConnection::connect(url).await
}

/// A scratch database name no other call in this process gets: the pid and the clock tell processes apart, and
/// a process-wide counter tells apart two calls that read the clock in the same nanosecond (restactd#1930).
/// `prefix` starts with a lowercase letter and holds only lowercase letters, digits and `_`, so the name needs
/// no quoting.
fn scratch_db_name(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    scratch_db_name_at(prefix, nanos)
}

fn scratch_db_name_at(prefix: &str, nanos: u128) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    assert!(
        prefix.bytes().next().is_some_and(|c| c.is_ascii_lowercase())
            && prefix.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
        "scratch database prefix {prefix:?} must start with a lowercase letter and hold only lowercase letters, digits and _"
    );
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("{prefix}{}x{}x{seq}", std::process::id(), nanos % 10u128.pow(19));
    // PostgreSQL cuts a longer name to 63 bytes with only a notice, and the counter is what it would cut.
    assert!(name.len() <= 63, "scratch database name {name} is longer than PostgreSQL's 63-byte limit");
    name
}

/// Create a fresh scratch database over `admin` and return its name. The only way test code creates a database
/// (`tests/pg_test_isolation_guards.rs`), so every name comes from [`scratch_db_name`].
pub(crate) async fn create_scratch_database(admin: &mut sqlx::PgConnection, prefix: &str) -> sqlx::Result<String> {
    let name = scratch_db_name(prefix);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}"))).execute(&mut *admin).await?;
    Ok(name)
}

/// A fresh scratch database on `url`'s server: its URL, and the guard that drops it. The admin connection comes
/// from the thread's [`scope`]; `drop_unit` is one unit kept for the drop.
pub(crate) async fn scratch_database(url: &str, prefix: &str, drop_unit: Budget) -> (String, DropScratch) {
    let (base, query) = url.split_once('?').map_or((url, String::new()), |(a, b)| (a, format!("?{b}")));
    let slash = base.rfind('/').expect("database url has a database name");
    let mut admin = raw_connect(url).await.expect("admin connection");
    let name = create_scratch_database(&mut admin, prefix).await.expect("create scratch database");
    let scratch_url = format!("{}/{name}{query}", &base[..slash]);
    (scratch_url, DropScratch { url: url.to_string(), name, unit: Some(drop_unit) })
}

/// A store per call over one fresh scratch database, dropped with the returned closure, or `None` (skip) when
/// `RESTACT_DATABASE_URL` is unset. For a test that boots many executors: a boot loads every verb in its database,
/// and other tests leave thousands in the shared one.
pub(crate) fn scratch_stores(prefix: &str, what: &str) -> Option<impl Fn() -> Arc<dyn crate::store::Store>> {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP postgres leg of {what}: RESTACT_DATABASE_URL unset");
        return None;
    };
    let mut all = reserve(POOLS_WEIGHT + 2);
    let (drop_unit, admin_unit) = (all.split(1), all.split(1));
    let (own_url, own) = {
        let _admin = scope(admin_unit);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        rt.block_on(scratch_database(&url, prefix, drop_unit))
    };
    let backend = backend_in(all, &own_url).expect("connect the PostgreSQL test backend");
    Some(move || {
        let _own = &own;
        Arc::new(super::PgStore::from_backend_with_object_cap(backend.clone(), None)) as Arc<dyn crate::store::Store>
    })
}

/// Drops the scratch database when the test returns or panics, from its own thread and runtime so an
/// unwinding test still cleans up.
pub(crate) struct DropScratch {
    url: String,
    name: String,
    /// Reserved with the test's other units, so the drop never waits on the gate while the test holds its share.
    unit: Option<Budget>,
}

impl Drop for DropScratch {
    fn drop(&mut self) {
        let (url, name) = (self.url.clone(), self.name.clone());
        let unit = self.unit.take();
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
            let _scope = unit.map(scope);
            rt.block_on(async {
                if let Ok(mut c) = raw_connect(&url).await {
                    let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
                        .execute(&mut c)
                        .await;
                }
            });
        })
        .join();
    }
}

/// Passes connections through to a server and keeps the text of each statement run over them, so a test counts what
/// was sent and not what the code says it sent. The server must not offer TLS: the relay reads the messages.
pub(crate) struct StatementTap {
    /// The server's URL with the relay's address in it.
    pub(crate) url: String,
    addr: std::net::SocketAddr,
    ran: Arc<Mutex<Vec<String>>>,
    /// Both ends of every connection so far. A new one waits for this lock.
    links: Arc<Mutex<Vec<[std::net::TcpStream; 2]>>>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl StatementTap {
    pub(crate) fn new(url: &str) -> Self {
        let (scheme, rest) = url.split_once("://").expect("a database URL has a scheme");
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let (user, host) = authority.rsplit_once('@').map_or((String::new(), authority), |(u, h)| (format!("{u}@"), h));
        let server = if host.contains(':') { host.to_string() } else { format!("{host}:5432") };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the relay");
        let addr = listener.local_addr().expect("the relay's address");
        let ran = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let links = Arc::new(Mutex::new(Vec::new()));
        let (log, kept, stop) = (ran.clone(), links.clone(), done.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let mut links = kept.lock().unwrap_or_else(|e| e.into_inner());
                let (Ok(client), Ok(server)) = (client, std::net::TcpStream::connect(&server)) else { continue };
                let (Ok(near), Ok(far)) = (client.try_clone(), server.try_clone()) else { continue };
                links.push([near, far]);
                drop(links);
                let log = log.clone();
                std::thread::spawn(move || {
                    let _ = Self::relay(&client, &server, &log);
                    let _ = server.shutdown(std::net::Shutdown::Both);
                    let _ = client.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        Self { url: format!("{scheme}://{user}{addr}{path}"), addr, ran, links, done }
    }

    /// End every connection without a word. A new one is held back until the answer is dropped.
    pub(crate) fn cut(&self) -> MutexGuard<'_, Vec<[std::net::TcpStream; 2]>> {
        let mut links = self.links.lock().unwrap_or_else(|e| e.into_inner());
        for end in links.drain(..).flatten() {
            let _ = end.shutdown(std::net::Shutdown::Both);
        }
        links
    }

    /// The statements run since the last call whose text contains `part`.
    pub(crate) fn take(&self, part: &str) -> Vec<String> {
        let ran = std::mem::take(&mut *self.ran.lock().unwrap_or_else(|e| e.into_inner()));
        ran.into_iter().filter(|sql| sql.contains(part)).collect()
    }

    fn relay(client: &std::net::TcpStream, server: &std::net::TcpStream, log: &Mutex<Vec<String>>) -> io::Result<()> {
        use std::io::{Read, Write};
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        let (mut answers, mut back) = (server.try_clone()?, client.try_clone()?);
        std::thread::spawn(move || {
            let _ = io::copy(&mut answers, &mut back);
            let _ = back.shutdown(std::net::Shutdown::Both);
        });
        // A message is its kind, its length (which counts itself) and its body; the first ones have no kind.
        let read = |kind: &[u8]| -> io::Result<(Vec<u8>, Vec<u8>)> {
            let mut client = client;
            let mut len = [0; 4];
            client.read_exact(&mut len)?;
            let mut body = vec![0; (u32::from_be_bytes(len) as usize).saturating_sub(4)];
            client.read_exact(&mut body)?;
            Ok(([kind, &len, &body].concat(), body))
        };
        let forward = |message: &[u8]| {
            let mut server = server;
            server.write_all(message)
        };
        // A request for encryption is 4 bytes long and is followed by the real start.
        loop {
            let (message, body) = read(&[])?;
            forward(&message)?;
            if body.len() != 4 {
                break;
            }
        }
        let mut prepared = std::collections::HashMap::new();
        let mut bound = std::collections::HashMap::new();
        let text = |part: Option<&[u8]>| String::from_utf8_lossy(part.unwrap_or_default()).into_owned();
        loop {
            let mut kind = [0; 1];
            { client }.read_exact(&mut kind)?;
            // Noted before it is forwarded, so a caller that has the answer finds the statement here.
            let note = |sql: String| log.lock().unwrap_or_else(|e| e.into_inner()).push(sql);
            let (message, body) = read(&kind)?;
            let mut parts = body.split(|b| *b == 0);
            match kind[0] {
                b'P' => {
                    prepared.insert(text(parts.next()), text(parts.next()));
                }
                b'B' => {
                    let portal = text(parts.next());
                    bound.insert(portal, prepared.get(&text(parts.next())).cloned().unwrap_or_default());
                }
                b'E' => note(bound.get(&text(parts.next())).cloned().unwrap_or_default()),
                b'Q' => note(text(parts.next())),
                _ => {}
            }
            forward(&message)?;
        }
    }
}

impl Drop for StatementTap {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
    }
}

/// The bare backend under a connected set, for a test that needs the pool.
pub(crate) fn node_of(pg: &PgBackends) -> Arc<PgBackend> {
    pg.event_transport.backend().clone()
}

/// Delete the objects under `tag`, their replay-floor tombstones and the exact paths `also` in one statement
/// (a row at a time starves the tests waiting for connection units), crediting each owner's count but not its bytes.
/// Returns (deleted under `tag`, left under it).
pub(crate) fn remove_tagged(pg: &Arc<PgBackend>, tag: &str, also: &[String]) -> io::Result<(i64, i64)> {
    let pool = pg.pool();
    let (tag, also) = (tag.to_owned(), also.to_vec());
    pg.block(async move {
        let io = |e: sqlx::Error| io::Error::other(e.to_string());
        let deleted: i64 = sqlx::query_scalar(
            "WITH gone AS (DELETE FROM object_attrs WHERE starts_with(object_path, $1) OR object_path = ANY($2) \
             OR starts_with(object_path, '@replay-floor/' || $1) \
             OR starts_with(object_path, '@secrets/' || $1) \
             RETURNING object_path, CASE WHEN jsonb_typeof(attrs->'$owner') = 'string' THEN attrs->>'$owner' END AS owner), \
             by_owner AS (SELECT owner, count(*) AS n FROM gone WHERE owner IS NOT NULL GROUP BY owner), \
             credit AS (UPDATE object_counts c SET n = GREATEST(c.n - b.n, 0) FROM by_owner b WHERE c.owner = b.owner RETURNING 1) \
             SELECT count(*) FROM gone WHERE starts_with(object_path, $1) OR starts_with(object_path, '@secrets/' || $1)",
        )
        .bind(&tag)
        .bind(&also)
        .fetch_one(&pool)
        .await
        .map_err(io)?;
        // Only the tag counts: a sibling test may write an `also` path again between the two statements.
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM object_attrs \
             WHERE starts_with(object_path, $1) OR starts_with(object_path, '@replay-floor/' || $1) \
             OR starts_with(object_path, '@secrets/' || $1)",
        )
        .bind(&tag)
        .fetch_one(&pool)
        .await
        .map_err(io)?;
        Ok((deleted, left))
    })
}

/// Whether `work` waited for a row `held` locks, and what it returned. The server says who waits, so a slow machine
/// is not taken for a wait; the 60 s bound work stuck on anything else.
pub(crate) async fn waited_on_held_rows<T>(
    mut held: sqlx::Transaction<'_, sqlx::Postgres>,
    work: tokio::task::JoinHandle<T>,
) -> (bool, T) {
    let waited = waits_on_held_rows(&mut held, || work.is_finished()).await;
    held.rollback().await.expect("release the held rows");
    let waited = waited.expect("the work neither finished nor waited for a held row in 60 s");
    (waited, work.await.expect("the work held against the rows"))
}

/// `Some(true)` once a statement waits for a row `held` locks, `Some(false)` when `finished` comes first, `None`
/// when neither does in 60 s.
pub(crate) async fn waits_on_held_rows(
    held: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    finished: impl Fn() -> bool,
) -> Option<bool> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        // A wait for a held row is one for its holder's transaction. Another test's wait for the table is not.
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'transactionid' \
             AND pg_backend_pid() = ANY (pg_blocking_pids(pid))",
        )
        .fetch_one(&mut **held)
        .await
        .expect("read the lock waits");
        if waiting > 0 {
            return Some(true);
        }
        if finished() {
            return Some(false);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    None
}

/// Reserve, and make the thread's scope, `nodes` backends plus `lockers` raw connections.
pub(crate) fn scope_for(nodes: u32, lockers: u32) -> Scope {
    scope(reserve(nodes * POOLS_WEIGHT + lockers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_names_read_in_the_same_nanosecond_differ() {
        let (a, b) = (scratch_db_name_at("t", 7), scratch_db_name_at("t", 7));
        assert_ne!(a, b, "two names from one clock reading must differ");
    }

    #[test]
    fn scratch_names_are_distinct_under_a_thread_burst() {
        let start = Arc::new(std::sync::Barrier::new(16));
        let names: Vec<String> = (0..16)
            .map(|_| {
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    (0..500).map(|_| scratch_db_name("burst")).collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let distinct: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(distinct.len(), names.len());
    }

    #[test]
    fn scratch_names_are_plain_identifiers_within_the_postgres_limit() {
        let n = scratch_db_name_at("rprace", u128::from(u64::MAX));
        assert!(n.len() <= 63, "{n} is longer than PostgreSQL's 63-byte identifier limit");
        assert!(n.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'), "{n}");
    }

    #[test]
    #[should_panic(expected = "scratch database prefix")]
    fn a_scratch_prefix_that_needs_quoting_is_refused() {
        let _ = scratch_db_name("Bad-Name");
    }

    #[test]
    #[should_panic(expected = "scratch database prefix")]
    fn a_scratch_prefix_starting_with_a_digit_is_refused() {
        let _ = scratch_db_name("1x");
    }

    #[test]
    #[should_panic(expected = "63-byte limit")]
    fn a_scratch_name_past_the_postgres_limit_is_refused() {
        let _ = scratch_db_name("a_prefix_long_enough_to_push_the_name_past_63");
    }

    #[test]
    #[should_panic(expected = "whole budget")]
    fn a_request_above_the_whole_budget_panics_instead_of_waiting() {
        let _ = reserve(TOTAL_UNITS + 1);
    }

    #[test]
    fn a_request_waits_for_units_and_is_served_in_order() {
        static G: Gate = Gate::new(4);
        let held = G.acquire(3);
        let t = std::thread::spawn(|| {
            let b = G.acquire(2);
            drop(b);
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!t.is_finished(), "2 units were granted with only 1 free");
        drop(held);
        t.join().expect("the waiter proceeds once units are released");
        assert_eq!(G.lock().free, 4, "every unit is back");
    }

    /// The wait of a queued test is the sum of the holds ahead of it, which says nothing about a leak.
    #[test]
    fn a_long_queue_that_keeps_moving_does_not_time_out() {
        static G: Gate = Gate::with_wait(1, Duration::from_secs(4));
        let holders: Vec<_> = (0..5)
            .map(|_| {
                std::thread::spawn(|| {
                    let _held = G.acquire(1);
                    std::thread::sleep(Duration::from_millis(1500));
                })
            })
            .collect();
        let failed = holders.into_iter().map(|h| h.join()).filter(Result::is_err).count();
        assert_eq!(failed, 0, "waiters gave up although units were released in time");
    }

    #[test]
    #[should_panic(expected = "not releasing")]
    fn units_that_are_never_released_still_time_out() {
        static G: Gate = Gate::with_wait(1, Duration::from_millis(200));
        let _leaked = G.acquire(1);
        let _ = G.acquire(1);
    }

    #[test]
    fn a_timed_out_ticket_does_not_stall_the_ones_behind_it() {
        let mut st = GateState { free: 2, next_ticket: 4, serving: 1, abandoned: vec![2, 1], last_release: None };
        st.skip_abandoned();
        assert_eq!(st.serving, 3, "tickets 1 and 2 gave up, so ticket 3 is next");
    }

    #[test]
    fn a_split_moves_units_and_each_part_releases_its_own() {
        static G: Gate = Gate::new(6);
        let mut all = G.acquire(6);
        let part = all.split(4);
        drop(part);
        assert_eq!(G.lock().free, 4);
        drop(all);
        assert_eq!(G.lock().free, 6);
    }

    /// A backend keeps its units for its whole life: without `attach_budget` they would return as soon as the
    /// connect did, and the budget would bound nothing.
    #[test]
    fn a_backend_holds_its_units() {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP a_backend_holds_its_units: RESTACT_DATABASE_URL unset");
            return;
        };
        let b = backend(&url).expect("connect postgres");
        assert!(b.budget_units() >= POOLS_WEIGHT, "the backend holds {} units", b.budget_units());
        drop(b);
        let pg = connect(&url).expect("connect postgres");
        assert!(pg.event_transport.backend().budget_units() >= POOLS_WEIGHT);
    }
}
