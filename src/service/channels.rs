//! What comes from the messengers.

use std::sync::PoisonError;

use oc_kit::identity::users::User;

use super::{NO_ATTACHMENT, Sent, Service, ServiceParts, refusal_as_reply};
use crate::channels::{Arrived, ChannelName, ChatKind};
use crate::commands::{self, Command, Input};
use crate::engine::to_the_end;
use crate::error::Error;
use crate::store::{NewFile, NewMessage};
use crate::tools::path::flat;

/// Whoever wants to fill the memory with new names stops being named in the log.
const MOST_STRANGERS: usize = 1_000;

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
    pub(crate) async fn obey(
        &self,
        received: i64,
        user: &User,
        thread: i64,
        text: &str,
        has_media: bool,
    ) -> Result<bool, Error> {
        let store = &self.parts.store;
        let command = match commands::parse(text) {
            Input::Message => return Ok(false),
            Input::Refused(sentence) => return store.answer_command(received, &sentence).await.map(|_| true),
            Input::Command(_) if has_media => {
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
            command => self.command(user, thread, command).await,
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

    /// Queues the run that answers a received message.
    pub(crate) async fn accept(&self, received: i64, message: NewMessage, files: Vec<NewFile>) -> Result<(), Error> {
        let parts = self.parts.clone();
        to_the_end(async move {
            let run = parts.store.accept(received, message, files).await?;
            parts.engine.send_queued(&run);
            parts.runner.wake(run.thread_id);
            Ok(())
        })
        .await
    }
}
