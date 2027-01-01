//! Test cases that were made of confirmed work, and what of a run says whether it can be one.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::asked::count_try;
use super::{Asking, Store, Topic};
use crate::error::Error;
use crate::eval::tasks::expect::Spec;
use crate::memory::valid::sameness;

/// How many cases there are at most, besides those that something still goes on with.
const MOST_KEPT: i64 = 60;
/// Of the runs that wait, the newest ones that are looked at. The verdict of each can be of a judge that nobody has measured.
const MOST_WAITING: i64 = 200;
/// Of the memories of a run, those that a judge is asked about at most.
const MOST_MEMORIES: i64 = 10;
/// One in so many is sealed.
const SEALED_EACH: i64 = 4;

/// A piece of confirmed work that can be done again.
#[derive(Debug, Clone)]
pub struct Case {
    pub id: i64,
    /// The run that it was made of.
    pub run: Option<i64>,
    /// What is asked for, the files, and what is expected.
    pub spec: Spec,
    /// Nothing is expected that code could look for, so a judge says whether the result does what was asked for.
    pub judged: bool,
    /// Never shown to whatever proposes changes.
    pub sealed: bool,
}

/// What a run was for, if all that it was given is known.
#[derive(Debug, Clone)]
pub(crate) struct Repeatable {
    pub(crate) aim: String,
    /// The request may have something from outside in it.
    pub(crate) outside: bool,
    /// The task that has started it.
    task: Option<i64>,
}

/// What came of looking at a run that could become a case.
#[derive(Debug)]
pub(crate) enum Made {
    Case(Spec),
    /// It is known that it can be none.
    Nothing,
    /// There was no answer that can be used.
    Unanswered,
}

/// A case of the same work.
struct Known {
    id: i64,
    run: Option<i64>,
    is_sealed: bool,
    is_active: bool,
    is_in_use: bool,
}

impl Store {
    /// Those that whoever proposes changes may see, the newest first.
    pub async fn cases(&self) -> Result<Vec<Case>, Error> {
        self.cases_that(false).await
    }

    /// Only for measuring what was proposed. Neither these nor the runs that they were made of are shown to whoever
    /// proposes changes.
    pub async fn sealed_cases(&self) -> Result<Vec<Case>, Error> {
        self.cases_that(true).await
    }

    async fn cases_that(&self, are_sealed: bool) -> Result<Vec<Case>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", run_id, spec AS "spec: Json<Spec>", judged AS "judged: bool", sealed AS "sealed: bool"
               FROM cases WHERE state = 'active' AND sealed = ? ORDER BY run_id DESC, id DESC"#,
            are_sealed
        );
        let rows = rows.fetch_all(&self.pool).await?.into_iter();
        let case = rows.map(|row| Case {
            id: row.id,
            run: row.run_id,
            spec: row.spec.0,
            judged: row.judged,
            sealed: row.sealed,
        });
        Ok(case.collect())
    }

    /// Every run in this database is made for a case from now on, so nothing is learned from any.
    pub(crate) async fn is_for_cases(&self) -> Result<(), Error> {
        sqlx::query!("INSERT OR IGNORE INTO case_database (id) VALUES (1)").execute(&self.pool).await?;
        Ok(())
    }

    /// The newest confirmed run of which nobody has tried to make a case. One waits for as long as nobody knows how good
    /// the judge is who has confirmed it, or on which memories it relied.
    pub(crate) async fn next_case(&self, most: u32, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        if self.asked_on(Topic::Case, now).await? >= most {
            return Ok(None);
        }
        let next = sqlx::query!(
            r#"SELECT run_id AS "run_id!", tried AS "tried!: bool" FROM (
                 SELECT run_id, tries > 0 OR failed AS tried FROM asked_runs INDEXED BY asked_runs_open
                 WHERE topic = 'case' AND NOT done AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
                 ORDER BY run_id DESC LIMIT ?) w
               WHERE NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = w.run_id)
                 AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = w.run_id)
                 AND NOT EXISTS (SELECT 1 FROM asked_runs WHERE topic = 'used' AND run_id = w.run_id AND NOT done)
               ORDER BY run_id DESC LIMIT 1"#,
            now,
            MOST_WAITING
        );
        let next = next.fetch_optional(&self.pool).await?;
        Ok(next.map(|next| Asking { topic: Topic::Case, run: next.run_id, follow_up: None, tried: next.tried }))
    }

    /// What the run was for, if it is a confirmed one of this user and had nothing but that: no earlier message, no file or
    /// result of others that came with it, no result of the last time, and no memory of which a judge has said that it relied
    /// on it, or nothing. Not one whose steps are no longer kept.
    pub(crate) async fn repeatable(&self, run: i64, username: &str) -> Result<Option<Repeatable>, Error> {
        let found = sqlx::query!(
            r#"SELECT c.aim AS "aim!: String", c.task_id AS "task: i64",
                      (SELECT outside FROM messages WHERE run_id = r.id AND role = 'user' ORDER BY id LIMIT 1)
                        AS "outside!: bool"
               FROM confirmed_runs c JOIN runs r ON r.id = c.id
               WHERE c.id = ?1 AND c.username = ?2 COLLATE NOCASE AND r.emptied_at IS NULL
                 AND (SELECT COUNT(*) FROM messages WHERE run_id = r.id AND role = 'user' AND NOT correction) = 1
                 AND NOT EXISTS (SELECT 1 FROM messages m JOIN files f ON f.message_id = m.id WHERE m.run_id = r.id)
                 AND NOT EXISTS (SELECT 1 FROM workers w WHERE w.run_id = r.id AND (
                       w.context IS NOT NULL
                       OR w.objective LIKE '%' || char(10, 10) || 'This task has run % Last result: %' OR EXISTS (SELECT 1 FROM worker_needs WHERE run_id = r.id)))
                 -- The greeting of a new conversation says nothing that an answer could be about.
                 AND NOT EXISTS (
                   SELECT 1 FROM runs o CROSS JOIN messages m ON m.run_id = o.id
                   WHERE o.thread_id = r.thread_id AND o.id < r.id
                     AND (m.archived_at IS NULL OR julianday(m.archived_at) >= julianday(r.created_at))
                     AND NOT (o.kind = 'chat' AND o.hops = 0
                              AND (SELECT hidden FROM messages WHERE run_id = o.id ORDER BY id LIMIT 1)))
                 AND NOT EXISTS (SELECT 1 FROM summaries s WHERE s.thread_id = r.thread_id
                                   AND julianday(s.created_at) <= julianday(r.ended_at))
                 AND NOT EXISTS (SELECT 1 FROM effects WHERE run_id = r.id AND kind = 'memory' AND relied)
                 AND (SELECT COUNT(*) FROM effects WHERE run_id = r.id AND kind = 'memory') >= MIN(?3, (
                       SELECT COUNT(*) FROM shown WHERE run_id = r.id AND kind = 'memory' AND NOT withheld))"#,
            run,
            username,
            MOST_MEMORIES
        );
        let found = found.fetch_optional(&self.pool).await?;
        Ok(found.map(|found| Repeatable { aim: found.aim, outside: found.outside, task: found.task }))
    }

    /// Whether a case of this run would stay: it is newer than the oldest one of as many as there may be, and than one of
    /// the same work, with which nothing goes on. `request` is what the case would have.
    pub(crate) async fn is_case_wanted(&self, run: i64, was: &Repeatable, request: &str) -> Result<bool, Error> {
        let is_old = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM (
                 SELECT run_id FROM cases INDEXED BY cases_active WHERE state = 'active'
                 ORDER BY run_id DESC LIMIT 1 OFFSET ?) WHERE run_id > ?) AS "is_old!: bool""#,
            MOST_KEPT - 1,
            run
        );
        if is_old.fetch_one(&self.pool).await? {
            return Ok(false);
        }
        let known = same_work(&mut *self.pool.acquire().await?, run, was.task, &sameness(request)).await?;
        Ok(makes_way(&known, run))
    }

    /// Saves the case of a run, and that nobody has to be asked about it any more. It takes the place of the one of the same
    /// work, and the oldest ones go for it. Without an answer that can be used it is asked again as [`Store::end_asking`]
    /// says. Nothing is saved for a run that is no longer confirmed.
    pub(crate) async fn end_case(&self, asking: Asking, made: &Made, now: OffsetDateTime) -> Result<(), Error> {
        let mut tx = self.write().await?;
        if !count_try(&mut tx, asking, !matches!(made, Made::Unanswered), now).await? {
            return Ok(());
        }
        if let Made::Case(spec) = made {
            save(&mut tx, asking.run, spec, now).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn save(db: &mut SqliteConnection, run: i64, spec: &Spec, now: OffsetDateTime) -> Result<(), Error> {
    let confirmed = sqlx::query_scalar!(
        r#"SELECT task_id AS "task: i64" FROM confirmed_runs
           WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = ?1)
             AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = ?1)"#,
        run
    );
    let Some(task) = confirmed.fetch_optional(&mut *db).await? else { return Ok(()) };
    let request = sameness(&spec.messages.join("\n"));
    let known = same_work(db, run, task, &request).await?;
    if !makes_way(&known, run) {
        return Ok(());
    }
    let (judged, spec, now) = (spec.expect.is_empty(), Json(spec), now.to_offset(UtcOffset::UTC));
    // In the row that there was, also if that was dropped: one that was open may have been seen, so it is never sealed.
    let case = if let Some(kept) = known.iter().find(|known| !known.is_sealed).or(known.first()) {
        for other in known.iter().filter(|other| other.id != kept.id) {
            sqlx::query!("UPDATE cases SET state = 'dropped', run_id = NULL WHERE id = ?", other.id)
                .execute(&mut *db)
                .await?;
            sqlx::query!("UPDATE case_works SET case_id = ? WHERE case_id = ?", kept.id, other.id)
                .execute(&mut *db)
                .await?;
        }
        sqlx::query!(
            "UPDATE cases SET run_id = ?, spec = ?, judged = ?, state = 'active', created_at = ? WHERE id = ?",
            run,
            spec,
            judged,
            now,
            kept.id
        )
        .execute(&mut *db)
        .await?;
        kept.id
    } else {
        let new = sqlx::query!(
            "INSERT INTO cases (run_id, spec, judged, sealed, state, created_at) VALUES (?, ?, ?, 0, 'active', ?)",
            run,
            spec,
            judged,
            now
        );
        let new = new.execute(&mut *db).await?.last_insert_rowid();
        sqlx::query!("UPDATE cases SET sealed = id % ? = 0 WHERE id = ?", SEALED_EACH, new).execute(&mut *db).await?;
        new
    };
    // Those that are there already are of this case by now.
    sqlx::query!("INSERT OR IGNORE INTO case_works (case_id, request) VALUES (?, ?)", case, request)
        .execute(&mut *db)
        .await?;
    if let Some(task) = task {
        sqlx::query!("INSERT OR IGNORE INTO case_works (case_id, task_id) VALUES (?, ?)", case, task)
            .execute(&mut *db)
            .await?;
    }
    sqlx::query!(
        "UPDATE cases SET state = 'dropped' WHERE state = 'active' AND id NOT IN (SELECT id FROM cases_in_use)
           AND run_id < (SELECT run_id FROM cases INDEXED BY cases_active WHERE state = 'active'
                         ORDER BY run_id DESC LIMIT 1 OFFSET ?)",
        MOST_KEPT - 1
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The cases that were ever of this task or this request, or are of the run itself, also those that were dropped, the first
/// one first.
async fn same_work(db: &mut SqliteConnection, run: i64, task: Option<i64>, request: &str) -> Result<Vec<Known>, Error> {
    let known = sqlx::query_as!(
        Known,
        r#"SELECT id AS "id!", run_id AS run, sealed AS "is_sealed!: bool", state = 'active' AS "is_active!: bool",
                  id IN (SELECT id FROM cases_in_use) AS "is_in_use!: bool"
           FROM cases WHERE run_id = ?1 OR id IN (SELECT case_id FROM case_works WHERE task_id = ?2
                                                  UNION SELECT case_id FROM case_works WHERE request = ?3)
           ORDER BY id"#,
        run,
        task,
        request
    );
    Ok(known.fetch_all(db).await?)
}

/// Whether a run takes the place of these. What something goes on with has to stay what it is.
fn makes_way(known: &[Known], run: i64) -> bool {
    !known.iter().any(|known| known.is_in_use || known.is_active && known.run.is_some_and(|other| other > run))
}
