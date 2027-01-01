//! What comes from the messengers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use oc_kit::OcError;
use oc_kit::identity::users::User;
use tokio_util::sync::CancellationToken;

use super::{NO_ATTACHMENT, Sent, Service, ServiceParts, refusal_as_reply};
use crate::channels::{Arrived, Channel, ChannelName, ChatKind, NOT_UNDER_WAY, Parcel, Reaction, State, Verification};
use crate::commands::{self, Command, Input};
use crate::engine::to_the_end;
use crate::error::Error;
use crate::store::{Chat, FailedParcel, KnownChat, NewFile, NewMessage, Received};
use crate::tools::path::flat;

/// Whoever wants to fill the memory with new names stops being named in the log.
pub(crate) const MOST_STRANGERS: usize = 1_000;

#[cfg(feature = "matrix")]
const UNREAD: &str = "I could not decrypt a message, because its key has not arrived. Please send it again.";
#[cfg(feature = "matrix")]
const UNREAD_IN_GROUP: &str = "I could not decrypt a message here, because its key has not arrived, so I do not know \
    whether it was for me. If it was, please send it again.";
#[cfg(feature = "matrix")]
const UNASKED: &str = "I could not decrypt a message, because the homeserver does not say whether it has its key. Please \
    send it again.";
#[cfg(feature = "matrix")]
const UNASKED_IN_GROUP: &str = "I could not decrypt a message here, because the homeserver does not say whether it has its \
    key, so I do not know whether it was for me. If it was, please send it again.";
const ODD: &str = "I could not read a message, because it is written in a form that I do not know. Please send it again in \
    another way.";
const UNREAD_AGAIN: Duration = Duration::from_secs(60 * 60);

#[cfg(feature = "matrix")]
const UNSIGNED: &str = "I only answer devices that you have verified. Verify this one in your Matrix client first.";
#[cfg(feature = "matrix")]
const OPEN_ROOM: &str = "I only answer you in encrypted rooms since you have verified me. Please write to me in one.";
#[cfg(feature = "matrix")]
const NEW_KEYS: &str = "The keys of your account or mine are not the ones that you have verified, so I do not answer. If \
    you know why they are new, verify me again in your Matrix client.";
#[cfg(feature = "matrix")]
const UNPROVEN: &str = "I cannot tell which device a message comes from, and I only answer devices that you have \
    verified. Please send it again.";

#[cfg(feature = "matrix")]
const NO_KEYS: &str = "I have no keys of my own with which I could tell your devices apart, so I do not answer. The page \
    Connections says what is wrong.";

/// How many of those that were given up are shown.
const MOST_FAILED: u32 = 50;
const NOT_CONFIGURED: &str = "The messenger is not configured any more, so this waits.";
const NOT_LISTED: &str = "Nobody there is in the lists of the configuration any more, so this waits.";
const NOT_FAILED: &str = "This message is no longer among those that were not sent.";
const NOT_DISCARDED: &str = "This message was not discarded, or it is back already.";

/// Why a message is not answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    #[cfg(feature = "matrix")]
    NoKey,
    /// Nobody has said whether its key is there.
    #[cfg(feature = "matrix")]
    NoAnswer,
    /// In a group, only what says that it is for Kuang.
    OddForm,
    /// It is from a device that the owner has not signed, although Kuang knows the keys of the owner.
    #[cfg(feature = "matrix")]
    Unsigned,
    /// It is from an owner who has verified Kuang, in a room without encryption, where anybody else could have written it.
    #[cfg(feature = "matrix")]
    OpenRoom,
    /// The owner or Kuang has other keys than those that were verified.
    #[cfg(feature = "matrix")]
    NewKeys,
    /// Kuang cannot tell anything of the devices of the owner, because its own keys are missing.
    #[cfg(feature = "matrix")]
    NoKeys,
    /// Its key is from where nobody says whose it is.
    #[cfg(feature = "matrix")]
    Unproven,
}

/// Something is being done with a received message for as long as this is there.
pub(crate) struct Preparing {
    all: Arc<Mutex<HashMap<i64, CancellationToken>>>,
    received: i64,
    token: CancellationToken,
}

impl Preparing {
    /// Nothing if a `/stop` has dropped the message.
    pub(crate) async fn unless_dropped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.token.run_until_cancelled(work).await
    }
}

impl Drop for Preparing {
    fn drop(&mut self) {
        self.all.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.received);
    }
}

/// Everything about the messengers that the owner is shown.
#[derive(Debug, Clone)]
pub struct Connections {
    pub messengers: Vec<Messenger>,
    /// The newest ones.
    pub failed: Vec<Failed>,
    pub all_failed: u32,
}

#[derive(Debug, Clone)]
pub struct Messenger {
    pub name: ChannelName,
    pub setup: Setup,
    pub confirm_at: Option<String>,
    pub verification: Option<Verification>,
    /// Only from [`Service::connections`].
    pub chats: Vec<ChatDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setup {
    /// What to do to have it.
    Missing(String),
    Running(State),
}

#[derive(Debug, Clone)]
pub struct ChatDetail {
    pub known: KnownChat,
    /// Nothing while it is not known.
    pub is_encrypted: Option<bool>,
    /// Why what waits does so, if anything does.
    pub waits_for: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Failed {
    pub parcel: FailedParcel,
    pub chat: Chat,
    /// Of the chat.
    pub name: String,
    /// What was to be sent, but only of the owner's own chats.
    pub text: Option<String>,
}

fn missing(name: ChannelName) -> String {
    if name == ChannelName::Matrix && cfg!(not(feature = "matrix")) {
        return "This build of Kuang has no Matrix; build it with the feature matrix to have it.".to_owned();
    }
    let section = match name {
        ChannelName::Matrix => "[app.matrix]",
        ChannelName::Signal => "[app.signal]",
    };
    format!(
        "Not set up. To write to Kuang from {}, fill in {section} in config.toml and start Kuang again.",
        name.title()
    )
}

fn is_done(done: bool, otherwise: &str) -> Result<(), Error> {
    if done { Ok(()) } else { Err(OcError::Conflict(otherwise.to_owned()).into()) }
}

impl Service {
    pub(crate) fn parts(&self) -> &ServiceParts {
        &self.parts
    }

    /// The messengers that run from now on, in the place of those before. None once they have stopped, because they
    /// have the service themselves.
    pub fn attach(&self, channels: Vec<Arc<dyn Channel>>) {
        *self.channels.lock().unwrap_or_else(PoisonError::into_inner) = channels;
    }

    fn channel(&self, name: ChannelName) -> Option<Arc<dyn Channel>> {
        let channels = self.channels.lock().unwrap_or_else(PoisonError::into_inner);
        channels.iter().find(|channel| channel.name() == name).cloned()
    }

    fn is_configured(&self, name: ChannelName) -> bool {
        let settings = &self.parts.settings;
        match name {
            ChannelName::Matrix => cfg!(feature = "matrix") && settings.matrix.is_some(),
            ChannelName::Signal => settings.signal.is_some(),
        }
    }

    /// Whether somebody in the lists is still in the chat, as far as the configuration says. The lists of a running
    /// server do not change, but what waits may be from before its start.
    pub(crate) async fn is_listed(&self, chat: &Chat) -> Result<bool, Error> {
        let sender = self.parts.store.last_sender(chat.id).await?.unwrap_or_default();
        Ok(self.parts.settings.lists(chat.channel, chat.kind, &chat.address, &sender))
    }

    pub async fn connections(&self, user: &User) -> Result<Connections, Error> {
        self.check_owner(user)?;
        let known = self.parts.store.known_chats().await?;
        let (parcels, all_failed) = self.parts.store.failed_parcels(MOST_FAILED).await?;
        let mut failed = Vec::new();
        for parcel in parcels {
            let Some(chat) = known.iter().find(|known| known.chat.id == parcel.chat) else { continue };
            let text = match &parcel.parcel {
                _ if chat.chat.kind != ChatKind::Owner => None,
                Parcel::Text { markdown } => Some(markdown.clone()),
                Parcel::File { file, .. } => match self.parts.store.file_in(chat.chat.thread, *file).await {
                    Ok(file) => Some(file.name),
                    Err(Error::Kit(OcError::NotFound)) => None,
                    Err(error) => return Err(error),
                },
            };
            failed.push(Failed { chat: chat.chat.clone(), name: chat.name.clone(), text, parcel });
        }
        let mut messengers = self.messengers(user)?;
        for messenger in &mut messengers {
            let (name, channel) = (messenger.name, self.channel(messenger.name));
            for known in known.iter().filter(|known| known.chat.channel == name).cloned() {
                let waits_for = if known.waiting == 0 {
                    None
                } else if !self.is_configured(name) {
                    Some(NOT_CONFIGURED.to_owned())
                } else if !self.is_listed(&known.chat).await? {
                    Some(NOT_LISTED.to_owned())
                } else {
                    known.error.clone()
                };
                let is_encrypted = channel.as_ref().and_then(|channel| channel.is_encrypted(&known.chat.address));
                messenger.chats.push(ChatDetail { known, is_encrypted, waits_for });
            }
        }
        Ok(Connections { messengers, failed, all_failed })
    }

    /// Whether the page about the messengers has anything to say.
    pub(crate) async fn has_connections(&self) -> Result<bool, Error> {
        let settings = &self.parts.settings;
        Ok(settings.matrix.is_some() || settings.signal.is_some() || self.parts.store.has_unsent().await?)
    }

    /// Without the chats and without the database, for a page that asks again and again.
    pub fn messengers(&self, user: &User) -> Result<Vec<Messenger>, Error> {
        self.check_owner(user)?;
        Ok([ChannelName::Matrix, ChannelName::Signal].map(|name| self.messenger(name)).into())
    }

    /// The configured ones, and how each is.
    pub(super) fn running(&self, user: &User) -> Result<Vec<(ChannelName, State)>, Error> {
        let running = |messenger: Messenger| match messenger.setup {
            Setup::Running(state) => Some((messenger.name, state)),
            Setup::Missing(_) => None,
        };
        Ok(self.messengers(user)?.into_iter().filter_map(running).collect())
    }

    fn messenger(&self, name: ChannelName) -> Messenger {
        let channel = self.channel(name);
        let setup = match &channel {
            Some(channel) => Setup::Running(channel.state()),
            None if self.is_configured(name) => Setup::Running(State::Starting),
            None => Setup::Missing(missing(name)),
        };
        let confirm_at = channel.as_ref().and_then(|channel| channel.confirm_at());
        let verification = channel.as_ref().and_then(|channel| channel.verification());
        Messenger { name, setup, confirm_at, verification, chats: Vec::new() }
    }

    /// The owner says whether both sides show the same emoji. Only this ever confirms a verification.
    pub async fn answer_verification(&self, user: &User, id: i64, matches: bool) -> Result<(), Error> {
        let is_there = |one: &Messenger| {
            one.verification.as_ref().is_some_and(|verification| verification.latest.iter().any(|it| it.id == id))
        };
        let messenger = self.messengers(user)?.into_iter().find(is_there);
        let Some(channel) = messenger.and_then(|messenger| self.channel(messenger.name)) else {
            return Err(OcError::Conflict(NOT_UNDER_WAY.to_owned()).into());
        };
        // Both sides would wait for the rest if it was broken off in the middle.
        to_the_end(async move {
            channel.answer_verification(id, matches).await.map_err(|sentence| OcError::Conflict(sentence).into())
        })
        .await
    }

    /// Has a message that was given up sent after all.
    pub async fn retry_parcel(&self, user: &User, parcel: i64) -> Result<(), Error> {
        self.check_owner(user)?;
        is_done(self.parts.store.retry(parcel).await?, NOT_FAILED)
    }

    pub async fn discard_parcel(&self, user: &User, parcel: i64) -> Result<(), Error> {
        self.check_owner(user)?;
        is_done(self.parts.store.discard(parcel).await?, NOT_FAILED)
    }

    /// Undoes [`Service::discard_parcel`].
    pub async fn restore_parcel(&self, user: &User, parcel: i64) -> Result<(), Error> {
        self.check_owner(user)?;
        is_done(self.parts.store.restore_parcel(parcel).await?, NOT_DISCARDED)
    }

    /// Saves what a messenger has brought, together with the position after it, and gives how many of the messages are
    /// new. What is from nobody in a list is dropped here. After an error nothing is saved, and the channel has to give
    /// the same messages again, as it does with all after the last position when it starts.
    pub async fn arrived(
        &self,
        channel: ChannelName,
        mut arrived: Vec<Arrived>,
        position: Option<&str>,
    ) -> Result<usize, Error> {
        let ServiceParts { store, settings, .. } = &*self.parts;
        // Of anybody else it says nothing.
        arrived.retain(|message| message.reaction.is_none() || settings.is_from_owner(channel, message));
        arrived.retain(|message| {
            let is_admitted = settings.admits(channel, message);
            if !is_admitted {
                self.name_stranger(channel, message);
            }
            is_admitted
        });
        store.receive(channel, &arrived, position).await
    }

    /// Saves that a message has come which is not answered, and tells the chat so, but not more than once an hour for
    /// the same reason.
    pub(crate) async fn arrived_unread(&self, channel: ChannelName, message: &Arrived, why: Why) -> Result<(), Error> {
        let sentence = match why {
            #[cfg(feature = "matrix")]
            // In a group most is not for Kuang, and it cannot see whether this was.
            Why::NoKey if message.kind == ChatKind::Group => UNREAD_IN_GROUP,
            #[cfg(feature = "matrix")]
            Why::NoKey => UNREAD,
            #[cfg(feature = "matrix")]
            Why::NoAnswer if message.kind == ChatKind::Group => UNASKED_IN_GROUP,
            #[cfg(feature = "matrix")]
            Why::NoAnswer => UNASKED,
            Why::OddForm => ODD,
            #[cfg(feature = "matrix")]
            Why::Unsigned => UNSIGNED,
            #[cfg(feature = "matrix")]
            Why::OpenRoom => OPEN_ROOM,
            #[cfg(feature = "matrix")]
            Why::NewKeys => NEW_KEYS,
            #[cfg(feature = "matrix")]
            Why::NoKeys => NO_KEYS,
            #[cfg(feature = "matrix")]
            Why::Unproven => UNPROVEN,
        };
        self.parts.store.receive_unread(channel, message, sentence, UNREAD_AGAIN).await
    }

    fn name_stranger(&self, channel: ChannelName, message: &Arrived) {
        // Of somebody who is in a list, it is the chat that is in none.
        let is_known = self.parts.settings.admits(channel, &Arrived { kind: ChatKind::Guest, ..message.clone() });
        let address = if is_known { &message.address } else { &message.sender };
        let mut strangers = self.strangers.lock().unwrap_or_else(PoisonError::into_inner);
        if strangers.len() < MOST_STRANGERS && strangers.insert((channel, address.clone())) {
            tracing::info!(
                channel = channel.title(),
                address = flat(address),
                "messages from here are dropped, because the address is in no list of the configuration"
            );
        }
    }

    /// To be called before it is read whether the message is still to be dealt with, so that no `/stop` is missed.
    pub(crate) fn prepare(&self, received: i64) -> Preparing {
        let token = CancellationToken::new();
        self.preparing.lock().unwrap_or_else(PoisonError::into_inner).insert(received, token.clone());
        Preparing { all: self.preparing.clone(), received, token }
    }

    /// Ends what is being done with a message that is dropped.
    pub(super) fn give_up(&self, received: i64) {
        let preparing = self.preparing.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = preparing.get(&received) {
            token.cancel();
        }
    }

    /// Does what the text of a received message asks for if it is a command, and saves the answer. False when it is
    /// none.
    pub(crate) async fn obey(&self, message: &Received, user: &User, thread: i64) -> Result<bool, Error> {
        let store = &self.parts.store;
        let Received { id: received, arrived, .. } = message;
        let received = *received;
        // What somebody else has written asks for nothing.
        let parsed = if arrived.forwarded { Input::Message } else { commands::parse(&arrived.text) };
        let command = match parsed {
            Input::Message => return Ok(false),
            Input::Refused(sentence) => return store.answer_command(received, &sentence).await.map(|_| true),
            Input::Command(_) if !arrived.media.is_empty() => {
                return store.answer_command(received, NO_ATTACHMENT).await.map(|_| true);
            }
            Input::Command(command) => command,
        };
        let done = match command {
            // Saved together with the end of the message, or a kill between the two would empty the next conversation.
            Command::New => {
                let service = self.clone();
                to_the_end(async move { service.start_over(thread, Some(received)).await }).await
            }
            // The other way round, the next start would find the command again and restart too, without end.
            Command::Restart(rest) => match self.may_restart(user, &rest) {
                Ok(reply) => {
                    store.answer_command(received, &reply).await?;
                    self.restarting.cancel();
                    return Ok(true);
                }
                Err(error) => Err(error),
            },
            command => self.command(user, thread, command, Some(message)).await,
        };
        let reply = match refusal_as_reply(done) {
            Ok(Sent::Run(_)) => return Ok(true),
            Ok(Sent::Reply(reply)) => reply,
            // Nothing is known of what was done, and it is tried again.
            Err(error @ Error::Database(_)) => return Err(error),
            Err(error) => {
                tracing::warn!(received, %error, "a command from a messenger has failed");
                error.to_string()
            }
        };
        store.answer_command(received, &reply).await?;
        Ok(true)
    }

    /// Takes a thumb at a message of Kuang for what the owner says of its run, as `/good` and `/bad` are, and its removal
    /// for taking that back. One of anybody else is dropped. Nobody is answered.
    pub async fn react(&self, message: &Received, reaction: &Reaction) -> Result<(), Error> {
        let ServiceParts { store, settings, .. } = &*self.parts;
        // The lists may have changed since it was saved.
        if !settings.is_from_owner(store.chat(message.chat).await?.channel, &message.arrived) {
            store.decline(message.id, None).await?;
            return Ok(());
        }
        store.react(message, reaction).await
    }

    /// Queues the run that answers a received message, and tells the chat what is in `told`.
    pub(crate) async fn accept(
        &self,
        received: i64,
        message: NewMessage,
        files: Vec<NewFile>,
        told: Option<String>,
    ) -> Result<(), Error> {
        let parts = self.parts.clone();
        to_the_end(async move {
            // Nothing if a `/stop` has dropped it meanwhile.
            if let Some(run) = parts.store.accept(received, message, files, told.as_deref()).await? {
                parts.engine.send_queued(&run);
                parts.runner.wake(run.thread_id);
            }
            Ok(())
        })
        .await
    }
}
