//! The real server, ended by a real SIGKILL while a command runs.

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
owner = "mario"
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
        let user = support::add_user(&pool, "mario").await;
        let now = time::OffsetDateTime::now_utc();
        let token = oc_kit::identity::tokens::mint(&pool, user, "test", APP, now).await.unwrap().1;
        pool.close().await;
        Self { address, token, dir }
    }

    /// Without a wrapper around it, so that the signal reaches the server itself.
    async fn start(&self) -> Running {
        let server = Command::new(env!("CARGO_BIN_EXE_kuang"))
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
