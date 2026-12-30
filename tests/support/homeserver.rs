//! A stand-in for a homeserver. It does what a test tells it, and knows as much about keys as the SDK needs to start.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Response, StatusCode, Uri};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

pub const KUANG: &str = "@kuang:test";
pub const PASSWORD: &str = "pw-kuang-secret";

#[derive(Debug, Clone)]
pub struct Asked {
    pub method: String,
    /// Decoded, without what all have in front.
    pub path: String,
    pub query: HashMap<String, String>,
    pub body: Value,
}

/// What the server asks for before it takes new keys for cross-signing.
#[derive(Default, Clone, PartialEq)]
pub enum Confirm {
    #[default]
    Nothing,
    At(String),
    Password,
}

#[derive(Default)]
struct Inner {
    asked: Vec<Asked>,
    tokens: Vec<String>,
    devices: usize,
    soft_logout: bool,
    /// What a sync from this position gives. One that has nothing is held.
    syncs: HashMap<String, Value>,
    /// Syncs are answered at once also when there is nothing.
    is_hasty: bool,
    rooms: HashMap<String, Vec<Value>>,
    pages: HashMap<String, Value>,
    events: HashMap<String, Value>,
    /// Requests whose path contains the text get this answer, so often. A text is not sent as JSON.
    failures: Vec<(String, usize, u16, Value)>,
    /// Requests whose path contains one of these are not answered as long as it is here.
    held: Vec<String>,
    /// By transaction.
    sent: BTreeMap<String, Value>,
    account_data: HashMap<String, Value>,
    device_keys: HashMap<String, Value>,
    cross_signing: Value,
    confirm: Confirm,
    backup: Option<Value>,
    at_login: Option<Box<dyn Fn() + Send>>,
    /// Of a homeserver from before media needed a token.
    is_old: bool,
    /// What a download gives, by the id of the media.
    media: HashMap<String, Download>,
    most_upload: Option<u64>,
    /// The type and the bytes of what was uploaded.
    uploads: Vec<(String, Vec<u8>)>,
}

#[derive(Clone)]
pub enum Download {
    Bytes(Vec<u8>),
    /// Does not say how much it is, and never ends.
    Endless,
    Elsewhere(String),
}

pub struct Homeserver {
    inner: Arc<Mutex<Inner>>,
    news: Arc<Notify>,
    port: u16,
    task: Mutex<Option<JoinHandle<()>>>,
}

type Shared = (Arc<Mutex<Inner>>, Arc<Notify>);

fn reply(status: u16, body: &Value) -> Response<axum::body::Body> {
    let status = StatusCode::from_u16(status).unwrap();
    Response::builder().status(status).header("content-type", "application/json").body(body.to_string().into()).unwrap()
}

fn refused(status: u16, code: &str) -> Response<axum::body::Body> {
    reply(status, &json!({"errcode": code, "error": "secret words of the server about @alice:test"}))
}

fn decoded(text: &str) -> String {
    percent_decode_str(&text.replace('+', " ")).decode_utf8().unwrap().into_owned()
}

async fn answer(
    State((inner, news)): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response<axum::body::Body> {
    // A plus is a blank only behind the question mark.
    let path = percent_decode_str(uri.path()).decode_utf8().unwrap().replace("/_matrix/client/", "");
    let path = ["v3/", "r0/", "v1/"].iter().find_map(|v| path.strip_prefix(v)).unwrap_or(&path).to_owned();
    let pairs = uri.query().unwrap_or_default().split('&').filter_map(|pair| pair.split_once('='));
    let query: HashMap<String, String> = pairs.map(|(key, value)| (key.to_owned(), decoded(value))).collect();
    let raw = body;
    let body: Value = serde_json::from_slice(&raw).unwrap_or_default();
    let token = headers.get("authorization").and_then(|v| v.to_str().ok()?.strip_prefix("Bearer ")).map(str::to_owned);
    {
        let mut inner = inner.lock().unwrap();
        let asked = Asked { method: method.to_string(), path: path.clone(), query: query.clone(), body: body.clone() };
        inner.asked.push(asked);
    }
    loop {
        let waiting = news.notified();
        tokio::pin!(waiting);
        waiting.as_mut().enable();
        if !inner.lock().unwrap().held.iter().any(|part| path.contains(part.as_str())) {
            break;
        }
        waiting.await;
    }
    {
        let mut inner = inner.lock().unwrap();
        let failure = inner.failures.iter_mut().find(|(part, left, ..)| path.contains(part.as_str()) && *left > 0);
        if let Some((_, left, status, body)) = failure {
            *left -= 1;
            if let Some(page) = body.as_str() {
                let answer = Response::builder().status(*status).header("content-type", "text/html");
                return answer.body(page.to_owned().into()).unwrap();
            }
            return reply(*status, body);
        }
        if path == "versions" {
            let versions = if inner.is_old { json!(["v1.1"]) } else { json!(["v1.1", "v1.11"]) };
            return reply(200, &json!({"versions": versions, "unstable_features": {}}));
        }
        if path == "login" {
            if body["password"] != PASSWORD {
                return refused(403, "M_FORBIDDEN");
            }
            inner.devices += 1;
            if let Some(happens) = &inner.at_login {
                happens();
            }
            let made = format!("DEVICE{}", inner.devices);
            let device = body["device_id"].as_str().map_or(made, str::to_owned);
            let token = format!("token-secret-{}", inner.devices);
            inner.tokens.push(token.clone());
            // Nobody listens there.
            let elsewhere = json!({"m.homeserver": {"base_url": "http://127.0.0.1:9/"}});
            return reply(
                200,
                &json!({"user_id": KUANG, "device_id": device, "access_token": token, "well_known": elsewhere}),
            );
        }
        if !token.is_some_and(|token| inner.tokens.contains(&token)) {
            let soft = inner.soft_logout;
            return reply(401, &json!({"errcode": "M_UNKNOWN_TOKEN", "error": "gone", "soft_logout": soft}));
        }
    }
    if path == "sync" {
        return sync(&inner, &news, &query).await;
    }
    let mut inner = inner.lock().unwrap();
    if path == "/_matrix/media/v3/upload" {
        let kind = headers["content-type"].to_str().unwrap().to_owned();
        inner.uploads.push((kind, raw.to_vec()));
        return reply(200, &json!({"content_uri": format!("mxc://test/upload{}", inner.uploads.len())}));
    }
    let download = if inner.is_old { "/_matrix/media/v3/download/test/" } else { "media/download/test/" };
    if let Some(id) = path.strip_prefix(download) {
        return match inner.media.get(id).cloned() {
            None => refused(404, "M_NOT_FOUND"),
            Some(Download::Bytes(bytes)) => Response::new(bytes.into()),
            Some(Download::Endless) => {
                let chunks = futures_util::stream::repeat_with(|| Ok::<_, std::io::Error>(vec![7; 1000]));
                Response::new(axum::body::Body::from_stream(chunks))
            }
            Some(Download::Elsewhere(address)) => {
                Response::builder().status(307).header("location", address).body("".into()).unwrap()
            }
        };
    }
    known(&mut inner, &method, &path, &query, body)
}

async fn sync(inner: &Mutex<Inner>, news: &Notify, query: &HashMap<String, String>) -> Response<axum::body::Body> {
    let since = query.get("since").cloned().unwrap_or_default();
    let hold: u64 = query.get("timeout").and_then(|timeout| timeout.parse().ok()).unwrap_or(0);
    let until = tokio::time::Instant::now() + Duration::from_millis(hold);
    loop {
        let waiting = news.notified();
        tokio::pin!(waiting);
        waiting.as_mut().enable();
        {
            let inner = inner.lock().unwrap();
            if let Some(answer) = inner.syncs.get(&since) {
                return reply(200, answer);
            }
            if inner.is_hasty || tokio::time::Instant::now() >= until {
                return reply(200, &json!({"next_batch": if since.is_empty() { "s0" } else { &since }}));
            }
        }
        _ = tokio::time::timeout_at(until, waiting).await;
    }
}

fn known(
    inner: &mut Inner,
    method: &Method,
    path: &str,
    query: &HashMap<String, String>,
    body: Value,
) -> Response<axum::body::Body> {
    let parts: Vec<&str> = path.split('/').collect();
    let missing = || refused(404, "M_NOT_FOUND");
    match parts[..] {
        ["rooms", room, "state"] => match inner.rooms.get(room) {
            Some(state) => reply(200, &json!(state)),
            None => refused(403, "M_FORBIDDEN"),
        },
        ["rooms", room, "state", "m.room.encryption", ..] => {
            let mut state = inner.rooms.get(room).into_iter().flatten();
            let found = state.find(|event| event["type"] == "m.room.encryption");
            found.map_or_else(missing, |event| reply(200, &event["content"]))
        }
        ["rooms", _, "state", ..] => missing(),
        ["rooms", room, "members"] => {
            let state = inner.rooms.get(room).cloned().unwrap_or_default();
            let members: Vec<_> = state.into_iter().filter(|event| event["type"] == "m.room.member").collect();
            reply(200, &json!({"chunk": members}))
        }
        ["rooms", _, "messages"] => match inner.pages.get(&query["from"]) {
            Some(page) => reply(200, page),
            None => reply(200, &json!({"start": query["from"], "chunk": []})),
        },
        ["rooms", _, "event", event] => inner.events.get(event).map_or_else(missing, |event| reply(200, event)),
        ["rooms", room, "send", _, transaction] => {
            let at = inner.sent.len();
            let entry = inner.sent.entry(transaction.to_owned());
            let sent = entry.or_insert_with(|| json!({"room": room, "content": body, "id": format!("$sent{at}")}));
            reply(200, &json!({"event_id": sent["id"]}))
        }
        ["media", "config"] => {
            reply(200, &inner.most_upload.map_or_else(|| json!({}), |most| json!({"m.upload.size": most})))
        }
        ["join", room] | ["rooms", room, "join"] => reply(200, &json!({"room_id": room})),
        ["user", _, "account_data", kind] => {
            if method == Method::PUT {
                inner.account_data.insert(kind.to_owned(), body);
                return reply(200, &json!({}));
            }
            inner.account_data.get(kind).map_or_else(missing, |content| reply(200, content))
        }
        ["keys", "upload"] => {
            if let Some(device) = body["device_keys"]["device_id"].as_str() {
                inner.device_keys.insert(device.to_owned(), body["device_keys"].clone());
            }
            reply(200, &json!({"one_time_key_counts": {"signed_curve25519": 50}}))
        }
        ["keys", "query"] => {
            let mut answer = json!({"device_keys": {KUANG: inner.device_keys}});
            for kind in ["master", "self_signing", "user_signing"] {
                let key = &inner.cross_signing[format!("{kind}_key")];
                if key.is_object() {
                    answer[format!("{kind}_keys")] = json!({KUANG: key});
                }
            }
            reply(200, &answer)
        }
        ["keys", "device_signing", "upload"] => {
            let flow = |stage: &str, params: Value| {
                reply(401, &json!({"session": "s", "flows": [{"stages": [stage]}], "params": params}))
            };
            match &inner.confirm {
                Confirm::At(address) => return flow("m.oauth", json!({"m.oauth": {"url": address}})),
                Confirm::Password if body["auth"]["password"] != PASSWORD => {
                    return flow("m.login.password", json!({}));
                }
                _ => {}
            }
            inner.cross_signing = body;
            reply(200, &json!({}))
        }
        ["room_keys", "version"] if method == Method::POST => {
            let mut backup = body;
            (backup["version"], backup["count"], backup["etag"]) = ("1".into(), 0.into(), "0".into());
            inner.backup = Some(backup);
            reply(200, &json!({"version": "1"}))
        }
        ["room_keys", "version", ..] if method == Method::DELETE => {
            inner.backup = None;
            reply(200, &json!({}))
        }
        ["room_keys", "version", ..] => {
            inner.backup.as_ref().map_or_else(|| refused(404, "M_NOT_FOUND"), |backup| reply(200, backup))
        }
        ["room_keys", "keys", ..] if method == Method::GET => missing(),
        _ => reply(200, &json!({})),
    }
}

impl Homeserver {
    pub async fn start() -> Self {
        let server = Self { inner: Arc::default(), news: Arc::default(), port: 0, task: Mutex::default() };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        server.serve(listener);
        Self { port, ..server }
    }

    fn serve(&self, listener: TcpListener) {
        let router = Router::new().fallback(answer).with_state((self.inner.clone(), self.news.clone()));
        *self.task.lock().unwrap() = Some(tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }));
    }

    /// Nobody listens any more, and what was under way is broken off.
    pub async fn stop(&self) {
        let task = self.task.lock().unwrap().take().unwrap();
        task.abort();
        _ = task.await;
    }

    pub async fn go_on(&self) {
        self.serve(TcpListener::bind(("127.0.0.1", self.port)).await.unwrap());
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn asked(&self, part: &str) -> Vec<Asked> {
        self.inner.lock().unwrap().asked.iter().filter(|asked| asked.path.contains(part)).cloned().collect()
    }

    /// The positions that were synced from, without repetitions.
    pub fn synced_from(&self) -> Vec<Option<String>> {
        let mut all: Vec<_> = self.asked("sync").iter().map(|asked| asked.query.get("since").cloned()).collect();
        all.dedup();
        all
    }

    pub fn give(&self, since: &str, answer: Value) {
        self.inner.lock().unwrap().syncs.insert(since.to_owned(), answer);
        self.news.notify_waiters();
    }

    /// A sync that brings these events of a room.
    pub fn give_events(&self, since: &str, next: &str, room: &str, events: &[Value]) {
        self.give(since, joined(next, room, events, json!({"limited": false})));
    }

    pub fn page(&self, from: &str, page: Value) {
        self.inner.lock().unwrap().pages.insert(from.to_owned(), page);
    }

    pub fn event(&self, event: Value) {
        self.inner.lock().unwrap().events.insert(event["event_id"].as_str().unwrap().to_owned(), event);
    }

    pub fn is_encrypted(&self, room: &str) {
        let state = json!({"type": "m.room.encryption", "state_key": "", "sender": KUANG, "event_id": "$encryption",
                           "origin_server_ts": 1, "content": {"algorithm": "m.megolm.v1.aes-sha2"}});
        self.inner.lock().unwrap().rooms.get_mut(room).unwrap().push(state);
    }

    pub fn room(&self, room: &str, members: &[(&str, &str)]) {
        let state = members.iter().map(|(who, membership)| member(who, membership)).collect();
        self.inner.lock().unwrap().rooms.insert(room.to_owned(), state);
    }

    pub fn fail(&self, part: &str, times: usize, status: u16, body: Value) {
        self.inner.lock().unwrap().failures.push((part.to_owned(), times, status, body));
    }

    pub fn hold(&self, part: &str) {
        self.inner.lock().unwrap().held.push(part.to_owned());
    }

    /// Answers what was held for this part.
    pub fn release(&self, part: &str) {
        self.inner.lock().unwrap().held.retain(|held| held != part);
        self.news.notify_waiters();
    }

    pub fn works(&self) {
        self.inner.lock().unwrap().failures.clear();
    }

    pub fn is_hasty(&self) {
        self.inner.lock().unwrap().is_hasty = true;
        self.news.notify_waiters();
    }

    /// Takes no token any more that there is now.
    pub fn forget_tokens(&self, soft: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.tokens.clear();
        inner.soft_logout = soft;
        drop(inner);
        // Those that are held find nothing and are answered, and the next ones are refused.
        self.is_hasty();
    }

    pub fn confirm(&self, confirm: Confirm) {
        self.inner.lock().unwrap().confirm = confirm;
    }

    /// As what a text was sent.
    pub fn event_of(&self, body: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let sent = inner.sent.values().find(|sent| sent["content"]["body"] == body)?;
        Some(sent["id"].as_str().unwrap().to_owned())
    }

    /// What was sent to rooms: the room and the content.
    pub fn sent(&self) -> Vec<(String, Value)> {
        let inner = self.inner.lock().unwrap();
        inner.sent.values().map(|sent| (sent["room"].as_str().unwrap().to_owned(), sent["content"].clone())).collect()
    }

    pub fn is_old(&self) {
        self.inner.lock().unwrap().is_old = true;
    }

    pub fn media(&self, id: &str, download: Download) {
        self.inner.lock().unwrap().media.insert(id.to_owned(), download);
    }

    pub fn takes_at_most(&self, bytes: u64) {
        self.inner.lock().unwrap().most_upload = Some(bytes);
    }

    pub fn uploads(&self) -> Vec<(String, Vec<u8>)> {
        self.inner.lock().unwrap().uploads.clone()
    }

    pub fn has_backup(&self) -> bool {
        self.backup().is_some()
    }

    pub fn backup(&self) -> Option<Value> {
        self.inner.lock().unwrap().backup.clone()
    }

    pub fn lose_backup(&self) {
        self.inner.lock().unwrap().backup = None;
    }

    pub fn at_login(&self, happens: impl Fn() + Send + 'static) {
        self.inner.lock().unwrap().at_login = Some(Box::new(happens));
    }
}

pub fn joined(next: &str, room: &str, events: &[Value], more: Value) -> Value {
    let mut timeline = more;
    timeline["events"] = json!(events);
    let room_update = json!({"timeline": timeline, "state": {"events": []}});
    let mut answer = json!({"next_batch": next, "device_one_time_keys_count": {"signed_curve25519": 50}});
    answer["rooms"]["join"][room] = room_update;
    answer
}

pub fn member(who: &str, membership: &str) -> Value {
    json!({"type": "m.room.member", "state_key": who, "sender": who, "event_id": format!("$member{who}{membership}"),
           "origin_server_ts": 1, "content": {"membership": membership}})
}

pub fn event(id: &str, sender: &str, content: Value) -> Value {
    json!({"type": "m.room.message", "event_id": id, "sender": sender, "origin_server_ts": 1_798_000_000_123_u64,
           "content": content})
}

pub fn said(id: &str, sender: &str, text: &str) -> Value {
    event(id, sender, json!({"msgtype": "m.text", "body": text}))
}
