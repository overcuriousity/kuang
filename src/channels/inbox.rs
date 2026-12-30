//! The loop that turns what has come from the messengers into runs and answers to commands.

use std::sync::Arc;
use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::typing::show_typing;
use super::{
    ABREAST, Attempts, Author, COURTESY, Channel, ChannelParts, ChatKind, FOR_OWNER, Media, MediaKind, PATIENCE,
    Quoted, SendError, too_slow,
};
use crate::background::looping::{Lanes, Looping, guarded};
use crate::error::Error;
use crate::files::{self, MAX_FILE, Saved, put_into_inbox, safe_name, too_large};
use crate::llm::LlmError;
use crate::llm::transcribe::{Transcriber, is_broken_off, is_worth_another, sentence};
use crate::sandbox::sound::Sound;
use crate::store::{Chat, Heard, NewFile, NewMessage, Received, Role, Transcript};
use crate::tools::path::{UNHEARD, VOICE, marked};

const LONGEST: Duration = Duration::from_secs(60);
const AFTER_AN_ERROR: Duration = Duration::from_secs(5);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Before each further attempt to fetch what came with a message, or to have it transcribed. After the last one it goes
/// on without.
const AGAIN: [Duration; 2] = [Duration::from_secs(10), Duration::from_secs(60)];
/// The chat waits as long, so a server cannot ask for any time.
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);
const BROKEN: &str = "I could not deal with this message because of an error of my own.";
const NOTHING_SAID: &str = "I heard nothing in this recording.";
const NOT_SET_UP: &str = "Voice messages are not transcribed, because no server for it is configured. Add \
    [app.transcription] with base_url and model to the configuration and restart Kuang.";

pub struct Inbox {
    answering: Looping,
    typing: Looping,
}

impl Inbox {
    /// Must come after `Service::resume`, which finds the runs that a stop has left behind.
    pub fn start(parts: ChannelParts) -> Self {
        let typing = Looping::start("typing display", show_typing(parts.clone()));
        let answering = Looping::start_until("inbox", |stopping| {
            let (lanes, overtaking) = (Lanes::new(ABREAST, FOR_OWNER), Lanes::new(ABREAST, FOR_OWNER));
            let (attempts, overtaking_attempts) = (Attempts::default(), Attempts::default());
            Rounds { parts, lanes, overtaking, attempts, overtaking_attempts, stopping }.go_on()
        });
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
    /// For the commands that do not wait until the other lane of their chat, or any, is free.
    overtaking: Lanes,
    attempts: Attempts,
    /// Of `overtaking`, or two messages of a chat would take turns to begin anew.
    overtaking_attempts: Attempts,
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
                () = self.overtaking.ended() => {}
                () = tokio::time::sleep_until(next) => {}
            }
        }
        tokio::join!(self.lanes.finish(PATIENCE), self.overtaking.finish(PATIENCE));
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
                None => {
                    let work = self.answer_all(due.chat, Turn::InOrder);
                    self.lanes.start(due.chat, due.kind == ChatKind::Owner, work);
                }
            }
        }
        for urgent in self.parts.store().overtaking(None).await? {
            if self.parts.channel(urgent.channel).is_some() {
                let work = self.answer_all(urgent.chat, Turn::Overtaking);
                self.overtaking.start(urgent.chat, urgent.kind == ChatKind::Owner, work);
            }
        }
        Ok([self.lanes.next(), self.overtaking.next()].into_iter().flatten().fold(next, Instant::min))
    }

    fn answer_all(&self, chat: i64, turn: Turn) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        let attempts = match turn {
            Turn::InOrder => &self.attempts,
            Turn::Overtaking => &self.overtaking_attempts,
        };
        answer_all(self.parts.clone(), self.stopping.clone(), chat, turn, attempts.clone())
    }
}

/// Which messages of a chat are dealt with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    InOrder,
    /// Those of [`Store::overtaking`](crate::store::Store::overtaking). Once the first message is done with, there are
    /// none any more, and the other lane goes on with them. Both can then have the same one for a moment, which does no
    /// harm: whatever the first of them has saved is not saved again.
    Overtaking,
}

/// Deals with the messages of the chat in their order until none is left, or until one has to wait.
async fn answer_all(
    parts: ChannelParts,
    stopping: CancellationToken,
    chat: i64,
    turn: Turn,
    attempts: Attempts,
) -> Result<(), Error> {
    let store = parts.store();
    let chat = store.chat(chat).await?;
    let Some(channel) = parts.channel(chat.channel) else { return Ok(()) };
    while !stopping.is_cancelled() {
        // Known before it is read, because reading it can be what fails.
        let first = match turn {
            Turn::InOrder => store.first_received(chat.id).await?,
            Turn::Overtaking => store.overtaking(Some(chat.id)).await?.first().map(|urgent| urgent.id),
        };
        let Some(first) = first else { return Ok(()) };
        match guarded(answer_one(&parts, channel, &chat, first, turn)).await {
            Ok(goes_on) => {
                attempts.forget(chat.id);
                if !goes_on {
                    return Ok(());
                }
            }
            // Or nothing after it is ever answered.
            Err(error) if attempts.are_over(chat.id, first) => {
                tracing::error!(received = first, %error, "a message could not be answered and is given up");
                // It can be the message itself that cannot be read.
                let given_up = store.new_received(first).await.ok().flatten();
                let is_reaction = given_up.as_ref().is_some_and(|(received, _)| received.arrived.reaction.is_some());
                store.decline(first, (!is_reaction).then_some(BROKEN)).await?;
                if let Some((received, _)) = given_up {
                    forget(channel, &received).await;
                }
                attempts.forget(chat.id);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// False when nothing more is to be done now.
async fn answer_one(
    parts: &ChannelParts,
    channel: &Arc<dyn Channel>,
    chat: &Chat,
    id: i64,
    turn: Turn,
) -> Result<bool, Error> {
    // What overtakes the others is not dropped itself, and the other lane can have the same one.
    let preparing = (turn == Turn::InOrder).then(|| parts.service.prepare(id));
    // The other lane may have dealt with it meanwhile.
    let Some((received, next)) = parts.store().new_received(id).await? else { return Ok(true) };
    if next.is_some_and(|next| next > OffsetDateTime::now_utc()) {
        return Ok(false);
    }
    if received.arrived.takes_long() {
        // What may overtake it from now on has perhaps arrived long ago.
        parts.store().nudge_inbox();
    }
    let answering = Answering { parts, channel, chat, received: &received };
    let is_read = match &preparing {
        Some(preparing) => preparing.unless_dropped(answering.answer()).await.unwrap_or(Ok(false))?,
        None => answering.answer().await?,
    };
    if is_read {
        let read = channel.read(chat, &received.arrived.event, &received.arrived.sender);
        _ = timeout(COURTESY, read).await;
    }
    if !received.arrived.media.is_empty() && parts.store().new_received(id).await?.is_none() {
        forget(channel, &received).await;
    }
    Ok(true)
}

async fn forget(channel: &Arc<dyn Channel>, received: &Received) {
    for media in &received.arrived.media {
        _ = timeout(COURTESY, channel.forget(media)).await;
    }
}

struct Answering<'a> {
    parts: &'a ChannelParts,
    channel: &'a Arc<dyn Channel>,
    chat: &'a Chat,
    received: &'a Received,
}

/// What has come with a message and is there.
enum Taken {
    File(Saved),
    Voice(Voice),
}

struct Voice {
    /// What is said in it, if that could be found out.
    text: Option<String>,
    /// The recording, only if it is the owner's.
    saved: Option<Saved>,
    /// Why there is no text, for the owner.
    why: Option<String>,
}

impl Voice {
    fn words(&self) -> String {
        self.text.as_ref().map_or_else(|| UNHEARD.to_owned(), |text| format!("{VOICE}{text}"))
    }
}

/// What came of a recording.
enum Written {
    Text(String),
    TooLong,
    Broken,
    Failed(LlmError),
}

/// Why something that came with a message is not taken.
enum Reason {
    Missing(Missing),
    Later(Duration),
}

/// Something that came with a message and is not there.
struct Missing {
    /// For the text of the message, and for whoever has sent it.
    sentence: String,
    /// Only for the owner, because it can say how Kuang reaches the messenger.
    why: Option<String>,
}

impl Missing {
    fn new(sentence: String) -> Self {
        Self { sentence, why: None }
    }

    fn for_owner(&self) -> Option<String> {
        self.why.as_ref().map(|why| format!("{} {why}", self.sentence))
    }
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
        if let Some(reaction) = &arrived.reaction {
            parts.service.react(received, reaction).await?;
            return Ok(false);
        }
        if parts.service.obey(received, &user, chat.thread).await? {
            return Ok(true);
        }
        // In full before anything is made of it, or each try would leave a copy in the workspace.
        let Some(brought) = self.fetch_all().await? else { return Ok(false) };
        let missing: Vec<&Missing> = brought.iter().filter_map(|taken| taken.as_ref().err()).collect();
        let text = arrived.text.trim();
        if text.is_empty() && missing.len() == brought.len() {
            let is_owner = chat.kind == ChatKind::Owner;
            let sentence = |missing: &&Missing| match missing.for_owner() {
                Some(sentence) if is_owner => sentence,
                _ => missing.sentence.clone(),
            };
            let reply = missing.iter().map(sentence).collect::<Vec<_>>().join("\n\n");
            store.decline(received.id, Some(reply.as_str()).filter(|reply| !reply.is_empty())).await?;
            return Ok(true);
        }
        let told = brought.iter().filter_map(|taken| match taken {
            Ok(Taken::Voice(voice)) => voice.why.clone(),
            Ok(Taken::File(_)) => None,
            Err(missing) => missing.for_owner(),
        });
        let told: Vec<String> = told.collect();
        let told = (chat.kind == ChatKind::Owner && !told.is_empty()).then(|| told.join("\n\n"));

        let mut outside = arrived.forwarded || arrived.media.iter().any(|media| media.kind != MediaKind::Voice);
        let mut notes = Vec::new();
        let spoken = brought.iter().filter_map(|taken| match taken {
            Ok(Taken::Voice(voice)) => Some(voice.words()),
            _ => None,
        });
        let own = Some(text.to_owned()).filter(|text| !text.is_empty()).into_iter().chain(spoken);
        let own = own.collect::<Vec<_>>().join("\n\n");
        let typed = if arrived.forwarded { "" } else { own.as_str() };
        if arrived.forwarded && !own.is_empty() {
            notes.push(format!("[the user has forwarded this message]\n{own}"));
        }
        let mut files = Vec::new();
        for taken in brought {
            match taken {
                // The model is not told of the copy: it has the words, and could not listen to it.
                Ok(Taken::Voice(voice)) => {
                    let Some(saved) = voice.saved else { continue };
                    match self.place(saved).await {
                        Ok((file, _)) => files.push(file),
                        Err(error) => self.without_recording(&error),
                    }
                }
                Ok(Taken::File(saved)) => {
                    let (file, note) = self.place(saved).await?;
                    files.push(file);
                    notes.extend(note);
                }
                Err(missing) => notes.push(format!("[{}]", missing.sentence)),
            }
        }
        if let Some(Quoted { text, by }) = &arrived.quoted {
            let whose = match by {
                Author::User => "of their own",
                Author::Kuang => "of yours",
                Author::Other => "of somebody else",
            };
            notes.push(format!("[the user answers this message {whose}]\n{text}"));
            outside |= !store.is_said_here(chat, text).await?;
        }
        // At the end, because nothing from this mark on counts as words of the user.
        let content = match (typed, notes.join("\n")) {
            (typed, notes) if notes.is_empty() => typed.to_owned(),
            ("", notes) => marked("attachment", &notes),
            (typed, notes) => format!("{typed}\n\n{}", marked("attachment", &notes)),
        };
        let message =
            NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden: false, outside };
        parts.service.accept(received.id, message, files, told).await?;
        Ok(true)
    }

    /// Nothing if the message has to wait for one of them.
    async fn fetch_all(&self) -> Result<Option<Vec<Result<Taken, Missing>>>, Error> {
        let mut brought = Vec::new();
        let mut heard = self.received.heard.clone();
        for (place, media) in self.received.arrived.media.iter().enumerate() {
            let taken = match media.kind {
                MediaKind::Voice => self.hear(place, media, &mut heard).await?.map(Taken::Voice),
                _ => self.take(media).await?.map(Taken::File),
            };
            match taken {
                Ok(taken) => brought.push(Ok(taken)),
                Err(Reason::Missing(missing)) => brought.push(Err(missing)),
                Err(Reason::Later(wait)) => {
                    self.parts.store().answer_later(self.received.id, OffsetDateTime::now_utc() + wait).await?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(brought))
    }

    /// Keeps the bytes, which are there only once however often they are fetched.
    async fn take(&self, media: &Media) -> Result<Result<Saved, Reason>, Error> {
        let name = safe_name(&media.name);
        let is_owner = self.chat.kind == ChatKind::Owner;
        let refused = || {
            let sentence = format!("{name} was not taken, because only the owner can send files here.");
            Ok(Err(Reason::Missing(Missing::new(sentence))))
        };
        if !is_owner && media.kind != MediaKind::Image && !media.mime.starts_with("image/") {
            return refused();
        }
        let bytes = match self.fetch(media, &name).await {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Err(reason)),
        };
        // What a messenger says of a file is only what its sender has said.
        if !is_owner && !files::is_image(&bytes) {
            return refused();
        }
        self.parts.service.parts().files.save(&name, bytes).await.map(Ok)
    }

    /// Puts a file of the owner into the workspace, and gives what the text says of it unless the model sees it.
    async fn place(&self, saved: Saved) -> Result<(NewFile, Option<String>), Error> {
        let path = if self.chat.kind == ChatKind::Owner {
            let bytes = self.parts.service.parts().files.read(&saved.sha256).await?;
            self.put_into_workspace(&saved.name, &bytes).await
        } else {
            None
        };
        let place = match &path {
            Some(path) => format!("saved as {path}"),
            None => "which could not be put into the workspace".to_owned(),
        };
        let note = format!("[file {} ({}, {} bytes), {place}]", saved.name, saved.mime, saved.bytes);
        let is_image = saved.mime.starts_with("image/");
        Ok((saved.at(path), (!is_image).then_some(note)))
    }

    /// The text is saved as soon as it is there, and not only with the run: something else that came with the message
    /// can still have to wait, and saving the run can fail or be cut off. It is kept with the message that it belongs
    /// to, so it goes when that is done with.
    async fn hear(&self, place: usize, media: &Media, heard: &mut Heard) -> Result<Result<Voice, Reason>, Error> {
        if let Some(Transcript { text, saved }) = heard.get(&place).cloned() {
            return Ok(heard_in(text, saved));
        }
        let name = safe_name(&media.name);
        let Some(transcriber) = &self.parts.service.parts().transcriber else {
            return self.leave_unheard(media, &name).await;
        };
        let missing = |sentence: String| Ok(Err(Reason::Missing(Missing::new(sentence))));
        if media.seconds.is_some_and(|seconds| seconds > transcriber.longest().as_secs()) {
            return missing(too_long(transcriber));
        }
        let bytes = match self.fetch(media, &name).await {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Err(reason)),
        };
        let why = match self.write_down(transcriber, &name, &bytes).await {
            Written::Text(text) => {
                // Before the text, because with a text the recording is not fetched again. It cannot fail this.
                let saved = if text.is_empty() { None } else { self.keep_recording(&name, bytes).await };
                heard.insert(place, Transcript { text: text.clone(), saved: saved.clone() });
                self.parts.store().keep_heard(self.received.id, heard).await?;
                return Ok(heard_in(text, saved));
            }
            Written::TooLong => return missing(too_long(transcriber)),
            Written::Broken => "There is no sound in it that can be read.".to_owned(),
            Written::Failed(error) => {
                tracing::warn!(received = self.received.id, %error, "a voice message could not be transcribed");
                let tries = self.received.tries;
                if let Some(pause) = AGAIN.get(tries as usize).filter(|_| is_worth_another(&error, tries)) {
                    let after = if let LlmError::RateLimited { retry_after } = error { retry_after } else { None };
                    return Ok(Err(Reason::Later(pause_of(*pause, after))));
                }
                sentence(&error)
            }
        };
        let saved = self.keep_recording(&name, bytes).await;
        Ok(Ok(Voice { text: None, saved, why: Some(format!("{name} could not be transcribed. {why}")) }))
    }

    /// Without a server for it. The owner may still want to listen to it on the web.
    async fn leave_unheard(&self, media: &Media, name: &str) -> Result<Result<Voice, Reason>, Error> {
        if self.chat.kind != ChatKind::Owner {
            return Ok(Ok(Voice { text: None, saved: None, why: None }));
        }
        let bytes = match self.fetch(media, name).await {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Err(reason)),
        };
        let saved = self.keep_recording(name, bytes).await;
        Ok(Ok(Voice { text: None, saved, why: Some(NOT_SET_UP.to_owned()) }))
    }

    async fn write_down(&self, transcriber: &Transcriber, name: &str, bytes: &[u8]) -> Written {
        let sandbox = self.parts.service.parts().engine.toolbox().sandbox();
        let (converter, longest) = (transcriber.converter(), transcriber.longest());
        let sound = sandbox.sound(converter, bytes, longest, &CancellationToken::new()).await;
        let sound = sound.unwrap_or_else(|error| {
            tracing::warn!(received = self.received.id, %error, "a recording is sent as it came");
            Sound::NoProgram
        });
        let original = || transcriber.text(named_by_type(name, bytes), bytes.to_vec());
        let text = match sound {
            Sound::TooLong => return Written::TooLong,
            Sound::Broken => return Written::Broken,
            // The server decides what it makes of it.
            Sound::NoProgram | Sound::Failed => original().await,
            Sound::Wave(wave) => {
                let is_large = wave.len() as u64 > MAX_FILE;
                match transcriber.text("voice.wav", wave).await {
                    Err(LlmError::ContextTooLarge) => original().await,
                    // Some servers break off instead of saying that it is too much.
                    Err(error) if is_large && is_broken_off(&error) => original().await,
                    answered => answered,
                }
            }
        };
        text.map_or_else(Written::Failed, Written::Text)
    }

    /// Only that of the owner. Of a guest's voice message nothing stays but the text, because [`Channel::forget`] takes
    /// away what the messenger itself has kept. The message goes on without the recording if it cannot be kept.
    async fn keep_recording(&self, name: &str, bytes: Vec<u8>) -> Option<Saved> {
        if self.chat.kind != ChatKind::Owner {
            return None;
        }
        self.parts.service.parts().files.save(name, bytes).await.inspect_err(|error| self.without_recording(error)).ok()
    }

    fn without_recording(&self, error: &Error) {
        tracing::error!(received = self.received.id, %error, "the recording of a voice message could not be kept");
    }

    async fn fetch(&self, media: &Media, name: &str) -> Result<Vec<u8>, Reason> {
        let larger = || Reason::Missing(Missing::new(format!("{}.", too_large(name))));
        if media.bytes > MAX_FILE {
            return Err(larger());
        }
        let fetched = timeout(FETCH_TIMEOUT, self.channel.fetch(media, MAX_FILE)).await;
        let missing =
            |why| Reason::Missing(Missing { sentence: format!("{name} could not be fetched."), why: Some(why) });
        match fetched.unwrap_or_else(|_| too_slow()) {
            Ok(bytes) if bytes.len() as u64 > MAX_FILE => Err(larger()),
            Ok(bytes) => Ok(bytes),
            Err(SendError::Later { after, reason }) => Err(match AGAIN.get(self.received.tries as usize) {
                Some(pause) => Reason::Later(pause_of(*pause, after)),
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

fn heard_in(text: String, saved: Option<Saved>) -> Result<Voice, Reason> {
    if text.is_empty() {
        return Err(Reason::Missing(Missing::new(NOTHING_SAID.to_owned())));
    }
    Ok(Voice { text: Some(text), saved, why: None })
}

fn pause_of(least: Duration, asked_for: Option<Duration>) -> Duration {
    asked_for.map_or(least, |asked_for| asked_for.clamp(least, LONGEST_PAUSE))
}

fn too_long(transcriber: &Transcriber) -> String {
    let most = match transcriber.most_minutes() {
        1 => "a minute".to_owned(),
        minutes => format!("{minutes} minutes"),
    };
    format!("This recording is longer than {most}, which is the most that I listen to.")
}

/// Messengers often give a recording no name with an ending, by which servers know what it is.
fn named_by_type<'a>(name: &'a str, bytes: &[u8]) -> &'a str {
    match files::mime_of(bytes, name).as_str() {
        "audio/ogg" => "voice.ogg",
        "audio/mp4" | "video/mp4" => "voice.m4a",
        "audio/mpeg" => "voice.mp3",
        "audio/wav" => "voice.wav",
        "video/webm" => "voice.webm",
        _ => name,
    }
}
