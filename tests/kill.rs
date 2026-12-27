//! The real server, ended by a real SIGKILL while a command runs, or by `/restart`.

#![allow(clippy::unwrap_used)]

mod support;

use std::ops::{Deref, DerefMut};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kuang::config::APP;
use serde_json::{Value, json};
use support::model_server::{ModelServer, Reply};
use support::sandbox::{parent, pids, text, until_running};

/// Does not outlive a failed assertion.
struct Running(Child);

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

struct Server {
    address: String,
    token: String,
    dir: tempfile::TempDir,
}

impl Server {
    /// With an account for the owner, but not started.
    async fn new(model: &ModelServer) -> Self {
        // Not in /tmp, where commands may do as they like.
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let address = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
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
"#,
            model.url()
        );
        std::fs::write(dir.path().join("etc/config.toml"), config).unwrap();
        let pool = kuang::db::open(&dir.path().join("data")).await.unwrap();
        let user = support::add_user(&pool, "alice").await;
        let now = time::OffsetDateTime::now_utc();
        let token = oc_kit::identity::tokens::mint(&pool, user, "test", APP, now).await.unwrap().1;
        pool.close().await;
        Self { address, token, dir }
    }

    /// Without a wrapper around it, so that the signal reaches the server itself.
    async fn start(&self) -> Running {
        let mut server = Command::new(env!("CARGO_BIN_EXE_kuang"));
        server.env_remove("INVOCATION_ID").env_remove("SYSTEMD_EXEC_PID");
        self.run(server).await
    }

    /// With what systemd gives to a service. `pid` is the process it has started, in the words of a shell that becomes
    /// the server and so keeps its own number.
    async fn start_under_systemd(&self, pid: &str) -> Running {
        let mut server = Command::new("sh");
        server.env("INVOCATION_ID", "0123456789abcdef0123456789abcdef");
        server.args(["-c", &format!(r#"SYSTEMD_EXEC_PID={pid} exec "$0" "$@""#), env!("CARGO_BIN_EXE_kuang")]);
        self.run(server).await
    }

    async fn run(&self, mut server: Command) -> Running {
        let server = server
            .env("KUANG__DATA_DIR", self.dir.path().join("data"))
            .arg("--config")
            .arg(self.dir.path().join("etc/config.toml"))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Running(server);
        let start = Instant::now();
        while std::net::TcpStream::connect(&self.address).is_err() {
            assert_eq!(server.try_wait().unwrap(), None);
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server
    }

    async fn ask(&self, path: &str, body: Option<Value>) -> Value {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{}/api/v1/{path}", self.address);
        let request = match body {
            Some(body) => http.post(url).json(&body),
            None => http.get(url),
        };
        request.bearer_auth(&self.token).send().await.unwrap().error_for_status().unwrap().json().await.unwrap()
    }
}

/// A process that has ended but that nobody has asked about yet has no command line any more.
fn alive(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| !line.is_empty())
}

#[tokio::test]
async fn a_killed_server_continues_its_run() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    let workspace = server.dir.path().join("data/workspace");
    let sleep = format!("sleep 3.{}", std::process::id());
    let command = format!("echo x >> begun; {sleep}; echo x >> finished");
    model.reply(Reply::Calls(None, vec![("execute_shell".into(), json!({"command": command}).to_string())]));
    model.reply(Reply::Text("I will check first.".into()));

    let mut first = server.start().await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    let sent = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "Go."}))).await;
    until_running(&sleep, 1).await;
    let mut family = pids(&sleep);
    while family.last() != Some(&first.id()) {
        family.push(parent(*family.last().unwrap()));
    }
    // The command, its shell, the supervisor and the server.
    assert_eq!(family.len(), 4);

    let killed = Instant::now();
    first.kill().unwrap();
    first.wait().unwrap();
    while family.iter().any(|pid| alive(*pid)) {
        // Before the command would have ended by itself.
        assert!(killed.elapsed() < Duration::from_secs(2), "still there: {family:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut second = server.start().await;
    let start = Instant::now();
    let run = loop {
        let run = server.ask(&format!("runs/{}", sent["run"]), None).await;
        if !["queued", "running"].contains(&run["status"].as_str().unwrap()) {
            break run;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{run}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    Command::new("kill").arg(second.id().to_string()).status().unwrap();
    assert!(second.wait().unwrap().success());

    assert_eq!(run["status"], "done", "{run}");
    let step = run["steps"].as_array().unwrap().iter().find(|step| step["kind"] == "tool").unwrap();
    assert_eq!(step["status"], "unknown");
    let told = model.requests().pop().unwrap()["messages"].to_string();
    assert!(told.contains("It may or may not have happened. Check before repeating it."), "{told}");
    assert_eq!(text(&std::fs::read(workspace.join("begun")).unwrap()), "x\n");
    assert!(!workspace.join("finished").exists());
    assert_eq!(pids(&sleep), Vec::<u32>::new());
}

#[tokio::test]
async fn restart_ends_the_server_with_75_once_its_reply_is_out() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    model.reply(Reply::Slow(Duration::from_secs(60)));
    let mut running = server.start_under_systemd("$$").await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    let messages = format!("threads/{thread}/messages");
    // A page that follows the thread, and an answer that is under way.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let events = http.get(format!("http://{}/api/v1/threads/{thread}/events", server.address));
    let events = events.bearer_auth(&server.token).send().await.unwrap().error_for_status().unwrap();
    let sent = server.ask(&messages, Some(json!({"text": "Go."}))).await;
    while model.requests().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let said = server.ask(&messages, Some(json!({"text": "/restart"}))).await;

    assert_eq!(said, json!({"reply": "Kuang restarts now and is back in a moment."}));
    let asked = Instant::now();
    let status = loop {
        if let Some(status) = running.try_wait().unwrap() {
            break status;
        }
        assert!(asked.elapsed() < Duration::from_secs(15));
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status.code(), Some(75));
    // The stream has ended by itself.
    events.bytes().await.unwrap();

    // A stop as after SIGTERM: the next start goes on with the answer.
    model.reply(Reply::Text("Here I am.".into()));
    let mut second = server.start_under_systemd("$$").await;
    let start = Instant::now();
    while server.ask(&format!("runs/{}", sent["run"]), None).await["status"] != "done" {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A stop by the user is no failure, which systemd would answer with a start.
    Command::new("kill").arg(second.id().to_string()).status().unwrap();
    assert_eq!(second.wait().unwrap().code(), Some(0));
}

#[tokio::test]
async fn a_stop_by_the_user_wins_over_a_restart() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    // A step that does not end by itself keeps the server for ten seconds after it was asked to end.
    model.reply(Reply::Slow(Duration::from_secs(60)));
    let mut running = server.start_under_systemd("$$").await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    let messages = format!("threads/{thread}/messages");
    server.ask(&messages, Some(json!({"text": "Go."}))).await;
    while model.requests().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let said = server.ask(&messages, Some(json!({"text": "/restart"}))).await;
    assert_eq!(said["reply"], "Kuang restarts now and is back in a moment.");

    Command::new("kill").arg(running.id().to_string()).status().unwrap();

    assert_eq!(running.wait().unwrap().code(), Some(0));
}

#[tokio::test]
async fn a_server_that_was_started_by_hand_from_a_service_is_not_restarted() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    // As in a terminal that itself runs under systemd: everything is inherited, with the number of another process.
    for pid in [std::process::id().to_string(), "''".into(), "no".into()] {
        let mut running = server.start_under_systemd(&pid).await;
        let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();

        let said = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "/restart"}))).await;

        assert_eq!(said, json!({"reply": "Kuang does not run under systemd here, so restart it yourself."}), "{pid}");
        Command::new("kill").arg(running.id().to_string()).status().unwrap();
        assert_eq!(running.wait().unwrap().code(), Some(0));
    }
}

#[test]
fn the_unit_starts_the_server_again_after_a_restart_and_not_after_a_stop() {
    let unit = include_str!("../deploy/kuang.service");
    let value = |name: &str| unit.lines().filter_map(|line| line.split_once('=')).find(|(key, _)| *key == name);
    // After `systemctl stop`, systemd starts nothing, whatever this says.
    assert_eq!(value("Restart"), Some(("Restart", "on-failure")));
    for other in ["SuccessExitStatus", "RestartPreventExitStatus"] {
        assert_eq!(value(other), None, "75 has to count as a failure");
    }
}
