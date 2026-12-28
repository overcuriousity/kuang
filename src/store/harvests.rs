//! How far the conversations of the owner were read for facts, and what is still to be read.
//!
//! The place in a conversation is a run and a message in it, because a message that is queued behind a run has a lower
//! number than the answer of that run. Only runs that have ended are read, in their order, so nothing is ever added
//! before that place.

use futures_util::TryStreamExt;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime};

use super::memories::{Added, NewMemory, add};
use super::messages::MessageRow;
use super::{Message, Role, Store, ToolCall, Usage};
use crate::error::Error;
use crate::memory::valid::typed;

/// How many messages of the owner are enough, whatever else happens.
const MANY: i64 = 20;
/// How many are enough after a short quiet.
const SOME: i64 = 5;
const SHORT_QUIET: Duration = Duration::minutes(15);
/// After which a single one is enough.
const LONG_QUIET: Duration = Duration::DAY;
/// How often a model may fail with the same stretch before that is passed over.
const MOST_TRIES: i64 = 3;

/// Messages of a thread that are read together.
#[derive(Debug, Clone)]
pub struct Stretch {
    pub thread: i64,
    /// Those of the owner and the answers of Kuang, as they are saved.
    pub messages: Vec<Message>,
    /// So many characters of the first one were in the stretch before.
    pub skipped: usize,
    /// The stretch ends after so many characters of the last one. Nothing if it ends with that.
    pub chars_read: Option<usize>,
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

/// Why it has made nothing of it.
#[derive(Debug, Clone)]
pub struct Unusable {
    pub sentence: String,
    pub backend: Option<String>,
    pub usage: Usage,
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
    /// model has failed with is given again as it was then.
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
                 AND (h.chars_read IS NOT NULL OR EXISTS (
                   SELECT 1 FROM messages m WHERE m.thread_id = t.id AND NOT m.hidden AND m.role <> 'tool'
                   AND m.role = 'user' AND (m.run_id, m.id) > (COALESCE(l.run_id, 0), COALESCE(l.id, 0))))
               ORDER BY t.id"#,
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
        let first_open = sqlx::query_scalar!(
            r#"SELECT MIN(id) AS "id: i64" FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting')"#,
            thread
        )
        .fetch_one(&self.pool)
        .await?
        .unwrap_or(i64::MAX);
        let tried = sqlx::query!(
            r#"SELECT m.run_id, h.last_message, h.chars_read FROM harvests h JOIN messages m ON m.id = h.last_message
               WHERE h.thread_id = ? AND h.status = 'trying'"#,
            thread
        )
        .fetch_optional(&self.pool)
        .await?;
        if tried.is_none() && !behind.is_within_a_message() && !self.is_enough(behind, first_open, now).await? {
            return Ok(None);
        }

        let (last_run, last_message, read_then) = match tried {
            Some(tried) => (tried.run_id, tried.last_message, tried.chars_read),
            None => (first_open - 1, i64::MAX, None),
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
        .fetch(&self.pool);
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
        let count = |chars: i64| usize::try_from(chars).unwrap_or_default();
        let is_whole = |last: &Message| last.id == last_message;
        Ok((!messages.is_empty()).then(|| Stretch {
            thread,
            skipped: chars_read.map_or(0, count),
            chars_read: read_then.filter(|_| messages.last().is_some_and(is_whole)).map(count),
            messages,
            after,
        }))
    }

    /// Whether the owner has said enough in runs that have ended, or has been quiet for long enough. Reminders and
    /// reports do not end the quiet.
    async fn is_enough(&self, behind: &Behind, first_open: i64, now: OffsetDateTime) -> Result<bool, Error> {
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
        .fetch_one(&self.pool)
        .await?;
        let Some(last_run) = said.last_run else { return Ok(false) };
        let answered = self.run(last_run).await?.ended_at;
        let quiet = said.at.max(answered).map_or(Duration::ZERO, |since| now - since);
        Ok(said.count >= MANY || said.count >= SOME && quiet >= SHORT_QUIET || quiet >= LONG_QUIET)
    }

    /// Whether a run of anybody is at work or waits for its turn, so not one that waits for the owner.
    pub async fn is_working(&self) -> Result<bool, Error> {
        let working = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs INDEXED BY runs_open
               WHERE status IN ('queued','running','waiting') AND status <> 'waiting' LIMIT 1"#
        );
        Ok(working.fetch_optional(&self.pool).await?.is_some())
    }

    /// Saves the facts and that the stretch was read, all at once. False, with nothing saved, when it was read in the
    /// meantime. The facts are as [`Store::add_memory`] wants them.
    pub async fn end_harvest(
        &self,
        stretch: &Stretch,
        facts: Vec<NewMemory>,
        harvested: Harvested,
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if last_ended(&mut tx, stretch.thread).await? != stretch.after {
            return Ok(false);
        }
        let mut saved = 0;
        for fact in facts {
            saved += i64::from(matches!(add(&mut tx, fact, None, now).await?, Added::New(_)));
        }
        let Harvested { found, backend, usage } = harvested;
        let end = End { status: "done", found: i64::try_from(found).unwrap_or(i64::MAX), saved, error: None, backend };
        let tries = tries(&mut tx, stretch.thread).await?;
        write(&mut tx, stretch, tries, end, usage, now).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Counts that a model gave nothing that can be used for the stretch, and passes it over the third time. That is
    /// saved, because a server that is restarted often would otherwise try for ever. False, with nothing saved, when the
    /// stretch was read in the meantime.
    pub async fn fail_harvest(&self, stretch: &Stretch, why: Unusable, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if last_ended(&mut tx, stretch.thread).await? != stretch.after {
            return Ok(false);
        }
        let Unusable { sentence, backend, usage } = why;
        let tries = tries(&mut tx, stretch.thread).await? + 1;
        let status = if tries < MOST_TRIES { "trying" } else { "failed" };
        let end = End { status, found: 0, saved: 0, error: Some(sentence), backend };
        write(&mut tx, stretch, tries, end, usage, now).await?;
        tx.commit().await?;
        Ok(true)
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

struct End {
    status: &'static str,
    found: i64,
    saved: i64,
    error: Option<String>,
    backend: Option<String>,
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
    End { status, found, saved, error, backend }: End,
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
        "INSERT INTO harvests (thread_id, first_message, last_message, chars_read, status, tries, found, saved, error,
                               backend, tokens, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        stretch.thread,
        first.id,
        last.id,
        chars_read,
        status,
        tries,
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
