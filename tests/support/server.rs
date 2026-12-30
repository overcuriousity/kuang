//! The real server in a process of its own, for tests that end it.

use std::collections::BTreeSet;
use std::hash::{BuildHasher, RandomState};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kuang::config::APP;
use serde_json::Value;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;

use super::model_server::ModelServer;

/// Does not outlive a failed assertion.
pub struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Deref for Running {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

/// For the tests that count what the model is asked, or that queue its replies one by one. Without
/// it the checks are on, and so are the jobs of the librarian that ask a model.
pub const UNCHECKED: &str = "[app.checks]\nanswers = false\nworkers = false\nlearned = false\n\
    [app.memory]\nharvest = false\nmerge = false\n[app.skills]\ndraft = false\n";

pub struct Server {
    pub address: String,
    pub token: String,
    pub dir: tempfile::TempDir,
}

/// Never the same twice. The system can give a port again as soon as it is let go, and of two servers with the same
/// one, the second does not start, while its test reaches the first. Below those that Linux takes for outgoing
/// connections, or one of them could have the port when a server that was killed starts again.
pub fn free_address() -> SocketAddr {
    static GIVEN: Mutex<BTreeSet<SocketAddr>> = Mutex::new(BTreeSet::new());
    loop {
        // Another one in each process that runs beside this one.
        let port = 10_000 + RandomState::new().hash_one(0) % 22_000;
        let address = SocketAddr::from(([127, 0, 0, 1], u16::try_from(port).unwrap()));
        if TcpListener::bind(address).is_ok() && GIVEN.lock().unwrap().insert(address) {
            return address;
        }
    }
}

impl Server {
    /// With an account for the owner, but not started.
    pub async fn new(model: &ModelServer) -> Self {
        Self::with(model, UNCHECKED).await
    }

    /// With more of the configuration.
    pub async fn with(model: &ModelServer, more: &str) -> Self {
        // Not in /tmp, where commands may do as they like.
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let address = free_address().to_string();
        std::fs::create_dir(dir.path().join("etc")).unwrap();
        let config = format!(
            r#"
bind = "{address}"
[app]
owner = "alice"
[[app.backends]]
name = "local"
provider = "openai"
base_url = "{}"
model = "m"
[app.roles]
base = ["local"]
{more}
"#,
            model.url()
        );
        std::fs::write(dir.path().join("etc/config.toml"), config).unwrap();
        let pool = kuang::db::open(&dir.path().join("data")).await.unwrap();
        let user = super::add_user(&pool, "alice").await;
        let now = time::OffsetDateTime::now_utc();
        let token = oc_kit::identity::tokens::mint(&pool, user, "test", APP, now).await.unwrap().1;
        pool.close().await;
        Self { address, token, dir }
    }

    /// Without a wrapper around it, so that the signal reaches the server itself.
    pub async fn start(&self) -> Running {
        let mut server = Command::new(env!("CARGO_BIN_EXE_kuang"));
        server.env_remove("INVOCATION_ID").env_remove("SYSTEMD_EXEC_PID");
        self.run(server).await
    }

    /// As [`Server::start`], with more variables.
    pub async fn start_with(&self, variables: &[(&str, &str)]) -> Running {
        let mut server = Command::new(env!("CARGO_BIN_EXE_kuang"));
        server.env_remove("INVOCATION_ID").env_remove("SYSTEMD_EXEC_PID").envs(variables.iter().copied());
        self.run(server).await
    }

    /// With what systemd gives to a service. `pid` is the process it has started, in the words of a shell that becomes
    /// the server and so keeps its own number.
    pub async fn start_under_systemd(&self, pid: &str) -> Running {
        let mut server = Command::new("sh");
        server.env("INVOCATION_ID", "0123456789abcdef0123456789abcdef");
        server.args(["-c", &format!(r#"SYSTEMD_EXEC_PID={pid} exec "$0" "$@""#), env!("CARGO_BIN_EXE_kuang")]);
        self.run(server).await
    }

    /// Only until it has its port, which comes before it opens the database.
    pub async fn start_to_port(&self) -> Running {
        let mut server = self.spawn(Command::new(env!("CARGO_BIN_EXE_kuang")));
        let start = Instant::now();
        while TcpStream::connect(&self.address).is_err() {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", self.log());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(server.try_wait().unwrap(), None, "{}", self.log());
        server
    }

    async fn run(&self, server: Command) -> Running {
        // Its own word for it. That something listens there could be another server.
        let starts = || self.log().matches("Listening on").count();
        let before = starts();
        let mut server = self.spawn(server);
        let start = Instant::now();
        while starts() == before {
            assert_eq!(server.try_wait().unwrap(), None, "{}", self.log());
            assert!(start.elapsed() < Duration::from_secs(10), "{}", self.log());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        server
    }

    fn spawn(&self, mut server: Command) -> Running {
        let log = std::fs::File::options().create(true).append(true).open(self.dir.path().join("log")).unwrap();
        let server = server
            .env_remove("RUST_LOG")
            .env("NO_COLOR", "1")
            .env("KUANG__DATA_DIR", self.dir.path().join("data"))
            .arg("--config")
            .arg(self.dir.path().join("etc/config.toml"))
            .stderr(log)
            .spawn();
        Running(server.unwrap())
    }

    /// What the servers have written so far.
    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }

    pub async fn ask(&self, path: &str, body: Option<Value>) -> Value {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{}/api/v1/{path}", self.address);
        let request = match body {
            Some(body) => http.post(url).json(&body),
            None => http.get(url),
        };
        request.bearer_auth(&self.token).send().await.unwrap().error_for_status().unwrap().json().await.unwrap()
    }
}

/// How many servers a test runs side by side.
pub const ABREAST: usize = 4;

/// For what a test waits for. With room for a slow machine.
pub const LONGEST: Duration = Duration::from_secs(60);

/// The database of a server, from outside.
pub async fn database(file: &Path, read_only: bool) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(file).read_only(read_only)).await.unwrap()
}

pub async fn numbers(pool: &SqlitePool, sql: &'static str) -> Vec<i64> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

pub async fn texts(pool: &SqlitePool, sql: &'static str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

impl Server {
    pub fn file(&self) -> std::path::PathBuf {
        self.dir.path().join("data/kuang.sqlite")
    }

    /// The database as a kill has left it. A copy, so that the next start finds it untouched. Only a server that was
    /// killed before it had `opened` the database can have left no `-wal`.
    pub async fn left_behind(&self, opened: bool) -> SqlitePool {
        // Another one for each kill. It goes with the directory of the server.
        let copy = tempfile::tempdir_in(self.dir.path()).unwrap().keep();
        for suffix in ["", "-wal"] {
            let name = format!("kuang.sqlite{suffix}");
            let file = self.dir.path().join("data").join(&name);
            if opened || suffix.is_empty() || file.exists() {
                std::fs::copy(file, copy.join(&name)).unwrap();
            }
        }
        database(&copy.join("kuang.sqlite"), false).await
    }

    /// Until this query gives 1.
    pub async fn until(&self, sql: &'static str) {
        let pool = database(&self.file(), true).await;
        let start = Instant::now();
        while numbers(&pool, sql).await != [1] {
            assert!(start.elapsed() < LONGEST, "not yet: {sql}\n{}", self.log());
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
    }

    /// Until a server has written this to its log.
    pub async fn until_logged(&self, text: &str) {
        let start = Instant::now();
        while !self.log().contains(text) {
            assert!(start.elapsed() < LONGEST, "not yet: {text}\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn change(&self, sql: &'static str) {
        let pool = database(&self.file(), false).await;
        sqlx::query(sql).execute(&pool).await.unwrap();
        pool.close().await;
    }
}

pub const REPORTED: &str =
    "SELECT COUNT(*) FROM workflows w JOIN runs r ON r.id = w.report_run WHERE r.status = 'done'";

/// What holds for every database once nothing is left to do.
pub async fn assert_at_rest(pool: &SqlitePool, about: &str) {
    let open = "SELECT status FROM runs WHERE status NOT IN ('done','failed','cancelled','skipped')";
    assert_eq!(texts(pool, open).await, Vec::<String>::new(), "{about}");
    let open = "SELECT name FROM steps WHERE status IN ('waiting','approved','started')";
    assert_eq!(texts(pool, open).await, Vec::<String>::new(), "{about}");
    assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(pool).await.unwrap().is_empty(), "{about}");
    assert_eq!(texts(pool, "PRAGMA integrity_check").await, ["ok"], "{about}");
    let calls = "SELECT m.run_id || ' ' || json_extract(c.value, '$.id') FROM messages m, json_each(m.tool_calls) c
                 WHERE m.tool_calls IS NOT NULL ORDER BY 1";
    let results = "SELECT run_id || ' ' || call_id FROM messages WHERE role = 'tool' ORDER BY 1";
    assert_eq!(texts(pool, calls).await, texts(pool, results).await, "{about}");
}
