//! Matrix, with an account of its own for Kuang on the homeserver of the configuration.
//!
//! The SDK notes how far it has read before anybody else has seen what it read. So Kuang keeps a position of its own,
//! which is saved together with the messages before it, and starts each sync from there.

mod media;
mod message;
mod rescue;
mod rooms;
mod session;
mod sync;
mod verify;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::api::client::typing::create_typing_event::v3::{Request as ShowTyping, Typing, TypingInfo};
use matrix_sdk::ruma::api::error::{Error as Said, ErrorKind, RetryAfter};
use matrix_sdk::ruma::events::Mentions;
use matrix_sdk::ruma::events::receipt::ReceiptThread;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
use matrix_sdk::ruma::{EventId, OwnedEventId, RoomId};
use matrix_sdk::{Client, HttpError, Room};
use time::OffsetDateTime;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

pub(super) use self::session::SESSION;

use self::rescue::Unread;
use self::rooms::Doors;
use self::verify::Verifying;
use super::format::{cut_for_matrix, to_html};
use super::{Channel, ChannelName, ChatKind, Media, Part, SendError, State, Verification};
use crate::background::looping::{Looping, guarded};
use crate::config;
use crate::service::Service;
use crate::store::Chat;
use crate::tools::sha256;

const MATRIX: ChannelName = ChannelName::Matrix;
/// Below the data directory.
pub(super) const FOLDER: &str = "matrix";
const SHORTEST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// When only the owner can help, whose changes need a restart anyway.
const LONG_REST: Duration = Duration::from_secs(10 * 60);
/// How long a new device waits for its keys before it reads what has come.
const KEYS_FIRST: Duration = Duration::from_secs(60);
/// A session that went on for so long has not failed at its start.
const RAN_WELL: Duration = Duration::from_secs(60);

/// A key that has not come by then mostly never comes.
pub const KEY_LIMIT: Duration = Duration::from_secs(60);

/// More than the time until it is said again.
const TYPING: Duration = Duration::from_secs(20);

const UNREACHABLE: &str = "The homeserver cannot be reached; check app.matrix.homeserver and the connection to it. \
                           Kuang tries again.";
const NOT_THERE: &str = "Kuang is no longer in this room.";

pub struct MatrixParts {
    pub service: Service,
    /// The data directory of Kuang.
    pub data: PathBuf,
    /// How long a message waits for its key. [`KEY_LIMIT`] but for tests.
    pub key_limit: Duration,
}

pub struct Matrix {
    inner: Arc<Inner>,
    looping: Looping,
}

struct Inner {
    service: Service,
    config: config::Matrix,
    folder: PathBuf,
    key_limit: Duration,
    health: Mutex<Health>,
    /// There from the first sync on, because before it the rooms are not known.
    link: Mutex<Option<Client>>,
    /// For the start of the next session.
    unread: Mutex<Option<Unread>>,
    /// The last files, by the transaction of their message, or each attempt to send it would upload the file again.
    uploaded: Mutex<VecDeque<(String, MediaSource)>>,
    doors: Mutex<Doors>,
    /// For how long the messages that have no key yet have waited for it, and when that was noted. A session can be
    /// ended again and again by what anybody sends, and each one gets these messages anew.
    waiting: Mutex<HashMap<OwnedEventId, (Duration, Instant)>>,
    verifying: Mutex<Verifying>,
    /// Whoever changes something in a verification has this until it is done.
    turn: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Health {
    phase: Phase,
    /// Why messages cannot be saved.
    unsaved: Option<String>,
    /// Why there is no cross-signing or no backup of the keys.
    keys: Option<String>,
    confirm_at: Option<String>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Starting,
    Connected(OffsetDateTime),
    /// It stays until something has worked, or the page would mostly say that it is starting.
    Down(String),
}

/// Why a session has ended.
struct Broken {
    sentence: String,
    /// The least time before the next one.
    rest: Duration,
    refused: Option<Refused>,
}

/// The server no longer takes the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refused {
    /// It has kept the device, so the keys go on being of use.
    keeps_device: bool,
}

/// What the homeserver has made of a request.
#[derive(Debug)]
enum Trouble {
    Refused(Refused),
    Later { after: Option<Duration>, reason: String },
    Never(String),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long to wait after this many failures and one more.
fn pause(failures: u32, most: Duration) -> Duration {
    SHORTEST_PAUSE.saturating_mul(2_u32.saturating_pow(failures)).min(most)
}

impl Matrix {
    /// Nothing if it is not configured. Whatever is wrong is only said by [`Matrix::state`].
    pub fn start(parts: MatrixParts) -> Option<Arc<Self>> {
        let config = parts.service.parts().settings.matrix.clone()?;
        let inner = Arc::new(Inner {
            service: parts.service,
            config,
            folder: parts.data.join(FOLDER),
            key_limit: parts.key_limit,
            health: Mutex::default(),
            link: Mutex::default(),
            unread: Mutex::default(),
            uploaded: Mutex::default(),
            doors: Mutex::default(),
            waiting: Mutex::default(),
            verifying: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
        });
        let running = Arc::clone(&inner);
        let looping = Looping::start("connection to Matrix", async move { running.run().await });
        Some(Arc::new(Self { inner, looping }))
    }

    pub fn state(&self) -> State {
        self.inner.state()
    }

    /// Where the owner has to confirm in the browser that Kuang gets new keys for cross-signing. Kuang goes on by
    /// itself after that.
    pub fn confirm_at(&self) -> Option<String> {
        lock(&self.inner.health).confirm_at.clone()
    }

    /// What was under way is done again at the next start.
    pub async fn shutdown(&self) {
        self.looping.shutdown().await;
        self.inner.end_verifications().await;
        *lock(&self.inner.link) = None;
    }
}

impl Inner {
    fn state(&self) -> State {
        let health = lock(&self.health);
        let since = match &health.phase {
            Phase::Starting => return State::Starting,
            Phase::Down(sentence) => return State::Failing(sentence.clone()),
            Phase::Connected(since) => *since,
        };
        let sentence = health.unsaved.as_ref().or(health.keys.as_ref());
        sentence.map_or(State::Connected { since, hint: None }, |sentence| State::Failing(sentence.clone()))
    }

    fn is_down(&self, sentence: String) {
        lock(&self.health).phase = Phase::Down(sentence);
    }

    fn is_up(&self) {
        let mut health = lock(&self.health);
        if !matches!(health.phase, Phase::Connected(_)) {
            tracing::info!("connected to Matrix");
            health.phase = Phase::Connected(OffsetDateTime::now_utc());
        }
    }

    async fn run(&self) {
        let mut failures: u32 = 0;
        let mut refused = None;
        loop {
            let began = Instant::now();
            // On the heap, as are the parts of a session: the futures of the SDK are so large that a debug build, which
            // copies them from frame to frame, has filled the stack of a worker with them.
            let ended = guarded(self.session(refused).boxed().map(Ok)).await;
            self.end_verifications().await;
            *lock(&self.link) = None;
            if lock(&self.unread).is_some() {
                // Nothing is broken, and no longer pause, or a stranger could make it as long as possible.
                refused = None;
                sleep(SHORTEST_PAUSE).await;
                // The homeserver has answered, so a key could have come in this time.
                lock(&self.waiting).values_mut().for_each(|(waited, _)| *waited += SHORTEST_PAUSE);
                continue;
            }
            let broken = ended.unwrap_or_else(|error| {
                tracing::error!(%error, "the connection to Matrix was broken off");
                let sentence = "The connection to Matrix has failed because of a mistake in Kuang and is started again; \
                                the log has more.";
                Broken { sentence: sentence.to_owned(), rest: Duration::ZERO, refused: None }
            });
            failures = if began.elapsed() >= RAN_WELL { 0 } else { failures };
            let rest = pause(failures, LONGEST_PAUSE).max(broken.rest);
            failures = failures.saturating_add(1);
            tracing::warn!(reason = broken.sentence, "Matrix is tried again in {} s", rest.as_secs());
            refused = broken.refused;
            self.is_down(broken.sentence);
            sleep(rest).await;
        }
    }

    /// From the sign-in until the server no longer takes the token.
    async fn session(&self, refused: Option<Refused>) -> Broken {
        let began = Instant::now();
        let opened = match self.open(refused).boxed().await {
            Ok(opened) => opened,
            Err(broken) => return broken,
        };
        let client = &opened.client;
        *lock(&self.doors) = Doors::default();
        let tried = CancellationToken::new();
        // One future for as long as the session lasts, because the SDK would not notice that it sets up the same keys
        // twice at once.
        let mut keys = self.keep_keys(client, &tried).boxed();
        let listening = async {
            if opened.is_new && timeout(KEYS_FIRST, tried.cancelled()).await.is_err() {
                tracing::warn!("the keys of Kuang in Matrix take long to set up, so messages are read before");
            }
            self.know_owners(&opened.base).await;
            self.listen(client, &opened.base, opened.is_new, opened.rescued).await
        };
        let mut broken = tokio::select! {
            broken = listening.boxed() => broken,
            never = &mut keys => match never {},
            never = self.keep_invitations(client).boxed() => match never {},
        };
        // The next session has the same keys.
        tokio::select! {
            _ = timeout(KEYS_FIRST, tried.cancelled()) => {}
            never = &mut keys => match never {},
        }
        let has_worked = refused.is_none() && lock(&self.link).is_some();
        if broken.refused.is_some() && opened.has_signed_in && !has_worked && began.elapsed() < RAN_WELL {
            // Each sign-in makes a device.
            broken.sentence = "The homeserver no longer takes the session of Kuang, although it has only just signed \
                               in. It signs in again after a while."
                .to_owned();
            broken.rest = LONG_REST;
        }
        broken
    }

    fn client(&self) -> Result<Client, SendError> {
        lock(&self.link).clone().ok_or_else(|| {
            let reason = match self.state() {
                State::Failing(sentence) => sentence,
                _ => "Matrix is not connected yet.".to_owned(),
            };
            SendError::Later { after: None, reason }
        })
    }

    fn room(&self, chat: &Chat) -> Result<Room, SendError> {
        let gone = || SendError::Never(NOT_THERE.to_owned());
        let id = RoomId::parse(&chat.address).map_err(|_| gone())?;
        self.client()?.get_room(&id).ok_or_else(gone)
    }

    async fn post(&self, room: &Room, transaction: String, content: RoomMessageEventContent) -> Result<(), SendError> {
        let sent = room.send(content).with_transaction_id(transaction.into()).await;
        sent.map(|_| ()).map_err(|error| Trouble::of(&error).into())
    }
}

/// With what is sent in it, because a new or restored database gives the numbers in the keys a second time, and the
/// server would take the new message for the old one.
fn transaction(key: &str, what: &str) -> String {
    format!("{key}-{:.16}", sha256(what.as_bytes()))
}

impl Trouble {
    fn reason(self) -> String {
        match self {
            Self::Refused(_) => "The homeserver no longer takes the session of Kuang.".to_owned(),
            Self::Later { reason, .. } | Self::Never(reason) => reason,
        }
    }

    fn of(error: &matrix_sdk::Error) -> Self {
        match error {
            matrix_sdk::Error::Http(error) => Self::of_http(error),
            matrix_sdk::Error::WrongRoomState(_) => Self::Never(NOT_THERE.to_owned()),
            error => {
                tracing::debug!(%error, "the SDK of Matrix has failed");
                let reason =
                    "Something went wrong with the data of Kuang for Matrix; with RUST_LOG=debug the log has more.";
                Self::Later { after: None, reason: reason.to_owned() }
            }
        }
    }

    /// What the server says itself is not passed on, because it can have addresses in it.
    fn of_http(error: &HttpError) -> Self {
        tracing::debug!(%error, "the homeserver has not done something");
        let later = |after, reason: &str| Self::Later { after, reason: reason.to_owned() };
        if let HttpError::Cached(error) = error {
            return Self::of_http(error);
        }
        let Some(said) = error.as_client_api_error() else {
            return match error {
                HttpError::Reqwest(_) => later(None, UNREACHABLE),
                _ => later(None, "The answer of the homeserver cannot be understood."),
            };
        };
        Self::of_answer(said)
    }

    fn of_answer(said: &Said) -> Self {
        let later = |after, reason: &str| Self::Later { after, reason: reason.to_owned() };
        match said.error_kind() {
            Some(ErrorKind::UnknownToken(data)) => return Self::Refused(Refused { keeps_device: data.soft_logout }),
            Some(ErrorKind::LimitExceeded(data)) => {
                let after = data.retry_after.as_ref().map(|after| match after {
                    RetryAfter::Delay(pause) => *pause,
                    RetryAfter::DateTime(at) => at.duration_since(SystemTime::now()).unwrap_or_default(),
                });
                return later(after, "The homeserver takes no more requests for a while.");
            }
            _ => {}
        }
        let status = said.status_code;
        let Some(code) = said.error_kind().map(ErrorKind::errcode) else {
            // A proxy that does not reach the homeserver says "not found" or "forbidden" as well.
            let reason = format!(
                "Something other than the homeserver has answered ({}); check app.matrix.homeserver and the proxy \
                 before it. Kuang tries again.",
                status.as_u16()
            );
            return later(None, &reason);
        };
        if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
            return later(None, &format!("The homeserver has a problem of its own ({code}). Kuang tries again."));
        }
        Self::Never(format!("The homeserver refuses it ({code})."))
    }
}

impl From<Trouble> for SendError {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Refused(_) => Self::Later { after: None, reason: trouble.reason() },
            Trouble::Later { after, reason } => Self::Later { after, reason },
            Trouble::Never(reason) => Self::Never(reason),
        }
    }
}

impl Channel for Matrix {
    fn name(&self) -> ChannelName {
        MATRIX
    }

    fn state(&self) -> State {
        self.inner.state()
    }

    fn confirm_at(&self) -> Option<String> {
        lock(&self.inner.health).confirm_at.clone()
    }

    fn is_encrypted(&self, address: &str) -> Option<bool> {
        let room = lock(&self.inner.link).as_ref()?.get_room(&RoomId::parse(address).ok()?)?;
        let state = room.encryption_state();
        (!state.is_unknown()).then(|| state.is_encrypted())
    }

    fn verification(&self) -> Option<Verification> {
        Some(lock(&self.inner.verifying).view())
    }

    fn answer_verification(&self, id: i64, matches: bool) -> BoxFuture<'_, Result<(), String>> {
        self.inner.answer(id, matches).boxed()
    }

    fn parts(&self, markdown: &str) -> Vec<String> {
        cut_for_matrix(markdown)
    }

    /// Asks the server each time. What was synced can be half a minute old, and somebody may have joined since.
    fn readers<'a>(&'a self, chat: &'a Chat) -> BoxFuture<'a, Result<ChatKind, SendError>> {
        async move {
            let is_listed = self.inner.config.groups.contains(&chat.address);
            if chat.kind == ChatKind::Group {
                let unlisted = || SendError::Never("This room is no longer in app.matrix.groups.".to_owned());
                return is_listed.then_some(ChatKind::Group).ok_or_else(unlisted);
            }
            let (client, room) = (self.inner.client()?, self.inner.room(chat)?);
            match self.inner.look(&client, room.room_id()).await?.kind(&self.inner.config) {
                Some(ChatKind::Group) if !is_listed => Err(SendError::Never(
                    "Others can read in this room now, and it is not in app.matrix.groups.".to_owned(),
                )),
                Some(kind) => Ok(kind),
                None => Err(SendError::Never("Nobody else is in this room any more.".to_owned())),
            }
        }
        .boxed()
    }

    /// The server knows the key and what is sent as the transaction, so a part that comes again is not shown twice.
    fn send<'a>(&'a self, chat: &'a Chat, key: &'a str, what: Part<'a>) -> BoxFuture<'a, Result<(), SendError>> {
        async move {
            let markdown = match what {
                Part::Text(markdown) => markdown,
                Part::File { name, mime, bytes, caption } => {
                    return self.inner.send_file(chat, key, (name, mime), bytes, caption).await;
                }
            };
            let mut content = RoomMessageEventContent::text_html(markdown, to_html(markdown));
            // Without it, some clients look for names in the text and notify whoever has one of them.
            content.mentions = Some(Mentions::new());
            self.inner.post(&self.inner.room(chat)?, transaction(key, markdown), content).await
        }
        .boxed()
    }

    fn fetch<'a>(&'a self, media: &'a Media, most: u64) -> BoxFuture<'a, Result<Vec<u8>, SendError>> {
        self.inner.fetch(media, most).boxed()
    }

    fn typing<'a>(&'a self, chat: &'a Chat, on: bool) -> BoxFuture<'a, ()> {
        async move {
            let (Ok(client), Ok(room)) = (self.inner.client(), self.inner.room(chat)) else { return };
            // Not by the SDK, whose notices end after four seconds.
            let typing = if on { Typing::Yes(TypingInfo::new(TYPING)) } else { Typing::No };
            let request = ShowTyping::new(room.own_user_id().to_owned(), room.room_id().to_owned(), typing);
            if let Err(error) = client.send(request).await {
                tracing::debug!(%error, "it could not be shown in Matrix that Kuang is writing");
            }
        }
        .boxed()
    }

    fn read<'a>(&'a self, chat: &'a Chat, event: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
        async move {
            let (Ok(room), Ok(event)) = (self.inner.room(chat), EventId::parse(event)) else { return };
            let done = room.send_single_receipt(ReceiptType::Read, ReceiptThread::Unthreaded, event).await;
            if let Err(error) = done {
                tracing::debug!(%error, "a message in Matrix could not be marked as read");
            }
        }
        .boxed()
    }
}
