//! What the thumbs of the owner at the messages of Kuang say of its runs.

use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::outbox::ParcelKind;
use super::received::answered;
use super::{Received, Store, Verdict, verdicts};
use crate::channels::{Arrived, ChannelName, Reaction};
use crate::error::Error;

impl Store {
    /// Does what a received reaction of the owner says. In one transaction with the note that it is dealt with, or after a
    /// kill it could take the place of what the owner has said since.
    pub(crate) async fn react(&self, received: &Received, reaction: &Reaction) -> Result<(), Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let Some(chat) = answered(&mut tx, received.id).await? else { return Ok(()) };
        let sender = &received.arrived.sender;
        let run = match reaction {
            Reaction::Given { to, up } => {
                let run = judged_by_thumb(&mut tx, chat, to).await?;
                if let Some(run) = run {
                    sqlx::query!(
                        "INSERT INTO thumbs (received_id, run_id, event, up) VALUES (?, ?, ?, ?)",
                        received.id,
                        run,
                        to,
                        up
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                run
            }
            Reaction::Taken { to } => {
                let gone = sqlx::query_scalar!(
                    "DELETE FROM thumbs WHERE event = ?
                       AND received_id IN (SELECT id FROM received WHERE chat_id = ? AND sender = ?) RETURNING run_id",
                    to,
                    chat,
                    sender
                );
                gone.fetch_all(&mut *tx).await?.pop()
            }
            Reaction::Undone { event } => {
                let gone = sqlx::query_scalar!(
                    "DELETE FROM thumbs WHERE received_id =
                       (SELECT id FROM received WHERE event = ? AND chat_id = ? AND sender = ?) RETURNING run_id",
                    event,
                    chat,
                    sender
                );
                gone.fetch_optional(&mut *tx).await?
            }
        };
        // Without a thumb that has come or gone, what the owner has said in another way stands.
        if let Some(run) = run {
            let newest = sqlx::query_scalar!(
                r#"SELECT up AS "up: bool" FROM thumbs WHERE run_id = ? ORDER BY received_id DESC LIMIT 1"#,
                run
            );
            let verdict =
                newest.fetch_optional(&mut *tx).await?.map(|up| if up { Verdict::Met } else { Verdict::NotMet });
            verdicts::judge_by_thumb(&mut tx, run, verdict, now).await?;
        }
        tx.commit().await?;
        // A confirmed run can be one to learn from.
        self.nudge_librarian();
        Ok(())
    }
}

/// Whether anything can come of a reaction: only if it is about a message that Kuang has sent to this chat.
pub(super) async fn is_of_use(
    db: &mut SqliteConnection,
    channel: ChannelName,
    message: &Arrived,
    reaction: &Reaction,
) -> Result<bool, Error> {
    let is_known = match reaction {
        Reaction::Given { to, .. } | Reaction::Taken { to } => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM chats c JOIN sent_parts s ON s.chat_id = c.id
                                  WHERE c.channel = ? AND c.address = ? AND c.kind = ? AND s.event = ?) AS "is_there!: bool""#,
                channel,
                message.address,
                message.kind,
                to
            )
            .fetch_one(db)
            .await?
        }
        Reaction::Undone { event } => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM received r JOIN chats c ON c.id = r.chat_id
                                  WHERE r.channel = ? AND r.event = ? AND c.address = ? AND c.kind = ? AND r.sender = ?
                                    AND json_extract(r.content, '$.reaction') IS NOT NULL) AS "is_there!: bool""#,
                channel,
                event,
                message.address,
                message.kind,
                message.sender
            )
            .fetch_one(db)
            .await?
        }
    };
    Ok(is_known)
}

/// The run that has sent the message, if that says what came of it. A thumb at a question whether a call may run could
/// mean yes, and one at a doubt, that the doubt is right. As with `/good`, an answer that is being corrected is not the
/// last word.
async fn judged_by_thumb(db: &mut SqliteConnection, chat: i64, event: &str) -> Result<Option<i64>, Error> {
    let sent = sqlx::query!(
        r#"SELECT o.kind AS "kind: ParcelKind", o.item FROM sent_parts s JOIN outbox o ON o.id = s.outbox_id
           WHERE s.chat_id = ? AND s.event = ?"#,
        chat,
        event
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some((kind, item)) = sent.and_then(|sent| Some((sent.kind, sent.item?))) else { return Ok(None) };
    let run = match kind {
        ParcelKind::Answer | ParcelKind::Correction => {
            sqlx::query_scalar!("SELECT run_id FROM messages WHERE id = ?", item).fetch_optional(&mut *db).await?
        }
        ParcelKind::File => {
            let run = sqlx::query_scalar!(
                "SELECT s.run_id FROM files f JOIN steps s ON s.id = f.step_id WHERE f.id = ?",
                item
            );
            run.fetch_optional(&mut *db).await?
        }
        ParcelKind::Failure => Some(item),
        ParcelKind::Doubt | ParcelKind::Approval | ParcelKind::Reply => None,
    };
    let Some(run) = run else { return Ok(None) };
    let has_answered = sqlx::query_scalar!(
        r#"SELECT status IN ('done','failed','cancelled')
                  OR COALESCE((SELECT role = 'assistant' AND tool_calls IS NULL FROM messages
                               WHERE run_id = runs.id ORDER BY id DESC LIMIT 1), 0) AS "has_answered!: bool"
           FROM runs WHERE id = ?"#,
        run
    );
    Ok(has_answered.fetch_optional(db).await?.unwrap_or_default().then_some(run))
}
