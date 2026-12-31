//! Test cases that were made of confirmed work, and what of a run says whether it can be one.

use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::asked::count_try;
use super::{Asking, Store, Topic};
use crate::error::Error;
use crate::eval::tasks::expect::Spec;

/// How many cases there are at most, besides those that something still goes on with.
const MOST_KEPT: i64 = 60;
/// Of the runs that wait, the newest ones that are looked at. The verdict of each can be of a judge that nobody has measured.
const MOST_WAITING: i64 = 200;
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
}

impl Store {
    /// Those that count, the newest first.
    pub async fn cases(&self) -> Result<Vec<Case>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", run_id, spec AS "spec: Json<Spec>", judged AS "judged: bool", sealed AS "sealed: bool"
               FROM cases WHERE state = 'active' ORDER BY run_id DESC, id DESC"#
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
    /// the judge is who has confirmed it.
    pub(crate) async fn next_case(&self, most: u32, now: OffsetDateTime) -> Result<Option<Asking>, Error> {
        if self.asked_on(Topic::Case, now).await? >= most {
            return Ok(None);
        }
        let next = sqlx::query!(
            r#"SELECT run_id AS "run_id!", tried AS "tried!: bool" FROM (
                 SELECT run_id, tries > 0 OR failed AS tried FROM asked_runs INDEXED BY asked_runs_open
                 WHERE topic = 'case' AND NOT done AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
                 ORDER BY run_id DESC LIMIT ?) w
               WHERE NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = w.run_id) ORDER BY run_id DESC LIMIT 1"#,
            now,
            MOST_WAITING
        );
        let next = next.fetch_optional(&self.pool).await?;
        Ok(next.map(|next| Asking { topic: Topic::Case, run: next.run_id, follow_up: None, tried: next.tried }))
    }

    /// What the run was for, if it is a confirmed one of this user and had nothing but that: no earlier message, no file or
    /// result of others that came with it, and no memory that it relied on.
    pub(crate) async fn repeatable(&self, run: i64, username: &str) -> Result<Option<Repeatable>, Error> {
        let found = sqlx::query!(
            r#"SELECT c.aim AS "aim!: String",
                      (SELECT outside FROM messages WHERE run_id = r.id AND role = 'user' ORDER BY id LIMIT 1)
                        AS "outside!: bool"
               FROM confirmed_runs c JOIN runs r ON r.id = c.id
               WHERE c.id = ?1 AND c.username = ?2 COLLATE NOCASE
                 AND (SELECT COUNT(*) FROM messages WHERE run_id = r.id AND role = 'user' AND NOT correction) = 1
                 AND NOT EXISTS (SELECT 1 FROM messages m JOIN files f ON f.message_id = m.id WHERE m.run_id = r.id)
                 AND NOT EXISTS (SELECT 1 FROM workers w WHERE w.run_id = r.id AND (
                       w.context IS NOT NULL OR EXISTS (SELECT 1 FROM worker_needs WHERE run_id = r.id)))
                 -- The greeting of a new conversation says nothing that an answer could be about.
                 AND NOT EXISTS (
                   SELECT 1 FROM runs o CROSS JOIN messages m ON m.run_id = o.id
                   WHERE o.thread_id = r.thread_id AND o.id < r.id
                     AND (m.archived_at IS NULL OR julianday(m.archived_at) >= julianday(r.created_at))
                     AND NOT (o.kind = 'chat' AND o.hops = 0
                              AND (SELECT hidden FROM messages WHERE run_id = o.id ORDER BY id LIMIT 1)))
                 AND NOT EXISTS (SELECT 1 FROM summaries s WHERE s.thread_id = r.thread_id
                                   AND julianday(s.created_at) <= julianday(r.ended_at))
                 AND NOT EXISTS (SELECT 1 FROM effects WHERE run_id = r.id AND kind = 'memory' AND relied)"#,
            run,
            username
        );
        let found = found.fetch_optional(&self.pool).await?;
        Ok(found.map(|found| Repeatable { aim: found.aim, outside: found.outside }))
    }

    /// Saves the case of a run, and that nobody has to be asked about it any more. The oldest ones go for it. Without a case
    /// there was no answer that can be used, and it is asked again as [`Store::end_asking`] says. Nothing is saved for a run
    /// that is no longer confirmed.
    pub(crate) async fn end_case(&self, asking: Asking, spec: Option<&Spec>, now: OffsetDateTime) -> Result<(), Error> {
        let mut tx = self.write().await?;
        if !count_try(&mut tx, asking, spec.is_some(), now).await? {
            return Ok(());
        }
        if let Some(spec) = spec {
            let (judged, spec) = (spec.expect.is_empty(), Json(spec));
            let now = now.to_offset(UtcOffset::UTC);
            sqlx::query!(
                "INSERT INTO cases (run_id, spec, judged, sealed, state, created_at)
                 SELECT id, ?2, ?3, 0, 'active', ?4 FROM confirmed_runs
                 WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = ?1)",
                asking.run,
                spec,
                judged,
                now
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query!("UPDATE cases SET sealed = id % ? = 0 WHERE run_id = ?", SEALED_EACH, asking.run)
                .execute(&mut *tx)
                .await?;
            sqlx::query!(
                "UPDATE cases SET state = 'dropped' WHERE state = 'active' AND id NOT IN (SELECT id FROM cases_in_use)
                   AND run_id < (SELECT run_id FROM cases INDEXED BY cases_active WHERE state = 'active'
                                 ORDER BY run_id DESC LIMIT 1 OFFSET ?)",
                MOST_KEPT - 1
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
