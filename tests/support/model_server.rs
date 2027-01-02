use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Response, StatusCode, Uri, header};
use axum::serve::ListenerExt;
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

pub enum Reply {
    Text(String),
    /// Text before the calls, if any, and the calls as (name, arguments).
    Calls(Option<String>, Vec<(String, String)>),
    /// Text that ends because the token limit was reached.
    Truncated(String),
    Empty,
    /// Sent as it is: a JSON body, or an event stream when it starts with `data:`.
    /// With status 429, a body that is a number is also sent as `Retry-After`.
    Status(u16, String),
    /// A text answer whose connection breaks after this many bytes, at the latest before `[DONE]`.
    Cut(usize),
    /// Sends the headers, waits, then answers with text.
    Slow(Duration),
    /// Sends the headers, then answers with the text once the token is cancelled.
    Once(CancellationToken, String),
    /// As `Once`, for calls as in `Calls`.
    CallsOnce(CancellationToken, Vec<(String, String)>),
    /// Sends what comes before any content of a text answer, goes silent, then finishes it.
    Hold(Duration),
    /// Sends the first content of a text answer, goes silent, then finishes it.
    Stall(Duration),
    /// Sends a space after each such pause, without end.
    Drip(Duration),
}

/// What to answer to a request, and after how long.
pub type Script = fn(&Value) -> (Duration, Reply);
type Answering = dyn Fn(&Value) -> (Duration, Reply) + Send + Sync;

const DONE: &str = "data: [DONE]\n\n";

#[derive(Default)]
struct Inner {
    replies: VecDeque<Reply>,
    /// For requests that find no reply in the queue.
    script: Option<Arc<Answering>>,
    refused: usize,
    requests: Vec<Value>,
    texts: Vec<String>,
    seen: Vec<(String, HeaderMap)>,
    calls: u32,
    /// Speaks the Anthropic Messages API instead of Chat Completions.
    anthropic: bool,
    /// Requests whose answer has not begun, and the most there ever were.
    open: usize,
    most_open: usize,
}

/// A request until its answer begins, which is before the client can have made another one because of it.
struct Open(Arc<Mutex<Inner>>);

impl Open {
    fn new(inner: &Arc<Mutex<Inner>>) -> Self {
        let mut counts = inner.lock().unwrap();
        counts.open += 1;
        counts.most_open = counts.most_open.max(counts.open);
        Self(inner.clone())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.lock().unwrap().open -= 1;
    }
}

pub struct ModelServer {
    url: Url,
    inner: Arc<Mutex<Inner>>,
}

impl ModelServer {
    pub async fn start() -> Self {
        Self::serve(false, "/v1").await
    }

    pub async fn anthropic() -> Self {
        Self::serve(true, "").await
    }

    async fn serve(anthropic: bool, base: &str) -> Self {
        let inner = Arc::new(Mutex::new(Inner { anthropic, ..Inner::default() }));
        let app = Router::new().fallback(answer).with_state(inner.clone());
        // Not where the tests start Kuang itself: until that listens on the port that was chosen for it, this server
        // could be given the same one, and would then be asked in its place.
        let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
        let url = format!("http://{}{base}", listener.local_addr().unwrap()).parse().unwrap();
        // Otherwise each answer waits about 40 ms for the client to confirm its headers.
        let listener = listener.tap_io(|tcp| tcp.set_nodelay(true).unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, inner }
    }

    pub fn url(&self) -> Url {
        self.url.clone()
    }

    pub fn reply(&self, r: Reply) {
        self.inner.lock().unwrap().replies.push_back(r);
    }

    /// For requests that can come more than once or in any order.
    pub fn follow(&self, script: Script) {
        self.follow_with(script);
    }

    /// As [`ModelServer::follow`], for a script that needs more than the request.
    pub fn follow_with(&self, script: impl Fn(&Value) -> (Duration, Reply) + Send + Sync + 'static) {
        self.inner.lock().unwrap().script = Some(Arc::new(script));
    }

    /// How many requests had a history that no model server takes.
    pub fn refused(&self) -> usize {
        self.inner.lock().unwrap().refused
    }

    /// Forgets the replies that nothing has asked for.
    pub fn clear(&self) {
        self.inner.lock().unwrap().replies.clear();
    }

    pub fn requests(&self) -> Vec<Value> {
        self.inner.lock().unwrap().requests.clone()
    }

    /// The requests as they came.
    pub fn texts(&self) -> Vec<String> {
        self.inner.lock().unwrap().texts.clone()
    }

    /// The largest number of requests that waited for their answer at the same time.
    pub fn most_at_once(&self) -> usize {
        self.inner.lock().unwrap().most_open
    }

    /// The path and headers of every request.
    pub fn seen(&self) -> Vec<(String, HeaderMap)> {
        self.inner.lock().unwrap().seen.clone()
    }
}

async fn answer(State(inner): State<Arc<Mutex<Inner>>>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response<Body> {
    if body.is_empty() {
        // Whether the server is there, which takes none of the replies.
        inner.lock().unwrap().seen.push((uri.path().to_owned(), headers));
        return respond(200, "application/json", br#"{"data":[]}"#.to_vec());
    }
    let open = Open::new(&inner);
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let usage = request["stream_options"]["include_usage"] == json!(true);
    let (wait, reply, first_call, anthropic) = {
        let mut inner = inner.lock().unwrap();
        let anthropic = inner.anthropic;
        let broken = if anthropic { broken_blocks(&request) } else { broken_history(&request) };
        let scripted = inner.script.as_ref().filter(|_| inner.replies.is_empty()).map(|script| script(&request));
        inner.requests.push(request);
        inner.texts.push(String::from_utf8_lossy(&body).into_owned());
        inner.seen.push((uri.path().to_owned(), headers));
        if let Some(why) = broken {
            inner.refused += 1;
            let body = json!({"error": {"message": why}}).to_string();
            return respond(400, "application/json", body.into_bytes());
        }
        let (wait, reply) = match scripted {
            Some((wait, reply)) => (wait, Some(reply)),
            None => (Duration::ZERO, inner.replies.pop_front()),
        };
        let first_call = inner.calls;
        if let Some(Reply::Calls(_, calls) | Reply::CallsOnce(_, calls)) = &reply {
            inner.calls += calls.len() as u32;
        }
        (wait, reply, first_call, anthropic)
    };
    tokio::time::sleep(wait).await;
    let text_events = |text: &str, reason: &str, usage: bool| {
        if anthropic { message_events(Some(text), &[], 0, reason) } else { text_events(text, reason, usage) }
    };
    match reply {
        None => respond(500, "application/json", br#"{"error":"no reply queued"}"#.to_vec()),
        Some(Reply::Text(text)) => stream(text_events(&text, "stop", usage)),
        Some(Reply::Truncated(text)) => stream(text_events(&text, "length", usage)),
        Some(Reply::Empty) => stream(text_events("", "stop", usage)),
        Some(Reply::Calls(text, calls)) => stream(if anthropic {
            message_events(text.as_deref(), &calls, first_call, "tool_calls")
        } else {
            call_events(text.as_deref(), &calls, first_call, usage)
        }),
        Some(Reply::Cut(after)) => {
            let mut body = text_events("This answer is cut off before it ends.", "stop", usage);
            body.truncate(after.min(body.len() - DONE.len()));
            broken_off(body)
        }
        Some(Reply::Slow(wait)) => paused(text_events("ok", "stop", usage), 0, async move {
            tokio::time::sleep(wait).await;
            drop(open);
        }),
        Some(Reply::Once(go, text)) => paused(text_events(&text, "stop", usage), 0, async move {
            go.cancelled().await;
            drop(open);
        }),
        Some(Reply::CallsOnce(go, calls)) => {
            let body = if anthropic {
                message_events(None, &calls, first_call, "tool_calls")
            } else {
                call_events(None, &calls, first_call, usage)
            };
            paused(body, 0, async move {
                go.cancelled().await;
                drop(open);
            })
        }
        // The Messages API opens with `message_start`, `ping` and an empty block, Chat Completions with a role.
        Some(Reply::Hold(wait)) => {
            let body = text_events("ok", "stop", usage);
            let at = events_end(&body, if anthropic { 3 } else { 1 });
            paused(body, at, tokio::time::sleep(wait))
        }
        Some(Reply::Stall(wait)) => {
            let body = text_events("ok", "stop", usage);
            let at = events_end(&body, if anthropic { 4 } else { 2 });
            paused(body, at, tokio::time::sleep(wait))
        }
        Some(Reply::Drip(pause)) => {
            let drops = futures_util::stream::repeat(()).then(move |()| async move {
                tokio::time::sleep(pause).await;
                Ok::<_, std::io::Error>(Bytes::from_static(b" "))
            });
            response(200, "application/json", Body::from_stream(drops))
        }
        Some(Reply::Status(status, body)) => {
            let kind = if body.starts_with("data:") { "text/event-stream" } else { "application/json" };
            let retry = (status == 429 && body.parse::<u64>().is_ok()).then(|| body.clone());
            let mut res = respond(status, kind, body.into_bytes());
            if let Some(seconds) = retry {
                res.headers_mut().insert(header::RETRY_AFTER, seconds.parse().unwrap());
            }
            res
        }
    }
}

/// What a real server refuses: a call without its result directly after it, a result without a call, or, with the chat
/// templates of some models, two user messages in a row.
fn broken_history(request: &Value) -> Option<&'static str> {
    if request["messages"].as_array()?.windows(2).any(|w| w[0]["role"] == "user" && w[1]["role"] == "user") {
        return Some("two neighbouring messages are from the user");
    }
    let mut open: Vec<&Value> = Vec::new();
    for message in request["messages"].as_array()? {
        if message["role"] == "tool" {
            let Some(call) = open.iter().position(|id| **id == message["tool_call_id"]) else {
                return Some("a tool message has no matching call");
            };
            open.remove(call);
        } else if !open.is_empty() {
            break;
        } else if let Some(calls) = message["tool_calls"].as_array() {
            open = calls.iter().map(|c| &c["id"]).collect();
        }
    }
    (!open.is_empty()).then_some("a tool call has no result")
}

/// What the Messages API refuses: two neighbours of one role, or a tool use without its result next.
fn broken_blocks(request: &Value) -> Option<&'static str> {
    let messages = request["messages"].as_array()?;
    if messages.first().is_some_and(|m| m["role"] != "user") {
        return Some("the first message is not from the user");
    }
    if messages.windows(2).any(|w| w[0]["role"] == w[1]["role"]) {
        return Some("two neighbouring messages have the same role");
    }
    let ids = |m: &Value, kind: &str, key: &str| -> Vec<String> {
        let blocks = m["content"].as_array().into_iter().flatten();
        blocks.filter(|b| b["type"] == kind).filter_map(|b| b[key].as_str().map(str::to_owned)).collect()
    };
    let mut open: Vec<String> = Vec::new();
    let mut used = std::collections::HashSet::new();
    for message in messages {
        if !ids(message, "tool_use", "id").into_iter().all(|id| used.insert(id)) {
            return Some("two tool uses have the same id");
        }
        let mut results = ids(message, "tool_result", "tool_use_id");
        results.sort();
        open.sort();
        if results != open {
            return Some("tool results do not match the tool uses before them");
        }
        open = ids(message, "tool_use", "id");
    }
    (!open.is_empty()).then_some("a tool use has no result")
}

/// An answer as the Messages API streams it; `reason` uses the Chat Completions words.
fn message_events(text: Option<&str>, calls: &[(String, String)], first: u32, reason: &str) -> Vec<u8> {
    let reason = match reason {
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        _ => "end_turn",
    };
    let usage = json!({"input_tokens": 5, "cache_creation_input_tokens": 2,
        "cache_read_input_tokens": 4, "output_tokens": 1});
    let mut events = vec![json!({"type": "message_start", "message": {"content": [], "usage": usage}})];
    events.push(json!({"type": "ping"}));
    let mut index = 0;
    let mut block = |start: Value, deltas: Vec<Value>| {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
        for delta in deltas {
            events.push(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
        index += 1;
    };
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        let deltas = pieces(text).into_iter().map(|p| json!({"type": "text_delta", "text": p})).collect();
        block(json!({"type": "text", "text": ""}), deltas);
    }
    for (number, (name, arguments)) in calls.iter().enumerate() {
        let id = format!("toolu_{}", first + number as u32);
        let parts = pieces(arguments).into_iter();
        let deltas = parts.map(|p| json!({"type": "input_json_delta", "partial_json": p})).collect();
        block(json!({"type": "tool_use", "id": id, "name": name, "input": {}}), deltas);
    }
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 7}}));
    events.push(json!({"type": "message_stop"}));
    let line = |e: &Value| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or_default());
    events.iter().map(line).collect::<String>().into_bytes()
}

fn stream(body: Vec<u8>) -> Response<Body> {
    respond(200, "text/event-stream", body)
}

/// The body goes out in small pieces, so that events and characters are split.
fn split(body: &[u8]) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + use<> {
    let pieces: Vec<Bytes> = body.chunks(7).map(Bytes::copy_from_slice).collect();
    futures_util::stream::iter(pieces).then(|piece| async {
        tokio::task::yield_now().await;
        Ok(piece)
    })
}

fn respond(status: u16, kind: &str, body: Vec<u8>) -> Response<Body> {
    response(status, kind, Body::from_stream(split(&body)))
}

fn response(status: u16, kind: &str, body: Body) -> Response<Body> {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_TYPE, kind)
        .body(body)
        .unwrap()
}

/// Sends the bytes and then drops the connection without ending the response.
fn broken_off(body: Vec<u8>) -> Response<Body> {
    let failure = futures_util::stream::once(async {
        // Lets the bytes leave before the connection goes.
        tokio::time::sleep(Duration::from_millis(20)).await;
        Err(std::io::Error::other("cut"))
    });
    response(200, "text/event-stream", Body::from_stream(split(&body).chain(failure)))
}

/// How many bytes the first `count` events take.
fn events_end(body: &[u8], count: usize) -> usize {
    let mut ends = body.windows(2).enumerate().filter(|(_, pair)| pair == b"\n\n");
    ends.nth(count - 1).map_or(body.len(), |(start, _)| start + 2)
}

/// Waits after the first `at` bytes of the body.
fn paused(body: Vec<u8>, at: usize, wait: impl Future<Output = ()> + Send + 'static) -> Response<Body> {
    let rest = split(&body[at..]);
    let pause = futures_util::stream::once(wait).filter_map(|()| async { None });
    response(200, "text/event-stream", Body::from_stream(split(&body[..at]).chain(pause).chain(rest)))
}

fn pieces(text: &str) -> Vec<String> {
    text.chars().collect::<Vec<_>>().chunks(5).map(|c| c.iter().collect()).collect()
}

fn delta(delta: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

fn finish(mut events: Vec<Value>, reason: &str, usage: bool) -> Vec<u8> {
    events.insert(0, delta(json!({"role": "assistant", "content": null})));
    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}));
    if usage {
        events.push(json!({"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 7}}));
    }
    let mut body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    body.push_str(DONE);
    body.into_bytes()
}

fn text_events(text: &str, reason: &str, usage: bool) -> Vec<u8> {
    let events = pieces(text).into_iter().map(|p| delta(json!({"content": p}))).collect();
    finish(events, reason, usage)
}

fn call_events(text: Option<&str>, calls: &[(String, String)], first: u32, usage: bool) -> Vec<u8> {
    let mut events: Vec<Value> = pieces(text.unwrap_or("")).into_iter().map(|p| delta(json!({"content": p}))).collect();
    for (index, (name, arguments)) in calls.iter().enumerate() {
        let id = format!("call_{}", first + index as u32);
        let start = json!({"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": ""}});
        events.push(delta(json!({"tool_calls": [start]})));
        for p in pieces(arguments) {
            events.push(delta(json!({"tool_calls": [{"index": index, "function": {"arguments": p}}]})));
        }
    }
    finish(events, "tool_calls", usage)
}
