//! A messenger that keeps what it was sent and does what a test tells it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use kuang::channels::format::cut_for_signal;
use kuang::channels::{Channel, ChannelName, ChatKind, Media, Part, SendError, State, Verification};
use kuang::store::Chat;
use tokio_util::sync::CancellationToken;

/// One message as it has gone out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gone {
    pub address: String,
    pub key: String,
    /// Of a file `<name> <type> <number of bytes>: <caption>`.
    pub text: String,
}

#[derive(Default)]
struct Inner {
    gone: Vec<Gone>,
    readers: HashMap<String, Result<ChatKind, SendError>>,
    failures: VecDeque<SendError>,
    media: HashMap<String, VecDeque<Result<Vec<u8>, SendError>>>,
    fetched: Vec<String>,
    gate: Option<CancellationToken>,
    typing: Vec<(String, bool)>,
    read: Vec<(String, String)>,
    under_way: Vec<String>,
    most_under_way: usize,
    twice_at_once: bool,
    state: Option<State>,
    confirm_at: Option<String>,
    unencrypted: Vec<String>,
    verification: Option<Verification>,
    answers: Vec<(i64, bool)>,
}

pub struct FakeChannel {
    name: ChannelName,
    inner: Mutex<Inner>,
}

impl FakeChannel {
    pub fn new(name: ChannelName) -> Arc<Self> {
        Arc::new(Self { name, inner: Mutex::default() })
    }

    pub fn gone(&self) -> Vec<Gone> {
        self.inner.lock().unwrap().gone.clone()
    }

    /// The texts that a chat has got.
    pub fn texts(&self, address: &str) -> Vec<String> {
        self.gone().into_iter().filter(|gone| gone.address == address).map(|gone| gone.text).collect()
    }

    /// The texts of the chat once it has got as many.
    pub async fn told(&self, address: &str, count: usize) -> Vec<String> {
        let start = Instant::now();
        while self.texts(address).len() < count {
            assert!(start.elapsed() < Duration::from_secs(20), "{address} was told only {:?}", self.texts(address));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.texts(address)
    }

    /// Who can read there from now on, which otherwise is whoever could at first.
    pub fn read_by(&self, address: &str, readers: Result<ChatKind, SendError>) {
        self.inner.lock().unwrap().readers.insert(address.into(), readers);
    }

    /// What becomes of the next attempt to send something.
    pub fn fail(&self, error: SendError) {
        self.inner.lock().unwrap().failures.push_back(error);
    }

    /// What one more attempt to fetch the file gives. The last one counts for all after it too.
    pub fn media(&self, name: &str, given: Result<Vec<u8>, SendError>) {
        self.inner.lock().unwrap().media.entry(name.into()).or_default().push_back(given);
    }

    /// The names of what was fetched, once for each attempt.
    pub fn fetched(&self) -> Vec<String> {
        self.inner.lock().unwrap().fetched.clone()
    }

    /// What it says of itself from now on, and where the owner has to confirm something.
    pub fn is(&self, state: State, confirm_at: Option<&str>) {
        let mut inner = self.inner.lock().unwrap();
        (inner.state, inner.confirm_at) = (Some(state), confirm_at.map(str::to_owned));
    }

    /// Every other chat is encrypted.
    pub fn is_open(&self, address: &str) {
        self.inner.lock().unwrap().unencrypted.push(address.into());
    }

    pub fn verifies(&self, verification: Verification) {
        self.inner.lock().unwrap().verification = Some(verification);
    }

    /// What the owner has said, by the id of the verification.
    pub fn answers(&self) -> Vec<(i64, bool)> {
        self.inner.lock().unwrap().answers.clone()
    }

    /// Nothing is sent or fetched before this is cancelled.
    pub fn wait_for(&self, gate: &CancellationToken) {
        self.inner.lock().unwrap().gate = Some(gate.clone());
    }

    pub fn typing(&self) -> Vec<(String, bool)> {
        self.inner.lock().unwrap().typing.clone()
    }

    /// The address and event of each receipt.
    pub fn receipts(&self) -> Vec<(String, String)> {
        self.inner.lock().unwrap().read.clone()
    }

    /// The largest number of messages that were being sent at the same time.
    pub fn most_under_way(&self) -> usize {
        self.inner.lock().unwrap().most_under_way
    }

    /// Whether two messages for the same chat were ever being sent at the same time.
    pub fn twice_at_once(&self) -> bool {
        self.inner.lock().unwrap().twice_at_once
    }

    async fn gate(&self) {
        let gate = self.inner.lock().unwrap().gate.clone();
        if let Some(gate) = gate {
            gate.cancelled().await;
        }
    }

    async fn send_one(&self, chat: &Chat, key: &str, what: Part<'_>) -> Result<Option<String>, SendError> {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.twice_at_once |= inner.under_way.contains(&chat.address);
            inner.under_way.push(chat.address.clone());
            inner.most_under_way = inner.most_under_way.max(inner.under_way.len());
        }
        self.gate().await;
        let mut inner = self.inner.lock().unwrap();
        inner.under_way.retain(|address| *address != chat.address);
        if let Some(error) = inner.failures.pop_front() {
            return Err(error);
        }
        let text = match what {
            Part::Text(text) => text.to_owned(),
            Part::File { name, mime, bytes, caption } => format!("{name} {mime} {}: {caption}", bytes.len()),
        };
        inner.gone.push(Gone { address: chat.address.clone(), key: key.into(), text });
        Ok(Some(format!("sent-{}", inner.gone.len())))
    }
}

impl Channel for FakeChannel {
    fn name(&self) -> ChannelName {
        self.name
    }

    fn state(&self) -> State {
        let connected = State::Connected { since: super::now(), hint: None };
        self.inner.lock().unwrap().state.clone().unwrap_or(connected)
    }

    fn confirm_at(&self) -> Option<String> {
        self.inner.lock().unwrap().confirm_at.clone()
    }

    fn is_encrypted(&self, address: &str) -> Option<bool> {
        Some(!self.inner.lock().unwrap().unencrypted.iter().any(|open| open == address))
    }

    fn verification(&self) -> Option<Verification> {
        self.inner.lock().unwrap().verification.clone()
    }

    fn answer_verification(&self, id: i64, matches: bool) -> BoxFuture<'_, Result<(), String>> {
        self.inner.lock().unwrap().answers.push((id, matches));
        async { Ok(()) }.boxed()
    }

    fn parts(&self, markdown: &str) -> Vec<String> {
        cut_for_signal(markdown)
    }

    fn readers<'a>(&'a self, chat: &'a Chat) -> BoxFuture<'a, Result<ChatKind, SendError>> {
        let now = self.inner.lock().unwrap().readers.get(&chat.address).cloned();
        async move { now.unwrap_or(Ok(chat.kind)) }.boxed()
    }

    fn send<'a>(
        &'a self,
        chat: &'a Chat,
        key: &'a str,
        what: Part<'a>,
    ) -> BoxFuture<'a, Result<Option<String>, SendError>> {
        self.send_one(chat, key, what).boxed()
    }

    fn fetch<'a>(&'a self, media: &'a Media, _most: u64) -> BoxFuture<'a, Result<Vec<u8>, SendError>> {
        async move {
            self.gate().await;
            let mut inner = self.inner.lock().unwrap();
            inner.fetched.push(media.name.clone());
            let given = inner.media.get_mut(&media.name).expect("a file that the test has prepared");
            if given.len() > 1 { given.pop_front().unwrap() } else { given[0].clone() }
        }
        .boxed()
    }

    fn typing<'a>(&'a self, chat: &'a Chat, on: bool) -> BoxFuture<'a, ()> {
        self.inner.lock().unwrap().typing.push((chat.address.clone(), on));
        async {}.boxed()
    }

    fn read<'a>(&'a self, chat: &'a Chat, event: &'a str, _sender: &'a str) -> BoxFuture<'a, ()> {
        self.inner.lock().unwrap().read.push((chat.address.clone(), event.into()));
        async {}.boxed()
    }
}
