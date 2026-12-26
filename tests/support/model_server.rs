use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Response, StatusCode, header};
use futures_util::StreamExt;
use serde_json::{Value, json};
use url::Url;

pub enum Reply {
    Text(String),
    /// Tool calls as (name, arguments).
    Calls(Vec<(String, String)>),
    /// Text that ends because the token limit was reached.
    Truncated(String),
    Empty,
    /// Sent as it is: a JSON body, or an event stream when it starts with `data:`.
    /// With status 429, a body that is a number is also sent as `Retry-After`.
    Status(u16, String),
    /// A text answer that stops after this many bytes.
    Cut(usize),
    /// Waits, then answers with text.
    Slow(Duration),
}

#[derive(Default)]
struct Inner {
    replies: VecDeque<Reply>,
    requests: Vec<Value>,
    calls: u32,
}

pub struct ModelServer {
    url: Url,
    inner: Arc<Mutex<Inner>>,
}

impl ModelServer {
    pub async fn start() -> Self {
        let inner = Arc::new(Mutex::new(Inner::default()));
        let app = Router::new().fallback(answer).with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap()).parse().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, inner }
    }

    pub fn url(&self) -> Url {
        self.url.clone()
    }

    pub fn reply(&self, r: Reply) {
        self.inner.lock().unwrap().replies.push_back(r);
    }

    pub fn requests(&self) -> Vec<Value> {
        self.inner.lock().unwrap().requests.clone()
    }
}

async fn answer(State(inner): State<Arc<Mutex<Inner>>>, body: Bytes) -> Response<Body> {
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let usage = request["stream_options"]["include_usage"] == json!(true);
    let (reply, first_call) = {
        let mut inner = inner.lock().unwrap();
        inner.requests.push(request);
        let reply = inner.replies.pop_front();
        let first_call = inner.calls;
        if let Some(Reply::Calls(calls)) = &reply {
            inner.calls += calls.len() as u32;
        }
        (reply, first_call)
    };
    match reply {
        None => respond(500, "application/json", br#"{"error":"no reply queued"}"#.to_vec()),
        Some(Reply::Text(text)) => stream(text_events(&text, "stop", usage)),
        Some(Reply::Truncated(text)) => stream(text_events(&text, "length", usage)),
        Some(Reply::Empty) => stream(text_events("", "stop", usage)),
        Some(Reply::Calls(calls)) => stream(call_events(&calls, first_call, usage)),
        Some(Reply::Cut(after)) => {
            let mut body = text_events("This answer is cut off before it ends.", "stop", usage);
            body.truncate(after);
            stream(body)
        }
        Some(Reply::Slow(wait)) => {
            tokio::time::sleep(wait).await;
            stream(text_events("ok", "stop", usage))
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

fn stream(body: Vec<u8>) -> Response<Body> {
    respond(200, "text/event-stream", body)
}

/// The body goes out in small pieces, so that events and characters are split.
fn respond(status: u16, kind: &str, body: Vec<u8>) -> Response<Body> {
    let pieces: Vec<Bytes> = body.chunks(7).map(Bytes::copy_from_slice).collect();
    let pieces = futures_util::stream::iter(pieces).then(|piece| async {
        tokio::task::yield_now().await;
        Ok::<_, Infallible>(piece)
    });
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_TYPE, kind)
        .body(Body::from_stream(pieces))
        .unwrap()
}

fn pieces(text: &str) -> Vec<String> {
    text.chars().collect::<Vec<_>>().chunks(5).map(|c| c.iter().collect()).collect()
}

fn delta(delta: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

fn finish(mut events: Vec<Value>, reason: &str, usage: bool) -> Vec<u8> {
    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}));
    if usage {
        events.push(json!({"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 7}}));
    }
    let mut body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    body.into_bytes()
}

fn text_events(text: &str, reason: &str, usage: bool) -> Vec<u8> {
    let events = pieces(text).into_iter().map(|p| delta(json!({"content": p}))).collect();
    finish(events, reason, usage)
}

fn call_events(calls: &[(String, String)], first: u32, usage: bool) -> Vec<u8> {
    let mut events = Vec::new();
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
