//! Signal, by way of the program `signal-cli`, which is a process of its own with the keys and an account for Kuang.
//!
//! It acknowledges a message to Signal's server before it prints it, and then forgets it. So a line that has been
//! printed is there only once, and is saved before the next one is read, if need be as one that waits (see `held`). What it has not printed in full it gives again
//! at its next start.

mod held;
mod rpc;
mod wire;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use oc_kit::OcError;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use super::courier::TOO_OLD;
use super::format::{Styled, cut_for_signal, styled};
use super::{Arrived, Channel, ChannelName, ChatKind, Media, Part, Phase, SendError, State, keep_private, lock};
use crate::background::looping::{Looping, growing, guarded};
use crate::beside_service::{AS_THE_SERVICE, is_the_service, quoted};
use crate::config::{self, TrustNewIdentities};
use crate::error::Error;
use crate::service::{MOST_STRANGERS, Service, Why};
use crate::store::Chat;
use held::{Held, Message, WHO_IS_KUANG};
use rpc::{Complaint, End, NoResult, Process, Rpc, Said, UNPACKED};
use wire::{Doubt, Envelope, Failure, Given, Incoming, People, Person, Refusal, Status};

pub(super) use rpc::{clean, found, unpacking_argument};

pub use rpc::become_program;

const SIGNAL: ChannelName = ChannelName::Signal;
/// Below the data directory.
pub(super) const FOLDER: &str = "signal";
/// Below the folder of `signal-cli`, which puts there what has come with messages.
const ATTACHMENTS: &str = "attachments";
/// How long the program may take until it answers for the first time. Java starts slowly on a small machine.
pub const START_LIMIT: Duration = Duration::from_secs(90);
/// How long a message whose sender is not clear may hold up a group.
pub const GROUP_LIMIT: Duration = Duration::from_secs(2 * 60);
/// Those before it end when a file of more than about 15 MB is sent.
const OLDEST: [u32; 3] = [0, 14, 9];
/// For what the program answers from Signal's servers before it is of use.
const SETUP_LIMIT: Duration = Duration::from_secs(60);
const SHORTEST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(5 * 60);
/// A program that ran for so long has not failed at its start.
const RAN_WELL: Duration = Duration::from_secs(60);
/// How often the directory is asked before messages are taken without it.
const DIRECTORY_ATTEMPTS: u32 = 5;
const DIRECTORY_AGAIN: Duration = Duration::from_secs(10 * 60);
/// Before the directory is asked again for a message that waits, if there was no network.
const UNREACHABLE_PAUSE: Duration = Duration::from_secs(5);
/// How long the program has to end once its input is closed. It gives what is under way before that.
const PATIENCE: Duration = Duration::from_secs(5);
/// How long the last lines of a program that has ended may take.
const LAST_LINES: Duration = Duration::from_secs(1);
/// An answer that has not come by then will not come any more.
const SEND_LIMIT: Duration = Duration::from_secs(10 * 60);
/// A file that is older and that no message waits for is deleted at the next start of the program.
const OLD: Duration = Duration::from_secs(24 * 60 * 60);
const LONGEST_SAVE_PAUSE: Duration = Duration::from_secs(30);

pub struct SignalParts {
    pub service: Service,
    /// The data directory of Kuang.
    pub data: PathBuf,
    /// Kuang itself, which starts the program.
    pub exe: PathBuf,
    /// [`START_LIMIT`], except in tests.
    pub start_limit: Duration,
    /// [`GROUP_LIMIT`], except in tests.
    pub group_limit: Duration,
}

pub struct Signal {
    inner: Arc<Inner>,
    looping: Looping,
}

struct Inner {
    parts: SignalParts,
    config: config::Signal,
    folder: PathBuf,
    people: Mutex<People>,
    /// Whether the directory has answered.
    is_asked: Mutex<bool>,
    held: Mutex<Held>,
    /// The strangers that the log has named.
    named: Mutex<HashSet<String>>,
    /// A message has begun to wait.
    has_held: Notify,
    health: Mutex<Health>,
    /// There once messages are taken.
    link: Mutex<Option<Rpc>>,
    /// When saving is given up, once there is a shutdown.
    last_save: Mutex<Option<Instant>>,
    /// What is being sent, by its key, and since when. An attempt that was given up goes on, and the next one with this
    /// key gets what comes of it.
    sending: Mutex<HashMap<String, (Instant, Sending)>>,
}

type Sending = Shared<BoxFuture<'static, Result<Option<String>, SendError>>>;

#[derive(Default)]
struct Health {
    phase: Phase,
    is_unreachable: bool,
    /// The last question to the directory has not got there.
    is_directory_unreachable: bool,
    /// Why messages cannot be saved.
    unsaved: Option<String>,
    /// Who has another key than before, so that nothing they write can be read.
    changed: BTreeSet<String>,
    /// The last one who was in no list although somebody there may have this ACI.
    unknown: Option<String>,
}

/// What has come of a question to the directory.
enum Asked {
    Answered,
    Refused,
    Unreachable,
    Gone,
}

/// Why the program has to be started again.
enum Broken {
    Said(String),
    /// It has ended by itself, and how says more.
    Ended,
    /// It has had the time to end, and has not.
    Stuck,
}

impl Signal {
    /// Nothing if it is not configured. Whatever is wrong with the program is only said by its state.
    pub fn start(parts: SignalParts) -> Option<Arc<Self>> {
        let config = parts.service.parts().settings.signal.clone()?;
        let people = People {
            account: config.account.clone(),
            owners: config.owners.clone(),
            guests: config.guests.clone(),
            groups: config.groups.clone(),
            ..People::default()
        };
        let inner = Arc::new(Inner {
            held: Mutex::new(Held::new(&parts.data.join(FOLDER))),
            folder: parts.data.join(FOLDER),
            parts,
            config,
            people: Mutex::new(people),
            is_asked: Mutex::new(false),
            named: Mutex::default(),
            has_held: Notify::new(),
            health: Mutex::default(),
            link: Mutex::default(),
            last_save: Mutex::default(),
            sending: Mutex::default(),
        });
        let running = Arc::clone(&inner);
        let looping =
            Looping::start_until("connection to Signal", |stopping| async move { running.run(stopping).await });
        Some(Arc::new(Self { inner, looping }))
    }

    /// Saves what the program still gives, and ends it.
    pub async fn shutdown(&self) {
        self.looping.shutdown().await;
    }
}

impl Inner {
    fn state(&self) -> State {
        let health = lock(&self.health);
        let since = match health.phase.since() {
            Ok(since) => since,
            Err(state) => return state,
        };
        if let Some(sentence) = &health.unsaved {
            return State::Failing(sentence.clone());
        }
        if let Some(person) = health.changed.first() {
            return State::Failing(self.changed_key(Some(person)));
        }
        if health.is_unreachable {
            let sentence =
                "Signal's servers cannot be reached; check the connection to the internet. Kuang tries again.";
            return State::Failing(sentence.to_owned());
        }
        let is_in_doubt = |aci: &&String| {
            let person = Person { aci: Some((*aci).clone()), number: None };
            let people = lock(&self.people);
            people.is_anybody_unseen() && people.listed(&person).is_none()
        };
        let is_waited_for = !lock(&self.held).is_empty() || !*lock(&self.is_asked);
        let of_directory = (health.is_directory_unreachable && is_waited_for).then(|| {
            "Signal's directory cannot be reached, so messages of people who hide the number may have to wait. Kuang \
             asks again."
                .to_owned()
        });
        let of_stranger = health.unknown.as_ref().filter(is_in_doubt).map(|aci| {
            format!(
                "Somebody who hides the number has written and was not answered. If it was you, add \"{aci}\" to \
                 app.signal.owners and start Kuang again."
            )
        });
        let hints: Vec<String> = of_directory.into_iter().chain(of_stranger).collect();
        State::Connected { since, hint: (!hints.is_empty()).then(|| hints.join(" ")) }
    }

    /// A command for `signal-cli` that the owner can copy.
    fn command(&self, rest: &str) -> String {
        command_line(&self.config, &self.folder, is_the_service(), rest)
    }

    /// Of a group it is not always known who.
    fn changed_key(&self, person: Option<&str>) -> String {
        let (who, look, person) = match person {
            Some(person) => (person, String::new(), person),
            None => {
                let look = format!(" (`{}` shows whose)", self.command("listIdentities"));
                ("Somebody in this group", look, "ACI")
            }
        };
        format!(
            "{who} has a new identity key, as after a new phone, so nothing goes there or comes from there. Compare the \
             safety number in Signal, stop Kuang, run `{}`{look} and start Kuang again. Or set trust_new_identities = \
             \"always\" in app.signal.",
            self.command(&format!("trust -v SAFETY_NUMBER {person}"))
        )
    }

    async fn run(self: Arc<Self>, stopping: CancellationToken) {
        let mut failures: u32 = 0;
        while !stopping.is_cancelled() {
            let began = Instant::now();
            let ended = guarded(async { Ok(self.session(&stopping).await) }).await;
            let sentence = ended.unwrap_or_else(|error| {
                tracing::error!(%error, "the connection to Signal was broken off");
                "The connection to Signal has failed because of a mistake in Kuang and is started again; the log has \
                 more."
                    .to_owned()
            });
            *lock(&self.link) = None;
            if stopping.is_cancelled() {
                break;
            }
            failures = if began.elapsed() >= RAN_WELL { 0 } else { failures };
            let pause = growing(SHORTEST_PAUSE, failures, LONGEST_PAUSE);
            failures = failures.saturating_add(1);
            tracing::warn!("signal-cli has ended and is started again in {} s", pause.as_secs());
            tracing::debug!(sentence, "why signal-cli has ended");
            lock(&self.health).phase = Phase::Down(sentence);
            _ = timeout(pause, stopping.cancelled()).await;
        }
    }

    /// From the start of the program to its end. Gives what was wrong.
    async fn session(&self, stopping: &CancellationToken) -> String {
        let started = keep_private(&self.folder)
            .and_then(|()| renew_private(&self.folder.join(UNPACKED)))
            .and_then(|()| Process::start(&self.parts.exe, &self.config.command, &self.arguments(), &self.folder));
        let mut process = match started {
            Ok(process) => process,
            Err(error) => return format!("signal-cli could not be started: {error}."),
        };
        self.restore_held(stopping).await;
        self.sweep().await;
        let mut broken = self.talk(&mut process, stopping).await;
        let patience = if matches!(broken, Broken::Ended) { PATIENCE } else { Duration::ZERO };
        *lock(&self.link) = None;
        let end = process.end(patience).await;
        if process.complaint() == Some(Complaint::InUse) {
            broken = Broken::Said(
                "Another signal-cli is using the account of Kuang; end it, because only one can at a time.".to_owned(),
            );
        }
        match broken {
            Broken::Said(sentence) => sentence,
            Broken::Ended | Broken::Stuck => self.why(end, process.complaint()),
        }
    }

    fn why(&self, end: End, complaint: Option<Complaint>) -> String {
        match (complaint, end) {
            (_, End::NotFound) => not_found(&self.config.command),
            (_, End::NotRunnable) => not_runnable(&self.config.command),
            (Some(Complaint::NotRegistered), _) => format!(
                "The number {} is not registered with signal-cli; stop Kuang, register it with `{}` and `{}`, and start \
                 Kuang again.",
                self.config.account,
                self.command("register"),
                self.command("verify CODE")
            ),
            (Some(Complaint::Java), _) => {
                "signal-cli needs Java 25 or later; install it, or take the build of signal-cli that needs none."
                    .to_owned()
            }
            (_, End::Code(Some(code))) => {
                format!(
                    "signal-cli has ended with code {code} and is started again; with RUST_LOG=debug the log has why."
                )
            }
            (_, End::Code(None)) => "signal-cli was killed and is started again.".to_owned(),
        }
    }

    fn arguments(&self) -> Vec<OsString> {
        let trust = match self.config.trust_new_identities {
            TrustNewIdentities::OnFirstUse => "on-first-use",
            TrustNewIdentities::Always => "always",
        };
        let mut args: Vec<OsString> = vec!["--config".into(), self.folder.clone().into()];
        args.extend(["-a", &self.config.account, "--trust-new-identities", trust, "--scrub-log"].map(Into::into));
        // With `on-start`, messages would come before it is known who is who, and there is no second time.
        args.extend(["jsonRpc", "--receive-mode", "manual", "--ignore-stories"].map(Into::into));
        args
    }

    /// Reads what the program says until it ends, does not answer at its start or has to stop.
    async fn talk(&self, process: &mut Process, stopping: &CancellationToken) -> Broken {
        let (rpc, complaints) = (process.rpc.clone(), Arc::clone(&process.complaints));
        let (lines, program) = process.parts();
        let mut setup = std::pin::pin!(self.set_up(&rpc));
        let mut upkeep = std::pin::pin!(self.ask_again(&rpc));
        let (mut is_ready, mut is_closed) = (false, false);
        // Set once nothing more is expected than what is under way.
        let mut deadline: Option<Instant> = None;
        loop {
            let end = lock(&self.held).next_end(self.parts.group_limit);
            tokio::select! {
                biased;
                () = stopping.cancelled(), if !is_closed => {
                    is_closed = true;
                    *lock(&self.link) = None;
                    rpc.close();
                    deadline = Some(Instant::now() + PATIENCE);
                }
                done = &mut setup, if !is_ready && !is_closed => match done {
                    Ok(()) => {
                        is_ready = true;
                        Process::forgive(&complaints);
                        *lock(&self.link) = Some(rpc.clone());
                        lock(&self.health).phase = Phase::Connected(OffsetDateTime::now_utc());
                        tracing::info!("connected to Signal");
                        self.settle(None, stopping).await;
                    }
                    // What it has said is read to the end all the same.
                    Err(Broken::Ended) => {
                        is_closed = true;
                        deadline = Some(Instant::now() + PATIENCE);
                    }
                    Err(broken) => return broken,
                },
                line = lines.next() => match line {
                    Ok(Some(line)) => self.hear(&rpc, &line, stopping).await,
                    Ok(None) => return Broken::Ended,
                    Err(error) => return Broken::Said(format!("signal-cli cannot be understood: {error}.")),
                },
                () = &mut upkeep, if is_ready && !is_closed => {
                    self.settle(None, stopping).await;
                    upkeep.set(self.ask_again(&rpc));
                }
                () = sleep_until(end.unwrap_or_else(Instant::now)), if end.is_some() && is_ready && !is_closed => {
                    self.settle(None, stopping).await;
                }
                // Something that it has started may hold the pipe open.
                _ = program.wait(), if deadline.is_none() => {
                    is_closed = true;
                    deadline = Some(Instant::now() + LAST_LINES);
                }
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => return Broken::Stuck,
            }
        }
    }

    async fn set_up(&self, rpc: &Rpc) -> Result<(), Broken> {
        let version = match timeout(self.parts.start_limit, rpc.call("version", json!({}))).await {
            Ok(Ok(answer)) => answer["version"].as_str().unwrap_or_default().to_owned(),
            Ok(Err(NoResult::Gone)) => return Err(Broken::Ended),
            Ok(Err(NoResult::Refused(_))) => String::new(),
            Err(_) => {
                let sentence = "signal-cli has started but does not answer; it is started again.";
                return Err(Broken::Said(sentence.to_owned()));
            }
        };
        if let Some(sentence) = too_old(&version) {
            return Err(Broken::Said(sentence));
        }
        self.ask_directory(rpc).await;
        match timeout(SETUP_LIMIT, rpc.call("subscribeReceive", json!({}))).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(NoResult::Gone)) => Err(Broken::Ended),
            Ok(Err(NoResult::Refused(_))) | Err(_) => {
                Err(Broken::Said("signal-cli gives no messages; it is started again.".to_owned()))
            }
        }
    }

    /// Finds out the ACI of Kuang, for mentions, and those of the numbers in the lists, whose owners mostly hide them.
    async fn ask_directory(&self, rpc: &Rpc) {
        let began = Instant::now();
        for attempt in 0..DIRECTORY_ATTEMPTS {
            if *lock(&self.is_asked) {
                return;
            }
            if began.elapsed() >= SETUP_LIMIT {
                break;
            }
            if attempt > 0 {
                sleep(SHORTEST_PAUSE * 2_u32.pow(attempt - 1)).await;
            }
            match self.ask(rpc).await {
                Asked::Answered | Asked::Gone => return,
                // Messages are not subscribed to yet, so none of them is held up or dropped meanwhile.
                Asked::Unreachable => {}
                Asked::Refused => break,
            }
        }
        tracing::warn!("Signal's directory gives no answer, so whoever hides a listed number is not known yet");
    }

    async fn ask(&self, rpc: &Rpc) -> Asked {
        let numbers = lock(&self.people).all_numbers();
        let due = lock(&self.held).due();
        let asked = match timeout(SETUP_LIMIT, rpc.call("getUserStatus", json!({ "recipient": numbers }))).await {
            Ok(Ok(answer)) => {
                self.learn(answer);
                Asked::Answered
            }
            Ok(Err(NoResult::Gone)) => return Asked::Gone,
            Ok(Err(NoResult::Refused(refusal))) if refusal.failure() != Failure::Network => Asked::Refused,
            Ok(Err(NoResult::Refused(_))) | Err(_) => Asked::Unreachable,
        };
        let is_unreachable = matches!(asked, Asked::Unreachable);
        lock(&self.health).is_directory_unreachable = is_unreachable;
        if !is_unreachable {
            lock(&self.held).count(&due);
        }
        asked
    }

    /// Returns when the directory was asked for messages that wait, or has answered for the first time. Lines are read
    /// meanwhile, because the answer is one of them.
    async fn ask_again(&self, rpc: &Rpc) {
        let began = Instant::now();
        let mut earliest = began;
        loop {
            let for_messages = lock(&self.held).next_ask().map(|at| at.max(earliest));
            let at = for_messages.or_else(|| (!*lock(&self.is_asked)).then(|| began.max(earliest) + DIRECTORY_AGAIN));
            let over = async {
                match at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = over => {}
                () = self.has_held.notified() => continue,
            }
            match self.ask(rpc).await {
                Asked::Answered | Asked::Refused => return,
                Asked::Unreachable => earliest = Instant::now() + UNREACHABLE_PAUSE,
                Asked::Gone => std::future::pending().await,
            }
        }
    }

    fn learn(&self, answer: Value) {
        let Ok(found) = serde_json::from_value::<Vec<Status>>(answer) else { return };
        let mut unknown = 0;
        let mut people = lock(&self.people);
        for Status { recipient, uuid } in found {
            match uuid {
                Some(uuid) => people.learn(&recipient, uuid),
                None => unknown += 1,
            }
        }
        drop(people);
        let was_asked = std::mem::replace(&mut *lock(&self.is_asked), true);
        if unknown > 0 && !was_asked {
            tracing::warn!(
                unknown,
                "some numbers in app.signal are not in Signal's directory; whoever hides such a number is only known by \
                 the ACI"
            );
        }
    }

    /// Nothing if it is clear, or has stayed unclear, whom the message is from and for.
    fn doubt(&self, envelope: &Envelope) -> Option<Doubt> {
        let doubt = envelope.doubt(&lock(&self.people))?;
        let held = lock(&self.held);
        let is_stranger = doubt.sender.as_ref().is_some_and(|aci| held.is_unknown(aci));
        let is_for_others = doubt.is_perhaps_for_kuang && held.is_unknown(WHO_IS_KUANG);
        (!is_stranger && !is_for_others).then_some(doubt)
    }

    /// If the disk still refuses at a shutdown, the message is in memory only.
    async fn hold(&self, message: Message, stopping: &CancellationToken) {
        lock(&self.held).add(message);
        self.has_held.notify_one();
        self.save_held(stopping).await;
    }

    async fn save_held(&self, stopping: &CancellationToken) {
        let (file, content) = {
            let held = lock(&self.held);
            (held.file(), Arc::new(held.content()))
        };
        let write = || {
            let (file, content) = (file.clone(), Arc::clone(&content));
            let written = tokio::task::spawn_blocking(move || held::write(&file, &content));
            async { written.await.map_err(io::Error::other).flatten().map_err(|e| OcError::internal(e).into()) }.boxed()
        };
        self.keep_trying(write, stopping).await;
    }

    /// Also after a panic, which loses what is in memory.
    async fn restore_held(&self, stopping: &CancellationToken) {
        if !lock(&self.held).is_empty() {
            return;
        }
        let file = lock(&self.held).file();
        let content = match tokio::fs::read(&file).await {
            Ok(content) => Some(content),
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(_) => None,
        };
        let restored = |line: &[u8]| Some(Message::new(line.to_vec(), received(line)?.envelope.chat()?, Vec::new()));
        let messages: Vec<Option<Message>> =
            held::whole_lines(content.as_deref().unwrap_or_default()).map(restored).collect();
        let is_damaged = content.is_none() || messages.iter().any(Option::is_none);
        lock(&self.held).put(messages.into_iter().flatten().collect());
        if is_damaged {
            let aside = file.with_extension(format!("unreadable-{}", OffsetDateTime::now_utc().unix_timestamp()));
            let moved = tokio::fs::rename(&file, &aside).await;
            tracing::error!(
                aside = %aside.display(),
                is_moved = moved.is_ok(),
                "messages from Signal that wait for the directory cannot be read, so their file is put aside"
            );
            self.save_held(stopping).await;
        }
    }

    /// Takes the messages whose sender is known by now, and leaves out those that have waited long enough and all of the
    /// chat `now`.
    /// The others of a chat stay behind the first one that goes on waiting.
    async fn settle(&self, now: Option<&str>, stopping: &CancellationToken) {
        let waiting = lock(&self.held).take();
        let before = waiting.len();
        let mut messages = Vec::with_capacity(before);
        for message in waiting {
            let Some(incoming) = received(&message.line) else { continue };
            lock(&self.people).see(&incoming.envelope);
            messages.push((message, incoming));
        }
        let (mut left, mut chats) = (Vec::new(), HashSet::new());
        for (mut message, incoming) in messages {
            if chats.contains(&message.chat) {
                left.push(message);
                continue;
            }
            let has_held_up = message.end(self.parts.group_limit).is_some_and(|end| end <= Instant::now());
            let is_over = has_held_up || now == Some(&*message.chat) || !lock(&self.held).may_ask();
            let doubt = self.doubt(&incoming.envelope).filter(|_| !is_over);
            if doubt.is_none() {
                self.leave_out(&incoming.envelope);
            }
            message.unclear = doubt.map(Doubt::questions).unwrap_or_default();
            if !message.unclear.is_empty() || !self.take(&incoming, stopping).await {
                chats.insert(message.chat.clone());
                left.push(message);
            }
        }
        let is_changed = left.len() != before;
        lock(&self.held).put(left);
        // If that fails, they are taken once more after the next start, and known by their events.
        if is_changed {
            self.save_held(stopping).await;
        }
    }

    /// Says that nobody waits any longer to know whom the message is from and for, if that is not clear.
    fn leave_out(&self, envelope: &Envelope) {
        let Some(doubt) = envelope.doubt(&lock(&self.people)) else { return };
        let Some(aci) = doubt.sender else {
            tracing::info!(
                "a message of somebody in the lists was left out, because it mentions somebody who may be Kuang, and the \
                 ACI of Kuang is not known"
            );
            return;
        };
        lock(&self.health).unknown = Some(aci.clone());
        // Otherwise the service names who it was, if the message reaches it.
        let is_for_kuang = envelope.message(&lock(&self.people)).is_some();
        if is_for_kuang && !lock(&self.held).is_unknown(&aci) {
            return;
        }
        let mut named = lock(&self.named);
        if named.len() < MOST_STRANGERS && named.insert(aci.clone()) {
            tracing::info!(
                aci,
                "somebody who hides the number has written and is in no list; add this ACI to app.signal.owners if it is \
                 you"
            );
        }
    }

    async fn hear(&self, rpc: &Rpc, line: &[u8], stopping: &CancellationToken) {
        let params = match rpc.hear(line) {
            Said::Answer => return,
            Said::Unknown => {
                tracing::debug!(bytes = line.len(), "a line of signal-cli was left out");
                return;
            }
            Said::Received(params) => params,
        };
        lock(&self.health).is_unreachable = false;
        match serde_json::from_value::<Given>(params) {
            Ok(given) => {
                let incoming = given.incoming();
                self.receive(line, &incoming, stopping).await;
            }
            Err(_) => {
                tracing::warn!("a message from Signal has a form that Kuang does not know, and was left out");
                self.hear_odd(line, stopping).await;
            }
        }
    }

    /// Tells the chat, if somebody in the lists has written there to Kuang.
    async fn hear_odd(&self, line: &[u8], stopping: &CancellationToken) {
        let Some(arrived) = wire::odd(line, &lock(&self.people)) else { return };
        if !self.parts.service.parts().settings.admits(SIGNAL, &arrived) {
            return;
        }
        let save = || self.parts.service.arrived_unread(SIGNAL, &arrived, Why::OddForm).boxed();
        self.keep_trying(save, stopping).await;
    }

    /// Takes the message, or lets it wait. In a chat, none overtakes another.
    async fn receive(&self, line: &[u8], incoming: &Incoming, stopping: &CancellationToken) {
        let envelope = &incoming.envelope;
        let is_new = lock(&self.people).see(envelope);
        if is_new && !lock(&self.held).is_empty() {
            self.settle(None, stopping).await;
        }
        if let Some(chat) = envelope.chat() {
            let unclear = self.doubt(envelope).map(Doubt::questions).unwrap_or_default();
            let is_for_kuang = envelope.message(&lock(&self.people)).is_some();
            let (waits, has_room) = {
                let mut held = lock(&self.held);
                (!unclear.is_empty() && held.may_ask() || is_for_kuang && held.has_of(&chat), held.has_room(line))
            };
            if waits && has_room {
                return self.hold(Message::new(line.to_vec(), chat, unclear), stopping).await;
            }
            if waits {
                self.settle(Some(&chat), stopping).await;
            }
            self.leave_out(envelope);
        }
        self.take(incoming, stopping).await;
    }

    /// Returns once the message is saved or is none for Kuang, because it does not come again. False if it was given up.
    async fn take(&self, incoming: &Incoming, stopping: &CancellationToken) -> bool {
        let envelope = &incoming.envelope;
        let (sender, arrived, is_listed) = {
            let people = lock(&self.people);
            let sender = people.completed(envelope.sender());
            let is_listed = people.listed(&sender).is_some();
            (sender, envelope.message(&people), is_listed)
        };
        if let Some(id) = sender.id().filter(|_| is_listed) {
            let mut health = lock(&self.health);
            if incoming.has_changed_key() {
                tracing::warn!("somebody in the lists has a new identity key, so their messages cannot be read");
                health.changed.insert(id.to_owned());
            } else if arrived.is_some() {
                health.changed.remove(id);
            }
        }
        let settings = &self.parts.service.parts().settings;
        let arrived = match arrived {
            Some(arrived) if settings.admits(SIGNAL, &arrived) => arrived,
            other => {
                let is_named = sender.aci.as_ref().is_some_and(|aci| lock(&self.held).is_unknown(aci));
                // The service names who it was.
                if let Some(stranger) = other.filter(|_| !is_named) {
                    _ = self.parts.service.arrived(SIGNAL, vec![stranger], None).await;
                }
                self.forget_files(envelope.files()).await;
                return true;
            }
        };
        let old = match (&sender.aci, &sender.number) {
            (Some(_), Some(number)) if envelope.is_direct() => Some(format!("user:{number}")),
            _ => None,
        };
        // Such as that of a long text, which the message has too, or what was to be seen once.
        let files = envelope.files().filter(|id| !arrived.media.iter().any(|media| id_of(media) == Some(id)));
        self.forget_files(files).await;
        self.save(arrived, old.as_deref(), stopping).await
    }

    async fn save(&self, arrived: Arrived, old_address: Option<&str>, stopping: &CancellationToken) -> bool {
        let arrived = &arrived;
        let save = || {
            async move {
                if let Some(old) = old_address {
                    self.parts.service.parts().store.readdress(SIGNAL, old, &arrived.address).await?;
                }
                self.parts.service.arrived(SIGNAL, vec![arrived.clone()], None).await.map(|_| ())
            }
            .boxed()
        };
        self.keep_trying(save, stopping).await
    }

    /// Tries until it has worked, or until the program would be killed at a shutdown.
    async fn keep_trying<'a>(
        &self,
        save: impl Fn() -> BoxFuture<'a, Result<(), Error>>,
        stopping: &CancellationToken,
    ) -> bool {
        let keep_trying = async {
            let mut pause = Duration::from_millis(100);
            while let Err(error) = save().await {
                tracing::error!(%error, "a message from Signal could not be saved and is tried again");
                lock(&self.health).unsaved = Some(match error {
                    Error::Config(sentence) => format!("Messages from Signal cannot be saved. {sentence}"),
                    _ => "Messages from Signal cannot be saved; look at the log and at the free space of the disk."
                        .to_owned(),
                });
                sleep(pause).await;
                pause = (pause * 2).min(LONGEST_SAVE_PAUSE);
            }
            lock(&self.health).unsaved = None;
        };
        let too_long = async {
            stopping.cancelled().await;
            // The same for all that are left, or each of them would hold up the shutdown.
            let until = *lock(&self.last_save).get_or_insert_with(|| Instant::now() + PATIENCE);
            sleep_until(until).await;
        };
        tokio::select! {
            biased;
            () = keep_trying => true,
            () = too_long => {
                tracing::error!("a message from Signal was given up, because it could not be saved");
                false
            }
        }
    }

    /// Anybody can send files to the number of Kuang, and `signal-cli` keeps all of them.
    async fn forget_files(&self, ids: impl Iterator<Item = &str>) {
        for id in ids {
            if let Some(path) = self.attachment(id) {
                _ = tokio::fs::remove_file(path).await;
            }
        }
    }

    /// The names of the files that messages still wait for.
    async fn awaited(&self) -> Result<HashSet<String>, Error> {
        let media = self.parts.service.parts().store.media_to_fetch(SIGNAL).await?;
        let mut awaited: HashSet<String> = media.iter().filter_map(id_of).map(str::to_owned).collect();
        for incoming in lock(&self.held).lines().filter_map(received) {
            awaited.extend(incoming.envelope.files().map(str::to_owned));
        }
        Ok(awaited)
    }

    /// Deletes old files that were left behind: after a kill, or because they are of something that Kuang does not
    /// read. A young one can be of a message that the program has not given yet.
    async fn sweep(&self) {
        let awaited = match self.awaited().await {
            Ok(awaited) => awaited,
            Err(error) => {
                tracing::error!(%error, "it is not known which files from Signal are still needed, so all are kept");
                return;
            }
        };
        let folder = self.folder.join(ATTACHMENTS);
        let swept = tokio::task::spawn_blocking(move || remove_old(&folder, &awaited)).await;
        if let Err(error) = swept.map_err(io::Error::other).flatten() {
            tracing::warn!(%error, "old files from Signal could not be deleted");
        }
    }

    /// Nothing if the id is no name of a file in the folder.
    fn attachment(&self, id: &str) -> Option<PathBuf> {
        let mut parts = Path::new(id).components();
        let is_name = matches!((parts.next(), parts.next()), (Some(Component::Normal(name)), None) if name == id);
        (is_name && !id.contains('\0')).then(|| self.folder.join(ATTACHMENTS).join(id))
    }

    fn rpc(&self) -> Result<Rpc, SendError> {
        lock(&self.link).clone().ok_or_else(|| {
            let reason = match self.state() {
                State::Failing(sentence) => sentence,
                _ => "Signal is not connected yet.".to_owned(),
            };
            SendError::Later { after: None, reason }
        })
    }

    /// Gives the time that Signal knows the message by.
    async fn deliver(&self, params: Value, person: Option<&str>) -> Result<Option<String>, SendError> {
        let gone = "signal-cli has ended before it was known whether the message has gone.";
        let later = |reason: &str| SendError::Later { after: None, reason: reason.to_owned() };
        let answer = timeout(SEND_LIMIT, self.rpc()?.call("send", params)).await;
        match answer.map_err(|_| later("signal-cli does not answer."))? {
            Ok(sent) => {
                lock(&self.health).is_unreachable = false;
                Ok(sent["timestamp"].as_i64().map(|at| at.to_string()))
            }
            Err(NoResult::Gone) => Err(later(gone)),
            Err(NoResult::Refused(refusal)) => Err(self.why_not_sent(&refusal, person)),
        }
    }

    /// What `signal-cli` says itself is not passed on, because it has numbers in it.
    fn why_not_sent(&self, refusal: &Refusal, person: Option<&str>) -> SendError {
        let failure = refusal.failure();
        tracing::debug!(code = refusal.code, ?failure, "signal-cli has not sent a message");
        let later = |reason: &str| SendError::Later { after: None, reason: reason.to_owned() };
        let never = |reason: &str| SendError::Never(reason.to_owned());
        lock(&self.health).is_unreachable = failure == Failure::Network;
        match failure {
            Failure::Network => later("Signal's servers cannot be reached."),
            Failure::RateLimit { after, token: None } => {
                SendError::Later { after, reason: "Signal takes no more messages for a while.".to_owned() }
            }
            Failure::RateLimit { after, token: Some(token) } => {
                let command =
                    self.command(&format!("submitRateLimitChallenge --challenge {} --captcha CAPTCHA", quoted(&token)));
                let reason = format!(
                    "Signal wants to know whether a person is sending. Solve the CAPTCHA at \
                     https://signalcaptchas.org/challenge/generate.html, stop Kuang, run `{command}` and start Kuang \
                     again, or wait."
                );
                SendError::Later { after, reason }
            }
            Failure::NotReady => later("The keys of a device there could not be fetched."),
            Failure::Broken => later("signal-cli has failed to send it."),
            Failure::Identity(whose) => SendError::Never(self.changed_key(person.or(whose.as_deref()))),
            Failure::Unregistered => never("This person is no longer registered with Signal."),
            Failure::NotInGroup => never("Kuang cannot write in this group, or is no longer in it."),
            Failure::Unsuited => never("signal-cli refuses this message."),
        }
    }

    /// For what is only a courtesy.
    async fn mention(&self, method: &str, params: Value) {
        let Ok(rpc) = self.rpc() else { return };
        if rpc.call(method, params).await.is_err() {
            tracing::debug!(method, "signal-cli has not done this");
        }
    }
}

/// The name that `signal-cli` has given the file.
fn id_of(media: &Media) -> Option<&str> {
    media.source["id"].as_str()
}

fn remove_old(folder: &Path, but: &HashSet<String>) -> io::Result<()> {
    let entries = match std::fs::read_dir(folder) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        // The inbox may delete it at the same time.
        let about = match entry.metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            about => about?,
        };
        let is_old = about.modified()?.elapsed().is_ok_and(|age| age > OLD);
        let is_awaited = entry.file_name().to_str().is_some_and(|name| but.contains(name));
        if is_old && !is_awaited && !about.is_dir() {
            match std::fs::remove_file(entry.path()) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                removed => removed?,
            }
        }
    }
    Ok(())
}

/// Forgets the attempts that have failed, because this is the next one, and those after which nobody tries again.
fn forget_over(sending: &mut HashMap<String, (Instant, Sending)>) {
    sending.retain(|_, (began, sending)| began.elapsed() < TOO_OLD && !matches!(sending.peek(), Some(Err(_))));
}

/// A line that has been understood before.
fn received(line: &[u8]) -> Option<Incoming> {
    let mut line: Value = serde_json::from_slice(line).ok()?;
    serde_json::from_value::<Given>(line["params"].take()).ok().map(Given::incoming)
}

/// The person of a chat, or the group.
enum To<'a> {
    Person(&'a str),
    Group(&'a str),
}

impl<'a> To<'a> {
    fn of(chat: &'a Chat) -> Self {
        let address = chat.address.as_str();
        match address.strip_prefix("group:") {
            Some(group) => Self::Group(group),
            None => Self::Person(address.strip_prefix("user:").unwrap_or(address)),
        }
    }

    fn params(&self) -> Value {
        match self {
            Self::Person(person) => json!({ "recipient": [person] }),
            Self::Group(group) => json!({ "groupId": group }),
        }
    }
}

/// A command for `signal-cli` that the owner can copy. Whatever another user than the one of the service writes into the
/// folder, the service cannot read.
pub(super) fn command_line(config: &config::Signal, folder: &Path, of_service: bool, rest: &str) -> String {
    let (program, folder) = (config.command.display().to_string(), folder.display().to_string());
    let around = if of_service { format!("{AS_THE_SERVICE} ") } else { String::new() };
    format!("{around}{} --config {} -a {} {rest}", quoted(&program), quoted(&folder), config.account)
}

pub(super) fn not_found(program: &Path) -> String {
    format!(
        "The program {} was not found; install signal-cli 0.14.9 or later, or set app.signal.command to its path.",
        program.display()
    )
}

pub(super) fn not_runnable(program: &Path) -> String {
    format!("The program {} may not be run; check app.signal.command and its permissions.", program.display())
}

/// Nothing for a version that can be used, or cannot be read.
pub(super) fn too_old(version: &str) -> Option<String> {
    // As in `0.14.12-SNAPSHOT`.
    let digits = |part: &str| part.split(|c: char| !c.is_ascii_digit()).next().and_then(|part| part.parse().ok());
    let numbers: Vec<u32> = version.split('.').map_while(digits).collect();
    let is_too_old = !numbers.is_empty() && numbers[..] < OLDEST[..];
    is_too_old.then(|| format!("signal-cli {version} is too old; install version 0.14.9 or later."))
}

/// Empty, because the program leaves behind what it has unpacked.
fn renew_private(folder: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(folder) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => DirBuilder::new().mode(0o700).create(folder),
    }
}

fn add_text(params: &mut Value, markdown: &str) {
    let Styled { text, styles } = styled(markdown);
    if text.is_empty() {
        return;
    }
    params["message"] = text.into();
    if !styles.is_empty() {
        params["textStyle"] = styles.iter().map(ToString::to_string).collect();
    }
}

fn data_uri(name: &str, mime: &str, bytes: &[u8]) -> String {
    // Its parameters would be taken for those of the address.
    let mime = mime.split(';').next().unwrap_or_default().trim();
    let name = utf8_percent_encode(name, NON_ALPHANUMERIC);
    format!("data:{mime};filename={name};base64,{}", STANDARD.encode(bytes))
}

/// No more than one byte beyond `most`.
fn read_file(path: &Path, most: u64) -> io::Result<Vec<u8>> {
    // A link or a pipe is nothing that `signal-cli` has put there.
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take(most.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl Channel for Signal {
    fn name(&self) -> ChannelName {
        SIGNAL
    }

    fn state(&self) -> State {
        self.inner.state()
    }

    fn parts(&self, markdown: &str) -> Vec<String> {
        cut_for_signal(markdown)
    }

    /// A chat with a person has no other readers, so it goes by the list that the person is in.
    fn readers<'a>(&'a self, chat: &'a Chat) -> BoxFuture<'a, Result<ChatKind, SendError>> {
        async move {
            let parts = self.inner.parts.service.parts();
            let lists = |kind, sender: &str| parts.settings.lists(SIGNAL, kind, &chat.address, sender);
            if let To::Group(_) = To::of(chat) {
                let unlisted = || SendError::Never("This group is no longer in app.signal.groups.".to_owned());
                return lists(ChatKind::Group, "").then_some(ChatKind::Group).ok_or_else(unlisted);
            }
            let sender = parts.store.last_sender(chat.id).await.map_err(|error| {
                tracing::error!(%error, "it is not known who is in a chat");
                SendError::Later { after: None, reason: "It could not be looked up who is in this chat.".to_owned() }
            })?;
            let sender = sender.unwrap_or_default();
            [ChatKind::Owner, ChatKind::Guest]
                .into_iter()
                .find(|kind| lists(*kind, &sender))
                .ok_or_else(|| SendError::Never("This person is no longer in the lists of app.signal.".to_owned()))
        }
        .boxed()
    }

    fn send<'a>(
        &'a self,
        chat: &'a Chat,
        key: &'a str,
        what: Part<'a>,
    ) -> BoxFuture<'a, Result<Option<String>, SendError>> {
        async move {
            let to = To::of(chat);
            let mut params = to.params();
            match what {
                Part::Text(markdown) => add_text(&mut params, markdown),
                Part::File { bytes: [], .. } => {
                    return Err(SendError::Never("Signal takes no empty file.".to_owned()));
                }
                Part::File { name, mime, bytes, caption } => {
                    add_text(&mut params, caption);
                    params["attachment"] = json!([data_uri(name, mime, bytes)]);
                }
            }
            let person = match to {
                To::Person(person) => Some(person.to_owned()),
                To::Group(_) => None,
            };
            let sending = {
                let mut all = lock(&self.inner.sending);
                forget_over(&mut all);
                all.entry(key.to_owned())
                    .or_insert_with(|| {
                        let inner = Arc::clone(&self.inner);
                        let task = tokio::spawn(async move { inner.deliver(params, person.as_deref()).await });
                        let broken_off =
                            |_| Err(SendError::Later { after: None, reason: "Sending was broken off.".to_owned() });
                        (Instant::now(), task.map(move |sent| sent.unwrap_or_else(broken_off)).boxed().shared())
                    })
                    .1
                    .clone()
            };
            let sent = sending.await;
            lock(&self.inner.sending).remove(key);
            sent
        }
        .boxed()
    }

    fn fetch<'a>(&'a self, media: &'a Media, most: u64) -> BoxFuture<'a, Result<Vec<u8>, SendError>> {
        async move {
            let path = id_of(media).and_then(|id| self.inner.attachment(id));
            let missing = || SendError::Never("signal-cli has not downloaded it.".to_owned());
            let path = path.ok_or_else(missing)?;
            let read = tokio::task::spawn_blocking(move || read_file(&path, most)).await;
            let bytes = read.map_err(io::Error::other).flatten().map_err(|error| {
                tracing::debug!(%error, "a file from Signal could not be read");
                missing()
            })?;
            if bytes.len() as u64 > most {
                return Err(SendError::Never("It is too large.".to_owned()));
            }
            Ok(bytes)
        }
        .boxed()
    }

    fn forget<'a>(&'a self, media: &'a Media) -> BoxFuture<'a, ()> {
        async move {
            let Some(id) = id_of(media) else { return };
            // The same file can have come with another message.
            if self.inner.awaited().await.is_ok_and(|awaited| !awaited.contains(id)) {
                self.inner.forget_files(std::iter::once(id)).await;
            }
        }
        .boxed()
    }

    fn typing<'a>(&'a self, chat: &'a Chat, on: bool) -> BoxFuture<'a, ()> {
        async move {
            let mut params = To::of(chat).params();
            if !on {
                params["stop"] = true.into();
            }
            self.inner.mention("sendTyping", params).await;
        }
        .boxed()
    }

    fn read<'a>(&'a self, _: &'a Chat, event: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
        async move {
            // The event has the sender as Signal knows them, and `sender` has them as the lists do.
            let Some((person, at)) = event.rsplit_once(':') else { return };
            let Ok(at) = at.parse::<i64>() else { return };
            let params = json!({ "recipient": person, "targetTimestamp": at, "type": "read" });
            self.inner.mention("sendReceipt", params).await;
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn what_came_of_an_attempt_is_not_remembered_for_ever() {
        let mut all = HashMap::new();
        let mut add = |key: &str, result: Result<Option<String>, SendError>| {
            let sending = std::future::ready(result).boxed().shared();
            _ = sending.clone().now_or_never();
            all.insert(key.to_owned(), (Instant::now(), sending));
        };
        add("old", Ok(None));
        tokio::time::advance(TOO_OLD).await;
        add("failed", Err(SendError::Never("No.".to_owned())));
        add("sent", Ok(None));
        forget_over(&mut all);
        assert_eq!(all.into_keys().collect::<Vec<_>>(), ["sent"]);
    }
}
