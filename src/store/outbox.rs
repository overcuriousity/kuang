//! What goes out to the chats of a messenger, from before it is sent until it has gone or was given up.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::Store;
use crate::channels::Parcel;
use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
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

impl Store {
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

    /// To be called before anything of it is sent. False when it is no longer to be sent.
    pub async fn begin_send(&self, parcel: i64) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE outbox SET state = 'sending', next_at = NULL WHERE id = ? AND state IN ('waiting','sending')",
            parcel
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// One more part has gone, which is not sent again.
    pub async fn sent_part(&self, parcel: i64) -> Result<bool, Error> {
        let done = sqlx::query!("UPDATE outbox SET part = part + 1 WHERE id = ? AND state = 'sending'", parcel)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// All of it has gone.
    pub async fn sent(&self, parcel: i64) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let done = sqlx::query!(
            "UPDATE outbox SET state = 'sent', error = NULL, ended_at = ? WHERE id = ? AND state = 'sending'",
            now,
            parcel
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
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
        let done = sqlx::query!(
            "UPDATE outbox SET state = 'failed', next_at = NULL, error = ?, ended_at = ?
             WHERE id = ? AND state IN ('waiting','sending')",
            error,
            now,
            parcel
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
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
        Ok(done.rows_affected() == 1)
    }

    /// Leaves one that has failed unsent for good. False when it has not failed.
    pub async fn discard(&self, parcel: i64) -> Result<bool, Error> {
        let done = sqlx::query!("UPDATE outbox SET state = 'discarded' WHERE id = ? AND state = 'failed'", parcel)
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
