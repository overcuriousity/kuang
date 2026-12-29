//! What has arrived from a messenger, from before anything is done with it until it is a run or has been answered.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::threads::touch;
use super::{Due, NewFile, NewMessage, Run, Store, files, messages, outbox, runs};
use crate::channels::{Arrived, ChannelName};
use crate::error::Error;

#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    pub id: i64,
    pub chat: i64,
    pub arrived: Arrived,
    pub tries: u32,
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
            r#"SELECT r.chat_id AS chat, c.channel AS "channel: ChannelName", r.next_at AS "at: OffsetDateTime"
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

    /// The oldest message of the chat that nothing was done with yet. Nothing while that one waits for another try,
    /// because the later ones must not overtake it.
    pub async fn next_received(&self, chat: i64, now: OffsetDateTime) -> Result<Option<Received>, Error> {
        let first = sqlx::query!(
            r#"SELECT id AS "id!", content AS "content: Json<Arrived>", tries AS "tries: u32",
                      next_at AS "next_at: OffsetDateTime"
               FROM received WHERE chat_id = ? AND state = 'new' ORDER BY id LIMIT 1"#,
            chat
        )
        .fetch_optional(&self.pool)
        .await?;
        let due = first.filter(|row| row.next_at.is_none_or(|time| time <= now));
        Ok(due.map(|row| Received { id: row.id, chat, arrived: row.content.0, tries: row.tries }))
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

    /// Queues the run that answers the message. Fails when something was done with the message before.
    pub async fn accept(&self, received: i64, mut message: NewMessage, files: Vec<NewFile>) -> Result<Run, Error> {
        // Its model may read in an image what somebody else has written there.
        message.outside |= files.iter().any(|file| file.mime.starts_with("image/"));
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let thread = sqlx::query_scalar!(
            "SELECT c.thread_id FROM received r JOIN chats c ON c.id = r.chat_id WHERE r.id = ? AND r.state = 'new'",
            received
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Impossible)?;
        let run = runs::queue(&mut tx, thread, &message, 0, now).await?;
        let message = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM messages WHERE run_id = ?"#, run.id)
            .fetch_one(&mut *tx)
            .await?;
        for file in &files {
            files::insert(&mut tx, thread, files::Of::Message(message), file, now).await?;
        }
        sqlx::query!("UPDATE received SET state = 'done', message_id = ? WHERE id = ?", message, received)
            .execute(&mut *tx)
            .await?;
        touch(&mut tx, thread, now).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// Leaves the message without a run, and says why if there is a `reply`. False when something was done with it
    /// before.
    pub async fn decline(&self, received: i64, reply: Option<&str>) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let chat = sqlx::query_scalar!(
            "UPDATE received SET state = 'declined' WHERE id = ? AND state = 'new' RETURNING chat_id",
            received
        )
        .fetch_optional(&mut *tx)
        .await?;
        let done = settle(&mut tx, chat, reply).await?;
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(done)
    }

    /// Of a command, which starts no run. False when something was done with it before.
    pub async fn answer_command(&self, received: i64, reply: &str) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let chat = sqlx::query_scalar!(
            "UPDATE received SET state = 'done' WHERE id = ? AND state = 'new' RETURNING chat_id",
            received
        )
        .fetch_optional(&mut *tx)
        .await?;
        let done = settle(&mut tx, chat, Some(reply)).await?;
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(done)
    }
}

async fn settle(db: &mut SqliteConnection, chat: Option<i64>, reply: Option<&str>) -> Result<bool, Error> {
    if let (Some(chat), Some(reply)) = (chat, reply) {
        outbox::reply(db, chat, reply).await?;
    }
    Ok(chat.is_some())
}
