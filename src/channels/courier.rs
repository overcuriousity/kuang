//! The loop that tells the chats of the messengers what they are to be told.

use std::sync::Arc;
use std::time::Duration;

use oc_kit::OcError;
use time::OffsetDateTime;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::{
    ABREAST, Attempts, Channel, ChannelName, ChannelParts, ChatKind, FOR_OWNER, PATIENCE, Parcel, Part, SendError,
    State, too_slow,
};
use crate::background::looping::{Lanes, Looping, guarded, pause};
use crate::error::Error;
use crate::store::{Chat, Outgoing, Store};

/// How often it looks when nothing has woken it.
const LONGEST: Duration = Duration::from_secs(60);
/// How long an answer waits for a check that takes little time.
const HOLD: Duration = Duration::from_secs(30);
/// How long after a start nothing is sent by a messenger that is not connected yet. `signal-cli` can take 90 s.
const LONGEST_START: Duration = Duration::from_secs(2 * 60);
const LOOK_AGAIN: Duration = Duration::from_millis(500);
const READERS_TIMEOUT: Duration = Duration::from_secs(30);
const TEXT_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// What cannot be sent for as long is given up.
pub(super) const TOO_OLD: Duration = Duration::from_secs(24 * 60 * 60);
/// What has waited for as long, because its messenger was away, is of no use to anybody without being looked at.
const FORGOTTEN: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const WAITED: &str = "This has waited for more than a week, so it was not sent by itself.";
const SHORTEST_WAIT: Duration = Duration::from_secs(5);
const OTHERS_READ: &str = "Others can read this chat by now, so this was not sent.";
const BROKEN: &str = "Kuang could not send this because of an error of its own, which is in the log.";

/// The only one that sends what is in the outbox, or two could send the same.
pub struct Courier(Looping);

impl Courier {
    pub fn start(parts: ChannelParts) -> Self {
        let settings = &parts.service.parts().settings;
        // A language model as judge would take too long.
        let waits = settings.checks.answers && settings.decision.as_ref().is_some_and(|decision| decision.active);
        Self(Looping::start_until("courier", |stopping| {
            let hold = waits.then_some(HOLD);
            Rounds {
                parts,
                hold,
                lanes: Lanes::new(ABREAST, FOR_OWNER),
                attempts: Attempts::default(),
                connecting: Connecting { began: Instant::now(), done: Vec::new() },
                failures: 0,
                collect_at: Instant::now(),
                stopping,
            }
            .go_on()
        }))
    }

    /// Lets each message under way go out for a few seconds, and begins no other.
    pub async fn shutdown(&self) {
        self.0.shutdown().await;
    }
}

/// The messengers that have been connected since the start. An attempt before that cannot succeed, and its failure would
/// cover up that something may have gone before a kill, which a correction has to know.
struct Connecting {
    began: Instant,
    done: Vec<ChannelName>,
}

impl Connecting {
    fn is_awaited(&mut self, name: ChannelName, state: impl FnOnce() -> State) -> bool {
        if self.began.elapsed() >= LONGEST_START || self.done.contains(&name) {
            return false;
        }
        let is_there = matches!(state(), State::Connected { .. });
        self.done.extend(is_there.then_some(name));
        !is_there
    }
}

struct Rounds {
    parts: ChannelParts,
    hold: Option<Duration>,
    lanes: Lanes,
    attempts: Attempts,
    connecting: Connecting,
    /// How often in a row it was not known of every chat what it is to be told.
    failures: u32,
    collect_at: Instant,
    stopping: CancellationToken,
}

impl Rounds {
    async fn go_on(mut self) {
        loop {
            let next = guarded(self.round()).await.unwrap_or_else(|error| {
                tracing::error!(%error, "what is to be sent to the messengers is looked at again in a moment");
                Instant::now() + SHORTEST_WAIT
            });
            tokio::select! {
                () = self.stopping.cancelled() => break,
                () = self.parts.store().courier_nudged() => self.collect_at = Instant::now(),
                () = self.lanes.ended() => {}
                () = tokio::time::sleep_until(next) => {}
            }
        }
        self.lanes.finish(PATIENCE).await;
    }

    /// Gives the time of the next one.
    async fn round(&mut self) -> Result<Instant, Error> {
        if self.collect_at <= Instant::now() {
            self.collect().await;
        }
        let now = OffsetDateTime::now_utc();
        let mut next = self.collect_at;
        for due in self.parts.store().chats_to_send().await? {
            let Some(channel) = self.parts.channel(due.channel) else { continue };
            if self.connecting.is_awaited(due.channel, || channel.state()) {
                next = next.min(Instant::now() + LOOK_AGAIN);
                continue;
            }
            if let Some(at) = due.at.filter(|at| *at > now) {
                next = next.min(Instant::now() + until(at, now));
                continue;
            }
            // It waits as one of a messenger that is not configured does.
            if !self.parts.is_listed(&self.parts.store().chat(due.chat).await?).await? {
                continue;
            }
            let work = send_all(self.parts.clone(), self.stopping.clone(), due.chat, self.attempts.clone());
            self.lanes.start(due.chat, due.kind == ChatKind::Owner, work);
        }
        Ok(self.lanes.next().map_or(next, |over| next.min(over)))
    }

    /// Puts into the outbox what is new, and notes when to do so again if nothing wakes the loop before.
    async fn collect(&mut self) {
        let now = OffsetDateTime::now_utc();
        let (unfinished, again_at) = match self.parts.store().collect(now, self.hold).await {
            Ok(collected) => (collected.unfinished, collected.again_at),
            Err(error) => {
                tracing::error!(%error, "it is not known what the chats are to be told");
                (true, None)
            }
        };
        let mut wait = LONGEST;
        if unfinished {
            wait = wait.min(pause(self.failures));
            self.failures = self.failures.saturating_add(1);
        } else {
            self.failures = 0;
        }
        if let Some(at) = again_at {
            wait = wait.min(until(at, now));
        }
        self.collect_at = Instant::now() + wait;
    }
}

fn until(at: OffsetDateTime, now: OffsetDateTime) -> Duration {
    Duration::try_from(at - now).unwrap_or_default()
}

enum Outcome {
    Gone,
    /// What is left goes after the next start.
    Stopped,
    Failed(SendError),
}

/// Sends what waits for the chat until nothing does, or until it has to wait again.
async fn send_all(
    parts: ChannelParts,
    stopping: CancellationToken,
    chat: i64,
    attempts: Attempts,
) -> Result<(), Error> {
    let store = parts.store();
    let chat = store.chat(chat).await?;
    let Some(channel) = parts.channel(chat.channel) else { return Ok(()) };
    let delivery = Delivery { parts: &parts, channel, chat: &chat, stopping: &stopping };
    while !stopping.is_cancelled() {
        // Known before it is read, because reading it can be what fails.
        let Some(first) = store.first_parcel(chat.id).await? else { return Ok(()) };
        match guarded(delivery.send_next()).await {
            Ok(goes_on) => {
                attempts.forget(chat.id);
                if !goes_on {
                    return Ok(());
                }
            }
            Err(error) if attempts.are_over(chat.id, first) => {
                tracing::error!(parcel = first, %error, "this could not be sent to a chat and is given up");
                store.fail(first, BROKEN).await?;
                attempts.forget(chat.id);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn is_older(parcel: &Outgoing, than: Duration) -> bool {
    OffsetDateTime::now_utc() - parcel.created_at >= than
}

async fn put_back(store: &Store, chat: &Chat, parcel: &Outgoing, error: SendError) -> Result<(), Error> {
    let channel = chat.channel.title();
    let reason = match error {
        SendError::Later { after, reason } if !is_older(parcel, TOO_OLD) => {
            let wait = after.map_or_else(|| pause(parcel.tries), |after| after.clamp(SHORTEST_WAIT, TOO_OLD));
            tracing::warn!(
                channel,
                parcel = parcel.id,
                "sending has failed and is tried again in {} s",
                wait.as_secs()
            );
            tracing::debug!(parcel = parcel.id, reason, "why sending has failed");
            store.send_later(parcel.id, OffsetDateTime::now_utc() + wait, &reason).await?;
            return Ok(());
        }
        SendError::Later { reason, .. } | SendError::Never(reason) => reason,
    };
    tracing::warn!(channel, parcel = parcel.id, "a message was given up");
    tracing::debug!(parcel = parcel.id, reason, "why a message was given up");
    store.fail(parcel.id, &reason).await?;
    Ok(())
}

struct Delivery<'a> {
    parts: &'a ChannelParts,
    channel: &'a Arc<dyn Channel>,
    chat: &'a Chat,
    stopping: &'a CancellationToken,
}

impl Delivery<'_> {
    /// False when nothing more is to be sent now.
    async fn send_next(&self) -> Result<bool, Error> {
        let store = self.parts.store();
        let next = store.next_parcel(self.chat.id, OffsetDateTime::now_utc()).await?;
        let Some(parcel) = next else { return Ok(false) };
        // Something may have been decided or said since it was looked at.
        if !store.begin_send(parcel.id).await? {
            return Ok(true);
        }
        if is_older(&parcel, FORGOTTEN) {
            store.fail(parcel.id, WAITED).await?;
            return Ok(true);
        }
        match self.deliver(&parcel).await? {
            Outcome::Gone => _ = store.sent(parcel.id).await?,
            Outcome::Stopped => return Ok(false),
            Outcome::Failed(error) => put_back(store, self.chat, &parcel, error).await?,
        }
        Ok(true)
    }

    /// Sends the parts that have not gone.
    async fn deliver(&self, parcel: &Outgoing) -> Result<Outcome, Error> {
        match &parcel.parcel {
            Parcel::Text { markdown } => {
                self.deliver_texts(parcel.id, parcel.part as usize, &self.channel.parts(markdown)).await
            }
            Parcel::File { file, caption } => {
                // What is too long for one message goes on after the file.
                let captions = self.channel.parts(caption);
                if parcel.part > 0 {
                    return self.deliver_texts(parcel.id, parcel.part as usize, &captions).await;
                }
                let gone =
                    |what: &str| Outcome::Failed(SendError::Never(format!("The file{what} is no longer there.")));
                let saved = match self.parts.store().file_in(self.chat.thread, *file).await {
                    Ok(saved) => saved,
                    Err(Error::Kit(OcError::NotFound)) => return Ok(gone("")),
                    Err(error) => return Err(error),
                };
                let bytes = match self.parts.service.parts().files.read(&saved.sha256).await {
                    Ok(bytes) => bytes,
                    Err(Error::Kit(OcError::NotFound)) => return Ok(gone(&format!(" {}", saved.name))),
                    Err(error) => return Err(error),
                };
                let part = Part::File {
                    name: &saved.name,
                    mime: &saved.mime,
                    bytes: &bytes,
                    caption: captions.first().map_or("", String::as_str),
                };
                match self.send(parcel.id, 0, part, FILE_TIMEOUT).await {
                    Ok(event) => _ = self.parts.store().sent_part(parcel.id, event.as_deref()).await?,
                    Err(error) => return Ok(Outcome::Failed(error)),
                }
                self.deliver_texts(parcel.id, 1, &captions).await
            }
        }
    }

    async fn deliver_texts(&self, parcel: i64, from: usize, pieces: &[String]) -> Result<Outcome, Error> {
        for (number, piece) in pieces.iter().enumerate().skip(from) {
            if self.stopping.is_cancelled() {
                return Ok(Outcome::Stopped);
            }
            match self.send(parcel, number, Part::Text(piece), TEXT_TIMEOUT).await {
                Ok(event) => _ = self.parts.store().sent_part(parcel, event.as_deref()).await?,
                Err(error) => return Ok(Outcome::Failed(error)),
            }
        }
        Ok(Outcome::Gone)
    }

    async fn send(
        &self,
        parcel: i64,
        number: usize,
        part: Part<'_>,
        most: Duration,
    ) -> Result<Option<String>, SendError> {
        // Each time anew, because somebody can join between two parts.
        let readers = timeout(READERS_TIMEOUT, self.channel.readers(self.chat)).await.unwrap_or_else(|_| too_slow())?;
        if !self.chat.kind.allows(readers) {
            return Err(SendError::Never(OTHERS_READ.to_owned()));
        }
        let key = format!("kuang-{parcel}-{number}");
        timeout(most, self.channel.send(self.chat, &key, part)).await.unwrap_or_else(|_| too_slow())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_messenger_that_never_connects_is_not_waited_for_without_end() {
        let mut connecting = Connecting { began: Instant::now(), done: Vec::new() };
        assert!(connecting.is_awaited(ChannelName::Signal, || State::Starting));
        let is_there = || State::Connected { since: OffsetDateTime::UNIX_EPOCH, hint: None };
        assert!(!connecting.is_awaited(ChannelName::Signal, is_there));
        assert!(!connecting.is_awaited(ChannelName::Signal, || State::Starting));
        assert!(connecting.is_awaited(ChannelName::Matrix, || State::Starting));
        tokio::time::advance(LONGEST_START).await;
        assert!(!connecting.is_awaited(ChannelName::Matrix, || State::Starting));
    }
}
