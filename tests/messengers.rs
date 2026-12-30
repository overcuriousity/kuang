//! The real server with messengers: how it starts and stops them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::model_server::{ModelServer, Reply};
use support::server::{Running, Server, UNCHECKED};
#[cfg(feature = "matrix")]
use tokio_util::sync::CancellationToken;

const KUANG: &str = "+4915100000000";
const ALICE: &str = "+4915111111111";
const ALICE_ACI: &str = "11111111-1111-4111-8111-111111111111";
const GONE: &str = "SELECT count(*) FROM outbox WHERE state = 'sent'";
/// Less than the 60 seconds of the unit.
const STOP_LIMIT: Duration = Duration::from_secs(40);

/// A server with the stand-in for `signal-cli`, which is driven by the files in `dir`.
struct World {
    model: ModelServer,
    server: Server,
    dir: tempfile::TempDir,
}

fn signal(command: &Path) -> String {
    format!("[app.signal]\naccount = '{KUANG}'\nowners = ['{ALICE}']\ncommand = '{}'\n", command.display())
}

/// Nothing listens there.
#[cfg(feature = "matrix")]
fn dead_end() -> String {
    format!("http://{}", support::server::free_address())
}

#[cfg(feature = "matrix")]
fn matrix(homeserver: &str) -> String {
    format!(
        "[app.matrix]\nhomeserver = '{homeserver}'\nuser_id = '@kuang:test'\npassword = 'pw-kuang-secret'\nowners = ['@alice:test']\n"
    )
}

async fn world(more: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_signal_cli.py");
    symlink(program, dir.path().join("signal-cli")).unwrap();
    fs::write(dir.path().join("numbers"), json!({ ALICE: ALICE_ACI }).to_string()).unwrap();
    let model = ModelServer::start().await;
    let server = Server::with(&model, &format!("{UNCHECKED}{}{more}", signal(&dir.path().join("signal-cli")))).await;
    World { model, server, dir }
}

fn said(at: i64, text: &str) -> String {
    let data = json!({"timestamp": at, "message": text});
    let envelope = json!({"source": ALICE, "sourceNumber": ALICE, "sourceUuid": ALICE_ACI, "sourceName": "Alice",
                          "sourceDevice": 1, "timestamp": at, "dataMessage": data});
    let params = json!({"subscription": 0, "result": {"envelope": envelope, "account": KUANG}});
    json!({"jsonrpc": "2.0", "method": "receive", "params": params}).to_string() + "\n"
}

impl World {
    fn add(&self, name: &str, lines: &str) {
        let mut file = fs::OpenOptions::new().create(true).append(true).open(self.dir.path().join(name)).unwrap();
        file.write_all(lines.as_bytes()).unwrap();
    }

    fn log(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
        let whole = log.rfind('\n').map_or("", |end| &log[..end]);
        whole.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    /// The texts that were given to Signal.
    fn sent(&self) -> Vec<String> {
        let sent = self.log().into_iter().filter(|entry| entry["request"]["method"] == "send");
        sent.map(|entry| entry["request"]["params"]["message"].as_str().unwrap().to_owned()).collect()
    }

    fn configure(&self, change: impl FnOnce(String) -> String) {
        let file = self.server.dir.path().join("etc/config.toml");
        fs::write(&file, change(fs::read_to_string(&file).unwrap())).unwrap();
    }
}

/// Asks it to end, and gives how long that took. It has to end by itself.
async fn stop(mut server: Running) -> Duration {
    let start = Instant::now();
    assert!(Command::new("kill").arg(server.id().to_string()).status().unwrap().success());
    loop {
        if let Some(status) = server.try_wait().unwrap() {
            assert!(status.success(), "{status:?}");
            return start.elapsed();
        }
        assert!(start.elapsed() < STOP_LIMIT, "it does not end");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The status once it says this of every messenger.
async fn messengers(server: &Server, reached: impl Fn(&Value) -> bool) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let status = server.ask("status", None).await;
        let messengers = status["messengers"].as_array().unwrap().clone();
        if messengers.iter().all(&reached) {
            return messengers;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{messengers:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_message_is_answered_in_its_messenger_and_only_once() {
    let w = world("").await;
    w.model.reply(Reply::Text("Hello Alice.".into()));
    let server = w.server.start().await;
    let status = messengers(&w.server, |one| one["state"] == "connected").await;
    assert_eq!(status, [json!({"name": "signal", "state": "connected", "about": null})]);
    w.add("say", &said(1_798_000_000_000, "Hello"));
    w.server.until("SELECT count(*) = 1 FROM outbox WHERE state = 'sent'").await;
    assert_eq!(w.sent(), ["Hello Alice."]);
    stop(server).await;

    let server = w.server.start().await;
    messengers(&w.server, |one| one["state"] == "connected").await;
    w.model.reply(Reply::Text("Still here.".into()));
    w.add("say", &said(1_798_000_000_001, "And now?"));
    w.server.until("SELECT count(*) = 2 FROM outbox WHERE state = 'sent'").await;
    assert_eq!(w.sent(), ["Hello Alice.", "Still here."]);
    stop(server).await;
}

#[tokio::test]
#[cfg(feature = "matrix")]
async fn a_messenger_that_cannot_start_does_not_stop_the_server() {
    let w = world(&matrix(&dead_end())).await;
    fs::remove_file(w.dir.path().join("signal-cli")).unwrap();
    let server = w.server.start().await;
    let status = messengers(&w.server, |one| one["state"] == "failing").await;
    let about: Vec<&str> = status.iter().map(|one| one["about"].as_str().unwrap()).collect();
    assert_eq!((&status[0]["name"], &status[1]["name"]), (&json!("matrix"), &json!("signal")));
    assert!(about[0].starts_with("The homeserver cannot be reached"), "{about:?}");
    assert!(about[1].contains("signal-cli was not found"), "{about:?}");

    let thread = w.server.ask("threads", Some(json!({"name": "a", "origin": "web"}))).await["id"].as_i64().unwrap();
    let path = format!("threads/{thread}/messages");
    let shown = w.server.ask(&path, Some(json!({"text": "/status"}))).await.to_string();
    assert!(shown.contains("\\nMatrix: does not work. The homeserver cannot be reached"), "{shown}");
    assert!(shown.contains("\\nSignal: does not work. The program "), "{shown}");
    w.model.reply(Reply::Text("Yes.".into()));
    w.server.ask(&path, Some(json!({"text": "Do you work?"}))).await;
    w.server.until("SELECT count(*) = 1 FROM runs WHERE status = 'done'").await;
    stop(server).await;
}

/// The courier ends first, so that what it is sending is noted as sent; then the program, whose last lines are saved.
#[tokio::test]
async fn a_stop_loses_nothing_that_is_on_its_way() {
    let w = world("").await;
    w.add(
        "answers",
        &(json!({"method": "send", "after": 2, "result": {"timestamp": 1, "results": []}}).to_string() + "\n"),
    );
    fs::write(w.dir.path().join("last"), said(1_798_000_000_009, "One more thing")).unwrap();
    w.model.reply(Reply::Text("Hello Alice.".into()));
    let server = w.server.start().await;
    w.add("say", &said(1_798_000_000_000, "Hello"));
    w.server.until("SELECT count(*) = 1 FROM outbox WHERE state = 'sending'").await;
    stop(server).await;

    let left = support::server::database(&w.server.file(), true).await;
    assert_eq!(support::server::numbers(&left, GONE).await, [1]);
    let texts = "SELECT json_extract(content, '$.text') FROM received ORDER BY id";
    assert_eq!(support::server::texts(&left, texts).await, ["Hello", "One more thing"]);
    left.close().await;
    assert_eq!(w.log().last().unwrap(), &json!({"end": true}));

    w.model.reply(Reply::Text("What is it?".into()));
    let server = w.server.start().await;
    w.server.until("SELECT count(*) = 2 FROM outbox WHERE state = 'sent'").await;
    assert_eq!(w.sent(), ["Hello Alice.", "What is it?"]);
    stop(server).await;
}

/// A send without an answer, a homeserver that is away and a model that says nothing.
#[tokio::test]
#[cfg(feature = "matrix")]
async fn a_stop_does_not_wait_for_what_hangs() {
    let w = world(&matrix(&dead_end())).await;
    w.add("answers", &(json!({"method": "send", "silent": true}).to_string() + "\n"));
    let never = CancellationToken::new();
    w.model.reply(Reply::Text("Hello Alice.".into()));
    w.model.reply(Reply::Once(never.clone(), "Never said.".into()));
    let server = w.server.start().await;
    w.add("say", &said(1_798_000_000_000, "Hello"));
    w.server.until("SELECT count(*) = 1 FROM outbox WHERE state = 'sending'").await;
    w.add("say", &said(1_798_000_000_001, "And?"));
    // A run is running before it asks the model; the next start would then get the answer that hangs.
    let asked = async {
        while w.model.requests().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), asked).await.unwrap();
    let took = stop(server).await;
    // Five seconds for the send and ten for the model.
    assert!(took < Duration::from_secs(25), "{took:?}");

    w.model.reply(Reply::Text("Here I am.".into()));
    let server = w.server.start().await;
    w.server.until("SELECT count(*) = 2 FROM outbox WHERE state = 'sent'").await;
    // The first may come twice, because nobody knows whether it has gone.
    assert_eq!(w.sent(), ["Hello Alice.", "Hello Alice.", "Here I am."]);
    stop(server).await;
}

/// Java can take a minute until it answers for the first time.
#[tokio::test]
async fn a_stop_does_not_wait_for_a_signal_cli_that_is_starting() {
    let w = world("").await;
    fs::write(w.dir.path().join("mode"), "hang").unwrap();
    let server = w.server.start().await;
    let start = Instant::now();
    while !w.log().iter().any(|line| line["request"].is_object()) {
        assert!(start.elapsed() < Duration::from_secs(20), "it is not asked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let status = messengers(&w.server, |_| true).await;
    assert_eq!(status[0]["state"], "starting");
    let pid = w.log()[0]["start"]["pid"].as_u64().unwrap();
    let took = stop(server).await;
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}

#[tokio::test]
#[cfg(feature = "matrix")]
async fn a_stop_does_not_wait_for_a_homeserver_that_says_nothing() {
    let homeserver = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let w = world(&matrix(&format!("http://{}", homeserver.local_addr().unwrap()))).await;
    let server = w.server.start().await;
    let asked = tokio::time::timeout(Duration::from_secs(20), homeserver.accept()).await.unwrap().unwrap();
    let status = messengers(&w.server, |_| true).await;
    assert_eq!((&status[0]["name"], &status[0]["state"]), (&json!("matrix"), &json!("starting")));
    let took = stop(server).await;
    assert!(took < Duration::from_secs(15), "{took:?}");
    drop(asked);
}

/// Or an answer to a chat whose messenger comes back after months would count as new.
#[tokio::test]
async fn what_a_chat_is_to_be_told_is_noted_also_without_its_messenger() {
    let w = world("").await;
    w.model.reply(Reply::Text("Hello Alice.".into()));
    let server = w.server.start().await;
    w.add("say", &said(1_798_000_000_000, "Hello"));
    w.server.until("SELECT count(*) = 1 FROM outbox WHERE state = 'sent'").await;
    stop(server).await;

    w.configure(|config| config[..config.find("[app.signal]").unwrap()].to_owned());
    let server = w.server.start().await;
    assert_eq!(w.server.ask("status", None).await["messengers"], json!([]));
    let thread = w.server.ask("threads", None).await[0]["id"].as_i64().unwrap();
    w.model.reply(Reply::Text("From the web.".into()));
    w.server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "Hello again"}))).await;
    w.server.until("SELECT count(*) = 1 FROM outbox WHERE state = 'waiting'").await;
    stop(server).await;
}

#[tokio::test]
async fn under_systemd_a_command_for_signal_cli_runs_as_the_service() {
    let w = world("").await;
    fs::write(w.dir.path().join("mode"), "exit 1 User is not registered.").unwrap();
    let data = w.server.dir.path().join("data");
    let server = w.server.start_with(&[("STATE_DIRECTORY", data.to_str().unwrap())]).await;
    let status = messengers(&w.server, |one| one["state"] == "failing").await;
    let command = format!(
        "`systemd-run --pty --wait -p DynamicUser=yes -p User=kuang -p StateDirectory=kuang {} --config {} -a {KUANG} \
         register`",
        w.dir.path().join("signal-cli").display(),
        data.join("signal").display()
    );
    let about = status[0]["about"].as_str().unwrap();
    assert!(about.contains(&command), "{about}");
    stop(server).await;
}

#[tokio::test]
#[cfg(feature = "matrix")]
async fn certificates_that_cannot_be_read_are_no_reason_to_delete_the_keys() {
    let model = ModelServer::start().await;
    let server = Server::with(&model, &format!("{UNCHECKED}{}", matrix(&dead_end()))).await;
    // A folder cannot be read as a file, also not by root. Cargo sets the other one.
    let _running = server.start_with(&[("SSL_CERT_FILE", "/etc"), ("SSL_CERT_DIR", "")]).await;
    let start = Instant::now();
    let about = loop {
        let matrix = server.ask("connections", None).await["messengers"][0].clone();
        if let Some(about) = matrix["about"].as_str().filter(|_| matrix["state"] == "failing") {
            break about.to_owned();
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{matrix}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(about.contains("SSL_CERT_FILE") && !about.contains("delete"), "{about}");
}
