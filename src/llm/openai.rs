use std::collections::HashMap;

use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::config::BackendConfig;
use crate::error::Error;
use crate::llm::http::{Http, Reading, TIMEOUTS, Timeouts, bad, bearer, endpoint, field, take_lines};
use crate::llm::types::{
    Completion, Finish, LlmError, OnDelta, Request, completion, estimate, estimate_input, pictures, text_of,
};
use crate::store::{Message, Role, ToolCall, Usage};

pub struct OpenAi {
    http: Http,
    model: String,
    reasoning: bool,
    images: bool,
}

impl OpenAi {
    pub fn new(backend: &BackendConfig) -> Result<Self, Error> {
        Self::with_timeouts(backend, TIMEOUTS)
    }

    pub fn with_timeouts(backend: &BackendConfig, timeouts: Timeouts) -> Result<Self, Error> {
        let server = format!("the backend {}", backend.name);
        let url = endpoint(&server, backend.base_url.clone(), &["chat", "completions"])?;
        let http = Http::new(&server, backend.api_key.as_ref(), url, HeaderMap::new(), bearer, timeouts)?;
        Ok(Self { http, model: backend.model.clone(), reasoning: backend.reasoning, images: backend.images })
    }

    pub(super) fn host(&self) -> String {
        self.http.host()
    }

    pub(super) async fn reachable(&self) -> bool {
        self.http.reachable(2).await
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
        let system = (!req.system.is_empty()).then(|| json!({"role": "system", "content": req.system}));
        let messages: Vec<Value> = system.into_iter().chain(wire_messages(req.messages, self.images)).collect();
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
        if let Some(schema) = req.schema {
            let format = json!({"name": "answer", "strict": true, "schema": schema});
            body["response_format"] = json!({"type": "json_schema", "json_schema": format});
        }
        body
    }

    /// Reads an event stream, or one JSON document from a server that ignores `stream`.
    async fn read(&self, mut reading: Reading, on_delta: OnDelta<'_>) -> Result<Answer, LlmError> {
        let mut answer = Answer::default();
        let mut buffer = Vec::new();
        let mut is_json = None;
        while !answer.done && reading.read_into(&mut buffer, answer.reason.is_some()).await? {
            if is_json.is_none() {
                is_json = buffer.iter().find(|b| !b.is_ascii_whitespace()).map(|b| *b == b'{');
            }
            if is_json == Some(false) {
                take_lines(&mut buffer, |line| {
                    self.line(line, &mut answer, on_delta)?;
                    Ok(answer.done)
                })?;
                if !answer.content.is_empty() || !answer.reasoning.is_empty() || !answer.calls.is_empty() {
                    reading.answer_started();
                }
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
        // llama.cpp reports a failure in the middle of a stream as an `error:` line.
        let (data, is_error) = if let Some(data) = field(line, b"data") {
            (data, false)
        } else if let Some(data) = field(line, b"error") {
            (data, true)
        } else {
            return Ok(());
        };
        if data == b"[DONE]" {
            answer.done = true;
        } else if !data.is_empty() {
            let event: Value = serde_json::from_slice(data).map_err(|_| bad("broken JSON"))?;
            if is_error {
                return Err(self.http.reported(event.get("error").unwrap_or(&event)));
            }
            self.take(&event, answer, on_delta)?;
        }
        Ok(())
    }

    fn take(&self, event: &Value, answer: &mut Answer, on_delta: OnDelta<'_>) -> Result<(), LlmError> {
        if let Some(error) = event.get("error").filter(|e| !e.is_null()) {
            return Err(self.http.reported(error));
        }
        answer.take(event, on_delta);
        Ok(())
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
            _ => Err(self.http.stopped_early(reason)),
        }
    }
}

/// Neighbouring user messages become one, because the chat templates of some models refuse two in a row.
fn wire_messages(messages: &[Message], sees: bool) -> Vec<Value> {
    let same_turn = |a: &Message, b: &Message| a.role == Role::User && b.role == Role::User;
    let turns = messages.chunk_by(same_turn).map(|turn| match turn {
        [message] if message.role != Role::User => wire_message(message),
        turn if sees && turn.iter().any(|m| pictures(m).next().is_some()) => {
            json!({"role": "user", "content": turn.iter().flat_map(parts).collect::<Vec<_>>()})
        }
        turn => {
            let texts: Vec<_> = turn.iter().map(|m| text_of(m, sees)).collect();
            json!({"role": "user", "content": texts.join("\n\n")})
        }
    });
    turns.collect()
}

fn parts(m: &Message) -> Vec<Value> {
    let images = pictures(m).map(|picture| {
        let url = format!("data:{};base64,{}", picture.mime, picture.base64);
        json!({"type": "image_url", "image_url": {"url": url}})
    });
    let text = Some(text_of(m, true)).filter(|text| !text.is_empty()).map(|text| json!({"type": "text", "text": text}));
    images.chain(text).collect()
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
        let calls = self.calls.into_iter().map(|PartialCall { id, name, arguments }| ToolCall { id, name, arguments });
        completion(self.content, self.reasoning, calls.collect(), ending, Usage { input, output })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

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
            images: false,
        };
        let (idle, total) = (Duration::from_millis(50), Duration::from_millis(400));
        let client = OpenAi::with_timeouts(&backend, Timeouts { connect: total, idle, total }).unwrap();
        let request = Request { system: "", messages: &[], tools: &[], max_tokens: 1, schema: None };
        let started = std::time::Instant::now();
        let result = client.attempt(&request, &mut false, &mut |_| {}).await;
        assert_eq!(result, Err(LlmError::TimedOut));
        // The idle limit does not apply while nothing has arrived.
        assert!(started.elapsed() >= total);
    }
}
