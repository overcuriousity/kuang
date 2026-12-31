//! Requests to the server, and what the client reads of the answers. The wire is described by the server's
//! /api/v1/openapi.json. Unknown fields, events and states are skipped, because the server may be newer.

use std::time::{Duration, Instant};

use percent_encoding::percent_decode_str;
use reqwest::header::{AUTHORIZATION, CONTENT_DISPOSITION, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Method, Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use url::Url;

use super::config::Login;
use super::terminal::one_line;
use super::{Error, Me};
use crate::checks;
use crate::store::Question;

const CONNECT: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(30);
/// A `/compact` is answered once the model has; the server gives up after 330 seconds.
const SENDING: Duration = Duration::from_secs(340);
/// The server answers after 2 hours at the latest.
const NIGHT: Duration = Duration::from_secs(2 * 60 * 60 + 60);
/// Before asking again for a night whose answer was cut off.
const CUT_OFF: Duration = Duration::from_secs(5);
/// The largest file over a slow line.
const LOADING: Duration = Duration::from_secs(600);
/// The server sends something at least every 15 seconds.
const SILENCE: Duration = Duration::from_secs(45);
/// The server may let go of an unused connection, and a message must not be sent into one that is gone.
const UNUSED: Duration = Duration::from_secs(5);
/// Longer waits after a 429 are left to the user.
const LONGEST_WAIT: Duration = Duration::from_secs(15);
pub(super) const WAITS: u32 = 3;
/// How many runs the server gives at once.
pub(super) const PAGE: usize = 200;
const BODY_BYTES: usize = 64 << 20;
const REFUSAL_BYTES: usize = 64 << 10;
const REFUSAL_CHARS: usize = 500;

pub(super) struct Server {
    client: Client,
    origin: Url,
}

#[derive(Deserialize)]
pub(super) struct Thread {
    pub(super) id: i64,
    pub(super) name: String,
}

/// What became of a message.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Sent {
    Run {
        run: i64,
    },
    /// The answer to a command.
    Reply {
        reply: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RunStatus {
    Queued,
    Done,
    Failed,
    Cancelled,
    Skipped,
    /// Still going on. An unknown one counts as that too, because the end of a run must not be made up.
    #[serde(other)]
    Open,
}

impl RunStatus {
    pub(super) fn has_ended(self) -> bool {
        match self {
            Self::Queued | Self::Open => false,
            Self::Done | Self::Failed | Self::Cancelled | Self::Skipped => true,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct RunLine {
    pub(super) id: i64,
    pub(super) status: RunStatus,
    /// No message of the user has led to it.
    pub(super) unasked: bool,
}

#[derive(Deserialize)]
pub(super) struct Worker {
    pub(super) run: i64,
    pub(super) approval: Option<Approval>,
}

/// A call that waits for the owner.
#[derive(Deserialize)]
pub(super) struct Approval {
    pub(super) step: i64,
    pub(super) line: String,
    pub(super) input: Value,
    /// Who has led to a change of a task besides the owner, and what it does.
    pub(super) why: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Run {
    pub(super) status: RunStatus,
    pub(super) error: Option<String>,
    pub(super) steps: Vec<Step>,
    pub(super) reply: Option<Reply>,
    #[serde(default)]
    pub(super) files: Vec<File>,
}

#[derive(Deserialize)]
pub(super) struct File {
    pub(super) id: i64,
    /// The call that has sent it; nothing for one that came from the user.
    pub(super) step: Option<i64>,
    pub(super) name: String,
    pub(super) bytes: u64,
}

#[derive(Deserialize)]
pub(super) struct Step {
    pub(super) id: i64,
    pub(super) kind: String,
    pub(super) status: String,
    pub(super) name: String,
    pub(super) input: Value,
    pub(super) why: Option<String>,
}

/// What a request is about, to say that there is none.
#[derive(Clone, Copy)]
pub(super) enum About<'a> {
    All,
    Memory(i64),
    Change(i64),
    Skill(&'a str),
    Version(&'a str, u32),
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

pub(super) fn no_skill(name: &str) -> Error {
    Error::Failed(format!("There is no skill named {}.", one_line(name)))
}

#[derive(Deserialize)]
pub(super) struct Reply {
    pub(super) message: i64,
    pub(super) text: String,
    #[serde(default)]
    pub(super) continues: bool,
    /// What checks say that it claims although it did not happen.
    #[serde(default)]
    questions: Vec<String>,
}

impl Reply {
    /// Nothing when no check has found anything.
    pub(super) fn doubt(&self) -> Option<String> {
        doubt(&self.questions)
    }
}

/// A question of a newer server is not named, but there is something to tell all the same.
pub(super) fn doubt(questions: &[String]) -> Option<String> {
    let known: Vec<Question> = questions.iter().filter_map(|name| name.parse().ok()).collect();
    (!questions.is_empty()).then(|| checks::doubt(&known))
}

pub(super) enum Heard {
    /// Some events were lost.
    Resync,
    Event {
        run: i64,
        event: Event,
    },
}

#[derive(Deserialize)]
struct Envelope {
    /// `background` belongs to none.
    #[serde(default)]
    run: i64,
    #[serde(flatten)]
    event: Event,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Event {
    Queued,
    Started,
    Delta {
        text: String,
    },
    DraftDropped,
    ToolStarted {
        step: i64,
        line: String,
    },
    ToolEnded {
        step: i64,
        ok: bool,
    },
    ApprovalNeeded {
        step: i64,
        line: String,
    },
    Reply {
        message: i64,
        markdown: String,
    },
    Checking,
    Checked {
        message: i64,
        questions: Vec<String>,
    },
    Ended,
    /// The workers or the tasks of the thread have changed.
    Background,
    #[serde(other)]
    Unknown,
}

/// The server as a person would name it.
pub(super) fn name(origin: &Url) -> String {
    origin.as_str().trim_end_matches('/').to_owned()
}

impl Server {
    pub(super) fn new(login: &Login) -> Result<Self, Error> {
        let mut token = HeaderValue::from_str(&format!("Bearer {}", login.token))
            .map_err(|_| Error::Usage("The token has characters that no token has; copy it again.".into()))?;
        token.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .no_gzip()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(HeaderMap::from_iter([(AUTHORIZATION, token)]))
            .connect_timeout(CONNECT)
            .pool_idle_timeout(UNUSED)
            .build()
            .map_err(|e| Error::Failed(format!("The connection cannot be set up: {e}.")))?;
        Ok(Self { client, origin: login.server.clone() })
    }

    pub(super) fn name(&self) -> String {
        name(&self.origin)
    }

    pub(super) async fn me(&self) -> Result<Me, Error> {
        self.read("/me", &[]).await
    }

    pub(super) async fn latest_thread(&self) -> Result<Option<Thread>, Error> {
        match self.read("/threads/latest", &[("origin", "terminal")]).await {
            Ok(thread) => Ok(Some(thread)),
            Err(Error::Refused { status: 404, .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Without a name, the thread is new.
    pub(super) async fn open_thread(&self, name: Option<&str>) -> Result<Thread, Error> {
        let body = json!({"name": name, "origin": "terminal"});
        self.json(self.call(Method::POST, "/threads", &[], Some(&body), Some(ANSWER)).await?).await
    }

    pub(super) async fn send(&self, thread: i64, text: &str, attachment: Option<&str>) -> Result<Sent, Error> {
        let body = json!({"text": text, "attachment": attachment});
        let path = format!("/threads/{thread}/messages");
        let sent = match self.call(Method::POST, &path, &[], Some(&body), Some(SENDING)).await {
            Ok(response) => self.json(response).await,
            Err(error) => Err(error),
        };
        sent.map_err(|error| match error {
            // Not sent again from here, or it could be answered twice.
            Error::Broken(_) => Error::Failed(format!(
                "The connection to {} broke while the message was sent; look at the thread before you send it again, \
                 because it may have arrived.",
                self.name()
            )),
            other => other,
        })
    }

    pub(super) async fn run(&self, run: i64) -> Result<Run, Error> {
        self.read(&format!("/runs/{run}"), &[]).await
    }

    /// The name that the server gives it, and the content.
    pub(super) async fn file(&self, id: i64) -> Result<(String, Vec<u8>), Error> {
        let answered = self.call(Method::GET, &format!("/files/{id}"), &[], None, Some(LOADING)).await;
        let response = answered.map_err(|error| match error {
            Error::Refused { status: 404, .. } => Error::Failed(format!("There is no file {id}.")),
            other => other,
        })?;
        let name = response.headers().get(CONTENT_DISPOSITION).and_then(|value| value.to_str().ok());
        let name = name.and_then(|value| value.split_once("filename*=UTF-8''")).map(|(_, name)| name);
        let name = percent_decode_str(name.unwrap_or_default()).decode_utf8_lossy().into_owned();
        Ok((name, self.body(response, BODY_BYTES).await?))
    }

    /// Without `after`, those that have not ended and the newest one.
    pub(super) async fn runs(&self, thread: i64, after: Option<i64>) -> Result<Vec<RunLine>, Error> {
        let after = after.map(|after| after.to_string());
        let query: Vec<(&str, &str)> = after.iter().map(|after| ("after", after.as_str())).collect();
        self.read(&format!("/threads/{thread}/runs"), &query).await
    }

    pub(super) async fn workers(&self, thread: i64) -> Result<Vec<Worker>, Error> {
        self.read(&format!("/threads/{thread}/workers"), &[]).await
    }

    pub(super) async fn tasks(&self, all: bool) -> Result<Value, Error> {
        self.read("/tasks", if all { &[("status", "all")] } else { &[] }).await
    }

    pub(super) async fn connections(&self) -> Result<Value, Error> {
        match self.read("/connections", &[]).await {
            Err(Error::Refused { status: 404, .. }) => {
                let sentence =
                    format!("{} runs an older version of Kuang, which has no Matrix or Signal.", self.name());
                Err(Error::Failed(sentence))
            }
            answer => answer,
        }
    }

    /// For what is about memories and skills. `about` names what the path is of, such as `memory 3`: only the server
    /// knows whether there is one.
    pub(super) async fn learned(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        about: About<'_>,
    ) -> Result<Value, Error> {
        let answered = match self.call(method, path, query, body, Some(ANSWER)).await {
            Ok(response) => self.json(response).await,
            Err(error) => Err(error),
        };
        let Err(Error::Refused { status: 404, .. }) = answered else { return answered };
        // An older server does not know the address itself.
        let skills: Vec<Named> = match self.read("/skills", &[]).await {
            Err(Error::Refused { status: 404, .. }) => {
                let sentence =
                    format!("{} runs an older version of Kuang, which has no memories or skills.", self.name());
                return Err(Error::Failed(sentence));
            }
            skills => skills?,
        };
        Err(match about {
            About::All => self.other_version(),
            About::Memory(id) => Error::Failed(format!("There is no memory {id}.")),
            About::Change(id) => Error::Failed(format!("There is no change {id}.")),
            About::Version(name, version) if skills.iter().any(|skill| skill.name.eq_ignore_ascii_case(name)) => {
                Error::Failed(format!("There is no version {version} of {name}."))
            }
            About::Skill(name) | About::Version(name, _) => no_skill(name),
        })
    }

    fn other_version(&self) -> Error {
        Error::Failed(format!("{} runs another version of Kuang; --json shows its answer.", self.name()))
    }

    pub(super) fn understood<T: DeserializeOwned>(&self, answer: Value) -> Result<T, Error> {
        serde_json::from_value(answer).map_err(|_| self.other_version())
    }

    /// Answers once nothing works on the run any more.
    pub(super) async fn cancel(&self, run: i64) -> Result<(), Error> {
        self.call(Method::POST, &format!("/runs/{run}/cancel"), &[], None, Some(ANSWER)).await.map(drop)
    }

    pub(super) async fn decide(&self, step: i64, allow: bool) -> Result<(), Error> {
        let body = json!({"allow": allow});
        self.call(Method::POST, &format!("/steps/{step}/decision"), &[], Some(&body), Some(ANSWER)).await.map(drop)
    }

    pub(super) async fn status(&self, thread: Option<i64>) -> Result<Value, Error> {
        let thread = thread.map(|id| id.to_string());
        let query: Vec<(&str, &str)> = thread.iter().map(|id| ("thread", id.as_str())).collect();
        self.read("/status", &query).await
    }

    /// What stands between here and the server may not wait for hours. The night goes on then, and asking again waits for
    /// the same one.
    pub(super) async fn night(&self) -> Result<Value, Error> {
        // With it, a night that has ended in the meantime is not done once more.
        let key = uuid::Uuid::new_v4().to_string();
        let asking = async {
            loop {
                let answered = match self.call(Method::POST, "/night", &[("key", &key)], None, None).await {
                    Ok(response) => self.json(response).await,
                    Err(error) => Err(error),
                };
                match answered {
                    Err(Error::Refused { status: 404, .. }) => {
                        return Err(Error::Failed(format!("{} runs an older version of Kuang.", self.name())));
                    }
                    Err(Error::Broken(_) | Error::Refused { status: 502 | 504, .. }) => {
                        tokio::time::sleep(CUT_OFF).await;
                    }
                    answer => return answer,
                }
            }
        };
        tokio::time::timeout(NIGHT, asking).await.unwrap_or_else(|_| Err(self.broken()))
    }

    /// `waits` says how often to wait when the server asks for it.
    pub(super) async fn events(&self, thread: i64, waits: u32) -> Result<Events, Error> {
        let path = format!("/threads/{thread}/events");
        let opened = self.call_waiting(Method::GET, &path, &[], None, None, waits);
        let opened = tokio::time::timeout(ANSWER, opened).await;
        let response = opened.unwrap_or_else(|_| Err(self.broken()))?;
        Ok(Events { response, buffer: Vec::new(), opened: Instant::now() })
    }

    async fn read<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, Error> {
        self.json(self.call(Method::GET, path, query, None, Some(ANSWER)).await?).await
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        limit: Option<Duration>,
    ) -> Result<Response, Error> {
        self.call_waiting(method, path, query, body, limit, WAITS).await
    }

    async fn call_waiting(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        limit: Option<Duration>,
        mut waits: u32,
    ) -> Result<Response, Error> {
        let mut url = self.origin.clone();
        url.set_path(&format!("/api/v1{path}"));
        loop {
            let mut request = self.client.request(method.clone(), url.clone()).query(query);
            if let Some(limit) = limit {
                request = request.timeout(limit);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|error| self.transport(&error))?;
            if response.status().is_success() {
                return Ok(response);
            }
            match pause(&response).filter(|_| waits > 0) {
                Some(pause) => tokio::time::sleep(pause).await,
                None => return Err(self.refusal(response).await),
            }
            waits -= 1;
        }
    }

    fn transport(&self, error: &reqwest::Error) -> Error {
        if !error.is_connect() {
            return self.broken();
        }
        let mut cause: &dyn std::error::Error = error;
        while let Some(source) = cause.source() {
            cause = source;
        }
        Error::Unreached(format!("{} cannot be reached: {}.", self.name(), one_line(&cause.to_string())))
    }

    fn broken(&self) -> Error {
        Error::Broken(format!("The connection to {} broke; try again.", self.name()))
    }

    async fn refusal(&self, response: Response) -> Error {
        #[derive(Deserialize)]
        struct Refusal {
            error: String,
        }
        let status = response.status();
        let name = self.name();
        let said = self.body(response, REFUSAL_BYTES).await.unwrap_or_default();
        let sentence = match serde_json::from_slice::<Refusal>(&said) {
            _ if status == StatusCode::UNAUTHORIZED => format!(
                "{name} does not accept the token; create a new one on its account page and run `kuang login {name}`."
            ),
            _ if status.is_redirection() => {
                format!("{name} sends requests elsewhere; run `kuang login` with the address it leads to.")
            }
            Ok(refusal) => one_line(&refusal.error).chars().take(REFUSAL_CHARS).collect(),
            Err(_) => format!("{name} answered with the status {}; check that Kuang runs there.", status.as_u16()),
        };
        Error::Refused { status: status.as_u16(), sentence }
    }

    async fn json<T: DeserializeOwned>(&self, response: Response) -> Result<T, Error> {
        let body = self.body(response, BODY_BYTES).await?;
        serde_json::from_slice(&body).map_err(|_| {
            Error::Failed(format!("The answer of {} cannot be read; check that Kuang runs there.", self.name()))
        })
    }

    async fn body(&self, mut response: Response, most: usize) -> Result<Vec<u8>, Error> {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| self.broken())? {
            body.extend_from_slice(&chunk);
            if body.len() > most {
                return Err(Error::Failed(format!("The answer of {} is too large.", self.name())));
            }
        }
        Ok(body)
    }
}

/// How long the server asks to wait. It has not looked at the request then, so the request can be sent again.
fn pause(response: &Response) -> Option<Duration> {
    if response.status() != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let seconds = response.headers().get(RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds)).filter(|pause| *pause <= LONGEST_WAIT)
}

/// The open event stream of a thread.
pub(super) struct Events {
    response: Response,
    buffer: Vec<u8>,
    pub(super) opened: Instant,
}

impl Events {
    /// Nothing once the stream has ended or broken. No event is lost when this is dropped while it waits.
    pub(super) async fn next(&mut self) -> Option<Heard> {
        loop {
            while let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\n\n") {
                let block: Vec<u8> = self.buffer.drain(..end + 2).collect();
                if let Some(heard) = parse(&String::from_utf8_lossy(&block)) {
                    return Some(heard);
                }
            }
            if self.buffer.len() > BODY_BYTES {
                return None;
            }
            let chunk = tokio::time::timeout(SILENCE, self.response.chunk()).await.ok()?.ok()??;
            self.buffer.extend_from_slice(&chunk);
        }
    }
}

fn parse(block: &str) -> Option<Heard> {
    let value = |name: &str| block.lines().find_map(|line| line.strip_prefix(name)).map(str::trim);
    if value("event:")? == "resync" {
        return Some(Heard::Resync);
    }
    let Envelope { run, event } = serde_json::from_str(value("data:")?).ok()?;
    Some(Heard::Event { run, event })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_that_is_not_known_is_read_as_still_going_on() {
        let run = |status: &str| {
            let run = json!({"id": 1, "status": status, "error": null, "steps": [], "reply": null});
            serde_json::from_value::<Run>(run).ok().map(|run| run.status)
        };
        for status in ["held", "running", "waiting", "postponed"] {
            assert_eq!(run(status), Some(RunStatus::Open), "{status}");
        }
        assert_eq!(run("queued"), Some(RunStatus::Queued));
        assert_eq!(run("skipped"), Some(RunStatus::Skipped));
        assert_eq!(run("done"), Some(RunStatus::Done));
    }

    #[test]
    fn a_claim_that_this_version_does_not_know_is_told_without_its_name() {
        let said = |names: &[&str]| doubt(&names.iter().map(ToString::to_string).collect::<Vec<_>>());
        assert_eq!(said(&[]), None);
        assert_eq!(said(&["claimed_visit"]).as_deref(), Some("A check found no sign that all of this was done."));
        let known = Some("A check found no sign that this was done: a worker was started.");
        assert_eq!(said(&["claimed_worker", "claimed_visit"]).as_deref(), known);
    }

    #[test]
    fn unknown_events_are_skipped_and_resync_is_not_parsed() {
        assert!(matches!(parse("event: resync\ndata: -\n\n"), Some(Heard::Resync)));
        assert!(parse(":\n\n").is_none());
        let later = "event: later\ndata: {\"thread\":1,\"run\":2,\"type\":\"later\",\"more\":[]}\n\n";
        assert!(matches!(parse(later), Some(Heard::Event { run: 2, event: Event::Unknown })));
        let delta = "event: delta\ndata: {\"thread\":1,\"run\":2,\"type\":\"delta\",\"text\":\"a\\nb\"}\n\n";
        assert!(matches!(parse(delta), Some(Heard::Event { event: Event::Delta { text }, .. }) if text == "a\nb"));
        let background = "event: background\ndata: {\"thread\":1,\"type\":\"background\"}\n\n";
        assert!(matches!(parse(background), Some(Heard::Event { run: 0, event: Event::Background })));
        let ended =
            "event: ended\ndata: {\"thread\":1,\"run\":2,\"type\":\"ended\",\"status\":\"x\",\"error\":null}\n\n";
        assert!(matches!(parse(ended), Some(Heard::Event { event: Event::Ended, .. })));
    }
}
