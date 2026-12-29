//! The Anthropic Messages API.

use std::collections::{HashMap, HashSet};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use crate::config::BackendConfig;
use crate::error::Error;
use crate::llm::http::{Http, Reading, TIMEOUTS, Timeouts, bad, endpoint, field, take_lines};
use crate::llm::types::{
    Completion, Finish, LlmError, OnDelta, Request, completion, estimate, estimate_input, pictures, text_of,
};
use crate::store::{Message, Role, ToolCall, Usage};

const BASE_URL: &str = "https://api.anthropic.com";
const API_VERSION: &str = "2026-10-21";

pub struct Anthropic {
    http: Http,
    model: String,
    images: bool,
}

impl Anthropic {
    pub fn new(backend: &BackendConfig) -> Result<Self, Error> {
        Self::with_timeouts(backend, TIMEOUTS)
    }

    pub fn with_timeouts(backend: &BackendConfig, timeouts: Timeouts) -> Result<Self, Error> {
        let server = format!("the backend {}", backend.name);
        let base = backend.base_url.clone().or_else(|| BASE_URL.parse().ok());
        let url = endpoint(&server, base, &["v1", "messages"])?;
        let version = (HeaderName::from_static("anthropic-version"), HeaderValue::from_static(API_VERSION));
        let api_key = |key: &str| (HeaderName::from_static("x-api-key"), key.to_owned());
        let http =
            Http::new(&server, backend.api_key.as_ref(), url, HeaderMap::from_iter([version]), api_key, timeouts)?;
        Ok(Self { http, model: backend.model.clone(), images: backend.images })
    }

    pub(super) fn host(&self) -> String {
        self.http.host()
    }

    pub(super) async fn reachable(&self) -> bool {
        self.http.reachable(1).await
    }

    /// `refused` says whether the server has refused the schema or the images of this request before.
    pub(super) async fn attempt(
        &self,
        req: &Request<'_>,
        refused: &mut bool,
        on_delta: OnDelta<'_>,
    ) -> Result<Completion, LlmError> {
        let reading = self.http.ask(req, self.images, refused, |req| self.body(req)).await?;
        let answer = self.read(reading, on_delta).await?;
        let ending = self.ending(answer.reason.as_deref())?;
        answer.finish(req, ending)
    }

    fn body(&self, req: &Request<'_>) -> Value {
        let mark = json!({"type": "ephemeral"});
        let mut messages = wire_messages(req.messages, self.images);
        // Without a system prompt it is a question on its own, which no later request begins with.
        if !req.system.is_empty()
            && let Some(block) = messages.last_mut().and_then(last_with_content)
        {
            block["cache_control"] = mark.clone();
        }
        let mut body = json!({
            "model": self.model,
            "max_tokens": req.max_tokens,
            "messages": messages,
            "stream": true,
        });
        if !req.system.is_empty() {
            body["system"] = json!([{"type": "text", "text": req.system, "cache_control": mark}]);
        }
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}))
            .collect();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = mark;
            body["tools"] = tools.into();
        }
        if let Some(schema) = req.schema {
            body["output_config"] = json!({"format": {"type": "json_schema", "schema": schema}});
        }
        body
    }

    async fn read(&self, mut reading: Reading, on_delta: OnDelta<'_>) -> Result<Answer, LlmError> {
        let mut answer = Answer::default();
        let mut buffer = Vec::new();
        while !answer.done && reading.read_into(&mut buffer, answer.reason.is_some()).await? {
            take_lines(&mut buffer, |line| {
                self.line(line, &mut answer, on_delta)?;
                Ok(answer.done)
            })?;
            if !answer.content.is_empty() || !answer.reasoning.is_empty() || !answer.calls.is_empty() {
                reading.answer_started();
            }
        }
        if !answer.done {
            self.line(&buffer, &mut answer, on_delta)?;
        }
        if answer.reason.is_none() {
            return Err(bad("the answer ended early"));
        }
        Ok(answer)
    }

    /// Every event names its type in its data, so the `event:` lines are not needed.
    fn line(&self, line: &[u8], answer: &mut Answer, on_delta: OnDelta<'_>) -> Result<(), LlmError> {
        let Some(data) = field(line, b"data").filter(|data| !data.is_empty()) else {
            return Ok(());
        };
        let event: Value = serde_json::from_slice(data).map_err(|_| bad("broken JSON"))?;
        if event["type"] == "error" {
            return Err(self.failed(&event["error"]));
        }
        answer.take(&event, on_delta);
        Ok(())
    }

    /// An error inside a stream has no status, so its type stands for one.
    fn failed(&self, error: &Value) -> LlmError {
        match error["type"].as_str() {
            Some("overloaded_error") => LlmError::Status(529),
            Some("api_error") => LlmError::Status(500),
            Some("timeout_error") => LlmError::Status(504),
            Some("rate_limit_error") => LlmError::RateLimited { retry_after: None },
            Some("authentication_error" | "permission_error") => LlmError::Unauthorized,
            Some("request_too_large") => LlmError::ContextTooLarge,
            _ => self.http.reported(error),
        }
    }

    fn ending(&self, reason: Option<&str>) -> Result<Finish, LlmError> {
        match reason.unwrap_or_default() {
            "end_turn" | "stop_sequence" => Ok(Finish::Stop),
            "tool_use" => Ok(Finish::ToolCalls),
            // A full context window cuts the answer off just as the token limit does.
            "max_tokens" | "model_context_window_exceeded" => Ok(Finish::Length),
            "refusal" => Err(LlmError::BadResponse(
                "The model declined to answer. Rephrase the request or use another model.".into(),
            )),
            other => Err(self.http.stopped_early(other)),
        }
    }
}

/// The API wants turns that alternate and start and end with the user; tool results are part of the user's turn.
fn wire_messages(messages: &[Message], sees: bool) -> Vec<Value> {
    let mut wire: Vec<(&str, Vec<Value>)> = Vec::new();
    let mut ids = CallIds::default();
    for message in messages {
        let text = Some(text_of(message, sees)).filter(|t| !t.trim().is_empty());
        let text = text.map(|t| json!({"type": "text", "text": t}));
        let (role, blocks): (_, Vec<Value>) = match message.role {
            Role::User => {
                let images = pictures(message).filter(|_| sees).map(|picture| {
                    let source = json!({"type": "base64", "media_type": picture.mime, "data": picture.base64});
                    json!({"type": "image", "source": source})
                });
                // The documentation advises this order.
                ("user", images.chain(text).collect())
            }
            Role::Assistant => {
                ids.open.clear();
                let calls = message.tool_calls.iter().map(|call| tool_use(call, ids.take(&call.id)));
                ("assistant", text.into_iter().chain(calls).collect())
            }
            Role::Tool => {
                let id = ids.answer(message.call_id.as_deref().unwrap_or_default());
                ("user", vec![json!({"type": "tool_result", "tool_use_id": id, "content": message.content})])
            }
        };
        if blocks.is_empty() {
            continue;
        }
        match wire.last_mut() {
            Some((last, content)) if *last == role => content.extend(blocks),
            _ => wire.push((role, blocks)),
        }
    }
    let go_on = || ("user", vec![json!({"type": "text", "text": "Continue."})]);
    if wire.first().is_some_and(|(role, _)| *role != "user") {
        wire.insert(0, go_on());
    }
    // A blank newest message is left out, and the API takes no request that ends with the model's own turn.
    if wire.last().is_some_and(|(role, _)| *role != "user") {
        wire.push(go_on());
    }
    wire.into_iter().map(|(role, content)| json!({"role": role, "content": content})).collect()
}

/// The API refuses a mark on an empty block. The last message has only texts, which are never blank, and tool results.
fn last_with_content(message: &mut Value) -> Option<&mut Value> {
    let blank = |block: &Value| block["content"].as_str().is_some_and(|text| text.trim().is_empty());
    message["content"].as_array_mut()?.iter_mut().rfind(|block| !blank(block))
}

/// The API wants every tool use of a conversation to have its own id. Local servers count from the start
/// in every answer, and two ids may become the same once their refused characters are replaced.
#[derive(Default)]
struct CallIds<'a> {
    used: HashSet<String>,
    /// The calls of the last assistant message that have no result yet, with the id each was sent under.
    open: Vec<(&'a str, String)>,
}

impl<'a> CallIds<'a> {
    fn take(&mut self, id: &'a str) -> String {
        let base = wire_id(id);
        let mut unique = base.clone();
        let mut number = 1;
        while !self.used.insert(unique.clone()) {
            number += 1;
            unique = format!("{base}_{number}");
        }
        self.open.push((id, unique.clone()));
        unique
    }

    fn answer(&mut self, id: &str) -> String {
        match self.open.iter().position(|(open, _)| *open == id) {
            Some(call) => self.open.remove(call).1,
            None => wire_id(id),
        }
    }
}

fn tool_use(call: &ToolCall, id: String) -> Value {
    // The API takes only an object, and a model may have written anything.
    let input = serde_json::from_str::<Value>(&call.arguments).ok().filter(Value::is_object);
    json!({"type": "tool_use", "id": id, "name": call.name, "input": input.unwrap_or_else(|| json!({}))})
}

/// Another backend may have made the id, with characters this API refuses.
fn wire_id(id: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    id.chars().map(|c| if allowed(c) { c } else { '_' }).collect()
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
    done: bool,
}

struct PartialCall {
    id: String,
    name: String,
    /// The input a block starts with; it stands if no pieces follow.
    start: Value,
    arguments: String,
}

impl Answer {
    fn take(&mut self, event: &Value, on_delta: OnDelta<'_>) {
        let index = event["index"].as_u64().unwrap_or_default();
        match event["type"].as_str() {
            Some("message_start") => self.count(&event["message"]["usage"]),
            Some("content_block_start") => {
                let block = &event["content_block"];
                let text = |key: &str| block[key].as_str().unwrap_or_default().to_owned();
                match block["type"].as_str() {
                    Some("text") => {
                        // Separate blocks are separate passages.
                        if !self.content.is_empty() {
                            self.say("\n", on_delta);
                        }
                        self.say(&text("text"), on_delta);
                    }
                    Some("tool_use") => {
                        self.by_index.insert(index, self.calls.len());
                        self.calls.push(PartialCall {
                            id: text("id"),
                            name: text("name"),
                            start: block["input"].clone(),
                            arguments: String::new(),
                        });
                    }
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let delta = &event["delta"];
                if let Some(text) = delta["text"].as_str() {
                    self.say(text, on_delta);
                }
                if let Some(text) = delta["thinking"].as_str() {
                    self.reasoning.push_str(text);
                }
                if let Some(part) = delta["partial_json"].as_str()
                    && let Some(&call) = self.by_index.get(&index)
                {
                    self.calls[call].arguments.push_str(part);
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.reason = Some(reason.to_owned());
                }
                self.count(&event["usage"]);
            }
            Some("message_stop") => self.done = true,
            // New event types may appear at any time.
            _ => {}
        }
    }

    fn say(&mut self, text: &str, on_delta: OnDelta<'_>) {
        if !text.is_empty() {
            self.content.push_str(text);
            on_delta(text);
        }
    }

    /// The counts are running totals; cached input is reported apart from the rest.
    fn count(&mut self, usage: &Value) {
        let count = |key: &str| usage[key].as_u64().and_then(|n| u32::try_from(n).ok());
        if let Some(input) = count("input_tokens") {
            let cached = ["cache_creation_input_tokens", "cache_read_input_tokens"];
            self.input = Some(cached.into_iter().filter_map(count).fold(input, u32::saturating_add));
        }
        self.output = count("output_tokens").or(self.output);
    }

    fn finish(self, req: &Request<'_>, ending: Finish) -> Result<Completion, LlmError> {
        let calls = self.calls.into_iter().map(|PartialCall { id, name, start, mut arguments }| {
            if arguments.is_empty() {
                arguments = if start.is_object() { start.to_string() } else { "{}".into() };
            }
            ToolCall { id, name, arguments }
        });
        let input = self.input.unwrap_or_else(|| estimate_input(req));
        let output = self.output.unwrap_or_else(|| estimate(&self.content));
        completion(self.content, self.reasoning, calls.collect(), ending, Usage { input, output })
    }
}
