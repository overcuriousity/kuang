//! What comes from the messengers.

use std::sync::PoisonError;
#[cfg(feature = "matrix")]
use std::time::Duration;

use oc_kit::identity::users::User;

use super::{NO_ATTACHMENT, Sent, Service, ServiceParts, refusal_as_reply};
use crate::channels::{Arrived, ChannelName, ChatKind};
use crate::commands::{self, Command, Input};
use crate::engine::to_the_end;
use crate::error::Error;
use crate::store::{NewFile, NewMessage, Received};
use crate::tools::path::flat;

/// Whoever wants to fill the memory with new names stops being named in the log.
const MOST_STRANGERS: usize = 1_000;

#[cfg(feature = "matrix")]
const UNREAD: &str = "I could not decrypt a message, because its key has not arrived. Please send it again.";
#[cfg(feature = "matrix")]
const UNREAD_IN_GROUP: &str = "I could not decrypt a message here, because its key has not arrived, so I do not know \
    whether it was for me. If it was, please send it again.";
#[cfg(feature = "matrix")]
const ODD: &str = "I could not read a message, because it is written in a form that I do not know. Please send it again in \
    another way.";
#[cfg(feature = "matrix")]
const UNREAD_AGAIN: Duration = Duration::from_secs(60 * 60);

/// Why nobody can read a message.
#[cfg(feature = "matrix")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum Why {
    NoKey,
    /// In a group, only what says that it is for Kuang.
    OddForm,
}

impl Service {
    pub(crate) fn parts(&self) -> &ServiceParts {
        &self.parts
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
        arrived.retain(|message| {
            let is_admitted = settings.admits(channel, message);
            if !is_admitted {
                self.name_stranger(channel, message);
            }
            is_admitted
        });
        store.receive(channel, &arrived, position).await
    }

    /// Saves that a message has come which nobody can read, and tells the chat so, but not more than once an hour for
    /// the same reason.
    #[cfg(feature = "matrix")]
    pub(crate) async fn arrived_unread(&self, channel: ChannelName, message: &Arrived, why: Why) -> Result<(), Error> {
        let sentence = match why {
            // In a group most is not for Kuang, and it cannot see whether this was.
            Why::NoKey if message.kind == ChatKind::Group => UNREAD_IN_GROUP,
            Why::NoKey => UNREAD,
            Why::OddForm => ODD,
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
            let run = parts.store.accept_and_tell(received, message, files, told.as_deref()).await?;
            parts.engine.send_queued(&run);
            parts.runner.wake(run.thread_id);
            Ok(())
        })
        .await
    }
}
