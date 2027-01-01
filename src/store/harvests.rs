//! How far the conversations of the owner were read for facts, and what is still to be read.
//!
//! The place in a conversation is a run and a message in it, because a message that is queued behind a run has a lower
//! number than the answer of that run. Only runs that have ended are read, in their order, so nothing is ever added
//! before that place.

use futures_util::TryStreamExt;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime};

use super::decisions::{self, About, Judged};
use super::memories::{NewMemory, add};
use super::messages::MessageRow;
use super::{Message, Role, Store, ToolCall, Usage, runs};
use crate::error::Error;
use crate::memory::valid::typed;

/// How many messages of the owner are enough, whatever else happens.
const MANY: i64 = 20;
/// How many are enough after a short quiet.
const SOME: i64 = 5;
const SHORT_QUIET: Duration = Duration::minutes(15);
/// After which a single one is enough.
const LONG_QUIET: Duration = Duration::DAY;
/// How often a model may fail with the same text before that is passed over.
const MOST_TRIES: i64 = 3;

/// Messages of a thread that are read together.
#[derive(Debug, Clone)]
pub struct Stretch {
    pub thread: i64,
    /// Those of the owner and the answers of Kuang, as they are saved.
    pub messages: Vec<Message>,
    /// So many characters of the first one were in the stretch before.
    pub skipped: usize,
    /// The stretch ends after so many characters of the last one. Nothing if it ends with that. They are counted after
    /// secrets were taken out, so when the secrets of the configuration have changed since, the next stretch begins a
    /// few characters too early or too late.
    pub chars_read: Option<usize>,
    /// A request with it has failed before.
    pub tried: bool,
    /// The last harvest of the thread that has ended.
    after: i64,
}

/// What a model has made of a stretch.
#[derive(Debug, Clone, Default)]
pub struct Harvested {
    /// How many facts it gave.
    pub found: usize,
    /// Nothing if none was asked.
    pub backend: Option<String>,
    pub usage: Usage,
}

/// One of the facts.
#[derive(Debug, Clone)]
pub struct HarvestedFact {
    /// As [`Store::add_memory`] wants it.
    pub memory: NewMemory,
    /// In which the owner has said it.
    pub run: i64,
    /// What judges have said about it.
    pub judged: Vec<Judged>,
    /// Otherwise only the answers are saved.
    pub is_kept: bool,
}

/// Why it has made nothing of it.
#[derive(Debug, Clone)]
pub struct Unusable {
    /// Whether it was the fault of the stretch, so that this counts as one of its tries.
    pub counts: bool,
    pub sentence: String,
    pub backend: Option<String>,
    pub usage: Usage,
}

/// The stretches that no model could make anything of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub count: u32,
    /// How many of them [`Store::read_again`] would have read.
    pub again: u32,
    /// Of the last one.
    pub thread: i64,
    pub thread_name: String,
    pub error: Option<String>,
}

/// A thread with something of its owner that was not read, and where the last stretch of it ended.
struct Behind {
    thread: i64,
    after: i64,
    run: i64,
    message: i64,
    chars_read: Option<i64>,
}

impl Behind {
    /// A stretch is never empty, so that is only so when a part of the message is left.
    fn is_within_a_message(&self) -> bool {
        self.chars_read.is_some()
    }
}

impl Store {
    /// The next stretch of a conversation of this user that there is reason to read by now. It has the whole of each run
    /// in it and ends with the run in which `most` characters are reached, so the caller has to shorten it. One that a
    /// model has failed with is given again as it was then, after a pause and after what is due of other threads.
    pub async fn harvest_due(
        &self,
        username: &str,
        most: usize,
        now: OffsetDateTime,
    ) -> Result<Option<Stretch>, Error> {
        let behind = sqlx::query_as!(
            Behind,
            r#"SELECT t.id AS "thread!", COALESCE(h.id, 0) AS "after!: i64", COALESCE(l.run_id, 0) AS "run!: i64",
                      COALESCE(l.id, 0) AS "message!: i64", h.chars_read
               FROM threads t JOIN oc_users u ON u.id = t.user_id
               LEFT JOIN harvests h
                 ON h.id = (SELECT MAX(id) FROM harvests WHERE thread_id = t.id AND status <> 'trying')
               LEFT JOIN messages l ON l.id = h.last_message
               WHERE t.origin <> 'worker' AND u.username = ? COLLATE NOCASE
                 AND NOT EXISTS (SELECT 1 FROM runs WHERE thread_id = t.id AND for_case)
                 AND (h.chars_read IS NOT NULL OR EXISTS (
                   SELECT 1 FROM messages m WHERE m.thread_id = t.id AND NOT m.hidden AND m.role <> 'tool'
                   AND m.tool_calls IS NULL AND m.run_id = l.run_id AND m.id > l.id) OR EXISTS (
                   SELECT 1 FROM messages m WHERE m.thread_id = t.id AND NOT m.hidden AND m.role <> 'tool'
                   AND m.role = 'user' AND (m.run_id, m.id) > (COALESCE(l.run_id, 0), COALESCE(l.id, 0))))
               ORDER BY EXISTS (SELECT 1 FROM harvests WHERE thread_id = t.id AND status = 'trying'), t.id"#,
            username
        )
        .fetch_all(&self.pool)
        .await?;
        for behind in behind {
            if let Some(stretch) = self.stretch(&behind, most, now).await? {
                return Ok(Some(stretch));
            }
        }
        Ok(None)
    }

    async fn stretch(&self, behind: &Behind, most: usize, now: OffsetDateTime) -> Result<Option<Stretch>, Error> {
        let Behind { thread, after, run, message, chars_read } = *behind;
        // A run that ends between two of these would otherwise be read without its answer.
        let mut tx = self.pool.begin().await?;
        let first_open = sqlx::query_scalar!(
            r#"SELECT MIN(id) AS "id: i64" FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting')"#,
            thread
        )
        .fetch_one(&mut *tx)
        .await?
        .unwrap_or(i64::MAX);
        let tried = sqlx::query!(
            r#"SELECT m.run_id, h.last_message, h.chars_read, h.again_at AS "again_at: OffsetDateTime"
               FROM harvests h JOIN messages m ON m.id = h.last_message
               WHERE h.thread_id = ? AND h.status = 'trying'"#,
            thread
        )
        .fetch_optional(&mut *tx)
        .await?;
        let is_tried = tried.is_some();
        let (last_run, last_message, read_then) = match tried {
            Some(tried) if tried.again_at.is_some_and(|time| time > now) => return Ok(None),
            Some(tried) => (tried.run_id, tried.last_message, tried.chars_read),
            None if is_enough(&mut tx, behind, first_open, now).await? => (first_open - 1, i64::MAX, None),
            // The rest of a run that a stretch has ended in is due, but nothing after it.
            None => (run, i64::MAX, None),
        };
        // What was read to its end is not read again.
        let from = if behind.is_within_a_message() { message } else { message + 1 };
        let mut rows = sqlx::query_as!(
            MessageRow,
            r#"SELECT m.id AS "id!", m.thread_id, m.run_id, m.role AS "role: Role", m.content,
                      m.tool_calls AS "tool_calls: Json<Vec<ToolCall>>", m.call_id, m.hidden AS "hidden: bool",
                      m.outside AS "outside: bool", m.correction AS "correction: bool",
                      m.created_at AS "created_at: OffsetDateTime"
               FROM messages m CROSS JOIN runs r ON r.id = m.run_id
               WHERE m.thread_id = ?1 AND NOT m.hidden AND m.role <> 'tool' AND m.tool_calls IS NULL
                 AND r.kind = 'chat' AND (m.run_id, m.id) >= (?2, ?3) AND (m.run_id, m.id) <= (?4, ?5)
               ORDER BY m.run_id, m.id"#,
            thread,
            run,
            from,
            last_run,
            last_message
        )
        .fetch(&mut *tx);
        let (mut messages, mut chars): (Vec<Message>, usize) = (Vec::new(), 0);
        while let Some(row) = rows.try_next().await? {
            if chars >= most && messages.last().is_some_and(|last| last.run_id != row.run_id) {
                break;
            }
            // Attachments and answers with the outside mark are not read, so there can be any amount of them.
            chars += match row.role {
                Role::User => typed(&row.content).chars().count(),
                _ if row.outside => 0,
                _ => row.content.chars().count(),
            };
            messages.push(row.into());
        }
        drop(rows);
        tx.commit().await?;
        self.leave_out_replaced(&mut messages).await?;
        let count = |chars: i64| usize::try_from(chars).unwrap_or_default();
        let is_whole = |last: &Message| last.id == last_message;
        Ok((!messages.is_empty()).then(|| Stretch {
            thread,
            skipped: chars_read.map_or(0, count),
            chars_read: read_then.filter(|_| messages.last().is_some_and(is_whole)).map(count),
            messages,
            tried: is_tried,
            after,
        }))
    }

    /// The messages of runs that the owner has taken back, and the answers that a correction has replaced, stay in the
    /// stretch without their text, because it can end with one.
    async fn leave_out_replaced(&self, messages: &mut [Message]) -> Result<(), Error> {
        let answers: Vec<i64> =
            messages.iter().filter(|message| message.role == Role::Assistant).map(|message| message.id).collect();
        let replaced = self.taken_back(&answers).await?;
        let unlearned = unlearned(&mut *self.pool.acquire().await?, messages).await?;
        let is_left_out = |message: &Message| replaced.contains(&message.id) || unlearned.contains(&message.run_id);
        for message in messages.iter_mut().filter(|message| is_left_out(message)) {
            message.content.clear();
            message.outside = false;
        }
        Ok(())
    }

    /// Whether a run of anybody is at work or waits for its turn, so not one that waits for the owner, and none behind
    /// that in its thread.
    pub async fn is_working(&self) -> Result<bool, Error> {
        let working = sqlx::query_scalar!(
            r#"SELECT r.id AS "id!" FROM runs r INDEXED BY runs_open
               WHERE r.status IN ('queued','running','waiting') AND (r.status = 'running' OR r.status = 'queued'
                 AND NOT EXISTS (SELECT 1 FROM runs w INDEXED BY runs_open
                   WHERE w.status IN ('queued','running','waiting') AND w.status = 'waiting'
                   AND w.thread_id = r.thread_id AND w.id < r.id))
               LIMIT 1"#
        );
        Ok(working.fetch_optional(&self.pool).await?.is_some())
    }

    /// Saves the facts and that the stretch was read, all at once. False, with nothing saved, when it was read in the
    /// meantime, or when the owner has taken back a run that it shows; it is then read again without that.
    pub async fn end_harvest(
        &self,
        stretch: &Stretch,
        facts: Vec<HarvestedFact>,
        harvested: Harvested,
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if last_ended(&mut tx, stretch.thread).await? != stretch.after {
            return Ok(false);
        }
        let gone = unlearned(&mut tx, &stretch.messages).await?;
        if stretch.messages.iter().any(|message| !message.content.is_empty() && gone.contains(&message.run_id)) {
            return Ok(false);
        }
        let mut saved = 0;
        for HarvestedFact { memory, run, judged, is_kept } in facts {
            let about = if is_kept {
                add(&mut tx, memory.source, memory, None, Some(run), now).await?.about()
            } else {
                About::Memory(None)
            };
            if let About::Memory(Some(memory)) = about {
                sqlx::query!("UPDATE memories SET run_id = ? WHERE id = ?", run, memory).execute(&mut *tx).await?;
                saved += 1;
            }
            for judged in &judged {
                decisions::save(&mut tx, judged, about, Some(run), now).await?;
            }
        }
        let Harvested { found, backend, usage } = harvested;
        let found = i64::try_from(found).unwrap_or(i64::MAX);
        let end = End { status: "done", found, saved, error: None, backend, again_at: None };
        let tries = tries(&mut tx, stretch.thread).await?;
        write(&mut tx, stretch, tries, end, usage, now).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Notes that a model gave nothing that can be used for the stretch, so that it is tried again after a pause, or
    /// passes it over when that has counted the third time. That is saved, because a server that is restarted often
    /// would otherwise try for ever. False, with nothing saved, when the stretch was read in the
    /// meantime.
    pub async fn fail_harvest(&self, stretch: &Stretch, why: Unusable, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if last_ended(&mut tx, stretch.thread).await? != stretch.after {
            return Ok(false);
        }
        let Unusable { counts, sentence, backend, usage } = why;
        let tries = tries(&mut tx, stretch.thread).await? + i64::from(counts);
        let again_at = again_at(tries, now);
        let status = if again_at.is_some() { "trying" } else { "failed" };
        let end = End { status, found: 0, saved: 0, error: Some(sentence), backend, again_at };
        write(&mut tx, stretch, tries, end, usage, now).await?;
        tx.commit().await?;
        Ok(true)
    }
}

impl Store {
    /// Of the conversations of this user, those since then. Nothing when all could be read.
    pub async fn unread_stretches(&self, username: &str, since: OffsetDateTime) -> Result<Option<Unread>, Error> {
        Ok(sqlx::query_as!(
            Unread,
            r#"SELECT COUNT(*) OVER () AS "count!: u32", h.thread_id AS thread, t.name AS thread_name, h.error,
                      SUM(h.id = (SELECT MAX(id) FROM harvests WHERE thread_id = h.thread_id)) OVER () AS "again!: u32"
               FROM harvests h JOIN threads t ON t.id = h.thread_id JOIN oc_users u ON u.id = t.user_id
               WHERE h.status = 'failed' AND u.username = ? COLLATE NOCASE
                 AND julianday(h.created_at) >= julianday(?) ORDER BY h.id DESC LIMIT 1"#,
            username,
            since
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Has those tried again that are the last of their thread. What comes after any other was read since, and would be
    /// read a second time with it.
    pub async fn read_again(&self, username: &str) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE harvests SET status = 'trying', tries = 0, again_at = NULL
             WHERE status = 'failed' AND id = (SELECT MAX(id) FROM harvests h WHERE h.thread_id = harvests.thread_id)
               AND thread_id IN (SELECT t.id FROM threads t JOIN oc_users u ON u.id = t.user_id
                                 WHERE u.username = ? COLLATE NOCASE)",
            username
        )
        .execute(&self.pool)
        .await?;
        self.nudge_librarian();
        Ok(())
    }
}

impl Stretch {
    /// Leaves out what comes after the first `count` messages, and what comes after `chars_read` characters of the last
    /// of them.
    pub fn end_at(&mut self, count: usize, chars_read: Option<usize>) {
        self.messages.truncate(count);
        self.chars_read = chars_read;
    }
}

/// When a model is asked again that has failed with the same text so often, or nothing if that was the last time.
pub(super) fn again_at(tries: i64, now: OffsetDateTime) -> Option<OffsetDateTime> {
    (tries < MOST_TRIES).then(|| now + Duration::minutes(1 << tries))
}

struct End {
    status: &'static str,
    found: i64,
    saved: i64,
    error: Option<String>,
    backend: Option<String>,
    again_at: Option<OffsetDateTime>,
}

/// Whether the owner has said enough in runs that have ended, or has been quiet for long enough. Reminders and
/// reports do not end the quiet.
async fn is_enough(
    db: &mut SqliteConnection,
    behind: &Behind,
    first_open: i64,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    let said = sqlx::query!(
        r#"SELECT COUNT(*) AS "count!: i64", MAX(m.run_id) AS "last_run: i64",
                  (SELECT created_at FROM messages n WHERE n.thread_id = ?1 AND NOT n.hidden AND n.role <> 'tool'
                     AND n.role = 'user' ORDER BY n.run_id DESC, n.id DESC LIMIT 1) AS "at: OffsetDateTime"
           FROM messages m
           WHERE m.thread_id = ?1 AND NOT m.hidden AND m.role <> 'tool' AND m.role = 'user'
             AND (m.run_id, m.id) > (?2, ?3) AND m.run_id < ?4"#,
        behind.thread,
        behind.run,
        behind.message,
        first_open
    )
    .fetch_one(&mut *db)
    .await?;
    let Some(last_run) = said.last_run else { return Ok(false) };
    let answered = runs::find(db, last_run).await?.and_then(|run| run.ended_at);
    let quiet = said.at.max(answered).map_or(Duration::ZERO, |since| now - since);
    Ok(said.count >= MANY || said.count >= SOME && quiet >= SHORT_QUIET || quiet >= LONG_QUIET)
}

/// Those of the runs of these messages that the owner has taken back.
async fn unlearned(db: &mut SqliteConnection, messages: &[Message]) -> Result<Vec<i64>, Error> {
    let runs = Json(messages.iter().map(|message| message.run_id).collect::<Vec<_>>());
    let unlearned = sqlx::query_scalar!(
        r#"SELECT run_id AS "run!" FROM unlearned_runs WHERE said AND run_id IN (SELECT value FROM json_each(?))"#,
        runs
    );
    Ok(unlearned.fetch_all(db).await?)
}

async fn last_ended(db: &mut SqliteConnection, thread: i64) -> Result<i64, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT COALESCE(MAX(id), 0) AS "id!: i64" FROM harvests WHERE thread_id = ? AND status <> 'trying'"#,
        thread
    )
    .fetch_one(db)
    .await?)
}

async fn tries(db: &mut SqliteConnection, thread: i64) -> Result<i64, Error> {
    let tries = sqlx::query_scalar!("SELECT tries FROM harvests WHERE thread_id = ? AND status = 'trying'", thread);
    Ok(tries.fetch_optional(db).await?.unwrap_or_default())
}

/// In the place of the row about earlier tries, if there is one.
async fn write(
    db: &mut SqliteConnection,
    stretch: &Stretch,
    tries: i64,
    End { status, found, saved, error, backend, again_at }: End,
    usage: Usage,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let (Some(first), Some(last)) = (stretch.messages.first(), stretch.messages.last()) else {
        return Err(Error::Impossible);
    };
    let before = sqlx::query_scalar!(
        "DELETE FROM harvests WHERE thread_id = ? AND status = 'trying' RETURNING tokens",
        stretch.thread
    )
    .fetch_optional(&mut *db)
    .await?;
    let tokens = before.unwrap_or_default() + i64::from(usage.input) + i64::from(usage.output);
    let chars_read = stretch.chars_read.map(|chars| i64::try_from(chars).unwrap_or(i64::MAX));
    sqlx::query!(
        "INSERT INTO harvests (thread_id, first_message, last_message, chars_read, status, tries, again_at, found, saved,
                               error, backend, tokens, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        stretch.thread,
        first.id,
        last.id,
        chars_read,
        status,
        tries,
        again_at,
        found,
        saved,
        error,
        backend,
        tokens,
        now
    )
    .execute(db)
    .await?;
    Ok(())
}
