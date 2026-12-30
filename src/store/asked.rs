//! Which runs a judge is still to be asked about, and what comes of its answer: `asked_runs`.

use futures_util::TryStreamExt;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::harvests::again_at;
use super::messages::{self, final_answer};
use super::received::bare;
use super::{
    Conversation, NewCheck, Question, Role, Run, RunKind, RunStatus, Store, VerdictSource, checks, decisions, runs,
    verdicts,
};
use crate::channels::{Arrived, Author};
use crate::checks::own_words;
use crate::error::Error;

/// How long after an answer the next message still says something of it.
const UNTIL_FOLLOWED: Duration = Duration::DAY;
/// Runs that the librarian asks [`Question::Answered`] about on one UTC day.
const MOST_ANSWERED: u32 = 50;
/// How many messages of all chats are looked at in one transaction.
const MESSAGES: i64 = 500;
/// The runs before one that a judge is shown something of.
const RUNS_BEFORE: i64 = 5;

/// One that the librarian is to ask about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Asking {
    pub(crate) question: Question,
    pub(crate) run: i64,
    /// What the owner wrote next, of [`Question::FollowUp`].
    pub(crate) follow_up: Option<i64>,
}

struct Following {
    id: i64,
    thread: i64,
    run: i64,
    content: String,
    created_at: OffsetDateTime,
}

/// The run whose answer a message is about.
enum Followed {
    Run(i64),
    Nobody,
    /// It has answered, but its answer is still being checked.
    NotYet,
}

impl Store {
    /// Finds out of the next messages of the owner which answers they follow, and notes that a judge is to be asked about
    /// these. False when there was no message that it had not looked at.
    pub(crate) async fn pair_follow_ups(&self, owner: &str) -> Result<bool, Error> {
        let is_read = sqlx::query_scalar!(
            r#"SELECT last_message >= (SELECT COALESCE(MAX(id), 0) FROM messages) AS "is_read!: bool" FROM followed"#
        );
        if is_read.fetch_one(&self.pool).await? {
            return Ok(false);
        }
        let mut tx = self.write().await?;
        let from = sqlx::query_scalar!("SELECT last_message FROM followed").fetch_one(&mut *tx).await?;
        let newest = sqlx::query_scalar!(r#"SELECT COALESCE(MAX(id), 0) AS "id!: i64" FROM messages"#);
        let mut to = newest.fetch_one(&mut *tx).await?.min(from + MESSAGES);
        let written = sqlx::query_as!(
            Following,
            r#"SELECT m.id AS "id!", m.thread_id AS thread, m.run_id AS run, m.content,
                      m.created_at AS "created_at: OffsetDateTime"
               FROM messages m CROSS JOIN threads t ON t.id = m.thread_id JOIN oc_users u ON u.id = t.user_id
               WHERE m.id > ? AND m.id <= ? AND m.role = 'user' AND NOT m.hidden AND t.origin <> 'worker'
                 AND u.username = ? COLLATE NOCASE ORDER BY m.id"#,
            from,
            to,
            owner
        )
        .fetch_all(&mut *tx)
        .await?;
        for message in written {
            match followed(&mut tx, &message).await? {
                Followed::Nobody => {}
                Followed::NotYet => {
                    to = message.id - 1;
                    break;
                }
                Followed::Run(run) => {
                    let topic = Question::FollowUp;
                    // One that has had its follow-up is not asked about again.
                    sqlx::query!(
                        "INSERT OR IGNORE INTO asked_runs (run_id, topic, message_id) VALUES (?, ?, ?)",
                        run,
                        topic,
                        message.id
                    )
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        sqlx::query!("UPDATE followed SET last_message = ?", to).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(to > from)
    }

    /// The next one that is due: follow-ups first, then answers, the newest first, as long as the day has room for them.
    pub(crate) async fn next_asking(&self, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        // By name, because SQLite would take the primary key and read all that were ever asked about.
        let follow_up = sqlx::query!(
            "SELECT run_id, message_id FROM asked_runs INDEXED BY asked_runs_open
             WHERE topic = 'follow_up' AND NOT done AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
             ORDER BY run_id LIMIT 1",
            now
        );
        if let Some(next) = follow_up.fetch_optional(&self.pool).await? {
            return Ok(Some(Asking { question: Question::FollowUp, run: next.run_id, follow_up: next.message_id }));
        }
        let day = now.to_offset(UtcOffset::UTC).date();
        let asked = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: u32" FROM asked_runs INDEXED BY asked_runs_day WHERE topic = 'answered' AND asked_on = ?"#,
            day
        );
        if asked.fetch_one(&self.pool).await? >= MOST_ANSWERED {
            return Ok(None);
        }
        let answer = sqlx::query_scalar!(
            "SELECT run_id FROM asked_runs INDEXED BY asked_runs_open
             WHERE topic = 'answered' AND NOT done AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
             ORDER BY run_id DESC LIMIT 1",
            now
        );
        let next = answer.fetch_optional(&self.pool).await?;
        Ok(next.map(|run| Asking { question: Question::Answered, run, follow_up: None }))
    }

    /// Nobody is asked about this one.
    pub(crate) async fn leave_unasked(&self, Asking { question, run, .. }: Asking) -> Result<(), Error> {
        sqlx::query!("UPDATE asked_runs SET done = 1 WHERE topic = ? AND run_id = ?", question, run)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Saves what a judge has said, with the verdict that comes of it. Without an answer that can be used it is due again
    /// after a pause, and after the third time no more.
    pub(crate) async fn end_asking(&self, asking: Asking, check: &NewCheck, now: OffsetDateTime) -> Result<(), Error> {
        let Asking { question, run, follow_up } = asking;
        let mut tx = self.write().await?;
        let tries = sqlx::query_scalar!(
            "SELECT tries FROM asked_runs WHERE topic = ? AND run_id = ? AND NOT done",
            question,
            run
        );
        let Some(tries) = tries.fetch_optional(&mut *tx).await? else { return Ok(()) };
        let is_answered = check.judged_by().is_some();
        let again_at = if is_answered { None } else { again_at(tries + 1, now) };
        let (is_done, day) = (again_at.is_none(), now.to_offset(UtcOffset::UTC).date());
        sqlx::query!(
            "UPDATE asked_runs SET tries = tries + 1, done = ?, again_at = ?, asked_on = ? WHERE topic = ? AND run_id = ?",
            is_done,
            again_at,
            day,
            question,
            run
        )
        .execute(&mut *tx)
        .await?;
        if is_answered {
            save(&mut tx, run, follow_up, check, None, now).await?;
        }
        tx.commit().await?;
        // A confirmed run can be one to learn from.
        self.nudge_librarian();
        Ok(())
    }

    /// The run with some of those before it, up to the start of its conversation, as they were for its model. Shortening the
    /// context since then has taken nothing away.
    pub(crate) async fn conversation_then(&self, run: &Run) -> Result<Conversation, Error> {
        let before = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND id <= ? ORDER BY id DESC LIMIT ? + 1"#,
            run.thread_id,
            run.id,
            RUNS_BEFORE
        )
        .fetch_all(&self.pool)
        .await?;
        let mut of_runs = Vec::new();
        for id in before {
            let run = self.run(id).await?;
            let messages = self.run_messages(&run).await?;
            let begins = begins_anew(&run, messages.first().is_some_and(|first| first.hidden));
            of_runs.push(messages);
            if begins {
                break;
            }
        }
        let messages = of_runs.into_iter().rev().flatten().collect();
        Ok(Conversation { user: self.username(run).await?, summary: None, messages })
    }
}

/// Of a judge that was asked in the check of an answer. One that has not answered leaves it to the librarian.
pub(super) async fn end_in_check(
    db: &mut SqliteConnection,
    run: i64,
    check: &NewCheck,
    now: OffsetDateTime,
) -> Result<(), Error> {
    if check.judged_by().is_none() {
        return Ok(());
    }
    sqlx::query!("INSERT OR REPLACE INTO asked_runs (run_id, topic, done) VALUES (?, ?, 1)", run, check.question)
        .execute(&mut *db)
        .await?;
    save(db, run, None, check, Some(run), now).await
}

async fn save(
    db: &mut SqliteConnection,
    run: i64,
    follow_up: Option<i64>,
    check: &NewCheck,
    asked_in: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    decisions::save_check(db, check, (run, follow_up), asked_in, now).await?;
    let source = if check.question == Question::FollowUp { VerdictSource::FollowUp } else { VerdictSource::Model };
    let judge = check.judged_by().map(|model| format!("{model} {}", check.wording));
    if let Some(verdict) = check.hindsight() {
        verdicts::judge(db, run, source, Some(verdict), judge.as_deref(), follow_up, now).await?;
    }
    Ok(())
}

/// A run that greets after `/new`.
fn begins_anew(run: &Run, first_is_hidden: bool) -> bool {
    run.kind == RunKind::Chat && run.hops == 0 && first_is_hidden
}

async fn followed(db: &mut SqliteConnection, message: &Following) -> Result<Followed, Error> {
    if own_words(&message.content).0.trim().is_empty() {
        return Ok(Followed::Nobody);
    }
    let run = match quoted(db, message).await? {
        Some(run) => Some(run),
        None => last_answered(db, message).await?,
    };
    let Some(run) = run else { return Ok(Followed::Nobody) };
    let run = runs::find(db, run).await?.ok_or(Error::Impossible)?;
    if !run.status.has_ended() {
        return Ok(Followed::NotYet);
    }
    if run.status != RunStatus::Done || is_over(db, message, run.id).await? {
        return Ok(Followed::Nobody);
    }
    let of_run = messages::of_run(db, &run).await?;
    let answer = final_answer(of_run.clone(), checks::first_answer_stands(db, run.id).await?);
    let answer = answer.and_then(|answer| of_run.into_iter().find(|message| message.id == answer.message));
    // The owner had not seen one that came later.
    let is_seen = |at: i64, time: OffsetDateTime| at < message.id && message.created_at - time <= UNTIL_FOLLOWED;
    Ok(match answer {
        Some(answer) if is_seen(answer.id, answer.created_at) => Followed::Run(run.id),
        _ => Followed::Nobody,
    })
}

/// The run that has answered last in the thread, unless the owner has written something else since then. By the numbers of the
/// messages and not of the runs, because a run can end after one that began later.
async fn last_answered(db: &mut SqliteConnection, message: &Following) -> Result<Option<i64>, Error> {
    let mut before = sqlx::query!(
        r#"SELECT id AS "id!", run_id, role = 'user' AS "is_user!: bool", tool_calls IS NULL AS "is_text!: bool",
                  created_at AS "created_at: OffsetDateTime"
           FROM messages INDEXED BY messages_spoken WHERE thread_id = ? AND run_id < ? AND NOT hidden AND role <> 'tool'
           ORDER BY run_id DESC, id DESC"#,
        message.thread,
        message.run
    )
    .fetch(db);
    let (mut answered, mut written) = (None, 0);
    while let Some(row) = before.try_next().await? {
        if message.created_at - row.created_at > UNTIL_FOLLOWED {
            break;
        }
        if row.id > message.id {
            continue;
        }
        if row.is_user {
            written = written.max(row.id);
        } else if row.is_text && answered.is_none_or(|(id, _)| id < row.id) {
            answered = Some((row.id, row.run_id));
        }
    }
    Ok(answered.filter(|(id, _)| *id > written).map(|(_, run)| run))
}

/// The run of the message that this one quotes, if the messenger has said so and the message is there. The newest that is the
/// same, or else the newest that has the words in it: a long answer is sent in parts.
async fn quoted(db: &mut SqliteConnection, message: &Following) -> Result<Option<i64>, Error> {
    let arrived = sqlx::query_scalar!(
        r#"SELECT content AS "content: Json<Arrived>" FROM received WHERE message_id = ? ORDER BY id LIMIT 1"#,
        message.id
    );
    let Some(quoted) = arrived.fetch_optional(&mut *db).await?.and_then(|arrived| arrived.0.quoted) else {
        return Ok(None);
    };
    let text = bare(&quoted.text);
    if text.is_empty() || quoted.by == Author::Other {
        return Ok(None);
    }
    let role = if quoted.by == Author::User { Role::User } else { Role::Assistant };
    let mut said = sqlx::query!(
        r#"SELECT id AS "id!", run_id, role AS "role: Role", content FROM messages INDEXED BY messages_spoken
           WHERE thread_id = ? AND run_id < ? AND NOT hidden AND role <> 'tool' ORDER BY run_id DESC, id DESC"#,
        message.thread,
        message.run
    )
    .fetch(db);
    let mut found = None;
    while let Some(row) = said.try_next().await? {
        if row.role != role || row.id > message.id {
            continue;
        }
        let words = bare(if role == Role::User { own_words(&row.content).0 } else { &row.content });
        if words == text {
            return Ok(Some(row.run_id));
        }
        if found.is_none() && words.contains(&text) {
            found = Some(row.run_id);
        }
    }
    Ok(found)
}

/// Whether the conversation of the run was over before this message, or it is the greeting of the new one.
async fn is_over(db: &mut SqliteConnection, message: &Following, run: i64) -> Result<bool, Error> {
    let greeting = sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND id >= ? AND id < ? AND kind = 'chat' AND hops = 0
             AND (SELECT hidden FROM messages m WHERE m.run_id = runs.id ORDER BY m.id LIMIT 1) LIMIT 1"#,
        message.thread,
        run,
        message.run
    );
    Ok(greeting.fetch_optional(db).await?.is_some())
}
