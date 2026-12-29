//! The loop that turns what has come from the messengers into runs and answers to commands.

use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::typing::show_typing;
use super::{ABREAST, COURTESY, Channel, ChannelParts, ChatKind, Media, MediaKind, PATIENCE, SendError, too_slow};
use crate::background::looping::{Lanes, Looping, guarded};
use crate::error::Error;
use crate::files::{self, MAX_FILE, put_into_inbox, safe_name, too_large};
use crate::store::{Chat, NewFile, NewMessage, Received, Role};
use crate::tools::path::marked;

const LONGEST: Duration = Duration::from_secs(60);
const AFTER_AN_ERROR: Duration = Duration::from_secs(5);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Before each further attempt to fetch what came with a message. After the last one it goes on without.
const FETCH_AGAIN: [Duration; 2] = [Duration::from_secs(10), Duration::from_secs(60)];
/// The chat waits as long, so a server cannot ask for any time.
const LONGEST_FETCH_PAUSE: Duration = Duration::from_secs(10 * 60);
const UNHEARD: &str = "This recording cannot be heard; write what you have said.";

pub struct Inbox {
    answering: Looping,
    typing: Looping,
}

impl Inbox {
    /// Must come after `Service::resume`, which finds the runs that a stop has left behind.
    pub fn start(parts: ChannelParts) -> Self {
        let typing = Looping::start("typing display", show_typing(parts.clone()));
        let answering =
            Looping::start_until("inbox", |stopping| Rounds { parts, lanes: Lanes::new(ABREAST), stopping }.go_on());
        Self { answering, typing }
    }

    /// Lets what is under way end for a few seconds, and begins nothing else.
    pub async fn shutdown(&self) {
        tokio::join!(self.answering.shutdown(), self.typing.shutdown());
    }
}

struct Rounds {
    parts: ChannelParts,
    lanes: Lanes,
    stopping: CancellationToken,
}

impl Rounds {
    async fn go_on(mut self) {
        loop {
            let next = guarded(self.round()).await.unwrap_or_else(|error| {
                tracing::error!(%error, "what has come from the messengers is looked at again in a moment");
                Instant::now() + AFTER_AN_ERROR
            });
            tokio::select! {
                () = self.stopping.cancelled() => break,
                () = self.parts.store().inbox_nudged() => {}
                () = self.lanes.ended() => {}
                () = tokio::time::sleep_until(next) => {}
            }
        }
        self.lanes.finish(PATIENCE).await;
    }

    /// Gives the time of the next one.
    async fn round(&mut self) -> Result<Instant, Error> {
        let now = OffsetDateTime::now_utc();
        let mut next = Instant::now() + LONGEST;
        for due in self.parts.store().chats_to_answer().await? {
            if self.parts.channel(due.channel).is_none() {
                continue;
            }
            match due.at.filter(|at| *at > now) {
                Some(at) => next = next.min(Instant::now() + Duration::try_from(at - now).unwrap_or_default()),
                None => self.lanes.start(due.chat, answer_all(self.parts.clone(), self.stopping.clone(), due.chat)),
            }
        }
        Ok(self.lanes.next().map_or(next, |over| next.min(over)))
    }
}

/// Deals with the messages of the chat in their order until none is left, or until one has to wait.
async fn answer_all(parts: ChannelParts, stopping: CancellationToken, chat: i64) -> Result<(), Error> {
    let store = parts.store();
    let chat = store.chat(chat).await?;
    let Some(channel) = parts.channel(chat.channel) else { return Ok(()) };
    while !stopping.is_cancelled() {
        let Some(received) = store.next_received(chat.id, OffsetDateTime::now_utc()).await? else { return Ok(()) };
        if (Answering { parts: &parts, channel, chat: &chat, received: &received }).answer().await? {
            let read = channel.read(&chat, &received.arrived.event, &received.arrived.sender);
            _ = timeout(COURTESY, read).await;
        }
    }
    Ok(())
}

struct Answering<'a> {
    parts: &'a ChannelParts,
    channel: &'a Arc<dyn Channel>,
    chat: &'a Chat,
    received: &'a Received,
}

/// What has become of one thing that came with a message.
enum Taken {
    /// With what the text says of it, unless the model sees it.
    File(NewFile, Option<String>),
    Not(Reason),
}

/// Why something that came with a message is not taken.
enum Reason {
    /// In a sentence for the text of the message.
    Missing(String),
    Later(Duration),
}

/// What came with a message, once nothing of it has to be waited for.
#[derive(Default)]
struct Brought {
    files: Vec<NewFile>,
    /// For the text of the message.
    notes: Vec<String>,
}

impl Answering<'_> {
    /// Whether the sender is to see that the message was read. It was not if they are in no list, or if it waits.
    async fn answer(&self) -> Result<bool, Error> {
        let Self { parts, chat, received, .. } = self;
        let (store, arrived) = (parts.store(), &received.arrived);
        let is_admitted = parts.service.parts().settings.admits(chat.channel, arrived);
        // The lists may have changed since it was saved.
        let user = if is_admitted { store.user_of(chat.thread).await? } else { None };
        let Some(user) = user else {
            store.decline(received.id, None).await?;
            return Ok(false);
        };
        let has_media = !arrived.media.is_empty();
        if parts.service.obey(received.id, &user, chat.thread, &arrived.text, has_media).await? {
            return Ok(true);
        }
        let Some(Brought { files, mut notes }) = self.fetch_all().await? else { return Ok(false) };
        let text = arrived.text.trim();
        if text.is_empty() && files.is_empty() {
            let reply = Some(notes.join("\n\n")).filter(|reply| !reply.is_empty());
            store.decline(received.id, reply.as_deref()).await?;
            return Ok(true);
        }
        notes.iter_mut().for_each(|note| *note = format!("[{note}]"));
        let mut outside = arrived.media.iter().any(|media| media.kind != MediaKind::Voice);
        if let Some(quoted) = &arrived.quoted {
            notes.push(format!("[the user answers this message]\n{quoted}"));
            // It can be an answer that repeats what a page said.
            outside |= store.has_seen_outside(chat.thread).await?;
        }
        // At the end, because nothing from this mark on counts as words of the user.
        let content = match (text, notes.join("\n")) {
            (text, notes) if notes.is_empty() => text.to_owned(),
            ("", notes) => marked("attachment", &notes),
            (text, notes) => format!("{text}\n\n{}", marked("attachment", &notes)),
        };
        let message =
            NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden: false, outside };
        parts.service.accept(received.id, message, files).await?;
        Ok(true)
    }

    /// Nothing if the message has to wait for one of them.
    async fn fetch_all(&self) -> Result<Option<Brought>, Error> {
        let mut brought = Brought::default();
        for media in &self.received.arrived.media {
            match self.take(media).await? {
                Taken::File(file, note) => {
                    brought.files.push(file);
                    brought.notes.extend(note);
                }
                Taken::Not(Reason::Missing(sentence)) => brought.notes.push(sentence),
                Taken::Not(Reason::Later(wait)) => {
                    self.parts.store().answer_later(self.received.id, OffsetDateTime::now_utc() + wait).await?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(brought))
    }

    async fn take(&self, media: &Media) -> Result<Taken, Error> {
        if media.kind == MediaKind::Voice {
            return self.hear(media).await;
        }
        let name = safe_name(&media.name);
        let is_owner = self.chat.kind == ChatKind::Owner;
        let refused = || {
            let sentence = format!("{name} was not taken, because only the owner can send files here.");
            Taken::Not(Reason::Missing(sentence))
        };
        if !is_owner && media.kind != MediaKind::Image && !media.mime.starts_with("image/") {
            return Ok(refused());
        }
        let bytes = match self.fetch(media, &name).await {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Taken::Not(reason)),
        };
        // What a messenger says of a file is only what its sender has said.
        if !is_owner && !files::is_image(&bytes) {
            return Ok(refused());
        }
        let path = if is_owner { self.put_into_workspace(&name, &bytes).await } else { None };
        let saved = self.parts.service.parts().files.save(&name, bytes).await?;
        let is_image = saved.mime.starts_with("image/");
        let place = match &path {
            Some(path) => format!("saved as {path}"),
            None => "which could not be put into the workspace".to_owned(),
        };
        let note = format!("file {name} ({}, {} bytes), {place}", saved.mime, saved.bytes);
        Ok(Taken::File(saved.at(path), (!is_image).then_some(note)))
    }

    /// The one place for voice messages. Whoever makes a text of the recording has to put it before the notes, because
    /// it is the user's own words.
    #[allow(clippy::unused_async)]
    async fn hear(&self, _recording: &Media) -> Result<Taken, Error> {
        Ok(Taken::Not(Reason::Missing(UNHEARD.to_owned())))
    }

    async fn fetch(&self, media: &Media, name: &str) -> Result<Vec<u8>, Reason> {
        let larger = || Reason::Missing(format!("{}.", too_large(name)));
        if media.bytes > MAX_FILE {
            return Err(larger());
        }
        let fetched = timeout(FETCH_TIMEOUT, self.channel.fetch(media, MAX_FILE)).await;
        let missing = |reason: String| Reason::Missing(format!("{name} could not be fetched. {reason}"));
        match fetched.unwrap_or_else(|_| too_slow()) {
            Ok(bytes) if bytes.len() as u64 > MAX_FILE => Err(larger()),
            Ok(bytes) => Ok(bytes),
            Err(SendError::Later { after, reason }) => Err(match FETCH_AGAIN.get(self.received.tries as usize) {
                Some(pause) => Reason::Later(after.map_or(*pause, |after| after.clamp(*pause, LONGEST_FETCH_PAUSE))),
                None => missing(reason),
            }),
            Err(SendError::Never(reason)) => Err(missing(reason)),
        }
    }

    /// The path of the copy. Without one the file is still kept, and shown on the web.
    async fn put_into_workspace(&self, name: &str, bytes: &[u8]) -> Option<String> {
        let parts = self.parts.service.parts();
        let (sandbox, at) = (parts.engine.toolbox().sandbox(), self.received.arrived.sent_at);
        let cancel = CancellationToken::new();
        put_into_inbox(sandbox, name, bytes, at, &parts.settings.timezone, &cancel)
            .await
            .inspect_err(|error| {
                tracing::warn!(received = self.received.id, %error, "a file could not be put into the workspace");
            })
            .ok()
    }
}
