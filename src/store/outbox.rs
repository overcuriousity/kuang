//! What a chat of a messenger is to be told: found in the tables, and saved before it is sent.

use std::time::Duration;

use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::messages::{self, final_answer};
use super::{Answer, Message, Role, Run, RunKind, RunStatus, Store, Verdict, chats, checks};
use crate::channels::{ChatKind, Parcel};
use crate::checks::doubt;
use crate::engine::asks_to_go_on;
use crate::error::Error;
use crate::tools::path::{ATTACHMENT, escaped, readable, start_of};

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
    /// Puts into the outbox what the chats are to be told and are not yet, and gives how many entries that made. With
    /// `hold`, an answer waits for its check, but not for longer than that. Fails only when nothing was added.
    pub async fn collect(&self, now: OffsetDateTime, hold: Option<Duration>) -> Result<usize, Error> {
        let due = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM chats c
               WHERE EXISTS (SELECT 1 FROM runs r
                             WHERE r.thread_id = c.thread_id AND r.ended_at IS NOT NULL AND r.id > c.told_run)
               OR EXISTS (SELECT 1 FROM runs r JOIN messages m ON m.run_id = r.id
                          WHERE r.thread_id = c.thread_id AND r.status IN ('queued','running','waiting')
                          AND m.id > c.told_message)"#
        )
        .fetch_all(&self.pool)
        .await?;
        // A worker can ask in the name of a chat in which nothing else happens.
        let asking = questions(&mut *self.pool.acquire().await?, None).await?;
        let mut chats: Vec<i64> = due.into_iter().chain(asking.into_iter().map(|question| question.chat)).collect();
        chats.sort_unstable();
        chats.dedup();
        let (mut added, mut failed) = (0, None);
        for chat in chats {
            match self.collect_for(chat, now, hold).await {
                Ok(more) => added += more,
                Err(error) => {
                    tracing::error!(chat, %error, "this chat cannot be told what is new");
                    failed = failed.or(Some(error));
                }
            }
        }
        failed.filter(|_| added == 0).map_or(Ok(added), Err)
    }

    /// One transaction, so that no entry is there without the note of how far the chat has been told, nor the other
    /// way round.
    async fn collect_for(&self, chat: i64, now: OffsetDateTime, hold: Option<Duration>) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let of_owner = chats::find(&mut tx, chat).await?.kind == ChatKind::Owner;
        let told = sqlx::query!("SELECT thread_id, told_message, told_run FROM chats WHERE id = ?", chat)
            .fetch_one(&mut *tx)
            .await?;
        // One that is under way and has said nothing new is left out.
        let runs = sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                      verdict AS "verdict: Verdict", error, outside AS "outside: bool", hops AS "hops: u32",
                      rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                      created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM runs WHERE id IN (
                 SELECT id FROM runs WHERE thread_id = ?1 AND ended_at IS NOT NULL AND id > ?2
                 UNION ALL
                 SELECT id FROM runs r WHERE thread_id = ?1 AND status IN ('queued','running','waiting')
                 AND EXISTS (SELECT 1 FROM messages m WHERE m.run_id = r.id AND m.id > ?3))
               ORDER BY id"#,
            told.thread_id,
            told.told_run,
            told.told_message
        )
        .fetch_all(&mut *tx)
        .await?;

        let mut found = Found { told_message: told.told_message, ..Found::default() };
        for run in &runs {
            found.look_at(&mut tx, chat, run, of_owner, now, hold).await?;
        }
        // Stable, so that a doubt stays behind its answer.
        found.entries.sort_by_key(|entry| entry.at);
        if let Some(held) = found.held {
            // What came after it would overtake it.
            found.entries.retain(|entry| entry.at < held);
            found.told_message = found.told_message.min(held - 1);
        }
        let mut added = 0;
        for Entry { kind, item, parcel, .. } in &found.entries {
            added += insert(&mut tx, chat, *kind, Some(*item), parcel, now).await?;
        }
        for question in questions(&mut tx, Some(chat)).await? {
            let parcel = Parcel::Text { markdown: question.text() };
            added += insert(&mut tx, chat, ParcelKind::Approval, Some(question.step), &parcel, now).await?;
        }

        // A notice can have a higher number than a run that is still under way.
        let open = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting')
               ORDER BY id LIMIT 1"#,
            told.thread_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        let through = runs.iter().rev().map(|run| run.id).find(|run| open.is_none_or(|open| *run < open));
        let told_run = through.unwrap_or(told.told_run);
        if (told_run, found.told_message) != (told.told_run, told.told_message) {
            sqlx::query!(
                "UPDATE chats SET told_message = ?, told_run = ? WHERE id = ?",
                found.told_message,
                told_run,
                chat
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(added)
    }

    /// The oldest entry of the chat that has not gone. Nothing while that one waits for another try, because the later
    /// ones must not overtake it. One that was being sent when the server stopped is given again.
    pub async fn next_parcel(&self, chat: i64, now: OffsetDateTime) -> Result<Option<Outgoing>, Error> {
        let first = sqlx::query!(
            r#"SELECT id AS "id!", kind AS "kind: ParcelKind", content AS "content: Json<Parcel>", part AS "part: u32",
                      tries AS "tries: u32", next_at AS "next_at: OffsetDateTime",
                      created_at AS "created_at: OffsetDateTime"
               FROM outbox WHERE chat_id = ? AND state IN ('waiting','sending') ORDER BY id LIMIT 1"#,
            chat
        )
        .fetch_optional(&self.pool)
        .await?;
        let due = first.filter(|row| row.next_at.is_none_or(|time| time <= now));
        Ok(due.map(|row| Outgoing {
            id: row.id,
            chat,
            kind: row.kind,
            parcel: row.content.0,
            part: row.part,
            tries: row.tries,
            created_at: row.created_at,
        }))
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
async fn insert(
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

struct Entry {
    /// The message that it comes after or is itself, for the order.
    at: i64,
    kind: ParcelKind,
    item: i64,
    parcel: Parcel,
}

/// What there is to tell a chat.
#[derive(Default)]
struct Found {
    entries: Vec<Entry>,
    /// The first answer that waits for its check.
    held: Option<i64>,
    told_message: i64,
}

impl Found {
    fn text(&mut self, at: i64, kind: ParcelKind, item: i64, markdown: String) {
        self.entries.push(Entry { at, kind, item, parcel: Parcel::Text { markdown } });
    }

    async fn look_at(
        &mut self,
        db: &mut SqliteConnection,
        chat: i64,
        run: &Run,
        of_owner: bool,
        now: OffsetDateTime,
        hold: Option<Duration>,
    ) -> Result<(), Error> {
        let mut messages = messages::of_run(db, run).await?;
        messages.retain(|message| message.role != Role::Assistant || !message.hidden);
        let Some(last) = messages.last() else { return Ok(()) };
        let (at, answered_at) = (last.id, last.created_at);
        self.told_message = self.told_message.max(at);
        if of_owner {
            self.files(db, run.id).await?;
        }

        let has_ended = run.status.has_ended();
        let stands = checks::first_answer_stands(db, run.id).await?;
        let Some(answer) = whole_answer(&messages, has_ended, stands) else {
            if run.status == RunStatus::Failed {
                let error = run.error.clone().unwrap_or_else(|| "The reason is not known.".to_owned());
                self.text(at, ParcelKind::Failure, run.id, error);
            }
            return Ok(());
        };
        let message = answer.message;
        if !is_told(db, chat, message).await? {
            let waits = hold.is_some_and(|hold| now - answered_at < hold);
            if waits && !has_ended && !checks::checked(db, run.id, message).await? {
                self.held = Some(self.held.map_or(message, |held| held.min(message)));
                return Ok(());
            }
            if was_sent_before(db, chat, run.id, message, now).await? {
                self.text(message, ParcelKind::Correction, message, format!("Correction:\n\n{}", answer.text));
            } else {
                let asked = asked_elsewhere(db, &messages).await?;
                let question = asked.map(|asked| format!("> {asked}\n\n")).unwrap_or_default();
                self.text(message, ParcelKind::Answer, message, question + answer.text.as_str());
            }
        }
        if of_owner && has_ended {
            let flags = checks::flagged(db, &[run.id]).await?;
            let questions: Vec<_> =
                flags.iter().filter(|flag| flag.message == message).map(|flag| flag.question).collect();
            if !questions.is_empty() {
                self.text(message, ParcelKind::Doubt, message, doubt(&questions));
            }
        }
        Ok(())
    }

    /// Those that a call of the run has sent.
    async fn files(&mut self, db: &mut SqliteConnection, run: i64) -> Result<(), Error> {
        let files = sqlx::query!(
            r#"SELECT f.id AS "id!", json_extract(s.input, '$.caption') AS "caption: String",
                      (SELECT MAX(m.id) FROM messages m WHERE m.run_id = s.run_id AND m.call_id = s.call_id) AS "at: i64"
               FROM steps s CROSS JOIN files f ON f.step_id = s.id WHERE s.run_id = ? AND s.status = 'done'
               ORDER BY s.seq"#,
            run
        )
        .fetch_all(db)
        .await?;
        self.entries.extend(files.into_iter().map(|file| Entry {
            at: file.at.unwrap_or_default(),
            kind: ParcelKind::File,
            item: file.id,
            parcel: Parcel::File { file: file.id, caption: file.caption.unwrap_or_default() },
        }));
        Ok(())
    }
}

/// The answer that a run has given, as far as it can be told now: nothing while it is written, corrected or continued,
/// and nothing that was only said before a call.
fn whole_answer(messages: &[Message], has_ended: bool, first_stands: bool) -> Option<Answer> {
    let answer = if has_ended {
        final_answer(messages.to_vec(), first_stands)?
    } else {
        messages.last().filter(|last| last.role == Role::Assistant && last.tool_calls.is_empty())?;
        messages::answer(messages.to_vec())?
    };
    let next = messages.iter().find(|message| message.id > answer.message);
    let is_cut_off = next.is_some_and(|next| next.hidden && asks_to_go_on(&next.content));
    (!is_cut_off && !answer.text.trim().is_empty()).then_some(answer)
}

async fn is_told(db: &mut SqliteConnection, chat: i64, message: i64) -> Result<bool, Error> {
    let told = sqlx::query!(
        r#"SELECT id AS "id!" FROM outbox WHERE chat_id = ? AND kind IN ('answer','correction') AND item = ? LIMIT 1"#,
        chat,
        message
    )
    .fetch_optional(db)
    .await?;
    Ok(told.is_some())
}

/// Whether the chat may have got an earlier answer of the run, which this message corrects. One that has not gone is
/// dropped, also where only its first parts have.
async fn was_sent_before(
    db: &mut SqliteConnection,
    chat: i64,
    run: i64,
    message: i64,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    sqlx::query!(
        "UPDATE outbox SET state = 'discarded', next_at = NULL, ended_at = ?
         WHERE chat_id = ? AND kind = 'answer' AND item IN (SELECT id FROM messages WHERE run_id = ? AND id < ?)
         AND state IN ('waiting','failed')",
        now,
        chat,
        run,
        message
    )
    .execute(&mut *db)
    .await?;
    let sent = sqlx::query!(
        r#"SELECT id AS "id!" FROM outbox
           WHERE chat_id = ? AND kind = 'answer' AND item IN (SELECT id FROM messages WHERE run_id = ? AND id < ?)
           AND (state IN ('sending','sent') OR part > 0) LIMIT 1"#,
        chat,
        run,
        message
    )
    .fetch_optional(db)
    .await?;
    Ok(sent.is_some())
}

/// The question of the run on one line, if it was not asked in the messenger, where nobody would know what is answered.
async fn asked_elsewhere(db: &mut SqliteConnection, messages: &[Message]) -> Result<Option<String>, Error> {
    let Some(asked) = messages.iter().find(|message| message.role == Role::User && !message.hidden) else {
        return Ok(None);
    };
    let received = sqlx::query!(r#"SELECT id AS "id!" FROM received WHERE message_id = ? LIMIT 1"#, asked.id)
        .fetch_optional(db)
        .await?;
    let typed = asked.content.split_once(ATTACHMENT.0).map_or(asked.content.as_str(), |(typed, _)| typed);
    Ok(Some(start_of(readable(typed))).filter(|typed| received.is_none() && !typed.is_empty()))
}

/// A call that waits for the owner.
struct Question {
    chat: i64,
    step: i64,
    tool: String,
    input: Value,
    why: Option<String>,
    worker: Option<i64>,
}

/// Those of this chat of the owner, or of all of them, that it was not told of: calls of its own runs and of all workers that belong to it.
async fn questions(db: &mut SqliteConnection, chat: Option<i64>) -> Result<Vec<Question>, Error> {
    let rows = sqlx::query!(
        r#"SELECT c.id AS "chat!", s.id AS "step!", s.name AS "tool!", s.input AS "input!: Json<Value>", s.why,
                  w.run_id AS "worker?"
           FROM runs r INDEXED BY runs_open CROSS JOIN steps s ON s.run_id = r.id
           LEFT JOIN workers w ON w.run_id = r.id LEFT JOIN workflows f ON f.id = w.workflow_id
           JOIN chats c ON c.thread_id = COALESCE(f.thread_id, r.thread_id)
           WHERE r.status IN ('queued','running','waiting') AND s.status = 'waiting' AND c.kind = 'owner'
           AND (?1 IS NULL OR c.id = ?1)
           AND NOT EXISTS (SELECT 1 FROM outbox o WHERE o.chat_id = c.id AND o.kind = 'approval' AND o.item = s.id)
           ORDER BY s.id"#,
        chat
    )
    .fetch_all(db)
    .await?;
    let question = rows.into_iter().map(|row| Question {
        chat: row.chat,
        step: row.step,
        tool: row.tool,
        input: row.input.0,
        why: row.why,
        worker: row.worker,
    });
    Ok(question.collect())
}

impl Question {
    /// The whole call with nothing hidden, because the owner says yes to all of it.
    fn text(&self) -> String {
        let step = self.step;
        let who = self.worker.map_or_else(|| "Kuang".to_owned(), |worker| format!("Worker {worker}"));
        let shown = |value: &Value| match value {
            Value::String(text) => escaped(text),
            value => escaped(&serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())),
        };
        let input = match &self.input {
            Value::Object(entries) => {
                entries.iter().map(|(name, value)| format!("{}: {}\n", escaped(name), shown(value))).collect()
            }
            value => format!("{}\n", shown(value)),
        };
        let call = format!("{}\n{input}", escaped(&self.tool));
        // Longer than any in the call, which could otherwise end the block and go on in the words of Kuang.
        let longest = call.split(|c| c != '`').map(str::len).max().unwrap_or_default();
        let fence = "`".repeat(longest.max(2) + 1);
        let why = self.why.as_deref().map(|why| format!(" {}", escaped(why))).unwrap_or_default();
        format!(
            "{who} asks for approval.{why}\n\n{fence}\n{call}{fence}\n\n\
             Answer with `/allow {step}` or `/deny {step}`."
        )
    }
}
