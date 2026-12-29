#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, SqliteConnection};

/// Of a run whose command was under way when the server stopped.
const INTERRUPTED: &str = "
INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) SELECT 1, id, 'a', 'web', created_at, created_at
  FROM oc_users;
INSERT INTO runs (id, thread_id, kind, status, created_at) SELECT 1, 1, 'chat', 'running', created_at FROM oc_users;
INSERT INTO messages (thread_id, run_id, role, content, created_at) SELECT 1, 1, 'user', 'go', created_at FROM oc_users;
INSERT INTO messages (thread_id, run_id, role, content, tool_calls, created_at) SELECT 1, 1, 'assistant', '',
  '[{\"id\":\"c\",\"name\":\"execute_shell\",\"arguments\":\"{}\"}]', created_at FROM oc_users;
INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, started_at)
  SELECT 1, 1, 'tool', 'started', 'execute_shell', 'c', '{}', created_at FROM oc_users;
";

const CONFIG: &str = r#"
bind = "127.0.0.1:0"
[app]
owner = "alice"
[[app.backends]]
name = "local"
provider = "openai"
base_url = "http://127.0.0.1:11434/v1"
model = "m"
[app.roles]
base = ["local"]
"#;

fn place() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(dir.path().join("etc")).unwrap();
    (dir, data)
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// With the usual umask, and a time limit in case it says nothing.
fn kuang(dir: &Path) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "umask 022; exec timeout 20 \"$@\"", "sh", env!("CARGO_BIN_EXE_kuang")]);
    cmd.env("KUANG__DATA_DIR", dir.join("data")).arg("--config").arg(dir.join("etc/config.toml"));
    cmd
}

/// Signals the server itself. What `timeout` makes of a signal that it gets differs between GNU and uutils.
fn stop(server: &std::process::Child, signal: &str) {
    let id = server.id();
    let children = std::fs::read_to_string(format!("/proc/{id}/task/{id}/children")).unwrap_or_default();
    // Without one, the server has ended by itself.
    if let Some(child) = children.split_whitespace().next() {
        Command::new("kill").args(["-s", signal, child]).stderr(Stdio::null()).status().unwrap();
    }
}

/// Runs the server until it listens or gives up, then `check`, and returns the log.
fn serve(dir: &Path, more: &str, check: impl FnOnce()) -> String {
    std::fs::write(dir.join("etc/config.toml"), format!("{CONFIG}{more}")).unwrap();
    let mut server = kuang(dir).arg("serve").stderr(Stdio::piped()).spawn().unwrap();
    let mut log = String::new();
    for line in BufReader::new(server.stderr.take().unwrap()).lines().map_while(Result::ok) {
        log.push_str(&line);
        if line.contains("Listening on ") {
            break;
        }
    }
    check();
    stop(&server, "TERM");
    server.wait().unwrap();
    log
}

#[test]
fn starting_the_server_makes_the_data_private_again() {
    let (dir, data) = place();
    let files = ["kuang.sqlite", "kuang.sqlite-wal", "kuang.sqlite-shm"].map(|name| data.join(name));
    std::fs::create_dir(&data).unwrap();
    for file in &files {
        std::fs::write(file, "").unwrap();
        set_mode(file, 0o644);
    }
    std::fs::create_dir(data.join("files")).unwrap();
    set_mode(&data.join("files"), 0o755);
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "", || {
        assert_eq!((mode(&data), mode(&data.join("files"))), (0o700, 0o700));
        assert_eq!(files.each_ref().map(|f| mode(f)), [0o600; 3]);
    });
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_new_data_directory_is_private() {
    let (dir, data) = place();
    let log = serve(dir.path(), "", || assert_eq!(mode(&data), 0o700));
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_folder_that_holds_no_data_of_kuang_keeps_its_mode() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("of-another-program"), "").unwrap();
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "", || assert_eq!(mode(&data), 0o755));
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_refused_configuration_changes_nothing() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("kuang.sqlite"), "").unwrap();
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "[app.sandbox]\nread_paths = [\"/var\"]\n", || {});
    assert!(log.contains("app.sandbox.read_paths has /var"), "{log}");
    assert_eq!(mode(&data), 0o755);
    assert_eq!(std::fs::read(data.join("kuang.sqlite")).unwrap(), b"");
}

#[test]
fn a_new_database_is_private_even_in_an_open_folder() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    set_mode(&data, 0o755);
    let log = serve(dir.path(), "", || {
        for name in ["kuang.sqlite", "kuang.sqlite-wal", "kuang.sqlite-shm"] {
            assert_eq!(mode(&data.join(name)), 0o600, "{name}");
        }
    });
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn adding_a_user_creates_a_private_database() {
    let (dir, data) = place();
    std::fs::write(dir.path().join("etc/config.toml"), CONFIG).unwrap();
    std::fs::create_dir(&data).unwrap();
    set_mode(&data, 0o755);
    let out = kuang(dir.path()).args(["user", "add", "alice"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mode(&data.join("kuang.sqlite")), 0o600);
}

#[test]
fn a_data_directory_that_was_closed_is_opened_again() {
    for closed in [0o000, 0o600, 0o500] {
        let (dir, data) = place();
        std::fs::create_dir_all(data.join("workspace")).unwrap();
        std::fs::write(data.join("kuang.sqlite"), "").unwrap();
        set_mode(&data, closed);
        let log = serve(dir.path(), "", || {});
        let after = mode(&data);
        // Otherwise the folder could not be removed.
        set_mode(&data, 0o700);
        assert!(log.contains("Listening on "), "{closed:o}: {log}");
        assert_eq!(after, 0o700);
    }
}

#[test]
fn a_closed_folder_without_data_of_kuang_stays_closed() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    set_mode(&data, 0o055);
    let log = serve(dir.path(), "", || {});
    let after = mode(&data);
    set_mode(&data, 0o700);
    assert_eq!(after, 0o055);
    assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
    assert!(!log.contains("Listening on ") && log.contains("data directory"), "{log}");
}

async fn with_an_interrupted_run(data: &Path) {
    let pool = kuang::db::open(data).await.unwrap();
    let now = time::OffsetDateTime::now_utc();
    oc_kit::identity::users::create(&pool, "alice", "Alice", true, None, now).await.unwrap();
    sqlx::raw_sql(INTERRUPTED).execute(&pool).await.unwrap();
    pool.close().await;
}

async fn statuses(data: &Path) -> (String, String) {
    let pool = kuang::db::open(data).await.unwrap();
    let query = "SELECT runs.status, steps.status FROM runs JOIN steps ON steps.run_id = runs.id ORDER BY seq LIMIT 1";
    let found = sqlx::query_as(query).fetch_one(&pool).await.unwrap();
    pool.close().await;
    found
}

#[tokio::test]
async fn a_second_server_on_the_same_address_touches_nothing() {
    let (dir, data) = place();
    with_an_interrupted_run(&data).await;
    set_mode(&data, 0o755);
    let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = first.local_addr().unwrap();
    std::fs::write(dir.path().join("etc/config.toml"), CONFIG.replace("127.0.0.1:0", &address.to_string())).unwrap();

    let out = kuang(dir.path()).arg("serve").output().unwrap();

    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains(&format!("Cannot listen on {address}")), "{said}");
    assert_eq!(mode(&data), 0o755);
    assert_eq!(statuses(&data).await, ("running".into(), "started".into()));
}

#[tokio::test]
async fn a_start_goes_on_with_what_the_last_one_left() {
    let (dir, data) = place();
    with_an_interrupted_run(&data).await;
    // Nothing answers there, so the run ends as soon as the model is asked.
    let model = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    std::fs::write(dir.path().join("etc/config.toml"), CONFIG.replace("127.0.0.1:11434", &model.to_string())).unwrap();
    let server = kuang(dir.path()).arg("serve").stderr(Stdio::piped()).spawn().unwrap();

    let start = Instant::now();
    while statuses(&data).await != ("failed".into(), "unknown".into()) {
        assert!(start.elapsed() < Duration::from_secs(10), "{:?}", statuses(&data).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let stopping = Instant::now();
    stop(&server, "TERM");
    ended_well(server);
    assert!(stopping.elapsed() < Duration::from_secs(5), "{:?}", stopping.elapsed());
}

/// It ended by itself, and not by the signal.
fn ended_well(server: std::process::Child) {
    let out = server.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
}

#[tokio::test]
async fn a_signal_during_the_start_ends_it_cleanly() {
    let (dir, data) = place();
    std::fs::create_dir(&data).unwrap();
    // Someone else has the database for as long as this is open, so the start waits for it.
    let options = SqliteConnectOptions::new().filename(data.join("kuang.sqlite")).create_if_missing(true);
    let mut database = SqliteConnection::connect_with(&options).await.unwrap();
    sqlx::raw_sql("CREATE TABLE t (a); BEGIN EXCLUSIVE").execute(&mut database).await.unwrap();
    for signal in ["TERM", "INT"] {
        let address = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let config = CONFIG.replace("127.0.0.1:0", &address.to_string());
        std::fs::write(dir.path().join("etc/config.toml"), config).unwrap();
        let server = kuang(dir.path()).arg("serve").stderr(Stdio::piped()).spawn().unwrap();
        // The port is the first thing that can be seen from outside.
        let start = Instant::now();
        while std::net::TcpStream::connect(address).is_err() {
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let stopping = Instant::now();
        stop(&server, signal);

        ended_well(server);
        assert!(stopping.elapsed() < Duration::from_secs(3), "{:?}", stopping.elapsed());
    }
}

#[tokio::test]
async fn a_second_server_on_the_same_data_does_not_start() {
    let (dir, data) = place();
    with_an_interrupted_run(&data).await;
    std::fs::write(dir.path().join("etc/config.toml"), CONFIG).unwrap();
    let mut first = kuang(dir.path()).arg("serve").stderr(Stdio::null()).spawn().unwrap();
    let start = Instant::now();
    while statuses(&data).await.0 == "running" {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pool = kuang::db::open(&data).await.unwrap();
    // As if the first one were in the middle of the command.
    sqlx::raw_sql("UPDATE runs SET status = 'running'; UPDATE steps SET status = 'started' WHERE seq = 1")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let second = kuang(dir.path()).arg("serve").output().unwrap();

    let said = String::from_utf8_lossy(&second.stderr);
    let sentence = format!("Another Kuang server uses the data directory {}; stop it first.", data.display());
    assert!(!second.status.success() && said.contains(&sentence), "{said}");
    assert_eq!(statuses(&data).await, ("running".into(), "started".into()));
    // Accounts can be managed while a server runs.
    let user = kuang(dir.path()).args(["user", "add", "guest"]).output().unwrap();
    assert!(user.status.success(), "{}", String::from_utf8_lossy(&user.stderr));

    stop(&first, "TERM");
    first.wait().unwrap();
    assert_eq!(mode(&data.join("kuang.lock")), 0o600);
    let log = serve(dir.path(), "", || {});
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn the_name_of_the_owner_is_not_left_to_the_first_who_signs_in() {
    let (dir, _) = place();
    let oidc = |auto: bool| {
        format!(
            "[auth.oidc]\nissuer = \"https://id.example.org\"\nclient_id = \"kuang\"\nclient_secret = \"s\"\n\
             auto_provision = {auto}\n"
        )
    };
    let log = serve(dir.path(), &oidc(true), || {});
    assert!(!log.contains("Listening on "), "{log}");
    assert!(log.contains("there is no account named alice"), "{log}");
    assert!(log.contains("`kuang user add alice --admin`"), "{log}");
    let log = serve(dir.path(), &oidc(false), || {});
    assert!(log.contains("Listening on "), "{log}");

    // Names are the same whatever their case.
    let out = kuang(dir.path()).args(["user", "add", "Alice"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = serve(dir.path(), &oidc(true), || {});
    assert!(log.contains("Listening on "), "{log}");
}

#[test]
fn a_start_that_fails_does_not_repeat_an_address() {
    let (dir, _) = place();
    let oidc = "[auth.oidc]\nissuer = \"http://me:hun#ter2@k.lan/\"\nclient_id = \"kuang\"\nclient_secret = \"s\"\n";
    let log = serve(dir.path(), oidc, || {});
    assert!(log.contains("auth.oidc.issuer") && !log.contains("ter2"), "{log}");
    let user = kuang(dir.path()).args(["user", "add", "alice"]).output().unwrap();
    let said = String::from_utf8(user.stderr).unwrap();
    assert!(said.contains("auth.oidc.issuer") && !said.contains("ter2"), "{said}");
}
