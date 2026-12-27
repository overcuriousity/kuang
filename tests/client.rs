//! The terminal client as its own process, against the real server on a free port.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Redirect};
use futures_util::StreamExt;
use kuang::client::terminal::clean;
use kuang::config::{Permission, Settings};
use oc_kit::config::OcConfig;
use serde_json::{Value, json};
use support::api::token;
use support::engine::calls;
use support::model_server::{ModelServer, Reply};
use support::tools::Site;
use support::{App, app_with};

struct Setup {
    app: App,
    model: ModelServer,
    token: String,
    home: tempfile::TempDir,
    /// As the server knows itself.
    host: String,
    /// How many bytes of events a stream still gives before it breaks; `usize::MAX` for no limit.
    stream_bytes: Arc<AtomicUsize>,
    /// How many more streams are opened before the others are refused.
    streams: Arc<AtomicUsize>,
    /// How long a request to stop a run takes, in seconds.
    slow_stop: Arc<AtomicUsize>,
}

async fn setup() -> Setup {
    setup_with(|_| {}).await
}

async fn setup_with(change: impl FnOnce(&mut Settings)) -> Setup {
    let model = ModelServer::start().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let cfg = OcConfig { bind: address, ..OcConfig::default() };
    let url = model.url();
    let app = app_with(cfg, |s| {
        s.backends[0].base_url = Some(url);
        change(s);
    })
    .await;
    let stream_bytes = Arc::new(AtomicUsize::new(usize::MAX));
    let (streams, slow_stop) = (Arc::new(AtomicUsize::new(usize::MAX)), Arc::new(AtomicUsize::new(0)));
    let (left, opened, slow) = (stream_bytes.clone(), streams.clone(), slow_stop.clone());
    let breaking = from_fn(move |request: Request, next: Next| {
        let (left, opened, slow) = (left.clone(), opened.clone(), slow.clone());
        async move {
            if request.uri().path().ends_with("/cancel") {
                tokio::time::sleep(Duration::from_secs(slow.load(Ordering::SeqCst) as u64)).await;
            }
            if request.uri().path().ends_with("/events") {
                let had = opened.load(Ordering::SeqCst);
                if had == 0 {
                    return (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "10")], "").into_response();
                }
                opened.store(had - 1, Ordering::SeqCst);
            }
            let response = next.run(request).await;
            if response.headers().get(CONTENT_TYPE).is_none_or(|kind| kind != "text/event-stream") {
                return response;
            }
            let (parts, body) = response.into_parts();
            let chunks = body.into_data_stream().map(move |chunk| {
                let chunk: Bytes = chunk.map_err(std::io::Error::other)?;
                let had = left.load(Ordering::SeqCst);
                if had != usize::MAX {
                    left.store(had.saturating_sub(chunk.len()), Ordering::SeqCst);
                }
                if had == 0 { Err(std::io::Error::other("cut")) } else { Ok(chunk) }
            });
            axum::response::Response::from_parts(parts, Body::from_stream(chunks))
        }
    });
    let router = app.router.clone().layer(breaking);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let token = token(&app, "alice").await;
    let s = Setup {
        app,
        model,
        token,
        home: tempfile::tempdir().unwrap(),
        host: format!("localhost:{}", address.port()),
        stream_bytes,
        streams,
        slow_stop,
    };
    let out = s.run(&["login", &format!("http://{}", s.host)], Some(&s.token)).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    s
}

impl Setup {
    fn login_file(&self) -> PathBuf {
        self.home.path().join("kuang/client.toml")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kuang"));
        command.env("XDG_CONFIG_HOME", self.home.path()).env_remove("NO_COLOR").env("TERM", "xterm");
        command
    }

    /// Without a terminal.
    async fn run(&self, args: &[&str], input: Option<&str>) -> Output {
        let mut command = self.command();
        command.args(args).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
        finish(command, input.unwrap_or_default().to_owned()).await
    }

    /// The content of the last message of the user that the model was sent.
    fn last_question(&self) -> String {
        let request = self.model.requests().pop().unwrap();
        let messages = request["messages"].as_array().unwrap().clone();
        let last = messages.iter().rfind(|m| m["role"] == "user").unwrap();
        last["content"].as_str().unwrap().to_owned()
    }

    async fn json(&self, uri: &str) -> Value {
        let mut request = support::api::request("GET", uri, &self.token);
        request.headers_mut().unwrap().insert("host", self.host.parse().unwrap());
        support::api::json(self.app.send(request.body(Body::empty()).unwrap()).await).await
    }
}

/// On a thread of its own, because the server runs in this one.
async fn finish(mut command: Command, input: String) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let work = tokio::task::spawn_blocking(move || {
        let mut child = command.spawn().unwrap();
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        child.wait_with_output().unwrap()
    });
    tokio::time::timeout(Duration::from_secs(60), work).await.expect("the client does not end").unwrap()
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

fn stdout(out: &Output) -> &str {
    std::str::from_utf8(&out.stdout).unwrap()
}

fn stderr(out: &Output) -> &str {
    std::str::from_utf8(&out.stderr).unwrap()
}

fn asking(tool: &str) -> BTreeMap<String, Permission> {
    BTreeMap::from([(tool.to_owned(), Permission::Ask)])
}

fn text(text: &str) -> Reply {
    Reply::Text(text.into())
}

#[tokio::test]
async fn a_question_on_the_command_line_prints_only_the_answer() {
    let s = setup().await;
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo hi"}))]));
    s.model.reply(text("Two things."));
    let out = s.run(&["chat", "what is due today?"], None).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "Two things.\n");
    assert_eq!(s.last_question(), "what is due today?");
    assert!(stderr(&out).contains("· execute_shell echo hi ✓\n"), "{}", stderr(&out));
    assert!(!stderr(&out).contains('\x1b'));
}

#[tokio::test]
async fn piped_input_is_sent_as_an_attachment() {
    let s = setup().await;
    s.model.reply(text("A full disk."));
    let out = s.run(&["chat", "explain these errors"], Some("no space left\n")).await;
    assert_eq!(stdout(&out), "A full disk.\n");
    let sent = s.last_question();
    assert_eq!(sent, "explain these errors\n\n<outside source=\"attachment\">no space left\n</outside>");
    s.model.reply(text("Hello."));
    s.run(&["chat"], Some("only this\n")).await;
    assert_eq!(s.last_question(), "only this");
}

#[tokio::test]
async fn the_last_terminal_thread_is_continued() {
    let s = setup().await;
    for question in ["one", "two"] {
        s.model.reply(text("Yes."));
        assert_eq!(code(&s.run(&["chat", question], None).await), 0);
    }
    let threads = s.json("/api/v1/threads").await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    assert_eq!(threads[0]["origin"], "terminal");
    let request = s.model.requests().pop().unwrap();
    assert!(request["messages"].as_array().unwrap().iter().any(|m| m["content"] == "one"));
}

#[tokio::test]
async fn a_named_thread_is_shared_with_the_web() {
    let mut s = setup().await;
    s.model.reply(text("Water the beans."));
    assert_eq!(code(&s.run(&["chat", "--thread", "garden", "what now?"], None).await), 0);
    let threads = s.json("/api/v1/threads").await;
    assert_eq!(threads[0]["name"], "garden");
    let messages = s.json(&format!("/api/v1/threads/{}/messages", threads[0]["id"])).await;
    assert_eq!(messages[1]["content"], "Water the beans.");
    s.app.sign_in("alice").await;
    let page = support::body(s.app.get(&format!("/threads/{}", threads[0]["id"])).await).await;
    assert!(page.contains("what now?") && page.contains("Water the beans."), "{page}");
}

#[tokio::test]
async fn a_broken_stream_still_prints_the_whole_reply_once() {
    let s = setup().await;
    let reply = "A long reply, of which the first part arrives and the rest only later. ".repeat(20);
    for bytes in [0, 150, 700, 2000] {
        s.stream_bytes.store(bytes, Ordering::SeqCst);
        s.model.reply(text(&reply));
        let out = s.run(&["chat", "go"], None).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert_eq!(stdout(&out), format!("{reply}\n"));
    }
}

#[tokio::test]
async fn a_failed_run_exits_with_1_and_its_sentence() {
    let s = setup().await;
    s.model.reply(Reply::Status(401, "{}".into()));
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!(code(&out), 1);
    assert_eq!(stdout(&out), "");
    let run = s.json("/api/v1/runs/1").await;
    let sentence = run["error"].as_str().unwrap();
    assert!(stderr(&out).contains(sentence), "{}", stderr(&out));
}

#[tokio::test]
async fn a_question_without_a_terminal_declines_the_call() {
    let s = setup_with(|s| s.tools = asking("write_file")).await;
    s.model.reply(calls(&[("write_file", json!({"path": "a", "content": "b"}))]));
    s.model.reply(text("Then not."));
    let out = s.run(&["chat", "write it"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Then not.\n"));
    assert!(stderr(&out).contains("there is no terminal to ask on"), "{}", stderr(&out));
    assert!(stderr(&out).contains("· write_file a ✗\n"), "{}", stderr(&out));
    assert_eq!(s.json("/api/v1/runs/1").await["steps"][1]["output"], "The owner declined this call.");
}

#[tokio::test]
async fn the_token_file_is_private() {
    let s = setup().await;
    let mode = |path: PathBuf| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(s.login_file()), 0o600);
    assert_eq!(mode(s.home.path().join("kuang")), 0o700);
    // Also when the file was there before with another mode.
    std::fs::set_permissions(s.login_file(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let out = s.run(&["login", &format!("http://{}", s.host)], Some(&s.token)).await;
    assert_eq!(code(&out), 0);
    assert!(!stdout(&out).contains(&s.token) && !stderr(&out).contains(&s.token));
    assert_eq!(mode(s.login_file()), 0o600);
    assert_eq!(code(&s.run(&["logout"], None).await), 0);
    assert!(!s.login_file().exists());
}

#[test]
fn escape_sequences_in_a_reply_are_removed() {
    assert_eq!(clean("a\x1b[2Jb\x07\x7f\u{9b}31m\r\n\tc"), "a[2Jb31m\n\tc");
    assert_eq!(clean("x\u{202e}y\u{200b}z\u{2066}\u{feff}\u{2028}"), "xyz");
    assert_eq!(clean("Grüße, 你好 ✓"), "Grüße, 你好 ✓");
    // Persian and emoji are written with these.
    let joined = "می\u{200c}خواهم 👩\u{200d}💻 ❤\u{fe0f}";
    assert_eq!(clean(joined), joined);
}

#[tokio::test]
async fn plain_http_needs_a_flag() {
    let s = setup().await;
    let before = std::fs::read(s.login_file()).unwrap();
    let out = s.run(&["login", "http://kuang.invalid"], Some("t")).await;
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("--allow-plain-http"), "{}", stderr(&out));
    let out = s.run(&["login", "--allow-plain-http", "http://kuang.invalid"], Some("t")).await;
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("cannot be reached"), "{}", stderr(&out));
    assert_eq!(std::fs::read(s.login_file()).unwrap(), before);
}

/// The client on a pseudo terminal, which `script` from util-linux makes.
struct Terminal {
    child: Child,
    shown: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    fn open(s: &Setup, arguments: &str) -> Self {
        let mut command = Command::new("script");
        let client = format!("exec {} {arguments}", env!("CARGO_BIN_EXE_kuang"));
        command.args(["--quiet", "--return", "--command", &client, "/dev/null"]).env("SHELL", "/bin/sh");
        command.env("XDG_CONFIG_HOME", s.home.path()).env("TERM", "xterm").env("NO_COLOR", "1");
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = child.stdout.take().unwrap();
        let shown = Arc::new(Mutex::new(Vec::new()));
        let copy = shown.clone();
        std::thread::spawn(move || {
            let mut chunk = [0; 1024];
            while let Ok(length @ 1..) = out.read(&mut chunk) {
                copy.lock().unwrap().extend_from_slice(&chunk[..length]);
            }
        });
        Self { child, shown }
    }

    fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).replace("\r\n", "\n")
    }

    async fn wait_for(&self, text: &str) {
        self.until(text, || self.shown().contains(text)).await;
    }

    async fn until(&self, what: &str, reached: impl Fn() -> bool) {
        let start = Instant::now();
        while !reached() {
            assert!(start.elapsed() < Duration::from_secs(20), "no {what} in {}", self.shown());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn type_in(&mut self, text: &str) {
        self.child.stdin.as_mut().unwrap().write_all(text.as_bytes()).unwrap();
    }

    /// The exit code and all that was shown.
    async fn end(mut self) -> (i32, String) {
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "the client does not end: {}", self.shown());
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        (status.code().unwrap(), self.shown())
    }
}

#[tokio::test]
async fn a_terminal_shows_the_reply_once_when_the_stream_breaks() {
    let s = setup().await;
    let reply = "A long reply that breaks off. ".repeat(20);
    for bytes in [0, 300, 900, 2500] {
        s.stream_bytes.store(bytes, Ordering::SeqCst);
        s.model.reply(text(&reply));
        let (code, shown) = Terminal::open(&s, "chat go").end().await;
        assert_eq!(code, 0, "{shown}");
        let shown = shown.replace("\n· The connection broke; trying again.\n", "");
        assert_eq!(shown.replace("· The connection broke; trying again.\n", ""), format!("{reply}\n"));
    }
}

#[tokio::test]
async fn the_owner_sees_the_whole_call_and_decides_in_the_terminal() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    for (typed, mark, output) in [("y\n", "✓", "made\n"), ("\n", "✗", "The owner declined this call.")] {
        let command = format!("echo made # {} \u{202e}end", "x".repeat(200));
        s.model.reply(calls(&[("execute_shell", json!({"command": command}))]));
        s.model.reply(text("Well."));
        let mut terminal = Terminal::open(&s, "chat go");
        terminal.wait_for("[y/N] ").await;
        terminal.type_in(typed);
        let (code, shown) = terminal.end().await;
        assert_eq!(code, 0, "{shown}");
        assert!(shown.contains(&format!("{} \\u{{202e}}end\"", "x".repeat(200))), "{shown}");
        assert!(shown.contains("\nAllow execute_shell echo made # xxx"), "{shown}");
        assert!(shown.contains(&format!("… {mark}\nWell.\n")), "{shown}");
        let run = s.json("/api/v1/threads/1/messages").await.as_array().unwrap().last().unwrap()["run"].clone();
        let steps = s.json(&format!("/api/v1/runs/{run}")).await["steps"].clone();
        assert!(steps[1]["output"].as_str().unwrap().contains(output.trim()), "{steps}");
    }
}

#[tokio::test]
async fn ctrl_c_stops_the_run() {
    let s = setup().await;
    s.model.reply(Reply::Stall(Duration::from_secs(60)));
    let mut terminal = Terminal::open(&s, "chat go");
    terminal.wait_for("ok").await;
    terminal.type_in("\x03");
    let (code, shown) = terminal.end().await;
    assert_eq!(code, 130, "{shown}");
    assert_eq!(s.json("/api/v1/runs/1").await["status"], "cancelled");
}

#[tokio::test]
async fn a_conversation_goes_on_until_ctrl_c_at_the_prompt() {
    let s = setup().await;
    let mut terminal = Terminal::open(&s, "chat --thread garden");
    terminal.wait_for("> ").await;
    assert!(terminal.shown().contains("· Thread garden."), "{}", terminal.shown());
    s.model.reply(text("The first answer."));
    terminal.type_in("one\n");
    terminal.wait_for("The first answer.\n").await;
    s.model.reply(Reply::Stall(Duration::from_secs(60)));
    terminal.type_in("two\n");
    terminal.wait_for("ok").await;
    terminal.type_in("\x03");
    terminal.wait_for("· Stopped.\n").await;
    s.model.reply(text("The third answer."));
    terminal.type_in("three\n");
    terminal.wait_for("The third answer.\n> ").await;
    assert!(s.last_question().ends_with("three"));
    terminal.type_in(&format!("{}\n", "x".repeat(5000)));
    terminal.wait_for("too long for a terminal").await;
    assert_eq!(s.model.requests().len(), 3);
    terminal.type_in("\x03");
    assert_eq!(terminal.end().await.0, 0);
}

#[tokio::test]
async fn a_call_without_an_event_does_not_repeat_the_answer() {
    let s = setup().await;
    s.model.reply(Reply::Calls(Some("Let me look.".into()), vec![("no_such_tool".into(), "{}".into())]));
    s.model.reply(text("The answer."));
    let (code, shown) = Terminal::open(&s, "chat go").end().await;
    assert_eq!((code, shown.as_str()), (0, "Let me look.\n· no_such_tool ✗\nThe answer.\n"));
}

#[tokio::test]
async fn status_is_for_people_and_for_scripts() {
    let s = setup().await;
    let out = s.run(&["status"], None).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).starts_with("Version: "), "{}", stdout(&out));
    assert!(stdout(&out).contains("\nBackend local: m, reachable\n"), "{}", stdout(&out));
    let out = s.run(&["status", "--json"], None).await;
    let status: Value = serde_json::from_str(stdout(&out)).unwrap();
    assert_eq!(status["backends"][0]["name"], "local");
}

#[tokio::test]
async fn an_answer_that_is_written_again_is_said_to_start_again() {
    let s = setup_with(|s| {
        let mut other = s.backends[0].clone();
        other.name = "other".into();
        s.backends.push(other);
        s.roles.base.push("other".into());
    })
    .await;
    s.model.reply(Reply::Cut(400));
    s.model.reply(text("Something else."));
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Something else.\n"));
    s.model.reply(Reply::Cut(400));
    s.model.reply(text("Something else."));
    let (code, shown) = Terminal::open(&s, "chat go").end().await;
    assert_eq!(code, 0, "{shown}");
    assert!(shown.ends_with("\n· The answer starts again.\nSomething else.\n"), "{shown}");
    assert!(shown.starts_with("This answer"), "{shown}");
}

#[tokio::test]
async fn wrong_usage_exits_with_2_and_sends_nothing() {
    let s = setup().await;
    let wrong: [&[&str]; 5] = [
        &["chat"],
        &["chat", ""],
        &["chat", "one", "two"],
        &["login", "localhost:8080"],
        &["--config", "/nowhere", "chat", "one"],
    ];
    for args in wrong {
        let out = s.run(args, None).await;
        assert_eq!((code(&out), stdout(&out)), (2, ""), "{args:?}: {}", stderr(&out));
    }
    assert!(s.model.requests().is_empty());
}

/// Of a client that is not waited for.
fn exit_code(child: &mut Child, limit: Duration) -> Option<i32> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    None
}

fn send_signal(name: &str, child: &Child) {
    assert!(Command::new("kill").args([name, &child.id().to_string()]).status().unwrap().success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_ctrl_c_ends_the_client_when_nobody_reads_its_output() {
    let s = setup().await;
    s.model.reply(text(&"A very long answer. ".repeat(15_000)));
    let mut command = s.command();
    command.args(["chat", "go"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    while s.model.requests().is_empty() || s.json("/api/v1/runs/1").await["status"] != "done" {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    send_signal("-INT", &child);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(child.try_wait().unwrap().is_none(), "the pipe was not full");
    send_signal("-INT", &child);
    assert_eq!(exit_code(&mut child, Duration::from_secs(3)), Some(130));
}

#[tokio::test]
async fn a_second_ctrl_c_does_not_wait_for_the_run_to_stop() {
    let s = setup().await;
    s.slow_stop.store(12, Ordering::SeqCst);
    s.model.reply(Reply::Stall(Duration::from_secs(60)));
    let mut terminal = Terminal::open(&s, "chat go");
    terminal.wait_for("ok").await;
    terminal.type_in("\x03");
    terminal.wait_for("Stopping.").await;
    let start = Instant::now();
    terminal.type_in("\x03");
    let (code, shown) = terminal.end().await;
    assert_eq!(code, 130, "{shown}");
    assert!(start.elapsed() < Duration::from_secs(3), "{shown}");
}

#[tokio::test]
async fn a_refused_stream_does_not_delay_the_answer() {
    let s = setup().await;
    s.streams.store(1, Ordering::SeqCst);
    s.stream_bytes.store(0, Ordering::SeqCst);
    s.model.reply(text("Two things."));
    let start = Instant::now();
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Two things.\n"));
    // The refusal asks for ten seconds.
    assert!(start.elapsed() < Duration::from_secs(9), "{:?}", start.elapsed());
}

#[tokio::test]
async fn a_question_can_be_answered_without_a_stream() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    s.streams.store(1, Ordering::SeqCst);
    s.stream_bytes.store(0, Ordering::SeqCst);
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo a\u{a0}b"}))]));
    s.model.reply(text("Well."));
    let mut terminal = Terminal::open(&s, "chat go");
    terminal.wait_for("[y/N] ").await;
    terminal.type_in("y\n");
    let (code, shown) = terminal.end().await;
    assert_eq!(code, 0, "{shown}");
    assert!(shown.contains("Allow execute_shell echo a\\u{a0}b? [y/N]"), "{shown}");
    assert!(shown.ends_with("✓\nWell.\n"), "{shown}");
}

#[tokio::test]
async fn an_edited_login_file_is_checked_like_a_new_address() {
    let s = setup().await;
    let good = std::fs::read_to_string(s.login_file()).unwrap();
    let url = format!("http://{}", s.host);
    for bad in [
        format!("http://alice:hunter2@{}", s.host),
        "http://alice:hunter2#@k.lan".into(),
        "http://kuang.invalid".into(),
        format!("{url}/path"),
    ] {
        std::fs::write(s.login_file(), good.replace(&url, &bad)).unwrap();
        for args in [&["status"][..], &["chat", "go"]] {
            let out = s.run(args, None).await;
            assert_eq!(code(&out), 1, "{bad}");
            assert!(stderr(&out).contains("run `kuang login`"), "{}", stderr(&out));
            assert!(!stderr(&out).contains("hunter2") && !stderr(&out).contains("reached"), "{}", stderr(&out));
        }
    }
    assert!(s.model.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn input_that_does_not_end_is_explained() {
    let s = setup().await;
    let mut command = s.command();
    command.args(["chat", "go"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut said = child.stderr.take().unwrap();
    let line = tokio::task::spawn_blocking(move || {
        let mut start = [0; 60];
        said.read_exact(&mut start).map(|()| String::from_utf8_lossy(&start).into_owned())
    });
    let line = tokio::time::timeout(Duration::from_secs(10), line).await;
    child.kill().unwrap();
    child.wait().unwrap();
    let line = line.expect("nothing is said").unwrap().unwrap();
    assert!(line.contains("standard input"), "{line}");
}

#[tokio::test]
async fn only_a_closed_pipe_is_silent() {
    let s = setup().await;
    let full = || std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let (reader, closed) = std::io::pipe().unwrap();
    drop(reader);
    for (output, sentence) in [(Stdio::from(full()), "The output cannot be written"), (Stdio::from(closed), "")] {
        s.model.reply(text("Two things."));
        let mut command = s.command();
        command.args(["chat", "go"]).stdin(Stdio::null()).stdout(output).stderr(Stdio::piped());
        let out = tokio::task::spawn_blocking(move || command.spawn().unwrap().wait_with_output().unwrap());
        let out = out.await.unwrap();
        assert_eq!(code(&out), 1);
        assert_eq!(stderr(&out).lines().count(), usize::from(!sentence.is_empty()), "{}", stderr(&out));
        assert!(stderr(&out).contains(sentence), "{}", stderr(&out));
    }
}

#[tokio::test]
async fn the_parts_of_an_answer_stand_apart_only_when_the_second_is_a_new_start() {
    let s = setup().await;
    let chunk = |delta: Value, reason: Value| {
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}))
    };
    let call = json!({"index": 0, "id": "c", "type": "function",
        "function": {"name": "write_file", "arguments": "{\"path\": \"a"}});
    let cut_call = [
        chunk(json!({"content": "I will write it."}), Value::Null),
        chunk(json!({"tool_calls": [call]}), Value::Null),
        chunk(json!({}), json!("length")),
        "data: [DONE]\n\n".into(),
    ];
    let cases = [
        (Reply::Status(200, cut_call.concat()), "I will write it.\n\nok"),
        (Reply::Truncated("Half ".into()), "Half ok"),
    ];
    for (first, whole) in cases {
        s.model.reply(first);
        // Still being written when the client decides what to put between the two.
        s.model.reply(Reply::Stall(Duration::from_secs(1)));
        let (code, shown) = Terminal::open(&s, "chat go").end().await;
        assert_eq!((code, shown), (0, format!("{whole}\n")));
    }
}

#[tokio::test]
async fn the_token_goes_to_no_redirect_target_and_no_proxy() {
    let s = setup().await;
    let other = Site::start(axum::Router::new()).await;
    let target = other.url("/");
    let leading = Site::start(axum::Router::new().fallback(move || async move { Redirect::temporary(&target) })).await;
    let out = s.run(&["login", leading.url("").as_str()], Some(&s.token)).await;
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("sends requests elsewhere"), "{}", stderr(&out));
    assert_eq!((leading.hits(), other.hits()), (1, 0));

    s.model.reply(text("Two things."));
    let mut command = s.command();
    for name in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        command.env(name, other.url(""));
    }
    command.env_remove("no_proxy").env_remove("NO_PROXY").args(["chat", "go"]).stdin(Stdio::null());
    let out = finish(command, String::new()).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Two things.\n"));
    assert_eq!(other.hits(), 0);
}

const CONFIG: &str = r#"
[app]
owner = "alice"
[[app.backends]]
name = "local"
provider = "openai"
model = "m"
[app.roles]
base = ["local"]
"#;

/// The real server in its own process, once it answers.
async fn serve(folder: &Path, port: u16) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kuang"));
    command.env("KUANG__DATA_DIR", folder.join("data")).arg("--config").arg(folder.join("config.toml")).arg("serve");
    let child = command.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let start = Instant::now();
    while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        assert!(start.elapsed() < Duration::from_secs(20), "the server does not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    child
}

#[tokio::test]
async fn an_answer_survives_a_killed_server() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let model = ModelServer::start().await;
    let port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let backend = format!("base_url = \"{}\"\nmodel", model.url());
    let config = format!("bind = \"127.0.0.1:{port}\"\n{}", CONFIG.replace("model", &backend));
    std::fs::write(folder.path().join("config.toml"), config).unwrap();
    std::fs::create_dir(folder.path().join("data")).unwrap();
    let pool = kuang::db::open(&folder.path().join("data")).await.unwrap();
    let user = support::add_user(&pool, "alice").await;
    let now = time::OffsetDateTime::now_utc();
    let token = oc_kit::identity::tokens::mint(&pool, user, "test", kuang::config::APP, now).await.unwrap().1;
    pool.close().await;

    let mut server = serve(folder.path(), port).await;
    let client = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kuang"));
        command.env("XDG_CONFIG_HOME", folder.path());
        command
    };
    let mut login = client();
    login.args(["login", &format!("http://localhost:{port}")]).stdin(Stdio::piped());
    let out = finish(login, token).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    model.reply(Reply::Stall(Duration::from_secs(60)));
    let mut chat = client();
    chat.args(["chat", "go"]).stdin(Stdio::null());
    let chat = tokio::spawn(finish(chat, String::new()));
    support::engine::until(|| !model.requests().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    server.kill().unwrap();
    server.wait().unwrap();
    model.reply(text("ok, this is the whole answer."));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut server = serve(folder.path(), port).await;
    let out = chat.await.unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    assert_eq!((code(&out), stdout(&out)), (0, "ok, this is the whole answer.\n"), "{}", stderr(&out));
    assert_eq!(stderr(&out), "· The connection broke; trying again.\n");
}

#[test]
fn the_help_says_whose_words_piped_text_is_taken_for() {
    let out = Command::new(env!("CARGO_BIN_EXE_kuang")).args(["chat", "--help"]).output().unwrap();
    let help = String::from_utf8(out.stdout).unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
    let sentence = "Text piped in without MESSAGE counts as your own words, so pipe text from elsewhere together with a \
        MESSAGE.";
    assert!(help.contains(sentence), "{help}");
}
