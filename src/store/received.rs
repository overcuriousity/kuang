//! What has arrived from a messenger, from before anything is done with it until it is a run or has been answered.

use std::collections::BTreeMap;
#[cfg(feature = "matrix")]
use std::time::Duration;

use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::threads::touch;
use super::{Chat, Due, NewFile, NewMessage, Run, Store, files, messages, outbox, runs};
use crate::channels::{Arrived, ChannelName, ChatKind, Media, Parcel};
use crate::commands::overtakes;
use crate::error::Error;
use crate::files::Saved;
use crate::tools::path::ATTACHMENT;

/// The texts of the recordings of a message, by their places in `Arrived::media`.
pub type Heard = BTreeMap<usize, Transcript>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    /// The recording, if it is kept.
    pub saved: Option<Saved>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    pub id: i64,
    pub chat: i64,
    pub arrived: Arrived,
    pub tries: u32,
    pub heard: Heard,
    pub created_at: OffsetDateTime,
}

/// A command that is dealt with before the messages that came earlier.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Overtaking {
    pub id: i64,
    pub chat: i64,
    pub channel: ChannelName,
    pub kind: ChatKind,
}

/// What a received `/stop` is for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Stopping {
    Run(i64),
    /// The command is done with, and so is this message before it if there is one, which must not go on.
    Told {
        reply: &'static str,
        dropped: Option<i64>,
    },
}

pub(crate) const NOTHING_TO_STOP: &str = "No answer is under way.";
const DROPPED: &str = "Stopped. The message that I was still reading gets no answer.";
const NOT_SHORTENED: &str = "Stopped shortening the context.";

/// What differs when the same text is shown with and without its Markdown.
const SIGNS: &str = "*_~`#>|[]()\\•-";

fn bare(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && !SIGNS.contains(*c)).collect()
}

impl Store {
    /// Saves what has come together with the position after it, so that neither is there without the other. Gives how
    /// many of the messages are new; one that is there already is left as it is.
    pub async fn receive(
        &self,
        channel: ChannelName,
        arrived: &[Arrived],
        position: Option<&str>,
    ) -> Result<usize, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let mut new = 0;
        for message in arrived {
            let known = sqlx::query!(
                r#"SELECT id AS "id!" FROM received WHERE channel = ? AND event = ?"#,
                channel,
                message.event
            )
            .fetch_optional(&mut *tx)
            .await?;
            if known.is_some() {
                continue;
            }
            let chat = self.chat_of(&mut tx, channel, message, now).await?;
            let content = Json(message);
            sqlx::query!(
                "INSERT INTO received (channel, event, chat_id, sender, content, state, sent_at, created_at)
                 VALUES (?, ?, ?, ?, ?, 'new', ?, ?)",
                channel,
                message.event,
                chat,
                message.sender,
                content,
                message.sent_at,
                now
            )
            .execute(&mut *tx)
            .await?;
            new += 1;
        }
        if let Some(position) = position {
            sqlx::query!(
                "INSERT INTO channel_state (channel, position) VALUES (?, ?)
                 ON CONFLICT (channel) DO UPDATE SET position = excluded.position",
                channel,
                position
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.inbox_nudge.nudge();
        Ok(new)
    }

    /// Saves a message that nobody can read as one that is declined, and has the `sentence` sent unless the chat was told
    /// it less than `apart` ago.
    #[cfg(feature = "matrix")]
    pub(crate) async fn receive_unread(
        &self,
        channel: ChannelName,
        message: &Arrived,
        sentence: &str,
        apart: Duration,
    ) -> Result<(), Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let chat = self.chat_of(&mut tx, channel, message, now).await?;
        let content = Json(message);
        let done = sqlx::query!(
            "INSERT INTO received (channel, event, chat_id, sender, content, state, sent_at, created_at)
             VALUES (?, ?, ?, ?, ?, 'declined', ?, ?) ON CONFLICT (channel, event) DO NOTHING",
            channel,
            message.event,
            chat,
            message.sender,
            content,
            message.sent_at,
            now
        )
        .execute(&mut *tx)
        .await?;
        let parcel = Json(Parcel::Text { markdown: sentence.to_owned() });
        let told = sqlx::query_scalar!(
            r#"SELECT created_at AS "created_at: OffsetDateTime" FROM outbox
               WHERE chat_id = ? AND kind = 'reply' AND content = ? ORDER BY id DESC LIMIT 1"#,
            chat,
            parcel
        )
        .fetch_optional(&mut *tx)
        .await?;
        if done.rows_affected() == 1 && told.is_none_or(|told| now - told >= apart) {
            outbox::reply(&mut tx, chat, sentence).await?;
        }
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(())
    }

    #[cfg(feature = "matrix")]
    pub(crate) async fn is_received(&self, channel: ChannelName, event: &str) -> Result<bool, Error> {
        let known = sqlx::query!(r#"SELECT id AS "id!" FROM received WHERE channel = ? AND event = ?"#, channel, event)
            .fetch_optional(&self.pool)
            .await?;
        Ok(known.is_some())
    }

    /// Whom the messenger has verified at any time, which is still so after it has lost its own keys.
    #[cfg(feature = "matrix")]
    pub(crate) async fn verified(&self, channel: ChannelName) -> Result<Vec<String>, Error> {
        let known = sqlx::query_scalar!(
            r#"SELECT verified AS "verified: Json<Vec<String>>" FROM channel_state WHERE channel = ?"#,
            channel
        );
        Ok(known.fetch_optional(&self.pool).await?.map(|known| known.0).unwrap_or_default())
    }

    #[cfg(feature = "matrix")]
    pub(crate) async fn note_verified(&self, channel: ChannelName, person: &str) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO channel_state (channel, verified) VALUES (?1, json_array(?2))
             ON CONFLICT (channel) DO UPDATE SET verified = json_insert(verified, '$[#]', ?2)
             WHERE NOT EXISTS (SELECT 1 FROM json_each(verified) WHERE value = ?2)",
            channel,
            person
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Up to where the messages of the channel are saved.
    pub async fn position(&self, channel: ChannelName) -> Result<Option<String>, Error> {
        let position = sqlx::query_scalar!("SELECT position FROM channel_state WHERE channel = ?", channel)
            .fetch_optional(&self.pool)
            .await?;
        Ok(position.flatten())
    }

    /// The chats with a message that nothing was done with yet, each with the time from which on
    /// [`Store::next_received`] gives it.
    pub async fn chats_to_answer(&self) -> Result<Vec<Due>, Error> {
        Ok(sqlx::query_as!(
            Due,
            r#"SELECT r.chat_id AS chat, c.channel AS "channel: ChannelName", c.kind AS "kind: ChatKind", r.next_at AS "at: OffsetDateTime"
               FROM received r JOIN chats c ON c.id = r.chat_id
               WHERE r.id IN (SELECT MIN(id) FROM received WHERE state = 'new' GROUP BY chat_id) ORDER BY r.id"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The chats for which [`Store::next_received`] gives something.
    pub async fn chats_with_received(&self, now: OffsetDateTime) -> Result<Vec<i64>, Error> {
        let mut due: Vec<i64> = self
            .chats_to_answer()
            .await?
            .into_iter()
            .filter(|due| due.at.is_none_or(|time| time <= now))
            .map(|due| due.chat)
            .collect();
        due.sort_unstable();
        Ok(due)
    }

    /// The oldest message of the chat that nothing was done with yet, whether it is due or not. Unlike
    /// [`Store::next_received`] it does not read it.
    pub(crate) async fn first_received(&self, chat: i64) -> Result<Option<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM received INDEXED BY received_new WHERE chat_id = ? AND state = 'new' ORDER BY id LIMIT 1"#,
            chat
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The oldest message of the chat that nothing was done with yet. Nothing while that one waits for another try,
    /// because the later ones must not overtake it, except those of [`Store::overtaking`].
    pub async fn next_received(&self, chat: i64, now: OffsetDateTime) -> Result<Option<Received>, Error> {
        let Some(first) = self.first_received(chat).await? else { return Ok(None) };
        let found = self.new_received(first).await?;
        Ok(found.filter(|(_, next)| next.is_none_or(|time| time <= now)).map(|(received, _)| received))
    }

    /// The message, if nothing was done with it yet, and until when it waits.
    pub(crate) async fn new_received(&self, id: i64) -> Result<Option<(Received, Option<OffsetDateTime>)>, Error> {
        let row = sqlx::query!(
            r#"SELECT chat_id, content AS "content: Json<Arrived>", tries AS "tries: u32", heard AS "heard: Json<Heard>",
                      next_at AS "next_at: OffsetDateTime", created_at AS "created_at: OffsetDateTime"
               FROM received WHERE id = ? AND state = 'new'"#,
            id
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| {
            let received = Received {
                id,
                chat: row.chat_id,
                arrived: row.content.0,
                tries: row.tries,
                heard: row.heard.map(|heard| heard.0).unwrap_or_default(),
                created_at: row.created_at,
            };
            (received, row.next_at)
        }))
    }

    /// The commands that do not wait for the first message of their chat if that [takes long](Arrived::takes_long), in
    /// their order: of this chat, or of all. A server that never answers would hold them too.
    pub(crate) async fn overtaking(&self, chat: Option<i64>) -> Result<Vec<Overtaking>, Error> {
        // What is damaged must not keep the others from being found.
        let rows = sqlx::query!(
            r#"SELECT r.id AS "id!", r.chat_id AS chat, c.channel AS "channel: ChannelName", c.kind AS "kind: ChatKind",
                      json_extract(CASE WHEN json_valid(r.content) THEN r.content END, '$.text') AS "text: String",
                      f.content AS first
               FROM received r INDEXED BY received_new JOIN chats c ON c.id = r.chat_id JOIN received f
                 ON f.id = (SELECT id FROM received INDEXED BY received_new
                            WHERE chat_id = r.chat_id AND state = 'new' ORDER BY id LIMIT 1)
               WHERE r.state = 'new' AND f.id < r.id AND (?1 IS NULL OR r.chat_id = ?1)
                 AND json_extract(CASE WHEN json_valid(r.content) THEN r.content END, '$.forwarded') = 0
                 AND json_array_length(CASE WHEN json_valid(r.content) THEN r.content END, '$.media') = 0
               ORDER BY r.id"#,
            chat
        )
        .fetch_all(&self.pool)
        .await?;
        let takes_long = |first: &str| serde_json::from_str::<Arrived>(first).is_ok_and(|first| first.takes_long());
        let urgent =
            rows.into_iter().filter(|row| row.text.as_deref().is_some_and(overtakes) && takes_long(&row.first));
        Ok(urgent.map(|row| Overtaking { id: row.id, chat: row.chat, channel: row.channel, kind: row.kind }).collect())
    }

    /// What has come with the messages of the channel that nothing was done with yet.
    pub(crate) async fn media_to_fetch(&self, channel: ChannelName) -> Result<Vec<Media>, Error> {
        let rows = sqlx::query_scalar!(
            "SELECT content FROM received INDEXED BY received_new WHERE state = 'new' AND channel = ?",
            channel
        )
        .fetch_all(&self.pool)
        .await?;
        // Nobody can do anything with one that is damaged.
        let arrived = rows.iter().filter_map(|row| serde_json::from_str::<Arrived>(row).ok());
        Ok(arrived.flat_map(|arrived| arrived.media).collect())
    }

    /// Keeps the texts of recordings until something is done with the message, because they took minutes to make and may
    /// have cost money.
    pub async fn keep_heard(&self, received: i64, heard: &Heard) -> Result<(), Error> {
        let heard = Json(heard);
        sqlx::query!("UPDATE received SET heard = ? WHERE id = ? AND state = 'new'", heard, received)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Has the message, and all after it in its chat, wait until `next`. False when something was done with it before.
    pub async fn answer_later(&self, received: i64, next: OffsetDateTime) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE received SET tries = tries + 1, next_at = ? WHERE id = ? AND state = 'new'",
            next,
            received
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The run that a received `/stop` is for: the oldest one that is open, unless it began after the command. It is
    /// noted before anything is stopped, so that after a kill the command does not stop the run after it. Without one,
    /// the command is for the first message before it if that takes long, and is answered at once.
    pub(crate) async fn to_stop_for(&self, received: &Received, thread: i64) -> Result<Stopping, Error> {
        // In one transaction, because both loops of the inbox can have come to the same command. For the later one the run
        // is noted already, or the command is done with, and then it must not find the next run.
        let mut tx = self.write().await?;
        let command = sqlx::query!(
            r#"SELECT m.run_id AS "run?" FROM received r LEFT JOIN messages m ON m.id = r.message_id
               WHERE r.id = ? AND r.state = 'new'"#,
            received.id
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(command) = command else { return Ok(Stopping::Told { reply: NOTHING_TO_STOP, dropped: None }) };
        if let Some(run) = command.run {
            return Ok(Stopping::Run(run));
        }
        let first = sqlx::query!(
            r#"SELECT r.id AS "run!", r.created_at AS "created_at: OffsetDateTime", m.id AS "message!",
                      EXISTS (SELECT 1 FROM received a WHERE a.message_id = m.id) AS "has_arrived!: bool"
               FROM runs r JOIN messages m ON m.run_id = r.id
               WHERE r.thread_id = ? AND r.status IN ('queued','running','waiting') ORDER BY r.id, m.id LIMIT 1"#,
            thread
        )
        .fetch_optional(&mut *tx)
        .await?;
        // What has arrived before the command can have got its run after that.
        if let Some(first) = first.filter(|first| first.has_arrived || first.created_at <= received.created_at) {
            sqlx::query!("UPDATE received SET message_id = ? WHERE id = ?", first.message, received.id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(Stopping::Run(first.run));
        }
        let before = sqlx::query!(
            r#"SELECT id AS "id!", content FROM received INDEXED BY received_new
               WHERE chat_id = ? AND state = 'new' ORDER BY id LIMIT 1"#,
            received.chat
        )
        .fetch_one(&mut *tx)
        .await?;
        let content = serde_json::from_str::<Arrived>(&before.content).ok().filter(|_| before.id < received.id);
        let dropped = content.filter(Arrived::takes_long);
        let reply = match &dropped {
            Some(dropped) if dropped.is_compaction() => NOT_SHORTENED,
            Some(_) => DROPPED,
            None => NOTHING_TO_STOP,
        };
        let dropped = dropped.map(|_| before.id);
        if let Some(dropped) = dropped {
            decline(&mut tx, dropped).await?;
        }
        // In the same transaction, or the other loop could find a run for the command that has begun meanwhile.
        let chat = answered(&mut tx, received.id).await?;
        settle(&mut tx, chat, Some(reply)).await?;
        tx.commit().await?;
        self.courier_nudge.nudge();
        self.inbox_nudge.nudge();
        Ok(Stopping::Told { reply, dropped })
    }

    /// Whether the words are those of a message in the thread of the chat that has nothing from outside, whoever is
    /// said to have written them. Those of a question for approval are not, because a page can have led to the call.
    pub(crate) async fn is_said_here(&self, chat: &Chat, text: &str) -> Result<bool, Error> {
        let text = bare(text);
        if text.is_empty() {
            return Ok(false);
        }
        let mut asked = sqlx::query_scalar!(
            r#"SELECT content AS "content: Json<Parcel>" FROM outbox WHERE chat_id = ? AND kind = 'approval'"#,
            chat.id
        )
        .fetch(&self.pool);
        while let Some(Json(asked)) = asked.try_next().await? {
            if matches!(asked, Parcel::Text { markdown } if bare(&markdown).contains(&text)) {
                return Ok(false);
            }
        }
        let mut said = sqlx::query!(
            r#"SELECT content, role = 'user' AS "is_user!: bool" FROM messages INDEXED BY messages_spoken
             WHERE thread_id = ? AND NOT hidden AND role <> 'tool' AND NOT outside"#,
            chat.thread
        )
        .fetch(&self.pool);
        while let Some(said) = said.try_next().await? {
            // What the user has quoted there was not said there.
            let own = said.content.split_once(ATTACHMENT.0).filter(|_| said.is_user).map(|(own, _)| own);
            if bare(own.unwrap_or(&said.content)).contains(&text) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// As [`Store::start_over`], for a message that asks for it. Fails when something was done with that before.
    pub async fn start_over_for(&self, received: i64, first: NewMessage) -> Result<Option<Run>, Error> {
        let mut tx = self.write().await?;
        let thread = sqlx::query_scalar!(
            "SELECT c.thread_id FROM received r JOIN chats c ON c.id = r.chat_id WHERE r.id = ? AND r.state = 'new'",
            received
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Impossible)?;
        let Some(run) = messages::start_over(&mut tx, thread, &first).await? else { return Ok(None) };
        sqlx::query!("UPDATE received SET state = 'done' WHERE id = ?", received).execute(&mut *tx).await?;
        tx.commit().await?;
        self.nudge();
        Ok(Some(run))
    }

    /// Queues the run that answers the message, and tells the chat what is in `told`, which the model is not told.
    /// Nothing when something was done with the message before.
    pub async fn accept(
        &self,
        received: i64,
        mut message: NewMessage,
        files: Vec<NewFile>,
        told: Option<&str>,
    ) -> Result<Option<Run>, Error> {
        // Its model may read in an image what somebody else has written there.
        message.outside |= files.iter().any(|file| file.mime.starts_with("image/"));
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let row = sqlx::query!(
            "SELECT c.id, c.thread_id FROM received r JOIN chats c ON c.id = r.chat_id
             WHERE r.id = ? AND r.state = 'new'",
            received
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let (chat, thread) = (row.id, row.thread_id);
        let run = runs::queue(&mut tx, thread, &message, 0, now).await?;
        let message = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM messages WHERE run_id = ?"#, run.id)
            .fetch_one(&mut *tx)
            .await?;
        for file in &files {
            files::insert(&mut tx, thread, files::Of::Message(message), file, now).await?;
        }
        sqlx::query!(
            "UPDATE received SET state = 'done', heard = NULL, message_id = ? WHERE id = ?",
            message,
            received
        )
        .execute(&mut *tx)
        .await?;
        touch(&mut tx, thread, now).await?;
        if let Some(told) = told {
            outbox::reply(&mut tx, chat, told).await?;
        }
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(Some(run))
    }

    /// Leaves the message without a run, and says why if there is a `reply`. False when something was done with it
    /// before.
    pub async fn decline(&self, received: i64, reply: Option<&str>) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let chat = decline(&mut tx, received).await?;
        let done = settle(&mut tx, chat, reply).await?;
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(done)
    }

    /// Of a command, which starts no run. False when something was done with it before.
    pub async fn answer_command(&self, received: i64, reply: &str) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let chat = answered(&mut tx, received).await?;
        let done = settle(&mut tx, chat, Some(reply)).await?;
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(done)
    }
}

/// Gives the chat, or nothing when something was done with the message before.
async fn decline(db: &mut SqliteConnection, received: i64) -> Result<Option<i64>, Error> {
    let done = sqlx::query_scalar!(
        "UPDATE received SET state = 'declined', heard = NULL WHERE id = ? AND state = 'new' RETURNING chat_id",
        received
    );
    Ok(done.fetch_optional(db).await?)
}

/// As [`decline`], for a command.
async fn answered(db: &mut SqliteConnection, received: i64) -> Result<Option<i64>, Error> {
    let done = sqlx::query_scalar!(
        "UPDATE received SET state = 'done', message_id = NULL WHERE id = ? AND state = 'new' RETURNING chat_id",
        received
    );
    Ok(done.fetch_optional(db).await?)
}

async fn settle(db: &mut SqliteConnection, chat: Option<i64>, reply: Option<&str>) -> Result<bool, Error> {
    if let (Some(chat), Some(reply)) = (chat, reply) {
        outbox::reply(db, chat, reply).await?;
    }
    Ok(chat.is_some())
}
