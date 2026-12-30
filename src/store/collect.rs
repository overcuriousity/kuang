//! Finds in the tables what a chat of a messenger is to be told, and puts it into the outbox.

use std::time::Duration;

use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::messages::{self, final_answer};
use super::outbox::insert;
use super::{
    Answer, Message, ParcelKind, Role, Run, RunKind, RunStatus, Store, Verdict, VerdictSource, chats, checks, runs,
};
use crate::channels::{ChatKind, Parcel};
use crate::checks::doubt;
use crate::engine::asks_to_go_on;
use crate::error::Error;
use crate::tools::path::{ATTACHMENT, escaped, readable, start_of};

/// What came of one look at the chats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Collected {
    /// How many entries are new.
    pub added: usize,
    /// An error, which is in the log, kept a chat from being told, so that the call has to be made again.
    pub unfinished: bool,
    /// When the first answer that still waits for its check goes without it.
    pub again_at: Option<OffsetDateTime>,
}

impl Store {
    /// Puts into the outbox what the chats are to be told and are not yet, and gives how many entries that made. With
    /// `hold`, an answer waits for its check, but not for longer than that. Fails only when nothing was added.
    pub async fn collect(&self, now: OffsetDateTime, hold: Option<Duration>) -> Result<Collected, Error> {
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
        let (mut added, mut failed, mut again_at) = (0, None, None);
        for chat in chats {
            match self.collect_for(chat, now, hold).await {
                Ok((more, held)) => {
                    added += more;
                    again_at = again_at.into_iter().chain(held).min();
                }
                Err(error) => {
                    tracing::error!(chat, %error, "this chat cannot be told what is new");
                    failed = failed.or(Some(error));
                }
            }
        }
        match failed {
            Some(error) if added == 0 => Err(error),
            failed => Ok(Collected { added, unfinished: failed.is_some(), again_at }),
        }
    }

    /// One transaction, so that no entry is there without the note of how far the chat has been told, nor the other
    /// way round. Gives how many entries are new, and until when an answer waits.
    async fn collect_for(
        &self,
        chat: i64,
        now: OffsetDateTime,
        hold: Option<Duration>,
    ) -> Result<(usize, Option<OffsetDateTime>), Error> {
        let mut tx = self.write().await?;
        let of_owner = chats::find(&mut tx, chat).await?.kind == ChatKind::Owner;
        let told = sqlx::query!("SELECT thread_id, told_message, told_run FROM chats WHERE id = ?", chat)
            .fetch_one(&mut *tx)
            .await?;
        // One that is under way and has said nothing new is left out.
        let runs = sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                      verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                      outside AS "outside: bool", hops AS "hops: u32",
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
        Ok((added, found.until))
    }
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
    /// When the first of those that wait goes all the same.
    until: Option<OffsetDateTime>,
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
        let messages = told_from(db, run).await?;
        let Some(last) = messages.last() else { return Ok(()) };
        let (at, answered_at) = (last.id, last.created_at);
        self.told_message = self.told_message.max(at);
        if of_owner {
            self.files(db, run.id).await?;
        }

        let has_ended = run.status.has_ended();
        let stands = checks::first_answer_stands(db, run.id).await?;
        let Some(answer) = whole_answer(&messages, has_ended, stands) else {
            if has_ended {
                // A call since may have made it untrue, so it does not stand.
                drop_unsent(db, chat, run.id, i64::MAX, now).await?;
            }
            if run.status == RunStatus::Failed {
                let error = run.error.clone().unwrap_or_else(|| "The reason is not known.".to_owned());
                self.text(at, ParcelKind::Failure, run.id, error);
            }
            return Ok(());
        };
        let message = answer.message;
        if !is_told(db, chat, message).await? {
            let until = hold.map(|hold| answered_at + hold).filter(|until| now < *until);
            if until.is_some() && !has_ended && !checks::checked(db, run.id, message).await? {
                self.until = self.until.into_iter().chain(until).min();
                self.held = Some(self.held.map_or(message, |held| held.min(message)));
                return Ok(());
            }
            drop_unsent(db, chat, run.id, message, now).await?;
            if was_sent_before(db, chat, run.id, message).await? {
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
                      (SELECT MAX(m.id) FROM messages m
                       WHERE m.run_id = s.run_id AND m.call_id = s.call_id) AS "at: i64"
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

/// The messages of the run that say something to its user.
async fn told_from(db: &mut SqliteConnection, run: &Run) -> Result<Vec<Message>, Error> {
    let mut messages = messages::of_run(db, run).await?;
    messages.retain(|message| message.role != Role::Assistant || !message.hidden);
    Ok(messages)
}

/// Whether this answer is no longer that of its run: another one has taken its place, or the run has ended without one
/// that stands. While it is only being corrected nobody knows that yet.
pub(super) async fn is_outdated(db: &mut SqliteConnection, message: i64) -> Result<bool, Error> {
    let run = sqlx::query_scalar!("SELECT run_id FROM messages WHERE id = ?", message).fetch_one(&mut *db).await?;
    let run = runs::find(db, run).await?.ok_or(Error::Impossible)?;
    let has_ended = run.status.has_ended();
    let stands = checks::first_answer_stands(db, run.id).await?;
    let answer = whole_answer(&told_from(db, &run).await?, has_ended, stands);
    Ok(answer.map_or(has_ended, |answer| answer.message != message))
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

/// Drops the answers of the run before this message that have not gone, also where only their first parts have.
async fn drop_unsent(
    db: &mut SqliteConnection,
    chat: i64,
    run: i64,
    before: i64,
    now: OffsetDateTime,
) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE outbox SET state = 'discarded', next_at = NULL, ended_at = ?
         WHERE chat_id = ? AND kind = 'answer' AND item IN (SELECT id FROM messages WHERE run_id = ? AND id < ?)
         AND state IN ('waiting','failed')",
        now,
        chat,
        run,
        before
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Whether the chat may have got an earlier answer of the run, which this message corrects.
async fn was_sent_before(db: &mut SqliteConnection, chat: i64, run: i64, message: i64) -> Result<bool, Error> {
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

/// Those of this chat of the owner, or of all of them, that it was not told of: calls of its own runs and of all
/// workers that belong to it.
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
