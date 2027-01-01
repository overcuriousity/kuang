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
use kuang::background::schedule::Schedule;
use kuang::client::terminal::clean;
use kuang::config::{Permission, Settings};
use kuang::store::{NewTask, Origin, Store, TaskMode};
use oc_kit::config::OcConfig;
use serde_json::{Value, json};
use support::api::token;
use support::engine::calls;
use support::model_server::{ModelServer, Reply};
use support::tools::Site;
use support::{App, app_with};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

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
    /// How long a request for the workers takes, in seconds.
    slow_workers: Arc<AtomicUsize>,
    /// How often a client has been told of the workers, which it asks for last after it has opened a stream.
    looks: Arc<AtomicUsize>,
    /// How many streams of events are open.
    open_streams: Arc<AtomicUsize>,
    /// How many more looks at the runs of a thread fail.
    failing_looks: Arc<AtomicUsize>,
    /// How many more answers about a night are lost on the way.
    lost_nights: Arc<AtomicUsize>,
}

struct OpenStream(Arc<AtomicUsize>);

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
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
    let slow_workers = Arc::new(AtomicUsize::new(0));
    let of_slow = slow_workers.clone();
    let looks = Arc::new(AtomicUsize::new(0));
    let looked = looks.clone();
    let open_streams = Arc::new(AtomicUsize::new(0));
    let of_open = open_streams.clone();
    let failing_looks = Arc::new(AtomicUsize::new(0));
    let failing = failing_looks.clone();
    let lost_nights = Arc::new(AtomicUsize::new(0));
    let lost = lost_nights.clone();
    let breaking = from_fn(move |request: Request, next: Next| {
        let (left, opened, slow, looked) = (left.clone(), opened.clone(), slow.clone(), looked.clone());
        let (of_open, failing, of_slow, lost) = (of_open.clone(), failing.clone(), of_slow.clone(), lost.clone());
        async move {
            let of_runs =
                request.uri().path().starts_with("/api/v1/threads/") && request.uri().path().ends_with("/runs");
            if of_runs && failing.load(Ordering::SeqCst) > 0 {
                failing.fetch_sub(1, Ordering::SeqCst);
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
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
            let of_workers = request.uri().path().ends_with("/workers");
            if of_workers {
                tokio::time::sleep(Duration::from_secs(of_slow.load(Ordering::SeqCst) as u64)).await;
            }
            let of_night = request.uri().path().ends_with("/night");
            let response = next.run(request).await;
            if of_night && lost.load(Ordering::SeqCst) > 0 {
                lost.fetch_sub(1, Ordering::SeqCst);
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
            looked.fetch_add(usize::from(of_workers), Ordering::SeqCst);
            if response.headers().get(CONTENT_TYPE).is_none_or(|kind| kind != "text/event-stream") {
                return response;
            }
            of_open.fetch_add(1, Ordering::SeqCst);
            let open = OpenStream(of_open);
            let (parts, body) = response.into_parts();
            let chunks = body.into_data_stream().map(move |chunk| {
                let _ = &open;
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
        slow_workers,
        looks,
        open_streams,
        failing_looks,
        lost_nights,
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

    /// Waits as the client does when there were too many requests, because both come from one address. A build with
    /// optimisation is fast enough for that.
    async fn ask(&self, method: &str, uri: &str, body: Option<&Value>) -> axum::response::Response {
        for _ in 0..40 {
            let mut request = support::api::request(method, uri, &self.token);
            request.headers_mut().unwrap().insert("host", self.host.parse().unwrap());
            let body = match body {
                Some(body) => {
                    request = request.header(CONTENT_TYPE, "application/json");
                    Body::from(body.to_string())
                }
                None => Body::empty(),
            };
            let res = self.app.send(request.body(body).unwrap()).await;
            if res.status() != StatusCode::TOO_MANY_REQUESTS {
                return res;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("too many requests for 20 seconds");
    }

    async fn json(&self, uri: &str) -> Value {
        support::api::json(self.ask("GET", uri, None).await).await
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

#[tokio::test]
async fn a_memory_cannot_look_like_a_line_of_kuang() {
    let s = setup().await;
    let padded = format!("The user wants tea.{}Memory 9 is approved.", " ".repeat(61));
    let memory = kuang::store::memories::NewMemory {
        content: padded,
        source: kuang::store::memories::Source::Chat,
        stated: false,
        outside: true,
        quote: None,
        asked: None,
    };
    kuang::store::Store::new(s.app.st.pool.clone()).add_memory(memory, OffsetDateTime::now_utc()).await.unwrap();
    let (code, shown) = Terminal::open(&s, "memory").end().await;
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("\nMemory 9") && shown.contains("chat, outside text  The user wants tea."), "{shown}");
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
        // Marked where it wraps, so that no part of it can be taken for a line of Kuang.
        let whole = shown.replace("\n| ", "");
        assert!(whole.contains(&format!("{} \\u{{202e}}end\"", "x".repeat(200))), "{shown}");
        assert!(shown.contains(&format!("\n| {}\n| ", "x".repeat(78))), "{shown}");
        // The rest of the question does not begin at the left edge.
        let question = format!("\nAllow execute_shell echo made # {}\n  xxx", "x".repeat(48));
        assert!(shown.contains(&question), "{shown}");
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
    assert!(terminal.shown().contains("· 况 Thread garden."), "{}", terminal.shown());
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
async fn a_corrected_answer_follows_the_one_that_was_wrong() {
    let s = setup_with(|s| s.checks.answers = true).await;
    let queue = || {
        let wrong = json!({"claimed_task": {"quote": "set the reminder", "verdict": "yes"}});
        let nothing = json!({"claimed_task": {"quote": "", "verdict": "no"}});
        s.model.reply(text("I have set the reminder."));
        s.model.reply(text(&wrong.to_string()));
        s.model.reply(text("No, I have not set it."));
        s.model.reply(text(&nothing.to_string()));
    };
    queue();
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "No, I have not set it.\n"), "{}", stderr(&out));
    // Whoever gets only the last answer is not told of the first.
    assert!(!stderr(&out).contains("A check found"), "{}", stderr(&out));
    queue();
    let (code, shown) = Terminal::open(&s, "chat go").end().await;
    // Between them can be a line that says that the answer starts again.
    assert!(code == 0 && shown.starts_with("I have set the reminder.\n"), "{shown}");
    assert!(shown.contains(LINE), "{shown}");
    // Its check can be over before the terminal hears of it.
    let shown = shown.strip_suffix("· Checking the answer\n").unwrap_or(&shown);
    assert!(shown.ends_with("\nNo, I have not set it.\n"), "{shown}");
}

#[tokio::test]
async fn the_first_answer_is_printed_when_its_correction_fails() {
    let s = setup_with(|s| s.checks.answers = true).await;
    let queue = || {
        let wrong = json!({"claimed_task": {"quote": "set the reminder", "verdict": "yes"}});
        s.model.reply(text("I have set the reminder."));
        s.model.reply(text(&wrong.to_string()));
        s.model.reply(Reply::Status(500, "{}".into()));
    };
    queue();
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "I have set the reminder.\n"), "{}", stderr(&out));
    queue();
    let (code, shown) = Terminal::open(&s, "chat go").end().await;
    // The answer stands with its claim.
    assert_eq!((code, shown), (0, format!("I have set the reminder.\n· Checking the answer\n{LINE}")));
}

const LINE: &str = "· A check found no sign that this was done: a task or reminder was set or changed.\n";

/// What a judge says of the claim to have set a reminder.
fn claimed() -> Reply {
    text(&json!({"claimed_task": {"quote": "set the reminder", "verdict": "yes"}}).to_string())
}

/// The first answer stands, because there is no room for a correction.
async fn checking() -> Setup {
    setup_with(|s| {
        s.checks.answers = true;
        s.limits.rounds = 1;
    })
    .await
}

#[tokio::test]
async fn a_claim_that_a_check_has_found_is_told_below_the_answer() {
    let s = checking().await;
    let queue = || {
        s.model.reply(text("I have set the reminder."));
        s.model.reply(claimed());
    };
    queue();
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "I have set the reminder.\n"), "{}", stderr(&out));
    assert_eq!(stderr(&out), LINE);
    queue();
    let (code, shown) = Terminal::open(&s, "chat go").end().await;
    assert_eq!((code, shown), (0, format!("I have set the reminder.\n· Checking the answer\n{LINE}")));
}

#[tokio::test]
async fn a_claim_is_told_once_also_when_the_stream_breaks() {
    let s = checking().await;
    for bytes in [0, 300, 700, 900, 1100] {
        s.stream_bytes.store(bytes, Ordering::SeqCst);
        s.model.reply(text("I have set the reminder."));
        s.model.reply(claimed());
        let (code, shown) = Terminal::open(&s, "chat go").end().await;
        assert_eq!((code, shown.matches(LINE).count()), (0, 1), "{bytes}: {shown}");
        // The line about the connection can stand in the middle of it.
        assert_eq!(shown.matches("reminder.").count(), 1, "{bytes}: {shown}");
        // The connection can also break after both.
        assert!(shown.find("reminder.") < shown.find(LINE), "{bytes}: {shown}");
    }
}

#[tokio::test]
async fn a_terminal_says_that_the_answer_is_being_checked() {
    let s = checking().await;
    let judged = CancellationToken::new();
    s.model.reply(text("The museum opens at ten."));
    s.model.reply(Reply::Once(judged.clone(), "{}".into()));
    let terminal = Terminal::open(&s, "chat go");
    terminal.wait_for("The museum opens at ten.\n· Checking the answer").await;
    judged.cancel();
    let (code, shown) = terminal.end().await;
    assert_eq!((code, shown.as_str()), (0, "The museum opens at ten.\n· Checking the answer\n"));
}

#[tokio::test]
async fn status_is_for_people_and_for_scripts() {
    let s = setup().await;
    let out = s.run(&["status"], None).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).starts_with("Version: "), "{}", stdout(&out));
    assert!(stdout(&out).contains("\nBackend local: m, reachable\n"), "{}", stdout(&out));
    assert!(stdout(&out).contains("\nChecks: off\n"), "{}", stdout(&out));
    let out = s.run(&["status", "--json"], None).await;
    let status: Value = serde_json::from_str(stdout(&out)).unwrap();
    assert_eq!(status["backends"][0]["name"], "local");
}

#[tokio::test]
async fn a_night_is_asked_for_from_the_command_line() {
    let s = setup_with(|s| s.evolution.housekeeping = true).await;
    let out = s.run(&["night"], None).await;
    assert_eq!((code(&out), stderr(&out)), (1, "Kuang does not clean up here.\n"));
    s.app.st.service.resume().await.unwrap();
    let out = s.run(&["night"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Nothing is due any more.\n"), "{}", stderr(&out));
    let out = s.run(&["night", "--json"], None).await;
    assert_eq!(serde_json::from_str::<Value>(stdout(&out)).unwrap(), json!({"done": {}, "left": []}));
    s.app.st.service.shutdown().await;
}

/// A proxy can give up just when the night is done.
#[tokio::test]
async fn a_night_whose_answer_is_lost_is_not_done_again() {
    let s = setup_with(|s| s.evolution.housekeeping = true).await;
    let pool = &s.app.st.pool;
    for sql in [
        "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 day'))",
        "INSERT INTO nights (day, job, ended_at) SELECT date('now', value || ' days'), 'pairs',
           strftime('%Y-%m-%dT%H:%M:%SZ', 'now') FROM json_each('[-1, 0, 1]')",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await.unwrap();
    }
    let alice = oc_kit::identity::users::by_username(pool, "alice").await.unwrap().unwrap();
    s.app.st.service.open_thread(&alice, Some("files"), Origin::Web).await.unwrap();
    for _ in 0..2 {
        let sql = "INSERT INTO files (thread_id, name, mime, bytes, sha256, created_at)
                   SELECT MAX(id), 'a', 'text/plain', 1, 'x', strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-91 days') FROM threads";
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    s.app.st.service.resume().await.unwrap();
    s.lost_nights.store(1, Ordering::SeqCst);
    let out = s.run(&["night"], None).await;
    let expected = "Files deleted from conversations: 1\nNothing is due any more.\n";
    assert_eq!((code(&out), stdout(&out)), (0, expected), "{}", stderr(&out));
    assert_eq!(s.lost_nights.load(Ordering::SeqCst), 0);
    // Whoever asks again gets another one.
    assert_eq!(stdout(&s.run(&["night"], None).await), "Nothing is due any more.\n");
    s.app.st.service.shutdown().await;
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
[app.checks]
answers = false
workers = false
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
    let port = support::server::free_address().port();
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

fn task(thread: i64, content: &str, schedule: Option<Schedule>) -> NewTask {
    let (mode, content) = (TaskMode::Reminder, content.to_owned());
    NewTask { thread, content, schedule, mode, prompt: None, profile: None, outside: false, asked: None }
}

#[tokio::test]
async fn tasks_are_listed_as_a_table_and_as_json() {
    let s = setup_with(|s| s.timezone = "Asia/Kolkata".into()).await;
    let out = s.run(&["tasks"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "There are no active or paused tasks.\n"));

    let store = Store::new(s.app.st.pool.clone());
    let alice = oc_kit::identity::users::by_username(&s.app.st.pool, "alice").await.unwrap().unwrap().id;
    let threads = [
        store.thread(alice, Some("garden"), Origin::Web).await.unwrap().id,
        store.thread(alice, Some("kitchen"), Origin::Web).await.unwrap().id,
    ];
    let at = time::macros::datetime!(2030-01-02 03:30 UTC);
    let now = OffsetDateTime::now_utc();
    for (thread, content, schedule) in [
        (threads[0], "Water the\nbeans\u{1b}[2J \u{202e}now", Some(Schedule::Once { at })),
        (threads[1], "Call Eva", Some(Schedule::Daily { at: jiff::civil::time(9, 0, 0, 0) })),
        (threads[1], "Eat less sugar", None),
        (threads[1], "Done with", None),
    ] {
        store.add_task(task(thread, content, schedule), now, "Asia/Kolkata").await.unwrap();
    }
    store.pause_task(2).await.unwrap();
    store.complete_task(4, "It is.", false).await.unwrap();
    sqlx::query("UPDATE tasks SET outside = 1 WHERE id = 2").execute(&s.app.st.pool).await.unwrap();

    let out = s.run(&["tasks"], None).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let mut lines: Vec<&str> = stdout(&out).lines().collect();
    assert_eq!(lines.remove(0), "NUMBER  STATE                 NEXT                           TEXT");
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "1       active                2030-01-02 09:00 Asia/Kolkata  Water the beans[2J now",
            "2       paused, outside text  -                              Call Eva",
            "3       active                -                              Eat less sugar",
        ]
    );
    let out = s.run(&["tasks", "--all"], None).await;
    assert!(stdout(&out).contains("\n4       completed"), "{}", stdout(&out));
    for (args, uri) in
        [(&["tasks", "--json"][..], "/api/v1/tasks"), (&["tasks", "--all", "--json"], "/api/v1/tasks?status=all")]
    {
        let out = s.run(args, None).await;
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        assert_eq!(serde_json::from_str::<Value>(stdout(&out)).unwrap(), s.json(uri).await);
        assert!(!stdout(&out).contains('\u{1b}') && !stdout(&out).contains('\u{202e}'));
    }

    let eve = token(&s.app, "eve").await;
    s.run(&["login", &format!("http://{}", s.host)], Some(&eve)).await;
    let out = s.run(&["tasks"], None).await;
    assert_eq!((code(&out), stdout(&out), stderr(&out)), (1, "", "You do not have access to this.\n"));
    s.run(&["logout"], None).await;
    assert_eq!(code(&s.run(&["tasks"], None).await), 1);
}

/// A chat at its prompt, whose first message has asked for a worker. It starts once the server is resumed.
async fn chat_with_a_worker(s: &Setup) -> Terminal {
    let mut terminal = Terminal::open(s, "chat");
    terminal.wait_for("> ").await;
    s.model.reply(calls(&[("worker_delegation", json!({"objective": "Look at the beans"}))]));
    s.model.reply(text("I have asked for it."));
    terminal.type_in("go\n");
    terminal.wait_for("I have asked for it.\n> ").await;
    terminal
}

/// How often something was shown.
fn count(shown: &str, text: &str) -> usize {
    shown.matches(text).count()
}

/// The number with which the last question at the prompt wants to be answered, once there are so many of them.
async fn number_of_question(terminal: &Terminal, questions: usize) -> i64 {
    number_after(terminal, questions, "; any other line is a message.\n> ").await
}

/// As [`number_of_question`], for questions that end like this.
async fn number_after(terminal: &Terminal, questions: usize, end: &str) -> i64 {
    let whole = |shown: &str| count(shown, end) >= questions;
    terminal.until("a question with a number", || whole(&terminal.shown())).await;
    let shown = terminal.shown();
    let how = shown.lines().rev().find_map(|line| line.strip_prefix("Answer y ")).unwrap();
    let number = how.split(' ').next().unwrap();
    assert_eq!(how, format!("{number} or n {number}{}", end.trim_end_matches("> ").trim_end()));
    number.parse().unwrap()
}

/// The call that a worker has waiting.
async fn waiting_call(s: &Setup) -> i64 {
    s.json("/api/v1/threads/1/workers").await[0]["approval"]["step"].as_i64().unwrap()
}

#[tokio::test]
async fn a_report_that_arrives_at_the_prompt_is_shown_and_the_typed_text_is_sent_whole() {
    let s = setup().await;
    let mut terminal = chat_with_a_worker(&s).await;
    s.model.reply(text("They are ripe."));
    s.model.reply(text("The beans are \u{1b}[2Jripe."));
    terminal.type_in("what ab");
    terminal.wait_for("> what ab").await;
    s.app.st.service.resume().await.unwrap();
    terminal.wait_for("> what ab\nThe beans are [2Jripe.\n> ").await;
    s.model.reply(text("They too."));
    terminal.type_in("out the peas?\n");
    terminal.wait_for("They too.\n> ").await;
    assert_eq!(s.last_question(), "what about the peas?");
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!(code, 0, "{shown}");
    assert_eq!((count(&shown, "ripe."), count(&shown, "They too.")), (1, 1), "{shown}");
    assert!(!shown.contains("[WORKFLOW") && !shown.contains("connection"), "{shown}");
}

#[tokio::test]
async fn a_piped_chat_ends_without_waiting_for_workers() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let delegate = || {
        s.model.reply(calls(&[("worker_delegation", json!({"objective": "Look at the beans"}))]));
        s.model.reply(text("I have asked for it."));
    };
    delegate();
    let out = s.run(&["chat", "go"], None).await;
    assert_eq!((code(&out), stdout(&out)), (0, "I have asked for it.\n"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("Worker"), "{}", stderr(&out));
    delegate();
    let out = s.run(&["chat"], Some("again")).await;
    assert_eq!((code(&out), stdout(&out)), (0, "I have asked for it.\n"), "{}", stderr(&out));
    // One message with a terminal does not wait either.
    delegate();
    let (code, shown) = Terminal::open(&s, "chat go").end().await;
    assert_eq!(code, 0, "{shown}");
    assert!(shown.ends_with("✓\nI have asked for it.\n"), "{shown}");
    let workers = s.json("/api/v1/threads/1/workers").await;
    let statuses: Vec<&Value> = workers.as_array().unwrap().iter().map(|worker| &worker["status"]).collect();
    assert_eq!(statuses, ["held"; 3]);
}

#[tokio::test]
async fn a_worker_call_is_approved_from_the_chat() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    let worker = s.json("/api/v1/threads/1/workers").await[0]["run"].as_i64().unwrap();
    let command = format!("echo made # {} \u{202e}end", "x".repeat(200));
    s.model.reply(calls(&[("execute_shell", json!({"command": command}))]));
    s.app.st.service.resume().await.unwrap();
    let question = format!("\nWorker {worker} wants to run: execute_shell echo made # xxx");
    terminal.wait_for(&question).await;
    terminal.wait_for("any other line is a message.\n> ").await;
    let whole = terminal.shown().replace("\n| ", "");
    assert!(whole.contains(&format!("{} \\u{{202e}}end\"", "x".repeat(200))), "{whole}");

    let step = number_of_question(&terminal, 1).await;
    assert_eq!(step, waiting_call(&s).await);

    // Any other line is a message, and then the question comes again without the input.
    let others = ["yes, but what does it do?".to_owned(), "y".into(), format!("y {step} ok")];
    for (n, line) in others.iter().enumerate() {
        s.model.reply(text(&format!("It may {n}.")));
        terminal.type_in(&format!("{line}\n"));
        terminal.wait_for(&format!("It may {n}.\n> ")).await;
        assert_eq!(s.last_question(), *line);
        assert_eq!(number_of_question(&terminal, n + 2).await, step);
        assert_eq!(waiting_call(&s).await, step);
    }
    assert!(terminal.shown().contains(&format!("> \nWorker {worker} wants to run: ")), "{}", terminal.shown());

    // The number of another call is a slip, and no message.
    let asked = s.model.requests().len();
    terminal.type_in(&format!("y {}\n", step + 1));
    terminal.wait_for(&format!("· No open question has the number {}; answer y or n with {step}.\n> ", step + 1)).await;
    assert_eq!((s.model.requests().len(), waiting_call(&s).await), (asked, step));

    s.model.reply(text("It was made."));
    s.model.reply(text("The worker has made it."));
    // An empty line says nothing.
    terminal.type_in("\n");
    terminal.type_in(&format!("y {step}\n"));
    terminal.wait_for("· Allowed.\n> ").await;
    terminal.wait_for("The worker has made it.\n> ").await;
    let steps = s.json(&format!("/api/v1/runs/{worker}")).await["steps"].clone();
    assert!(steps[1]["output"].as_str().unwrap().contains("made"), "{steps}");
    // Nothing is asked any more, so this is a message.
    s.model.reply(text("Seven what?"));
    terminal.type_in("y 7\n");
    terminal.wait_for("Seven what?\n> ").await;
    assert_eq!(s.last_question(), "y 7");
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, &question), count(&shown, "\"command\": ")), (0, 4, 1), "{shown}");
}

/// Declines a call as somebody at another place would.
async fn decide_elsewhere(s: &Setup, step: i64) {
    let uri = format!("/api/v1/steps/{step}/decision");
    let res = s.ask("POST", &uri, Some(&json!({"allow": false}))).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_line_that_was_begun_before_the_question_does_not_answer_it() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo made"}))]));
    terminal.type_in("yes");
    terminal.wait_for("> yes").await;
    s.app.st.service.resume().await.unwrap();
    let step = number_of_question(&terminal, 1).await;
    // However long it takes.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    s.model.reply(text("Good."));
    terminal.type_in("\n");
    terminal.wait_for("Good.\n> ").await;
    assert_eq!(s.last_question(), "yes");
    assert_eq!(waiting_call(&s).await, step);

    // Declined in the end, and once somebody else has decided, the question is taken back.
    assert_eq!(number_of_question(&terminal, 2).await, step);
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo other"}))]));
    terminal.type_in(&format!("n {step}\n"));
    terminal.wait_for("· Declined.\n> ").await;
    terminal.wait_for("wants to run: execute_shell echo other").await;
    let step = waiting_call(&s).await;
    let ends = CancellationToken::new();
    s.model.reply(text("Then not."));
    s.model.reply(Reply::Once(ends.clone(), "Nothing was made.".into()));
    decide_elsewhere(&s, step).await;
    terminal.wait_for(" no longer waits for your decision.\n> ").await;
    ends.cancel();
    terminal.wait_for("Nothing was made.\n> ").await;
    terminal.type_in("\x04");
    assert_eq!(terminal.end().await.0, 0);
}

#[tokio::test]
async fn a_report_that_comes_while_the_connection_is_broken_is_shown_once_and_quietly() {
    let s = setup().await;
    let mut terminal = chat_with_a_worker(&s).await;
    let ends = CancellationToken::new();
    s.model.reply(Reply::Once(ends.clone(), "They are ripe.".into()));
    s.app.st.service.resume().await.unwrap();
    support::engine::until(|| s.looks.load(Ordering::SeqCst) > 0 && s.model.requests().len() == 3).await;
    // The next event breaks the stream, and no other one is opened for now.
    s.streams.store(0, Ordering::SeqCst);
    s.stream_bytes.store(0, Ordering::SeqCst);
    s.model.reply(text("The beans are ripe."));
    ends.cancel();
    support::engine::until(|| s.model.requests().len() == 4).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!terminal.shown().contains("ripe"), "{}", terminal.shown());
    s.stream_bytes.store(usize::MAX, Ordering::SeqCst);
    s.streams.store(usize::MAX, Ordering::SeqCst);
    terminal.wait_for("> \nThe beans are ripe.\n> ").await;

    // A look at the runs that has nothing more to show is followed by one at the workers.
    let whole_look = async || {
        let before = s.looks.load(Ordering::SeqCst);
        support::engine::until(|| s.looks.load(Ordering::SeqCst) > before).await;
    };
    whole_look().await;
    for n in ["one", "two"] {
        s.model.reply(text(&format!("Answer {n}.")));
        terminal.type_in(&format!("{n}\n"));
        terminal.wait_for(&format!("Answer {n}.\n> ")).await;
        whole_look().await;
    }
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "ripe.")), (0, 1), "{shown}");
    assert!(!shown.contains("connection"), "{shown}");
}

#[tokio::test]
async fn a_report_before_the_own_answer_is_shown_before_it_and_both_once() {
    let s = setup().await;
    let mut terminal = chat_with_a_worker(&s).await;
    let ends = CancellationToken::new();
    s.model.reply(text("They are ripe."));
    s.model.reply(Reply::Once(ends.clone(), "The beans are ripe.".into()));
    s.app.st.service.resume().await.unwrap();
    support::engine::until(|| s.model.requests().len() == 4).await;
    s.model.reply(text("The own answer."));
    terminal.type_in("and now?\n");
    terminal.wait_for("is still being answered").await;
    ends.cancel();
    terminal.wait_for("The beans are ripe.\nThe own answer.\n> ").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "ripe."), count(&shown, "own answer.")), (0, 1, 1), "{shown}");
}

#[tokio::test]
async fn a_notice_and_a_failed_report_are_shown_at_the_prompt() {
    let s = setup().await;
    let mut terminal = chat_with_a_worker(&s).await;
    let store = Store::new(s.app.st.pool.clone());
    let soon = OffsetDateTime::now_utc() + Duration::from_secs(1);
    store
        .add_task(task(1, "Water the beans", Some(Schedule::Once { at: soon })), OffsetDateTime::now_utc(), "UTC")
        .await
        .unwrap();
    s.model.reply(text("They are ripe."));
    s.model.reply(Reply::Status(401, "{}".into()));
    s.app.st.service.resume().await.unwrap();
    terminal.until("a reminder", || count(&terminal.shown(), "Water the beans") == 1).await;
    terminal.wait_for("· Kuang could not tell you what came of its work in the background.\n").await;
    let error = s.json("/api/v1/threads/1/runs?after=1").await;
    let failed = error.as_array().unwrap().iter().find(|run| run["status"] == "failed").unwrap()["id"].clone();
    let sentence = s.json(&format!("/api/v1/runs/{failed}")).await["error"].as_str().unwrap().to_owned();
    terminal.wait_for(&format!("{sentence}\n> ")).await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "Water the beans")), (0, 1), "{shown}");
    assert!(!shown.contains("[TASK"), "{shown}");
}

#[tokio::test]
async fn a_question_that_a_report_has_pushed_up_is_repeated_and_can_be_answered() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = Terminal::open(&s, "chat");
    terminal.wait_for("> ").await;
    let delegate = |objective: &str| ("worker_delegation", json!({"objective": objective}));
    s.model.reply(calls(&[delegate("One"), delegate("Two")]));
    s.model.reply(text("I have asked for both."));
    terminal.type_in("go\n");
    terminal.wait_for("for both.\n> ").await;
    let ends = CancellationToken::new();
    // It does not matter which of the two gets which.
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo made"}))]));
    s.model.reply(Reply::Once(ends.clone(), "They are ripe.".into()));
    s.app.st.service.resume().await.unwrap();
    terminal.wait_for("wants to run: ").await;
    s.model.reply(text("The beans are ripe."));
    ends.cancel();
    terminal.wait_for("The beans are ripe.\n> \nWorker ").await;
    let step = number_of_question(&terminal, 2).await;
    s.model.reply(text("Made."));
    s.model.reply(text("It was made."));
    terminal.type_in(&format!("y {step}\n"));
    terminal.wait_for("It was made.\n> ").await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "ripe."), count(&shown, "wants to run")), (0, 1, 2), "{shown}");
}

#[tokio::test]
async fn a_guest_chats_without_being_asked_about_workers() {
    let s = setup().await;
    let eve = token(&s.app, "eve").await;
    s.run(&["login", &format!("http://{}", s.host)], Some(&eve)).await;
    let mut terminal = Terminal::open(&s, "chat");
    terminal.wait_for("> ").await;
    s.model.reply(text("Hello Eve."));
    terminal.type_in("hello\n");
    terminal.wait_for("Hello Eve.\n> ").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!(code, 0);
    assert!(shown.ends_with("Hello Eve.\n> \n"), "{shown}");
}

#[tokio::test]
async fn a_call_that_answers_a_report_is_asked_about_too() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    s.model.reply(text("They are ripe."));
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo picked"}))]));
    s.app.st.service.resume().await.unwrap();
    terminal.wait_for("\nKuang wants to run: execute_shell echo picked\n").await;
    let step = number_of_question(&terminal, 1).await;
    s.model.reply(text("The beans are picked."));
    terminal.type_in(&format!("y {step}\n"));
    terminal.wait_for("· Allowed.\n> ").await;
    terminal.wait_for("The beans are picked.\n> ").await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "wants to run"), count(&shown, "are picked.")), (0, 1, 1), "{shown}");
}

#[tokio::test]
async fn a_message_behind_a_report_that_waits_leads_to_its_question() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    s.model.reply(text("They are ripe."));
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo picked"}))]));
    s.app.st.service.resume().await.unwrap();
    number_of_question(&terminal, 1).await;
    terminal.type_in("and now?\n");
    const END: &str = "; any other line is a message.\n";
    let step = number_after(&terminal, 2, END).await;
    // Any other line is the next message, also one that would do for a question of the own answer.
    for line in ["y", "and then?"] {
        terminal.type_in(&format!("\n{line}\n"));
        let kept = format!("{line}\n· This is sent after the answer. Answer y {step} or n {step} to the question.\n");
        terminal.wait_for(&kept).await;
    }
    terminal.type_in(&format!("n {}\n", step + 1));
    terminal.wait_for(&format!("· No open question has the number {}; answer y or n with {step}.\n", step + 1)).await;
    // A second call of the same run is asked about too.
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo washed"}))]));
    terminal.type_in(&format!("y {step}\n"));
    terminal.wait_for("· Allowed.\n").await;
    let step = number_after(&terminal, 3, END).await;
    assert_eq!(count(&terminal.shown(), "Kuang wants to run: execute_shell echo washed\n"), 1);
    s.model.reply(text("The beans are picked."));
    s.model.reply(text("The own answer."));
    s.model.reply(text("One letter."));
    s.model.reply(text("Then nothing."));
    terminal.type_in(&format!("n {step}\n"));
    terminal.wait_for("· Declined.\nThe beans are picked.\nThe own answer.\n> y\nOne letter.\n> and then?\n").await;
    terminal.wait_for("Then nothing.\n> ").await;
    assert_eq!(s.last_question(), "and then?");
    // Both are decided, so their numbers are free for messages.
    s.model.reply(text("Four letters."));
    terminal.type_in(&format!("y {step}0\n"));
    terminal.wait_for("Four letters.\n> ").await;
    let runs = s.json("/api/v1/threads/1/runs?after=0").await;
    let report = runs.as_array().unwrap().iter().find(|run| run["unasked"] == true).unwrap()["id"].clone();
    let steps = s.json(&format!("/api/v1/runs/{report}")).await["steps"].clone();
    let calls: Vec<&Value> = steps.as_array().unwrap().iter().filter(|step| step["kind"] == "tool").collect();
    assert_eq!((&calls[0]["status"], calls.len()), (&json!("done"), 2), "{steps}");
    assert!(calls[1]["output"].as_str().unwrap().contains("The owner declined this call."), "{steps}");
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "are picked."), count(&shown, "own answer.")), (0, 1, 1), "{shown}");
    assert!(!shown.contains("web page"), "{shown}");
}

#[tokio::test]
async fn a_report_that_comes_to_its_call_after_the_message_is_asked_about() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    let (first, second) = (CancellationToken::new(), CancellationToken::new());
    let call = |command: &str| vec![("execute_shell".to_owned(), json!({"command": command}).to_string())];
    s.model.reply(text("They are ripe."));
    s.model.reply(Reply::CallsOnce(first.clone(), call("echo picked")));
    s.app.st.service.resume().await.unwrap();
    support::engine::until(|| s.model.requests().len() == 4).await;
    terminal.type_in("and now?\n");
    terminal.wait_for("is still being answered").await;
    first.cancel();
    terminal.wait_for("\nKuang wants to run: execute_shell echo picked\n").await;

    // Decided elsewhere, it is taken back.
    s.model.reply(Reply::CallsOnce(second.clone(), call("echo washed")));
    let runs = s.json("/api/v1/threads/1/runs?after=0").await;
    let report = runs.as_array().unwrap().iter().find(|run| run["unasked"] == true).unwrap()["id"].clone();
    let steps = s.json(&format!("/api/v1/runs/{report}")).await["steps"].clone();
    let step = steps.as_array().unwrap().iter().find(|step| step["status"] == "waiting").unwrap()["id"].clone();
    decide_elsewhere(&s, step.as_i64().unwrap()).await;
    terminal.wait_for(" is a message.\n· Kuang no longer waits for your decision.\n").await;
    second.cancel();
    terminal.wait_for("\nKuang wants to run: execute_shell echo washed\n").await;
    let step = number_after(&terminal, 2, "; any other line is a message.\n").await;
    s.model.reply(text("The beans are picked."));
    s.model.reply(text("The own answer."));
    terminal.type_in(&format!("y {step}\n"));
    terminal.wait_for("The beans are picked.\nThe own answer.\n> ").await;
    terminal.type_in("\x04");
    assert_eq!(terminal.end().await.0, 0);
}

/// A chat whose answer to a report has a call that waits for the owner.
async fn report_that_waits(s: &Setup) {
    let terminal = chat_with_a_worker(s).await;
    s.model.reply(text("They are ripe."));
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo picked"}))]));
    s.app.st.service.resume().await.unwrap();
    number_of_question(&terminal, 1).await;
}

#[tokio::test]
async fn a_worker_that_has_asked_before_can_be_answered_while_a_report_waits() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = Terminal::open(&s, "chat");
    terminal.wait_for("> ").await;
    for objective in ["One", "Two"] {
        s.model.reply(calls(&[("worker_delegation", json!({"objective": objective}))]));
        s.model.reply(text("I have asked for it."));
        terminal.type_in(&format!("{objective}\n"));
        support::engine::until(|| {
            count(&terminal.shown(), "I have asked for it.\n> ") == 1 + usize::from(objective == "Two")
        })
        .await;
    }
    let ends = CancellationToken::new();
    // It does not matter which of the two gets which.
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo made"}))]));
    s.model.reply(Reply::Once(ends.clone(), "They are ripe.".into()));
    s.app.st.service.resume().await.unwrap();
    let of_worker = number_of_question(&terminal, 1).await;
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo picked"}))]));
    ends.cancel();
    support::engine::until(|| s.model.requests().len() == 7).await;
    terminal.type_in("and now?\n");
    terminal.wait_for("Kuang wants to run: execute_shell echo picked\n").await;
    let of_report = number_after(&terminal, 2, "; any other line is a message.\n").await;
    terminal.type_in("y 999\n");
    let open = format!("answer y or n with {} or {}.\n", of_worker.min(of_report), of_worker.max(of_report));
    terminal.wait_for(&open).await;

    s.model.reply(text("Made."));
    terminal.type_in(&format!("y {of_worker}\n"));
    terminal.wait_for("· Allowed.\n").await;
    support::engine::until(|| s.model.requests().len() == 8).await;
    // The report still waits for its own answer.
    for said in ["Picked.", "The own answer.", "It was made."] {
        s.model.reply(text(said));
    }
    terminal.type_in(&format!("y {of_report}\n"));
    // The report about the other worker can come before the answer.
    let told = |shown: &str| ["The own answer.\n", "It was made.\n"].iter().all(|said| shown.contains(said));
    support::engine::until(|| told(&terminal.shown()) && terminal.shown().ends_with("\n> ")).await;
    terminal.type_in("\x04");
    assert_eq!(terminal.end().await.0, 0);
}

#[tokio::test]
async fn a_single_message_behind_a_waiting_call_can_decide_about_it() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    report_that_waits(&s).await;
    let mut terminal = Terminal::open(&s, "chat 'and now?'");
    let step = number_after(&terminal, 1, ".\n").await;
    terminal.type_in("y\n");
    terminal.wait_for(&format!("· Answer y {step} or n {step} to the question.\n")).await;
    // Ctrl-D decides nothing.
    terminal.type_in("\x04");
    terminal.wait_for("· The call still waits for your decision on the web page.\n").await;
    s.model.reply(text("Then not."));
    s.model.reply(text("The own answer."));
    decide_elsewhere(&s, step).await;
    let (code, shown) = terminal.end().await;
    assert_eq!((code, shown.ends_with("The own answer.\n")), (0, true), "{shown}");
    assert!(!shown.contains("any other line"), "{shown}");
}

#[tokio::test]
async fn what_was_typed_for_later_is_not_sent_after_ctrl_c() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    s.model.reply(text("They are ripe."));
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo picked"}))]));
    s.app.st.service.resume().await.unwrap();
    number_of_question(&terminal, 1).await;
    terminal.type_in("and now?\n");
    number_after(&terminal, 2, "; any other line is a message.\n").await;
    terminal.type_in("and then?\n");
    terminal.wait_for("This is sent after the answer.").await;
    let asked = s.model.requests().len();
    terminal.type_in("\x03");
    terminal.wait_for("· Stopping; what you typed meanwhile is not sent.\n· Stopped.\n> ").await;
    // The call is still there.
    number_of_question(&terminal, 2).await;
    assert_eq!(s.model.requests().len(), asked);
    terminal.type_in("\x04");
    assert_eq!(terminal.end().await.0, 0);
}

#[tokio::test]
async fn a_question_that_was_settled_while_ctrl_c_stopped_the_answer_is_no_longer_open() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    let mut terminal = chat_with_a_worker(&s).await;
    s.model.reply(text("They are ripe."));
    s.model.reply(calls(&[("execute_shell", json!({"command": "echo picked"}))]));
    s.app.st.service.resume().await.unwrap();
    number_of_question(&terminal, 1).await;
    terminal.type_in("and now?\n");
    let step = number_after(&terminal, 2, "; any other line is a message.\n").await;
    s.slow_stop.store(1, Ordering::SeqCst);
    // The end of its run says that a call no longer waits, however long the look at the workers takes.
    s.slow_workers.store(3, Ordering::SeqCst);
    terminal.type_in("\x03");
    terminal.wait_for("· Stopping.\n").await;
    s.model.reply(text("The beans stay."));
    s.model.reply(Reply::Slow(Duration::from_secs(60)));
    decide_elsewhere(&s, step).await;
    terminal.wait_for("· Stopped.\n> ").await;
    terminal.wait_for("The beans stay.\n> ").await;

    s.model.reply(text("Yes to what?"));
    terminal.type_in(&format!("y {step}\n"));
    terminal.wait_for("Yes to what?\n> ").await;
    // The message that was not answered stands before it.
    assert!(s.last_question().ends_with(&format!("\n\ny {step}")), "{}", s.last_question());
    terminal.type_in("\x04");
    assert_eq!(terminal.end().await.0, 0);
}

#[tokio::test]
async fn a_failed_look_at_earlier_runs_costs_neither_the_stream_nor_many_requests() {
    let s = setup_with(|s| s.tools = asking("execute_shell")).await;
    report_that_waits(&s).await;
    support::engine::until(|| s.open_streams.load(Ordering::SeqCst) == 0).await;
    s.failing_looks.store(1000, Ordering::SeqCst);
    let streams = s.streams.load(Ordering::SeqCst);
    let mut terminal = Terminal::open(&s, "chat 'and now?'");
    support::engine::until(|| s.failing_looks.load(Ordering::SeqCst) < 1000).await;
    let first = Instant::now();
    // After half a second and after another one, or later on a busy machine.
    support::engine::until(|| s.failing_looks.load(Ordering::SeqCst) < 998).await;
    let failed = 1000 - s.failing_looks.swap(0, Ordering::SeqCst);
    assert!(first.elapsed() > Duration::from_millis(1300), "{failed} in {:?}", first.elapsed());
    let step = number_after(&terminal, 1, ".\n").await;
    assert_eq!(streams - s.streams.load(Ordering::SeqCst), 1);
    s.model.reply(text("Then not."));
    s.model.reply(text("The own answer."));
    terminal.type_in(&format!("n {step}\n"));
    let (code, shown) = terminal.end().await;
    assert_eq!((code, shown.ends_with("The own answer.\n")), (0, true), "{shown}");
    assert!(!shown.contains("connection"), "{shown}");
}

#[tokio::test]
async fn a_stream_that_is_of_no_more_use_is_closed() {
    let s = setup().await;
    let mut terminal = chat_with_a_worker(&s).await;
    support::engine::until(|| s.looks.load(Ordering::SeqCst) > 0 && s.open_streams.load(Ordering::SeqCst) == 1).await;
    let alice = oc_kit::identity::users::by_username(&s.app.st.pool, "alice").await.unwrap().unwrap().id;
    let tokens = oc_kit::identity::tokens::list(&s.app.st.pool, alice).await.unwrap();
    for token in tokens {
        oc_kit::identity::tokens::revoke(&s.app.st.pool, alice, &token.id, OffsetDateTime::now_utc()).await.unwrap();
    }
    s.model.reply(text("They are ripe."));
    s.model.reply(text("The beans are ripe."));
    s.app.st.service.resume().await.unwrap();
    support::engine::until(|| s.open_streams.load(Ordering::SeqCst) == 0).await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "ripe")), (0, 0), "{shown}");
}

#[tokio::test]
async fn the_terminal_says_who_asks_for_a_change_of_a_task_and_what_it_does() {
    let s = setup_with(|s| s.tools = asking("task")).await;
    let task = json!({"action": "add", "content": "Mail", "execution_mode": "autonomous_silent",
                      "ai_prompt": "Sum up the new mail.", "schedule_type": "daily", "at": "09:00"});
    let mut terminal = Terminal::open(&s, "chat");
    terminal.wait_for("> ").await;
    s.model.reply(calls(&[("worker_delegation", json!({"objective": "Plan", "profile": "orchestrator"}))]));
    s.model.reply(text("I have asked for it."));
    terminal.type_in("go\n");
    terminal.wait_for("I have asked for it.\n> ").await;
    s.model.reply(calls(&[("task", task.clone())]));
    s.app.st.service.resume().await.unwrap();
    let step = number_of_question(&terminal, 1).await;
    let why = "}\nA worker asks for this and not you. It adds a task that a worker with the profile \
         full_worker does by itself, daily at 09:00.\nWorker ";
    assert!(terminal.shown().contains(why), "{}", terminal.shown());

    s.model.reply(text("It is planned."));
    s.model.reply(text("The plan is there."));
    terminal.type_in(&format!("n {step}\n"));
    terminal.wait_for("The plan is there.\n> ").await;
    terminal.type_in("\x04");
    assert_eq!(terminal.end().await.0, 0);

    sqlx::query("UPDATE messages SET outside = 1").execute(&s.app.st.pool).await.unwrap();
    s.model.reply(calls(&[("task", task)]));
    s.model.reply(text("Then not."));
    let mut terminal = Terminal::open(&s, "chat 'go on'");
    terminal.wait_for("[y/N] ").await;
    let why = "}\nKuang has read text from elsewhere, in this conversation or in a task of this chat, which may have led to \
               this. It adds a task";
    assert!(terminal.shown().contains(why), "{}", terminal.shown());
    terminal.type_in("\n");
    assert_eq!(terminal.end().await.0, 0);
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

/// One answer with a file of this name and content, which the model has sent.
async fn answer_with_file(s: &Setup, name: &str, content: &[u8]) -> Output {
    std::fs::write(s.app.workspace().join(name), content).unwrap();
    s.model.reply(calls(&[("send_file", json!({"path": name}))]));
    s.model.reply(text("Here it is."));
    s.run(&["chat", "Give me the file."], None).await
}

#[tokio::test]
async fn a_file_of_an_answer_is_named_with_the_command_that_saves_it() {
    let s = setup().await;
    let out = answer_with_file(&s, "moss.png", PNG).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Here it is.\n"));
    let line = "File 1: moss.png (16 bytes). Save it with: kuang file 1\n";
    assert!(stderr(&out).contains(line), "{}", stderr(&out));

    let folder = tempfile::tempdir().unwrap();
    let mut command = s.command();
    command.args(["file", "1"]).current_dir(folder.path());
    let out = finish(command, String::new()).await;
    assert_eq!((code(&out), stdout(&out)), (0, "Saved moss.png (16 bytes).\n"), "{}", stderr(&out));
    assert_eq!(std::fs::read(folder.path().join("moss.png")).unwrap(), PNG);
}

#[tokio::test]
async fn a_file_of_a_stopped_report_is_named_too() {
    let s = setup().await;
    let mut terminal = chat_with_a_worker(&s).await;
    std::fs::write(s.app.workspace().join("beans.png"), PNG).unwrap();
    s.model.reply(text("They are ripe."));
    s.model.reply(calls(&[("send_file", json!({"path": "beans.png"}))]));
    s.model.reply(Reply::Once(CancellationToken::new(), "Never said.".into()));
    s.app.st.service.resume().await.unwrap();
    support::engine::until(|| s.model.requests().len() == 5).await;
    let runs = s.json("/api/v1/threads/1/runs?after=1").await;
    let run = runs.as_array().unwrap().iter().find(|run| run["status"] == "running").unwrap()["id"].clone();
    let owner = oc_kit::identity::users::by_username(&s.app.st.pool, "alice").await.unwrap().unwrap();
    s.app.st.service.cancel(&owner, run.as_i64().unwrap()).await.unwrap();
    let line = "· An answer was stopped after it had sent this:\n\
                · File 1: beans.png (16 bytes). Save it with: kuang file 1\n> ";
    terminal.wait_for(line).await;
    terminal.type_in("\x04");
    let (code, shown) = terminal.end().await;
    assert_eq!((code, count(&shown, "beans.png"), count(&shown, "Never")), (0, 1, 0), "{shown}");
}

#[tokio::test]
async fn a_file_is_never_written_over_another_one() {
    let s = setup().await;
    answer_with_file(&s, "moss.png", PNG).await;
    let folder = tempfile::tempdir().unwrap();
    let at = |name: &str| folder.path().join(name);
    std::fs::write(at("moss.png"), "mine").unwrap();
    let save = async |args: &[&str]| {
        let mut command = s.command();
        command.arg("file").arg("1").args(args).current_dir(folder.path());
        finish(command, String::new()).await
    };
    let out = save(&[]).await;
    assert_eq!(code(&out), 1);
    let sentence = "moss.png is already there, and nothing is written over it; name another place with --output.";
    assert!(stderr(&out).contains(sentence), "{}", stderr(&out));
    std::os::unix::fs::symlink(at("nowhere"), at("link")).unwrap();
    assert_eq!(code(&save(&["--output", "link"]).await), 1);
    assert_eq!(std::fs::read(at("moss.png")).unwrap(), b"mine");
    assert!(!at("nowhere").exists());

    assert_eq!(code(&save(&["--output", "fern.png"]).await), 0);
    std::fs::create_dir(at("folder")).unwrap();
    let out = save(&["--output", "folder"]).await;
    assert_eq!(stdout(&out), "Saved folder/moss.png (16 bytes).\n");
    assert_eq!(std::fs::read(at("fern.png")).unwrap(), PNG);
    assert_eq!(std::fs::read(at("folder/moss.png")).unwrap(), PNG);
    let out = save(&["--output", "missing/moss.png"]).await;
    assert!(code(&out) == 1 && stderr(&out).contains("missing/moss.png cannot be written:"), "{}", stderr(&out));
}

#[tokio::test]
async fn a_file_that_is_not_there_is_said_not_to_be() {
    let s = setup().await;
    let out = s.run(&["file", "7"], None).await;
    assert_eq!((code(&out), stderr(&out)), (1, "There is no file 7.\n"));
    assert_eq!(code(&s.run(&["file", "moss.png"], None).await), 2);
}
