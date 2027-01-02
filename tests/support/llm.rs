//! Backends and histories for the tests that talk to the stand-in model server.

use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use kuang::config::{BackendConfig, Provider};
use kuang::llm::NamedBackend;
use kuang::store::{ImageRef, Message, Picture, Role, ToolCall, View};
use kuang::tools::defs::ToolDef;
use serde_json::json;
use time::OffsetDateTime;
use tracing::subscriber::DefaultGuard;
use url::Url;

/// Lets the network run until `done`, without letting a paused clock move by itself.
pub async fn until(done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(30), "waited too long");
        tokio::task::yield_now().await;
    }
}

/// The pauses that pools on this thread have begun for a busy server, read from their log lines.
/// A line is written just before the pause starts, so the clock may be moved once it is there.
pub struct Waits {
    log: Arc<Mutex<Vec<u8>>>,
    _guard: DefaultGuard,
}

struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Waits {
    pub fn record() -> Self {
        // While there is only one subscriber, tracing asks the thread that is the first to reach a line whether anybody
        // wants it, and keeps the answer for all threads. A test without a log would so silence the line in this one. A
        // second subscriber, for all threads, makes tracing ask every subscriber.
        static OTHERS: Once = Once::new();
        OTHERS.call_once(|| {
            let nowhere = tracing_subscriber::fmt().with_writer(std::io::sink).finish();
            tracing::subscriber::set_global_default(nowhere).unwrap();
        });
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || Log(sink.clone())).finish();
        Self { log, _guard: tracing::subscriber::set_default(subscriber) }
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.log.lock().unwrap().clone()).unwrap()
    }

    pub fn all(&self) -> Vec<Duration> {
        let log = self.text();
        let millis = log.split("wait_ms=").skip(1).filter_map(|rest| rest.split_whitespace().next()?.parse().ok());
        millis.map(Duration::from_millis).collect()
    }
}

pub fn config(name: &str, provider: Provider, url: Url) -> BackendConfig {
    BackendConfig {
        name: name.into(),
        provider,
        base_url: Some(url),
        api_key: None,
        model: "m".into(),
        context_size: 32768,
        max_tokens: 4096,
        reasoning: false,
        images: false,
        allowance: None,
    }
}

pub fn backend(name: &str, provider: Provider, url: Url) -> Arc<NamedBackend> {
    Arc::new(NamedBackend::new(&config(name, provider, url)).unwrap())
}

/// One whose model sees images.
pub fn seeing(name: &str, provider: Provider, url: Url) -> Arc<NamedBackend> {
    Arc::new(NamedBackend::new(&BackendConfig { images: true, ..config(name, provider, url) }).unwrap())
}

/// An image that has been read.
pub fn picture(name: &str) -> ImageRef {
    ImageRef {
        name: name.into(),
        sha256: String::new(),
        workspace_path: Some(format!("inbox/{name}")),
        view: View::Picture(Arc::new(Picture::new("image/png", b"abc"))),
    }
}

/// An address where nothing listens.
pub fn nowhere() -> Url {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/v1", listener.local_addr().unwrap()).parse().unwrap()
}

pub fn message(role: Role, content: &str) -> Message {
    Message {
        id: 1,
        thread_id: 1,
        run_id: 1,
        role,
        content: content.into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
        correction: false,
        images: Vec::new(),
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

pub fn calling(content: &str, ids: &[&str]) -> Message {
    let call = |id: &&str| ToolCall { id: (*id).into(), name: "read_file".into(), arguments: r#"{"path":"a"}"#.into() };
    Message { tool_calls: ids.iter().map(call).collect(), ..message(Role::Assistant, content) }
}

pub fn result(id: &str, content: &str) -> Message {
    Message { call_id: Some(id.into()), ..message(Role::Tool, content) }
}

pub fn tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "A tool.".into(),
        parameters: json!({"type": "object"}),
        read_only: true,
        repeatable: true,
        outside: false,
    }
}
