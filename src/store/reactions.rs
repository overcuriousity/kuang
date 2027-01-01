//! What the thumbs of the owner at the messages of Kuang say of its runs.

use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::outbox::ParcelKind;
use super::received::answered;
use super::telling::is_telling;
use super::{Received, Store, Verdict, collect, verdicts};
use crate::channels::{Arrived, ChannelName, Reaction};
use crate::error::Error;

/// A reaction of the owner, which may have waited for the note of what it is at.
struct Reacted<'a> {
    received: i64,
    chat: i64,
    sender: &'a str,
    reaction: &'a Reaction,
    waited_since: Option<OffsetDateTime>,
}

impl Store {
    /// Does what a received reaction of the owner says. In one transaction with the note that it is dealt with, or after a
    /// kill it could take the place of what the owner has said since.
    pub(crate) async fn react(&self, received: &Received, reaction: &Reaction) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let Some(chat) = answered(&mut tx, received.id).await? else { return Ok(()) };
        let sender = &received.arrived.sender;
        react(&mut tx, &Reacted { received: received.id, chat, sender, reaction, waited_since: None }).await?;
        tx.commit().await?;
        // A confirmed run can be one to learn from.
        self.nudge_librarian();
        Ok(())
    }
}

async fn react(db: &mut SqliteConnection, reacted: &Reacted<'_>) -> Result<(), Error> {
    let Reacted { received, chat, sender, reaction, waited_since } = *reacted;
    let now = OffsetDateTime::now_utc();
    if let Reaction::Given { to, .. } | Reaction::Taken { to } = reaction
        && !is_sent(db, chat, to).await?
    {
        if is_unfinished(db, chat).await? {
            sqlx::query!(
                "INSERT INTO early_reactions (received_id, chat_id, event, created_at) VALUES (?, ?, ?, ?)",
                received,
                chat,
                to,
                now
            )
            .execute(db)
            .await?;
        }
        return Ok(());
    }
    let run = match reaction {
        Reaction::Given { to, up } => {
            let Some(run) = judged_by_thumb(db, chat, to).await? else { return Ok(()) };
            // What the owner has said while it waited is newer.
            if let Some(since) = waited_since
                && verdicts::has_said_since(db, run, since).await?
            {
                return Ok(());
            }
            sqlx::query!(
                "INSERT INTO thumbs (received_id, run_id, event, up) VALUES (?, ?, ?, ?)",
                received,
                run,
                to,
                up
            )
            .execute(&mut *db)
            .await?;
            Some(run)
        }
        Reaction::Taken { to } => {
            let gone = sqlx::query_scalar!(
                "DELETE FROM thumbs WHERE event = ?
                   AND EXISTS (SELECT 1 FROM received r WHERE r.id = thumbs.received_id AND r.chat_id = ? AND r.sender = ?)
                 RETURNING run_id",
                to,
                chat,
                sender
            );
            gone.fetch_all(&mut *db).await?.pop()
        }
        Reaction::Undone { event } => {
            let undone = sqlx::query_scalar!(
                r#"SELECT id AS "id!" FROM received
                   WHERE channel = (SELECT channel FROM chats WHERE id = ?1) AND event = ?2 AND chat_id = ?1 AND sender = ?3"#,
                chat,
                event,
                sender
            );
            let Some(undone) = undone.fetch_optional(&mut *db).await? else { return Ok(()) };
            sqlx::query!("DELETE FROM early_reactions WHERE received_id = ?", undone).execute(&mut *db).await?;
            let gone = sqlx::query_scalar!("DELETE FROM thumbs WHERE received_id = ? RETURNING run_id", undone);
            gone.fetch_optional(&mut *db).await?
        }
    };
    // Without a thumb that has come or gone, what the owner has said in another way stands.
    let Some(run) = run else { return Ok(()) };
    if is_telling(db, run).await? {
        return Ok(());
    }
    let newest = sqlx::query_scalar!(
        r#"SELECT up AS "up: bool" FROM thumbs WHERE run_id = ? ORDER BY received_id DESC LIMIT 1"#,
        run
    );
    let thumb = newest.fetch_optional(&mut *db).await?.map(|up| if up { Verdict::Met } else { Verdict::NotMet });
    verdicts::judge_by_thumb(db, run, thumb, now).await
}

/// Does what the reactions say that have waited for the note that this has gone. Gives whether there were any.
pub(super) async fn catch_up(db: &mut SqliteConnection, chat: i64, event: &str) -> Result<bool, Error> {
    let early = sqlx::query!(
        r#"SELECT e.received_id AS "received!", e.created_at AS "since: OffsetDateTime", r.content
           FROM early_reactions e JOIN received r ON r.id = e.received_id
           WHERE e.chat_id = ? AND e.event = ? ORDER BY e.received_id"#,
        chat,
        event
    )
    .fetch_all(&mut *db)
    .await?;
    for row in &early {
        sqlx::query!("DELETE FROM early_reactions WHERE received_id = ?", row.received).execute(&mut *db).await?;
        // The message has gone, which has to be noted even if this cannot be read.
        let Ok(Arrived { sender, reaction: Some(reaction), .. }) = serde_json::from_str(&row.content) else { continue };
        let waited_since = Some(row.since);
        react(db, &Reacted { received: row.received, chat, sender: &sender, reaction: &reaction, waited_since })
            .await?;
    }
    Ok(!early.is_empty())
}

/// Forgets the reactions that wait, once nothing is on its way to the chat that they could be at.
pub(super) async fn stop_waiting(db: &mut SqliteConnection, chat: i64) -> Result<(), Error> {
    if !is_unfinished(db, chat).await? {
        sqlx::query!("DELETE FROM early_reactions WHERE chat_id = ?", chat).execute(db).await?;
    }
    Ok(())
}

async fn is_sent(db: &mut SqliteConnection, chat: i64, event: &str) -> Result<bool, Error> {
    let sent = sqlx::query_scalar!("SELECT outbox_id FROM sent_parts WHERE chat_id = ? AND event = ?", chat, event);
    Ok(sent.fetch_optional(db).await?.is_some())
}

/// Whether something may have reached the chat of which that is not noted.
async fn is_unfinished(db: &mut SqliteConnection, chat: i64) -> Result<bool, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM outbox WHERE chat_id = ? AND state IN ('waiting','sending')
                            AND (state = 'sending' OR tries > 0)) AS "is_unfinished!: bool""#,
        chat
    )
    .fetch_one(db)
    .await?)
}

/// Whether anything can come of a reaction: only if it is about a message that Kuang has sent to this chat, or may have.
pub(super) async fn is_of_use(
    db: &mut SqliteConnection,
    channel: ChannelName,
    message: &Arrived,
    reaction: &Reaction,
) -> Result<bool, Error> {
    let is_known = match reaction {
        Reaction::Given { to, .. } | Reaction::Taken { to } => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM chats c WHERE c.channel = ? AND c.address = ? AND c.kind = ?
                     AND (EXISTS (SELECT 1 FROM sent_parts s WHERE s.chat_id = c.id AND s.event = ?)
                          OR EXISTS (SELECT 1 FROM outbox o WHERE o.chat_id = c.id AND o.state IN ('waiting','sending')
                                       AND (o.state = 'sending' OR o.tries > 0)))) AS "is_there!: bool""#,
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
                                    AND json_extract(CASE WHEN json_valid(r.content) THEN r.content END, '$.reaction') IS NOT NULL) AS "is_there!: bool""#,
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
/// last word, and neither is one that a correction has replaced.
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
            if collect::is_outdated(db, item).await? {
                return Ok(None);
            }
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
