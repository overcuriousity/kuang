//! What goes out to the chats of a messenger, from before it is sent until it has gone or was given up.

use serde::Serialize;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::{Due, Store, collect, reactions};
use crate::channels::{ChannelName, ChatKind, Parcel};
use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ParcelKind {
    Answer,
    /// Of an answer that was sent.
    Correction,
    /// What a check says of an answer that stands.
    Doubt,
    Approval,
    Failure,
    /// To a command, or instead of a run.
    Reply,
    File,
}

/// An entry of the outbox that is to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub id: i64,
    pub chat: i64,
    pub kind: ParcelKind,
    pub parcel: Parcel,
    /// How many parts have gone.
    pub part: u32,
    pub tries: u32,
    pub created_at: OffsetDateTime,
}

/// An entry that was given up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedParcel {
    pub id: i64,
    pub chat: i64,
    pub kind: ParcelKind,
    pub parcel: Parcel,
    /// Whether some of its parts have gone.
    pub is_begun: bool,
    pub error: String,
    pub failed_at: Option<OffsetDateTime>,
}

impl Store {
    /// The chats with an entry that has not gone, each with the time from which on [`Store::next_parcel`] gives it.
    pub async fn chats_to_send(&self) -> Result<Vec<Due>, Error> {
        // A question that was answered elsewhere is not waited for, because only then the next entry can go.
        Ok(sqlx::query_as!(
            Due,
            r#"SELECT o.chat_id AS chat, c.channel AS "channel: ChannelName", c.kind AS "kind: ChatKind",
                      CASE WHEN o.kind = 'approval' AND NOT EXISTS
                             (SELECT 1 FROM steps s WHERE s.id = o.item AND s.status = 'waiting')
                           THEN NULL ELSE o.next_at END AS "at: OffsetDateTime"
               FROM outbox o JOIN chats c ON c.id = o.chat_id
               WHERE o.id IN (SELECT MIN(id) FROM outbox WHERE state IN ('waiting','sending') GROUP BY chat_id)
               ORDER BY o.id"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The oldest entry of the chat that has not gone, whether it is due or not. Unlike [`Store::next_parcel`] it does
    /// not read it.
    pub(crate) async fn first_parcel(&self, chat: i64) -> Result<Option<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM outbox WHERE chat_id = ? AND state IN ('waiting','sending') ORDER BY id LIMIT 1"#,
            chat
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The oldest entry of the chat that has not gone. Nothing while that one waits for another try, because the later
    /// ones must not overtake it. One that was being sent when the server stopped is given again. A question that was
    /// answered elsewhere meanwhile is dropped.
    pub async fn next_parcel(&self, chat: i64, now: OffsetDateTime) -> Result<Option<Outgoing>, Error> {
        loop {
            let first = sqlx::query!(
                r#"SELECT id AS "id!", kind AS "kind: ParcelKind", content AS "content: Json<Parcel>",
                          part AS "part: u32", tries AS "tries: u32", next_at AS "next_at: OffsetDateTime",
                          created_at AS "created_at: OffsetDateTime",
                          kind = 'approval' AND NOT EXISTS
                            (SELECT 1 FROM steps s WHERE s.id = item AND s.status = 'waiting') AS "is_settled!: bool"
                   FROM outbox WHERE chat_id = ? AND state IN ('waiting','sending') ORDER BY id LIMIT 1"#,
                chat
            )
            .fetch_optional(&self.pool)
            .await?;
            let Some(row) = first else { return Ok(None) };
            if row.is_settled {
                sqlx::query!(
                    "UPDATE outbox SET state = 'discarded', ended_at = ?, next_at = NULL
                     WHERE id = ? AND state IN ('waiting','sending')",
                    now,
                    row.id
                )
                .execute(&self.pool)
                .await?;
                continue;
            }
            return Ok(row.next_at.is_none_or(|time| time <= now).then_some(Outgoing {
                id: row.id,
                chat,
                kind: row.kind,
                parcel: row.content.0,
                part: row.part,
                tries: row.tries,
                created_at: row.created_at,
            }));
        }
    }

    /// To be called before anything of it is sent, also when it is tried again. False when it is no longer to be sent:
    /// a question that was answered elsewhere, and an answer that is no longer the one of its run, are dropped here.
    pub async fn begin_send(&self, parcel: i64) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(entry) = sqlx::query!(
            r#"SELECT kind AS "kind: ParcelKind", item,
                      EXISTS (SELECT 1 FROM steps s WHERE s.id = item AND s.status = 'waiting') AS "waits!: bool"
               FROM outbox WHERE id = ? AND state IN ('waiting','sending')"#,
            parcel
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        let is_outdated = match (entry.kind, entry.item) {
            (ParcelKind::Approval, _) => !entry.waits,
            (ParcelKind::Answer, Some(message)) => collect::is_outdated(&mut tx, message).await?,
            _ => false,
        };
        if is_outdated {
            let now = OffsetDateTime::now_utc();
            sqlx::query!(
                "UPDATE outbox SET state = 'discarded', next_at = NULL, ended_at = ? WHERE id = ?",
                now,
                parcel
            )
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query!("UPDATE outbox SET state = 'sending', next_at = NULL WHERE id = ?", parcel)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(!is_outdated)
    }

    /// One more part has gone, which is not sent again. The messenger knows it as this `event`.
    pub async fn sent_part(&self, parcel: i64, event: Option<&str>) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let chat = sqlx::query_scalar!(
            "UPDATE outbox SET part = part + 1 WHERE id = ? AND state = 'sending' RETURNING chat_id",
            parcel
        );
        let chat = chat.fetch_optional(&mut *tx).await?;
        let mut has_caught_up = false;
        if let (Some(chat), Some(event)) = (chat, event) {
            sqlx::query!(
                "INSERT OR REPLACE INTO sent_parts (chat_id, event, outbox_id) VALUES (?, ?, ?)",
                chat,
                event,
                parcel
            )
            .execute(&mut *tx)
            .await?;
            has_caught_up = reactions::catch_up(&mut tx, chat, event).await?;
        }
        tx.commit().await?;
        if has_caught_up {
            // A confirmed run can be one to learn from.
            self.nudge_librarian();
        }
        Ok(chat.is_some())
    }

    /// All of it has gone.
    pub async fn sent(&self, parcel: i64) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let chat = sqlx::query_scalar!(
            "UPDATE outbox SET state = 'sent', error = NULL, ended_at = ? WHERE id = ? AND state = 'sending'
             RETURNING chat_id",
            now,
            parcel
        );
        let chat = chat.fetch_optional(&mut *tx).await?;
        if let Some(chat) = chat {
            reactions::stop_waiting(&mut tx, chat).await?;
        }
        tx.commit().await?;
        Ok(chat.is_some())
    }

    /// It could not be sent now, and is tried again at the time `next`.
    pub async fn send_later(&self, parcel: i64, next: OffsetDateTime, error: &str) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE outbox SET state = 'waiting', tries = tries + 1, next_at = ?, error = ?
             WHERE id = ? AND state IN ('waiting','sending')",
            next,
            error,
            parcel
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// It is given up, and the next one can go.
    pub async fn fail(&self, parcel: i64, error: &str) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let chat = sqlx::query_scalar!(
            "UPDATE outbox SET state = 'failed', next_at = NULL, error = ?, ended_at = ?
             WHERE id = ? AND state IN ('waiting','sending') RETURNING chat_id",
            error,
            now,
            parcel
        );
        let chat = chat.fetch_optional(&mut *tx).await?;
        if let Some(chat) = chat {
            reactions::stop_waiting(&mut tx, chat).await?;
        }
        tx.commit().await?;
        Ok(chat.is_some())
    }

    /// Whether anything still has to be sent, or has failed and was not discarded.
    pub async fn has_unsent(&self) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT (EXISTS (SELECT 1 FROM outbox WHERE state IN ('waiting','sending'))
                       OR EXISTS (SELECT 1 FROM outbox WHERE state = 'failed')) AS "is_there!: bool""#
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The newest ones that have failed, and how many there are in all.
    pub async fn failed_parcels(&self, most: u32) -> Result<(Vec<FailedParcel>, u32), Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", chat_id, kind AS "kind: ParcelKind", content AS "content: Json<Parcel>",
                      part AS "part: u32", error, ended_at AS "ended_at: OffsetDateTime"
               FROM outbox WHERE state = 'failed' ORDER BY id DESC LIMIT ?"#,
            most
        )
        .fetch_all(&self.pool)
        .await?;
        let all = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: u32" FROM outbox WHERE state = 'failed'"#)
            .fetch_one(&self.pool)
            .await?;
        let failed = rows.into_iter().map(|row| FailedParcel {
            id: row.id,
            chat: row.chat_id,
            kind: row.kind,
            parcel: row.content.0,
            is_begun: row.part > 0,
            error: row.error.unwrap_or_default(),
            failed_at: row.ended_at,
        });
        Ok((failed.collect(), all))
    }

    /// Has one that has failed sent after all. False when it has not failed.
    pub async fn retry(&self, parcel: i64) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        // With a new time, because it is given up by its age.
        let done = sqlx::query!(
            "UPDATE outbox SET state = 'waiting', tries = 0, next_at = NULL, error = NULL, ended_at = NULL,
                               created_at = ?
             WHERE id = ? AND state = 'failed'",
            now,
            parcel
        )
        .execute(&self.pool)
        .await?;
        self.courier_nudge.nudge();
        Ok(done.rows_affected() == 1)
    }

    /// Leaves one that has failed unsent for good. False when it has not failed.
    pub async fn discard(&self, parcel: i64) -> Result<bool, Error> {
        let done = sqlx::query!("UPDATE outbox SET state = 'discarded' WHERE id = ? AND state = 'failed'", parcel)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Undoes [`Store::discard`]. False when nothing with a failure was discarded.
    pub async fn restore_parcel(&self, parcel: i64) -> Result<bool, Error> {
        // One that was dropped because it is no longer true is dropped again before it is sent.
        let done = sqlx::query!(
            "UPDATE outbox SET state = 'failed' WHERE id = ? AND state = 'discarded' AND error IS NOT NULL",
            parcel
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }
}

pub(super) async fn reply(db: &mut SqliteConnection, chat: i64, text: &str) -> Result<(), Error> {
    let parcel = Parcel::Text { markdown: text.to_owned() };
    insert(db, chat, ParcelKind::Reply, None, &parcel, OffsetDateTime::now_utc()).await?;
    Ok(())
}

/// Gives 0 when the chat was told of this item before.
pub(super) async fn insert(
    db: &mut SqliteConnection,
    chat: i64,
    kind: ParcelKind,
    item: Option<i64>,
    parcel: &Parcel,
    now: OffsetDateTime,
) -> Result<usize, Error> {
    let content = Json(parcel);
    let done = sqlx::query!(
        "INSERT INTO outbox (chat_id, kind, item, content, state, created_at) VALUES (?, ?, ?, ?, 'waiting', ?)
         ON CONFLICT (chat_id, kind, item) DO NOTHING",
        chat,
        kind,
        item,
        content,
        now
    )
    .execute(db)
    .await?;
    Ok(usize::from(done.rows_affected() == 1))
}
