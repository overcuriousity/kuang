//! Which runs a judge is still to be asked about, and what comes of its answer: `asked_runs`.

use futures_util::TryStreamExt;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::harvests::again_at;
use super::messages::{self, final_answer};
use super::received::bare;
use super::telling::is_telling;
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
/// The same for [`Question::FollowUp`].
const MOST_FOLLOWED: u32 = 100;
/// How many messages of all chats are looked at in one transaction.
const MESSAGES: i64 = 500;
/// The runs before one that a judge is shown something of.
const RUNS_BEFORE: i64 = 5;

/// The same for what a run used, in one request for each. As few as for [`Question::Answered`], because the evidence is as long.
const MOST_USED: u32 = 50;
/// The same for whether a skill was the reason.
const MOST_CAUSED: u32 = 50;

/// What is asked about runs that have ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub(crate) enum Topic {
    FollowUp,
    Answered,
    /// Which of its memories a run relied on, and which misled it.
    Used,
    /// Whether a skill that a failed run had read was the reason.
    Caused,
    /// Whether it can be made a case, and what is to be expected then.
    Case,
}

/// One that the librarian is to ask about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Asking {
    pub(crate) topic: Topic,
    pub(crate) run: i64,
    /// What the owner wrote next, of [`Topic::FollowUp`].
    pub(crate) follow_up: Option<i64>,
    /// A request about it has failed before.
    pub(crate) tried: bool,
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

/// The run of the message that another one quotes.
enum Quoted {
    Run(i64),
    /// It is not there, or nothing is quoted.
    Nothing,
    /// It is not there, but there are older messages.
    PerhapsOlder,
}

impl Store {
    /// Whether anybody is to be asked how the runs of the owner went. To be called before any run goes on. What ends or is
    /// written while it is off is never asked about, nor what was still open when it was turned off.
    pub(crate) async fn look_back(&self, is_on: bool) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let changed = sqlx::query!(
            "UPDATE followed SET is_on = ?1, last_message = (SELECT COALESCE(MAX(id), 0) FROM messages) WHERE is_on <> ?1",
            is_on
        );
        if changed.execute(&mut *tx).await?.rows_affected() > 0 {
            sqlx::query!("DELETE FROM follows_open_run").execute(&mut *tx).await?;
            // What a run used is asked by another job.
            sqlx::query!("UPDATE asked_runs SET done = 1 WHERE NOT done AND topic IN ('follow_up','answered')")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether the loops are on. To be called before any run goes on. Triggers note what there is to ask about each run also
    /// while they are not. That would be asked of months at once, so none of it is, and the skills are counted from here on:
    /// of the runs meanwhile the failures would be missing among the successes.
    pub async fn evolve(&self, is_on: bool) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let changed = sqlx::query!("UPDATE followed SET evolves = ?1 WHERE evolves <> ?1", is_on);
        if changed.execute(&mut *tx).await?.rows_affected() > 0 && is_on {
            sqlx::query!("UPDATE asked_runs SET done = 1 WHERE NOT done").execute(&mut *tx).await?;
            // What the owner has said meanwhile still tells how good the judges are, and nobody is asked for that.
            sqlx::query!("DELETE FROM to_weigh WHERE loop <> 'judges'").execute(&mut *tx).await?;
            sqlx::query!("UPDATE skill_runs_after SET run = (SELECT COALESCE(MAX(id), 0) FROM runs)")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Finds out of the next messages of the owner which answers they follow, and notes that a judge is to be asked about
    /// these. False when there was no message that it had not looked at.
    pub(crate) async fn pair_follow_ups(&self, owner: &str) -> Result<bool, Error> {
        let is_read = sqlx::query_scalar!(
            r#"SELECT last_message >= (SELECT COALESCE(MAX(id), 0) FROM messages)
                      AND NOT EXISTS (SELECT 1 FROM follows_open_run) AS "is_read!: bool" FROM followed"#
        );
        if is_read.fetch_one(&self.pool).await? {
            return Ok(false);
        }
        // Only read, so that nobody waits to write meanwhile. The librarian alone moves the place.
        let mut tx = self.pool.begin().await?;
        let from = sqlx::query_scalar!("SELECT last_message FROM followed").fetch_one(&mut *tx).await?;
        let newest = sqlx::query_scalar!(r#"SELECT COALESCE(MAX(id), 0) AS "id!: i64" FROM messages"#);
        let to = newest.fetch_one(&mut *tx).await?.min(from + MESSAGES);
        let mut written = sqlx::query_as!(
            Following,
            r#"SELECT m.id AS "id!", m.thread_id AS thread, m.run_id AS run, m.content,
                      m.created_at AS "created_at: OffsetDateTime"
               FROM follows_open_run w CROSS JOIN messages m ON m.id = w.message_id ORDER BY w.message_id"#
        )
        .fetch_all(&mut *tx)
        .await?;
        let waited = written.len();
        let new = sqlx::query_as!(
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
        written.extend(new);
        let mut found = Vec::new();
        for message in written {
            found.push((message.id, followed(&mut tx, &message).await?));
        }
        tx.commit().await?;

        let is_known = |(_, followed): &&(i64, Followed)| !matches!(followed, Followed::NotYet);
        let is_new = to > from || found[..waited].iter().any(|one| is_known(&one));
        if !is_new {
            return Ok(false);
        }
        let mut tx = self.write().await?;
        for (message, followed) in found {
            if let Followed::NotYet = followed {
                sqlx::query!("INSERT OR IGNORE INTO follows_open_run (message_id) VALUES (?)", message)
                    .execute(&mut *tx)
                    .await?;
                continue;
            }
            sqlx::query!("DELETE FROM follows_open_run WHERE message_id = ?", message).execute(&mut *tx).await?;
            if let Followed::Run(run) = followed {
                let topic = Question::FollowUp;
                // One that has had its follow-up is not asked about again.
                sqlx::query!(
                    "INSERT OR IGNORE INTO asked_runs (run_id, topic, message_id) VALUES (?, ?, ?)",
                    run,
                    topic,
                    message
                )
                .execute(&mut *tx)
                .await?;
            }
        }
        sqlx::query!("UPDATE followed SET last_message = ?", to).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The next one that is due: follow-ups first, then answers, the newest first, as long as the day has room for them.
    pub(crate) async fn next_asking(&self, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        if self.asked_on(Topic::FollowUp, now).await? < MOST_FOLLOWED {
            // By name, because SQLite would take the primary key and read all that were ever asked about.
            let follow_up = sqlx::query!(
                r#"SELECT run_id, message_id, tries > 0 OR failed AS "tried!: bool" FROM asked_runs INDEXED BY asked_runs_open
                   WHERE topic = 'follow_up' AND NOT done AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
                   ORDER BY run_id LIMIT 1"#,
                now
            );
            if let Some(next) = follow_up.fetch_optional(&self.pool).await? {
                let (topic, run) = (Topic::FollowUp, next.run_id);
                return Ok(Some(Asking { topic, run, follow_up: next.message_id, tried: next.tried }));
            }
        }
        self.newest_asking(Topic::Answered, MOST_ANSWERED, now).await
    }

    /// The next run to be asked what it used, as [`Self::next_asking`].
    pub(crate) async fn next_used(&self, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        self.newest_asking(Topic::Used, MOST_USED, now).await
    }

    /// The next failed run to be asked whether a skill was the reason, as [`Self::next_asking`].
    pub(crate) async fn next_caused(&self, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        self.newest_asking(Topic::Caused, MOST_CAUSED, now).await
    }

    async fn newest_asking(&self, topic: Topic, most: u32, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        if self.asked_on(topic, now).await? >= most {
            return Ok(None);
        }
        let next = sqlx::query!(
            r#"SELECT run_id, tries > 0 OR failed AS "tried!: bool" FROM asked_runs INDEXED BY asked_runs_open
               WHERE topic = ? AND NOT done AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
               ORDER BY run_id DESC LIMIT 1"#,
            topic,
            now
        );
        let next = next.fetch_optional(&self.pool).await?;
        Ok(next.map(|next| Asking { topic, run: next.run_id, follow_up: None, tried: next.tried }))
    }

    /// About how many runs the librarian has asked this on the UTC day.
    pub(super) async fn asked_on(&self, topic: Topic, now: OffsetDateTime) -> Result<u32, Error> {
        let day = now.to_offset(UtcOffset::UTC).date();
        let asked = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: u32" FROM asked_runs INDEXED BY asked_runs_day WHERE topic = ? AND asked_on = ?"#,
            topic,
            day
        );
        Ok(asked.fetch_one(&self.pool).await?)
    }

    /// To be saved before anybody asks whose fault it was, which can end in the middle.
    pub(crate) async fn note_failed_asking(&self, Asking { topic, run, .. }: Asking) -> Result<(), Error> {
        sqlx::query!("UPDATE asked_runs SET failed = 1 WHERE topic = ? AND run_id = ?", topic, run)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Nobody is asked about this one.
    pub(crate) async fn leave_unasked(&self, Asking { topic, run, .. }: Asking) -> Result<(), Error> {
        sqlx::query!("UPDATE asked_runs SET done = 1 WHERE topic = ? AND run_id = ?", topic, run)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Saves what a judge has said, with the verdict that comes of it. Without an answer that can be used it is due again
    /// after a pause, and after the third time no more.
    pub(crate) async fn end_asking(&self, asking: Asking, check: &NewCheck, now: OffsetDateTime) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let is_answered = check.judged_by().is_some();
        if !count_try(&mut tx, asking, is_answered, now).await? {
            return Ok(());
        }
        if is_answered {
            save(&mut tx, asking.run, asking.follow_up, check, None, now).await?;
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

/// Ends the asking if it was answered or was tried often enough. Otherwise it is due again after a pause. False if somebody
/// has ended it before, and then nothing may be saved.
pub(super) async fn count_try(
    db: &mut SqliteConnection,
    Asking { topic, run, .. }: Asking,
    is_answered: bool,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    let tries =
        sqlx::query_scalar!("SELECT tries FROM asked_runs WHERE topic = ? AND run_id = ? AND NOT done", topic, run);
    let Some(tries) = tries.fetch_optional(&mut *db).await? else { return Ok(false) };
    let again_at = if is_answered { None } else { again_at(tries + 1, now) };
    let (is_done, day) = (again_at.is_none(), now.to_offset(UtcOffset::UTC).date());
    sqlx::query!(
        "UPDATE asked_runs SET tries = tries + 1, done = ?, again_at = ?, asked_on = ? WHERE topic = ? AND run_id = ?",
        is_done,
        again_at,
        day,
        topic,
        run
    )
    .execute(db)
    .await?;
    Ok(true)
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
    decisions::save_beside(db, check, (run, follow_up), asked_in, now).await?;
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
        Quoted::Run(run) => Some(run),
        Quoted::Nothing => last_answered(db, message).await?,
        Quoted::PerhapsOlder => None,
    };
    let Some(run) = run else { return Ok(Followed::Nobody) };
    let run = runs::find(db, run).await?.ok_or(Error::Impossible)?;
    if is_telling(db, run.id).await? {
        return Ok(Followed::Nobody);
    }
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
             AND NOT EXISTS (SELECT 1 FROM told_acts WHERE run_id = messages.run_id)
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
/// same, or else the newest that has the words in it: a long answer is sent in parts. Looked for as far back as a message can
/// follow an answer, because a thread can be very long.
async fn quoted(db: &mut SqliteConnection, message: &Following) -> Result<Quoted, Error> {
    let arrived = sqlx::query_scalar!(
        r#"SELECT content AS "content: Json<Arrived>" FROM received WHERE message_id = ? ORDER BY id LIMIT 1"#,
        message.id
    );
    let Some(quoted) = arrived.fetch_optional(&mut *db).await?.and_then(|arrived| arrived.0.quoted) else {
        return Ok(Quoted::Nothing);
    };
    let text = bare(&quoted.text);
    if text.is_empty() || quoted.by == Author::Other {
        return Ok(Quoted::Nothing);
    }
    let role = if quoted.by == Author::User { Role::User } else { Role::Assistant };
    let mut said = sqlx::query!(
        r#"SELECT id AS "id!", run_id, role AS "role: Role", content, created_at AS "created_at: OffsetDateTime"
           FROM messages INDEXED BY messages_spoken
           WHERE thread_id = ? AND run_id < ? AND NOT hidden AND role <> 'tool' ORDER BY run_id DESC, id DESC"#,
        message.thread,
        message.run
    )
    .fetch(db);
    let (mut found, mut has_older) = (None, false);
    while let Some(row) = said.try_next().await? {
        if message.created_at - row.created_at > UNTIL_FOLLOWED {
            has_older = true;
            break;
        }
        if row.role != role || row.id > message.id {
            continue;
        }
        let words = bare(if role == Role::User { own_words(&row.content).0 } else { &row.content });
        if words == text {
            return Ok(Quoted::Run(row.run_id));
        }
        if found.is_none() && words.contains(&text) {
            found = Some(row.run_id);
        }
    }
    Ok(match found {
        Some(run) => Quoted::Run(run),
        None if has_older => Quoted::PerhapsOlder,
        None => Quoted::Nothing,
    })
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
