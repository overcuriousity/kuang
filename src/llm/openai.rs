use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oc_kit::config::Secret;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use url::Url;

use crate::config::BackendConfig;
use crate::error::Error;
use crate::llm::types::{Completion, Finish, LlmError, OnDelta, Request, estimate};
use crate::store::{Message, Role, ToolCall, Usage};

const CONTEXT_TOO_LARGE_PHRASES: [&str; 9] = [
    "context length",
    "too many tokens",
    "maximum context",
    "token limit",
    "content too large",
    "payload too large",
    "context size",
    "exceeds the available context",
    "max_tokens must be at least",
];

const ERROR_BODY_BYTES: usize = 64 * 1024;
const ERROR_LOG_CHARS: usize = 2000;
const ERROR_MESSAGE_CHARS: usize = 200;

#[derive(Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    /// The longest silence once the answer has started to arrive.
    pub idle: Duration,
    pub total: Duration,
}

const TIMEOUTS: Timeouts =
    Timeouts { connect: Duration::from_secs(10), idle: Duration::from_secs(120), total: Duration::from_secs(300) };

pub struct OpenAi {
    client: reqwest::Client,
    url: Url,
    model: String,
    key: Option<Secret>,
    reasoning: bool,
    idle: Duration,
}

impl OpenAi {
    pub fn new(backend: &BackendConfig) -> Result<Self, Error> {
        Self::with_timeouts(backend, TIMEOUTS)
    }

    pub fn with_timeouts(backend: &BackendConfig, timeouts: Timeouts) -> Result<Self, Error> {
        let name = &backend.name;
        let unusable = || Error::Config(format!("Set base_url for the backend {name} to an http or https address."));
        let mut url = backend.base_url.clone().ok_or_else(unusable)?;
        url.path_segments_mut().map_err(|()| unusable())?.pop_if_empty().extend(["chat", "completions"]);

        let key = backend.api_key.as_ref().map(|k| k.expose().trim()).filter(|k| !k.is_empty());
        let mut headers = HeaderMap::new();
        if let Some(key) = key {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
                Error::Config(format!("The api_key of the backend {name} has characters that cannot be sent."))
            })?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.total)
            .build()
            .map_err(|e| Error::Config(format!("Cannot set up the connection for the backend {name}: {e}.")))?;
        Ok(Self {
            client,
            url,
            model: backend.model.clone(),
            key: key.map(Secret::new),
            reasoning: backend.reasoning,
            idle: timeouts.idle,
        })
    }

    pub async fn complete(&self, req: &Request<'_>, on_delta: OnDelta<'_>) -> Result<Completion, LlmError> {
        let response = self.client.post(self.url.clone()).json(&self.body(req)).send().await.map_err(send_error)?;
        if !response.status().is_success() {
            return Err(self.refusal(response).await);
        }
        let answer = self.read(response, on_delta).await?;
        let ending = self.ending(answer.reason.as_deref())?;
        answer.finish(req, ending)
    }

    fn body(&self, req: &Request<'_>) -> Value {
        let system = (!req.system.is_empty()).then(|| json!({"role": "system", "content": req.system}));
        let messages: Vec<Value> = system.into_iter().chain(req.messages.iter().map(wire_message)).collect();
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        let limit = if self.reasoning { "max_completion_tokens" } else { "max_tokens" };
        body[limit] = req.max_tokens.into();
        if !req.tools.is_empty() {
            body["tools"] = req
                .tools
                .iter()
                .map(|t| {
                    json!({"type": "function", "function":
                        {"name": t.name, "description": t.description, "parameters": t.parameters}})
                })
                .collect();
        }
        body
    }

    /// Reads an event stream, or one JSON document from a server that ignores `stream`.
    async fn read(&self, mut response: Response, on_delta: OnDelta<'_>) -> Result<Answer, LlmError> {
        let mut answer = Answer::default();
        let mut buffer = Vec::new();
        let mut is_json = None;
        // A local server may spend minutes on the prompt, so silence counts only once the body has started.
        let mut started = false;
        while !answer.done {
            let next = if started {
                match tokio::time::timeout(self.idle, response.chunk()).await {
                    Ok(next) => next,
                    Err(_) if answer.reason.is_some() => break,
                    Err(_) => return Err(LlmError::TimedOut),
                }
            } else {
                response.chunk().await
            };
            let chunk = match next {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                // Some servers drop the connection instead of ending the response.
                Err(_) if answer.reason.is_some() => break,
                Err(e) if e.is_timeout() => return Err(LlmError::TimedOut),
                Err(_) => return Err(bad("the connection broke off")),
            };
            started |= !chunk.is_empty();
            buffer.extend_from_slice(&chunk);
            if is_json.is_none() {
                is_json = buffer.iter().find(|b| !b.is_ascii_whitespace()).map(|b| *b == b'{');
            }
            if is_json == Some(false) {
                let mut start = 0;
                while let Some(length) = buffer[start..].iter().position(|b| *b == b'\n') {
                    self.line(&buffer[start..start + length], &mut answer, on_delta)?;
                    start += length + 1;
                    if answer.done {
                        break;
                    }
                }
                buffer.drain(..start);
            }
        }
        if is_json == Some(true) {
            let document: Value = serde_json::from_slice(&buffer).map_err(|_| bad("broken JSON"))?;
            self.take(&document, &mut answer, on_delta)?;
            if !answer.has_choice {
                return Err(bad("no choices"));
            }
        } else {
            if !answer.done {
                self.line(&buffer, &mut answer, on_delta)?;
            }
            if !answer.done && answer.reason.is_none() {
                return Err(bad("the answer ended early"));
            }
        }
        Ok(answer)
    }

    fn line(&self, line: &[u8], answer: &mut Answer, on_delta: OnDelta<'_>) -> Result<(), LlmError> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        // llama.cpp reports a failure in the middle of a stream as an `error:` line.
        let (data, is_error) = if let Some(data) = line.strip_prefix(b"data:") {
            (data, false)
        } else if let Some(data) = line.strip_prefix(b"error:") {
            (data, true)
        } else {
            return Ok(());
        };
        let data = data.trim_ascii();
        if data == b"[DONE]" {
            answer.done = true;
        } else if !data.is_empty() {
            let event: Value = serde_json::from_slice(data).map_err(|_| bad("broken JSON"))?;
            if is_error {
                return Err(self.stream_error(event.get("error").unwrap_or(&event)));
            }
            self.take(&event, answer, on_delta)?;
        }
        Ok(())
    }

    fn take(&self, event: &Value, answer: &mut Answer, on_delta: OnDelta<'_>) -> Result<(), LlmError> {
        if let Some(error) = event.get("error").filter(|e| !e.is_null()) {
            return Err(self.stream_error(error));
        }
        answer.take(event, on_delta);
        Ok(())
    }

    fn stream_error(&self, error: &Value) -> LlmError {
        if says_context_too_large(&error.to_string()) {
            return LlmError::ContextTooLarge;
        }
        let message = error.get("message").unwrap_or(error);
        let message = message.as_str().map_or_else(|| message.to_string(), str::to_owned);
        let message = self.quoted(&message);
        LlmError::BadResponse(format!("The model server reported an error: {}.", message.trim_end_matches('.')))
    }

    /// Server text that goes into a sentence: one line, without the key, not too long.
    fn quoted(&self, text: &str) -> String {
        let text = self.without_key(text);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        shortened(&text, ERROR_MESSAGE_CHARS)
    }

    /// Why the answer ended. A reason that is not known may mean that part of it is missing.
    fn ending(&self, reason: Option<&str>) -> Result<Finish, LlmError> {
        let Some(reason) = reason else {
            return Ok(Finish::Stop);
        };
        match reason.to_ascii_lowercase().as_str() {
            "stop" | "eos" | "eos_token" | "stop_sequence" | "end_turn" => Ok(Finish::Stop),
            "tool_calls" | "function_call" | "tool_use" => Ok(Finish::ToolCalls),
            "length" | "max_tokens" | "model_length" => Ok(Finish::Length),
            _ => Err(LlmError::BadResponse(format!(
                "The model server stopped the answer early with the reason {}. Try again.",
                self.quoted(reason)
            ))),
        }
    }

    async fn refusal(&self, mut response: Response) -> LlmError {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
            .map(Duration::from_secs);
        let mut body = Vec::new();
        while body.len() < ERROR_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                _ => break,
            }
        }
        let body = String::from_utf8_lossy(&body);
        // Redact before shortening, so that no part of a key survives the cut.
        let shown = shortened(&self.without_key(&body), ERROR_LOG_CHARS);
        tracing::warn!(status = status.as_u16(), body = %shown, "the model server refused a request");
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => LlmError::Unauthorized,
            StatusCode::TOO_MANY_REQUESTS => LlmError::RateLimited { retry_after },
            StatusCode::PAYLOAD_TOO_LARGE => LlmError::ContextTooLarge,
            StatusCode::BAD_REQUEST if says_context_too_large(&body) => LlmError::ContextTooLarge,
            _ => LlmError::Status(status.as_u16()),
        }
    }

    fn without_key(&self, text: &str) -> String {
        match &self.key {
            Some(key) => text.replace(key.expose(), "[API-KEY-REDACTED]"),
            None => text.to_owned(),
        }
    }
}

fn send_error(e: reqwest::Error) -> LlmError {
    // A connect timeout is both; the server was never reached.
    if e.is_connect() {
        LlmError::Unreachable
    } else if e.is_timeout() {
        LlmError::TimedOut
    } else {
        bad("the connection broke off")
    }
}

fn bad(what: &str) -> LlmError {
    LlmError::BadResponse(format!("The model server's answer could not be read ({what}). Try again."))
}

fn shortened(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn says_context_too_large(text: &str) -> bool {
    let text = text.to_lowercase();
    CONTEXT_TOO_LARGE_PHRASES.iter().any(|p| text.contains(p))
}

fn wire_message(m: &Message) -> Value {
    match m.role {
        Role::User => json!({"role": "user", "content": m.content}),
        Role::Tool => json!({"role": "tool", "tool_call_id": m.call_id, "content": m.content}),
        Role::Assistant => {
            let mut wire = json!({"role": "assistant", "content": m.content});
            if !m.tool_calls.is_empty() {
                wire["tool_calls"] = m.tool_calls.iter().map(wire_call).collect();
            }
            wire
        }
    }
}

fn wire_call(call: &ToolCall) -> Value {
    // llama.cpp parses the arguments of past calls and fails the whole request on broken ones.
    let arguments = if is_json(&call.arguments) { call.arguments.as_str() } else { "{}" };
    json!({"id": call.id, "type": "function", "function": {"name": call.name, "arguments": arguments}})
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok()
}

#[derive(Default)]
struct Answer {
    content: String,
    reasoning: String,
    calls: Vec<PartialCall>,
    by_index: HashMap<u64, usize>,
    reason: Option<String>,
    input: Option<u32>,
    output: Option<u32>,
    has_choice: bool,
    done: bool,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl Answer {
    /// Takes one stream event or a whole response; they differ only in `delta` and `message`.
    fn take(&mut self, event: &Value, on_delta: OnDelta<'_>) {
        let count = |key: &str| event["usage"][key].as_u64().and_then(|n| u32::try_from(n).ok());
        self.input = count("prompt_tokens").or(self.input);
        self.output = count("completion_tokens").or(self.output);

        let Some(choice) = event["choices"].get(0) else {
            return;
        };
        self.has_choice = true;
        if let Some(reason) = choice["finish_reason"].as_str().filter(|r| !r.is_empty()) {
            self.reason = Some(reason.to_owned());
        }
        let part = choice.get("delta").unwrap_or(&choice["message"]);
        if let Some(text) = part["content"].as_str().filter(|t| !t.is_empty()) {
            self.content.push_str(text);
            on_delta(text);
        }
        if let Some(text) = part["reasoning_content"].as_str().or_else(|| part["reasoning"].as_str()) {
            self.reasoning.push_str(text);
        }
        if let Some(entries) = part["tool_calls"].as_array() {
            for (position, entry) in entries.iter().enumerate() {
                self.take_call(entry, position, entries.len());
            }
        }
    }

    fn take_call(&mut self, entry: &Value, position: usize, entries: usize) {
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let id = text(&entry["id"]);
        let name = text(&entry["function"]["name"]);
        let slot = self.slot(entry["index"].as_u64(), id.as_deref(), name.as_deref(), position, entries);
        let call = &mut self.calls[slot];
        if let Some(id) = id.filter(|_| call.id.is_empty()) {
            call.id = id;
        }
        if let Some(name) = name.filter(|_| call.name.is_empty()) {
            call.name = name;
        }
        match &entry["function"]["arguments"] {
            Value::String(part) => call.arguments.push_str(part),
            Value::Null => {}
            whole => call.arguments.push_str(&whole.to_string()),
        }
    }

    /// Finds the call an entry belongs to. Some servers leave out `index`, `id` or both.
    fn slot(
        &mut self,
        index: Option<u64>,
        id: Option<&str>,
        name: Option<&str>,
        position: usize,
        entries: usize,
    ) -> usize {
        let found = if let Some(index) = index {
            self.by_index.get(&index).copied().filter(|&s| {
                let call = &self.calls[s];
                // Another name or another id is another call, even if the index repeats.
                name.is_none_or(|name| {
                    let same_name = call.name.is_empty() || call.name == name;
                    same_name && (call.id.is_empty() || id.is_none_or(|id| id == call.id))
                })
            })
        } else if let Some(s) = id.and_then(|id| self.calls.iter().position(|c| c.id == id)) {
            Some(s)
        } else if let Some(name) = name {
            let last = self.calls.len().checked_sub(1);
            last.filter(|&s| id.is_none() && self.calls[s].name == name && !is_json(&self.calls[s].arguments))
        } else if entries > 1 && position < self.calls.len() {
            Some(position)
        } else {
            self.calls.len().checked_sub(1)
        };
        found.unwrap_or_else(|| {
            self.calls.push(PartialCall::default());
            let new = self.calls.len() - 1;
            if let Some(index) = index {
                self.by_index.insert(index, new);
            }
            new
        })
    }

    fn finish(self, req: &Request<'_>, ending: Finish) -> Result<Completion, LlmError> {
        let input = self.input.unwrap_or_else(|| estimate_input(req));
        let output = self.output.unwrap_or_else(|| {
            let calls = self.calls.iter().map(|c| estimate(&c.name) + estimate(&c.arguments));
            calls.fold(estimate(&self.content) + estimate(&self.reasoning), u32::saturating_add)
        });
        let mut calls: Vec<ToolCall> = Vec::with_capacity(self.calls.len());
        for PartialCall { mut id, name, arguments } in self.calls {
            if name.is_empty() {
                return Err(bad("a tool call without a name"));
            }
            if id.is_empty() || calls.iter().any(|c| c.id == id) {
                id = new_call_id();
            }
            calls.push(ToolCall { id, name, arguments });
        }
        let finish = match ending {
            Finish::Length => Finish::Length,
            _ if !calls.is_empty() => Finish::ToolCalls,
            _ => Finish::Stop,
        };
        Ok(Completion {
            content: self.content,
            reasoning: Some(self.reasoning).filter(|r| !r.is_empty()),
            calls,
            finish,
            usage: Usage { input, output },
        })
    }
}

fn estimate_input(req: &Request<'_>) -> u32 {
    let messages = req.messages.iter().map(|m| {
        let calls = m.tool_calls.iter().map(|c| estimate(&c.name) + estimate(&c.arguments));
        calls.fold(estimate(&m.content), u32::saturating_add)
    });
    let tools =
        req.tools.iter().map(|t| estimate(&t.name) + estimate(&t.description) + estimate(&t.parameters.to_string()));
    messages.chain(tools).fold(estimate(req.system), u32::saturating_add)
}

/// Unique across restarts, because results are matched to calls by id.
fn new_call_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("call_{time:x}_{:x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::Provider;

    #[tokio::test]
    async fn a_server_that_goes_silent_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let backend = BackendConfig {
            name: "local".into(),
            provider: Provider::Openai,
            base_url: Some(format!("http://{address}/v1").parse().unwrap()),
            api_key: None,
            model: "m".into(),
            context_size: 32768,
            max_tokens: 4096,
            reasoning: false,
        };
        let (idle, total) = (Duration::from_millis(50), Duration::from_millis(400));
        let client = OpenAi::with_timeouts(&backend, Timeouts { connect: total, idle, total }).unwrap();
        let request = Request { system: "", messages: &[], tools: &[], max_tokens: 1 };
        let started = std::time::Instant::now();
        let result = client.complete(&request, &mut |_| {}).await;
        assert_eq!(result, Err(LlmError::TimedOut));
        // The idle limit does not apply while nothing has arrived.
        assert!(started.elapsed() >= total);
    }
}
