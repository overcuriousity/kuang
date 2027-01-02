//! What every backend shares: the connection, refusals, the event stream and the sentences for the user.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use oc_kit::config::Secret;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::multipart::Form;
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::Value;
use url::Url;

use crate::error::Error;
use crate::llm::types::{LlmError, Request, Tries, has_pictures, without_images};

const CONTEXT_TOO_LARGE_PHRASES: [&str; 11] = [
    "context length",
    "too many tokens",
    "maximum context",
    "token limit",
    "content too large",
    "payload too large",
    "context size",
    "exceeds the available context",
    "max_tokens must be at least",
    "prompt is too long",
    "context limit",
];

/// Of an image that the server would not take.
const REFUSED_IMAGE: &str = "this model server has refused it";

const PROBE: Duration = Duration::from_secs(2);
const ERROR_BODY_BYTES: usize = 64 * 1024;
const ERROR_MESSAGE_CHARS: usize = 200;

/// How many requests may be sent in all. Every backend that has the same one shares it.
#[derive(Debug)]
pub struct Allowance {
    most: u64,
    used: AtomicU64,
    was_exceeded: AtomicBool,
}

impl Allowance {
    pub fn new(most: u64) -> Self {
        Self { most, used: AtomicU64::new(0), was_exceeded: AtomicBool::new(false) }
    }

    pub fn most(&self) -> u64 {
        self.most
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Why there are no more, once one was wanted that was not allowed.
    pub fn exceeded(&self) -> Option<String> {
        self.was_exceeded.load(Ordering::Relaxed).then(|| self.sentence())
    }

    fn sentence(&self) -> String {
        format!("All {} requests are used up.", self.most)
    }

    fn take(&self) -> Result<(), LlmError> {
        let next = |used: u64| (used < self.most).then_some(used + 1);
        if self.used.try_update(Ordering::Relaxed, Ordering::Relaxed, next).is_ok() {
            return Ok(());
        }
        self.was_exceeded.store(true, Ordering::Relaxed);
        Err(LlmError::BadResponse(self.sentence()))
    }
}

#[derive(Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    /// The longest silence once content of the answer has arrived.
    pub idle: Duration,
    pub total: Duration,
}

pub(super) const TIMEOUTS: Timeouts =
    Timeouts { connect: Duration::from_secs(10), idle: Duration::from_secs(120), total: Duration::from_secs(300) };

/// The address requests go to: `base` followed by `path`. `server` is what errors call it.
pub(crate) fn endpoint(server: &str, base: Option<Url>, path: &[&str]) -> Result<Url, Error> {
    let unusable = || Error::Config(format!("Set base_url for {server} to an http or https address."));
    let mut url = base.ok_or_else(unusable)?;
    // Such addresses are often given with the version, so it is not added a second time.
    let versioned = path.first() == Some(&"v1")
        && url.path_segments().and_then(|mut segments| segments.rfind(|s| !s.is_empty())) == Some("v1");
    url.path_segments_mut().map_err(|()| unusable())?.pop_if_empty().extend(&path[usize::from(versioned)..]);
    Ok(url)
}

/// The header most servers take a key in.
pub(crate) fn bearer(key: &str) -> (HeaderName, String) {
    (AUTHORIZATION, format!("Bearer {key}"))
}

pub(crate) struct Http {
    client: reqwest::Client,
    url: Url,
    key: Option<Secret>,
    idle: Duration,
    refuses_schemas: AtomicBool,
    logs_reasons: bool,
    logs_refusals: bool,
    allowance: Option<Arc<Allowance>>,
}

impl Http {
    /// `server` is what errors call it; `key_header` says how this kind of server wants to be given the key.
    pub(crate) fn new(
        server: &str,
        key: Option<&Secret>,
        url: Url,
        mut headers: HeaderMap,
        key_header: impl FnOnce(&str) -> (HeaderName, String),
        timeouts: Timeouts,
    ) -> Result<Self, Error> {
        let key = key.map(|k| k.expose().trim()).filter(|k| !k.is_empty());
        if let Some(key) = key {
            let (header, value) = key_header(key);
            let mut value = HeaderValue::from_str(&value)
                .map_err(|_| Error::Config(format!("The api_key of {server} has characters that cannot be sent.")))?;
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            // A server or proxy that compresses an event stream tends to hold its events back.
            .no_gzip()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.total)
            .build()
            .map_err(|e| Error::Config(format!("Cannot set up the connection for {server}: {e}.")))?;
        Ok(Self {
            client,
            url,
            key: key.map(Secret::new),
            idle: timeouts.idle,
            refuses_schemas: AtomicBool::new(false),
            logs_reasons: true,
            logs_refusals: true,
            allowance: None,
        })
    }

    /// The server's own words about a refusal, which can repeat what it was sent, stay out of the log.
    pub(super) fn without_reasons(self) -> Self {
        Self { logs_reasons: false, ..self }
    }

    /// The caller logs what fails, because it knows whether that is new.
    pub(crate) fn silent(self) -> Self {
        Self { logs_refusals: false, ..self }
    }

    pub(super) fn within(self, allowance: Option<Arc<Allowance>>) -> Self {
        Self { allowance, ..self }
    }

    /// The host and port, as a person would name the server.
    pub(crate) fn host(&self) -> String {
        let host = self.url.host_str().unwrap_or_default();
        match self.url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }

    /// Asks for the list of models, which is where the last `segments` of the address are. Any answer will do.
    pub(super) async fn reachable(&self, segments: usize) -> bool {
        let mut url = self.url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            for _ in 0..segments {
                path.pop();
            }
            path.push("models");
        }
        self.client.get(url).timeout(PROBE).send().await.is_ok()
    }

    pub(crate) async fn post(&self, body: &Value) -> Result<Reading, LlmError> {
        self.post_with_status(body).await.map_err(|(error, _)| error)
    }

    /// An error comes with the status, if there was an answer.
    async fn post_with_status(&self, body: &Value) -> Result<Reading, (LlmError, Option<StatusCode>)> {
        if let Some(allowance) = &self.allowance {
            allowance.take().map_err(|error| (error, None))?;
        }
        self.send(self.client.post(self.url.clone()).json(body)).await
    }

    /// `limit` takes the place of the one for every other request.
    pub(super) async fn post_form(&self, form: Form, limit: Duration) -> Result<Reading, LlmError> {
        let request = self.client.post(self.url.clone()).multipart(form).timeout(limit);
        self.send(request).await.map_err(|(error, _)| error)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Reading, (LlmError, Option<StatusCode>)> {
        let response = request.send().await.map_err(|error| (send_error(error), None))?;
        let status = response.status();
        if !status.is_success() {
            return Err((self.refusal(response).await, Some(status)));
        }
        Ok(Reading { response, idle: self.idle, answering: false })
    }

    /// Posts the body that `body` makes of a request, without the schema for a server that has refused one before.
    /// `tries` is kept by the caller for as long as it asks the same again. If it `sees` images, a request with some
    /// is made once more without them when the server has refused it.
    pub(super) async fn ask(
        &self,
        req: &Request<'_>,
        sees: bool,
        tries: &mut Tries,
        body: impl Fn(&Request<'_>) -> Value,
    ) -> Result<Reading, LlmError> {
        if sees && has_pictures(req.messages) {
            return self.ask_with_images(req, tries, body).await;
        }
        let plain = Request { schema: None, ..*req };
        if req.schema.is_none() || self.refuses_schemas.load(Ordering::Relaxed) {
            return self.post(&body(&plain)).await;
        }
        if !tries.refused {
            match self.post(&body(req)).await {
                Err(LlmError::Status(400 | 422)) => tries.refused = true,
                answered => return answered,
            }
        }
        let reading = self.post(&body(&plain)).await?;
        // Only now is it known that the schema was the reason.
        self.refuses_schemas.store(true, Ordering::Relaxed);
        tracing::warn!(host = self.host(), "the model server takes no schemas; it is asked without them from now on");
        Ok(reading)
    }

    /// No request has both images and a schema. The next one has its images again, because it may have been one of them.
    async fn ask_with_images(
        &self,
        req: &Request<'_>,
        tries: &mut Tries,
        body: impl Fn(&Request<'_>) -> Value,
    ) -> Result<Reading, LlmError> {
        if !tries.refused {
            match self.post_with_status(&body(req)).await {
                // Whether the images are what makes it too large shows without them.
                Err((LlmError::ContextTooLarge, Some(StatusCode::PAYLOAD_TOO_LARGE)))
                | Err((LlmError::Status(400 | 415 | 422), _)) => tries.refused = true,
                // Some servers whose model has no eyes say this, which can also mean anything else.
                Err((LlmError::Status(404 | 500), _)) if !tries.others_see => tries.refused = true,
                answered => return answered.map_err(|(error, _)| error),
            }
            tracing::warn!(host = self.host(), "the model server refused the images; it is asked again without them");
        }
        let mut messages = req.messages.to_vec();
        without_images(&mut messages, REFUSED_IMAGE);
        self.post(&body(&Request { messages: &messages, ..*req })).await
    }

    /// An error object that arrived inside an answer.
    pub(super) fn reported(&self, error: &Value) -> LlmError {
        if says_context_too_large(&error.to_string()) {
            return LlmError::ContextTooLarge;
        }
        let message = error.get("message").unwrap_or(error);
        let message = message.as_str().map_or_else(|| message.to_string(), str::to_owned);
        let message = self.quoted(&message);
        LlmError::BadResponse(format!("The model server reported an error: {}.", message.trim_end_matches('.')))
    }

    pub(super) fn stopped_early(&self, reason: &str) -> LlmError {
        LlmError::BadResponse(format!(
            "The model server stopped the answer early with the reason {}. Try again.",
            self.quoted(reason)
        ))
    }

    /// Server text that goes into a sentence: one line, without the key, not too long.
    fn quoted(&self, text: &str) -> String {
        // Before the cut, so that no part of a key survives it.
        let text = self.without_key(text);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        shortened(&text, ERROR_MESSAGE_CHARS)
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
        // Not the whole body, because some servers repeat the request in it.
        let (kind, reason) = self.named_error(&body);
        let reason = reason.filter(|_| self.logs_reasons);
        if self.logs_refusals {
            tracing::warn!(
                host = self.host(),
                status = status.as_u16(),
                kind,
                reason,
                "the model server refused a request"
            );
        }
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => LlmError::Unauthorized,
            StatusCode::TOO_MANY_REQUESTS => LlmError::RateLimited { retry_after },
            StatusCode::PAYLOAD_TOO_LARGE => LlmError::ContextTooLarge,
            StatusCode::BAD_REQUEST if says_context_too_large(&body) => LlmError::ContextTooLarge,
            _ => LlmError::Status(status.as_u16()),
        }
    }

    /// The type and the message of an error, as far as the body has them where servers usually put them.
    fn named_error(&self, body: &str) -> (Option<String>, Option<String>) {
        let body: Value = serde_json::from_str(body).unwrap_or_default();
        let error = body.get("error").unwrap_or(&body);
        let text = |value: &Value| value.as_str().map(|text| self.quoted(text));
        (text(&error["type"]), text(&error["message"]).or_else(|| text(error)))
    }

    fn without_key(&self, text: &str) -> String {
        match &self.key {
            Some(key) => text.replace(key.expose(), "[API-KEY-REDACTED]"),
            None => text.to_owned(),
        }
    }
}

/// The body of an answer as it arrives.
pub(crate) struct Reading {
    response: Response,
    idle: Duration,
    answering: bool,
}

impl Reading {
    /// Text, reasoning or a tool call has arrived: from here on a silence is a failure.
    pub(super) fn answer_started(&mut self) {
        self.answering = true;
    }

    /// Appends what arrives next to `buffer`; `false` when nothing more will come.
    /// `complete` says that the answer already has its ending, so a lost connection costs nothing.
    pub(crate) async fn read_into(&mut self, buffer: &mut Vec<u8>, complete: bool) -> Result<bool, LlmError> {
        // A server may spend minutes on the prompt after its opening events, so only the total applies until then.
        let next = if self.answering {
            match tokio::time::timeout(self.idle, self.response.chunk()).await {
                Ok(next) => next,
                Err(_) if complete => return Ok(false),
                Err(_) => return Err(LlmError::TimedOut),
            }
        } else {
            self.response.chunk().await
        };
        match next {
            Ok(Some(chunk)) => {
                buffer.extend_from_slice(&chunk);
                Ok(true)
            }
            Ok(None) => Ok(false),
            // Some servers drop the connection instead of ending the response.
            Err(_) if complete => Ok(false),
            Err(e) if e.is_timeout() => Err(LlmError::TimedOut),
            Err(_) => Err(broken_off()),
        }
    }
}

/// Hands every whole line in `buffer` to `line` and removes it, until `line` answers that the stream has ended.
pub(super) fn take_lines(
    buffer: &mut Vec<u8>,
    mut line: impl FnMut(&[u8]) -> Result<bool, LlmError>,
) -> Result<(), LlmError> {
    let mut start = 0;
    while let Some(length) = buffer[start..].iter().position(|b| *b == b'\n') {
        let done = line(&buffer[start..start + length])?;
        start += length + 1;
        if done {
            break;
        }
    }
    buffer.drain(..start);
    Ok(())
}

/// The value of a `name:` line of an event stream.
pub(super) fn field<'a>(line: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    Some(line.strip_prefix(name)?.strip_prefix(b":")?.trim_ascii())
}

fn send_error(e: reqwest::Error) -> LlmError {
    // A connect timeout is both; the server was never reached.
    if e.is_connect() {
        LlmError::Unreachable
    } else if e.is_timeout() {
        LlmError::TimedOut
    } else {
        broken_off()
    }
}

/// Unlike an answer that has arrived and cannot be used, this may go better the next time.
pub(super) fn broken_off() -> LlmError {
    bad("the connection broke off")
}

pub(crate) fn bad(what: &str) -> LlmError {
    LlmError::BadResponse(format!("The model server's answer could not be read ({what}). Try again."))
}

fn shortened(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn says_context_too_large(text: &str) -> bool {
    let text = text.to_lowercase();
    CONTEXT_TOO_LARGE_PHRASES.iter().any(|p| text.contains(p))
}
