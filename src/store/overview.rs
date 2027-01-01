//! What the loops have measured and done, for the owner.

use std::collections::BTreeMap;

use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

pub(crate) use super::acts::Loop;
use super::{Store, Verdict, VerdictSource};
use crate::error::Error;
use crate::evolution::rules::Act;

/// Something that a loop has done.
#[derive(Debug, Clone)]
pub(crate) struct ActRow {
    pub(crate) of: Loop,
    pub(crate) item: Option<i64>,
    pub(crate) act: Act,
    pub(crate) measured: Value,
    pub(crate) change: Option<i64>,
    pub(crate) is_undone: bool,
    pub(crate) created_at: OffsetDateTime,
    /// Of the loop of skills: the name, the version that is in use since, and whether a text from outside can have given it
    /// its name.
    pub(crate) skill: Option<String>,
    pub(crate) version: Option<u32>,
    pub(crate) is_outside: bool,
}

/// How often something went well.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Went {
    pub(crate) well: u32,
    pub(crate) all: u32,
}

/// How often something went well that one run can count for several times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Compared {
    pub(crate) went: Went,
    /// Different ones.
    pub(crate) runs: u32,
}

/// What can be left out of a prompt by chance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Learned {
    Memories,
    Skills,
}

/// How often a judge was right about a question, as the loops count it.
#[derive(Debug, Clone)]
pub(crate) struct RateRow {
    pub(crate) judge: String,
    pub(crate) question: String,
    pub(crate) wording: String,
    pub(crate) good_accepted: f64,
    pub(crate) good: f64,
    pub(crate) bad_caught: f64,
    pub(crate) bad: f64,
    pub(crate) threshold: Option<f64>,
    /// Answers of this judge where it is known what is right.
    pub(crate) answers: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NightRow {
    pub(crate) ended_at: Option<OffsetDateTime>,
    /// By the names of its parts. Nothing of a night of an earlier version, which did not count.
    pub(crate) done: Option<BTreeMap<String, u64>>,
}

impl Store {
    /// The last thing that this loop has done.
    pub(crate) async fn last_act(&self, of: Loop) -> Result<Option<ActRow>, Error> {
        let mut db = self.pool.acquire().await?;
        let id = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM acts WHERE loop = ? ORDER BY id DESC LIMIT 1"#, of);
        let Some(id) = id.fetch_optional(&mut *db).await? else { return Ok(None) };
        Ok(acts(&mut db, id, id).await?.pop())
    }

    /// Of the memories that runs have relied on or were misled by since then, how often that went well.
    pub(crate) async fn uses_of_memories(&self, since: OffsetDateTime) -> Result<Went, Error> {
        Ok(sqlx::query_as!(
            Went,
            r#"SELECT COUNT(*) AS "all!: u32", COALESCE(SUM(r.verdict = 'met' AND e.relied AND NOT e.misled), 0) AS "well!: u32"
               FROM runs r INDEXED BY runs_judged CROSS JOIN effects e ON e.run_id = r.id
               WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?) AND r.kind <> 'nightly'
                 AND e.kind = 'memory' AND (e.relied OR e.misled) AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
                 AND NOT EXISTS (SELECT 1 FROM doubtful_effects WHERE kind = e.kind AND item = e.item AND run_id = e.run_id)"#,
            since
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The same of runs that have read a skill.
    pub(crate) async fn runs_with_skills(&self, since: OffsetDateTime) -> Result<Went, Error> {
        Ok(sqlx::query_as!(
            Went,
            r#"SELECT COUNT(*) AS "all!: u32", COALESCE(SUM(r.verdict = 'met'), 0) AS "well!: u32"
               FROM runs r INDEXED BY runs_judged
               WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?) AND r.kind <> 'nightly'
                 AND EXISTS (SELECT 1 FROM skill_reads WHERE run_id = r.id)
                 AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)"#,
            since
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The same of the work of tasks. One that was blocked has missed its aim too.
    pub(crate) async fn runs_of_tasks(&self, since: OffsetDateTime) -> Result<Went, Error> {
        Ok(sqlx::query_as!(
            Went,
            r#"SELECT COUNT(*) AS "all!: u32", COALESCE(SUM(r.verdict = 'met'), 0) AS "well!: u32"
               FROM runs r INDEXED BY runs_by_end CROSS JOIN workers w ON w.run_id = r.id
               JOIN workflows f ON f.id = w.workflow_id
               WHERE r.verdict IN ('met','not_met','blocked') AND r.ended_at IS NOT NULL
                 AND julianday(r.ended_at) >= julianday(?) AND r.kind <> 'nightly'
                 AND w.parent_run IS NULL AND f.task_id IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)"#,
            since
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Of all memories, or all skills, that could be left out of prompts since then: how runs went that were given one, and
    /// those from which it was left out by itself. A run counts once for each of them, so it can be on
    /// both sides; it is also said how many different runs there are on each. Those from which a whole source was
    /// left out are another comparison.
    pub(crate) async fn went_without(&self, kind: Learned, since: OffsetDateTime) -> Result<[Compared; 2], Error> {
        let kind = match kind {
            Learned::Memories => "memory",
            Learned::Skills => "skill",
        };
        let row = sqlx::query!(
            r#"SELECT COUNT(*) FILTER (WHERE NOT s.withheld) AS "all_with!: u32",
                      COUNT(*) FILTER (WHERE NOT s.withheld AND r.verdict = 'met') AS "well_with!: u32",
                      COUNT(*) FILTER (WHERE s.withheld) AS "all_without!: u32",
                      COUNT(DISTINCT CASE WHEN NOT s.withheld THEN r.id END) AS "runs_with!: u32",
                      COUNT(DISTINCT CASE WHEN s.withheld THEN r.id END) AS "runs_without!: u32",
                      COUNT(*) FILTER (WHERE s.withheld AND r.verdict = 'met') AS "well_without!: u32"
               FROM runs r INDEXED BY runs_judged CROSS JOIN shown s ON s.run_id = r.id AND s.kind = ?2
               WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?1) AND r.kind <> 'nightly'
                 AND s.could_be_withheld AND NOT s.source_withheld
                 AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)"#,
            since,
            kind
        );
        let row = row.fetch_one(&self.pool).await?;
        Ok([
            Compared { went: Went { well: row.well_with, all: row.all_with }, runs: row.runs_with },
            Compared { went: Went { well: row.well_without, all: row.all_without }, runs: row.runs_without },
        ])
    }

    /// How often judges have said what somebody with a better word said of the same run.
    pub(crate) async fn right_judges(&self, since: OffsetDateTime) -> Result<Went, Error> {
        Ok(sqlx::query_as!(
            Went,
            r#"SELECT COUNT(*) AS "all!: u32", COALESCE(SUM(o.said = o.truth), 0) AS "well!: u32"
               FROM runs r INDEXED BY runs_judged CROSS JOIN observations o ON o.run_id = r.id
               WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?) AND r.kind <> 'nightly'
                 AND o.said IS NOT NULL"#,
            since
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Of all judges and questions in every wording that was ever used.
    pub(crate) async fn judge_rates(&self) -> Result<Vec<RateRow>, Error> {
        Ok(sqlx::query_as!(
            RateRow,
            r#"SELECT j.judge, j.question, j.wording, good_accepted, good, bad_caught, bad, threshold,
                      COALESCE(o.answers, 0) AS "answers!: u32"
               FROM judge_rates j LEFT JOIN (
                 SELECT judge, question, wording, COUNT(*) AS answers FROM observations WHERE said IS NOT NULL
                 GROUP BY judge, question, wording) o
                 ON o.judge = j.judge AND o.question = j.question AND o.wording = j.wording
               ORDER BY j.question, j.judge"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// How many cases there are, and how many of them nobody who proposes changes may see.
    pub(crate) async fn case_counts(&self) -> Result<(u32, u32), Error> {
        let row = sqlx::query!(
            r#"SELECT COUNT(*) AS "all!: u32", COALESCE(SUM(sealed), 0) AS "sealed!: u32" FROM cases WHERE state = 'active'"#
        );
        let row = row.fetch_one(&self.pool).await?;
        Ok((row.all, row.sealed))
    }

    /// The last one that has begun.
    pub(crate) async fn last_night(&self) -> Result<Option<NightRow>, Error> {
        let row = sqlx::query!(
            r#"SELECT ended_at AS "ended_at: OffsetDateTime", done AS "done: Json<BTreeMap<String, u64>>"
               FROM nights ORDER BY day DESC LIMIT 1"#
        );
        let row = row.fetch_optional(&self.pool).await?;
        Ok(row.map(|row| NightRow { ended_at: row.ended_at, done: row.done.map(|done| done.0) }))
    }
}

/// From the first of these numbers to the last.
pub(super) async fn acts(db: &mut SqliteConnection, from: i64, to: i64) -> Result<Vec<ActRow>, Error> {
    let rows = sqlx::query!(
        r#"SELECT a.id AS "id!", a.loop AS "of: Loop", a.item, a.act AS "act: Act", a.measured AS "measured: Json<Value>",
                  a.change_id, a.created_at AS "created_at: OffsetDateTime", s.name AS "skill?",
                  EXISTS (SELECT 1 FROM changes WHERE undoes = a.change_id) AS "is_undone!: bool",
                  (SELECT version FROM skill_versions WHERE id = a.measured ->> 'to') AS "version?: u32",
                  EXISTS (SELECT 1 FROM skill_versions WHERE skill_id = s.id AND outside) AS "is_outside!: bool"
           FROM acts a LEFT JOIN skills s ON a.loop = 'skills' AND s.id = a.item
           WHERE a.id BETWEEN ? AND ? ORDER BY a.id"#,
        from,
        to
    );
    let rows = rows.fetch_all(db).await?.into_iter().map(|row| ActRow {
        of: row.of,
        item: row.item,
        act: row.act,
        measured: row.measured.0,
        change: row.change_id,
        is_undone: row.is_undone,
        created_at: row.created_at,
        skill: row.skill,
        version: row.version,
        is_outside: row.is_outside,
    });
    Ok(rows.collect())
}

/// What a run has done with what its prompt could have had.
#[derive(Debug, Clone, Default)]
pub struct Traces {
    /// Every word on how it went, the one that counts first.
    pub verdicts: Vec<(VerdictSource, Verdict)>,
    pub memories: Vec<MemoryTrace>,
    pub skills: Vec<SkillTrace>,
}

#[derive(Debug, Clone)]
pub struct MemoryTrace {
    pub id: i64,
    pub content: String,
    pub outside: bool,
    /// It was left out of the prompt by chance, to see whether it helps.
    pub withheld: bool,
    /// The answer has relied on it.
    pub relied: bool,
    pub misled: bool,
}

#[derive(Debug, Clone)]
pub struct SkillTrace {
    pub name: String,
    pub version: u32,
    pub outside: bool,
    pub withheld: bool,
    pub read: bool,
    /// It was the reason for a failure.
    pub misled: bool,
}

impl Store {
    pub async fn traces_of(&self, run: i64) -> Result<Traces, Error> {
        let mut tx = self.pool.begin().await?;
        let verdicts = sqlx::query!(
            r#"SELECT source AS "source: VerdictSource", verdict AS "verdict: Verdict" FROM verdicts WHERE run_id = ?"#,
            run
        );
        let verdicts = verdicts.fetch_all(&mut *tx).await?.into_iter();
        let mut verdicts: Vec<_> = verdicts.map(|row| (row.source, row.verdict)).collect();
        verdicts.sort_by_key(|(source, _)| *source);
        let memories = sqlx::query_as!(
            MemoryTrace,
            r#"SELECT m.id AS "id!", m.content, m.outside AS "outside: bool", s.withheld AS "withheld: bool",
                      COALESCE(e.relied, FALSE) AS "relied!: bool", COALESCE(e.misled, FALSE) AS "misled!: bool"
               FROM shown s JOIN memories m ON m.id = s.item
               LEFT JOIN effects e ON e.run_id = s.run_id AND e.kind = 'memory' AND e.item = s.item
               WHERE s.run_id = ? AND s.kind = 'memory' AND m.purged_at IS NULL ORDER BY s.place"#,
            run
        );
        let memories = memories.fetch_all(&mut *tx).await?;
        // Also one that it has found by itself.
        let skills = sqlx::query_as!(
            SkillTrace,
            r#"WITH seen(version, withheld) AS (
                 SELECT version_id, withheld FROM shown WHERE run_id = ?1 AND kind = 'skill'
                 UNION ALL
                 SELECT version_id, FALSE FROM skill_reads WHERE run_id = ?1
                   AND version_id NOT IN (SELECT version_id FROM shown WHERE run_id = ?1 AND kind = 'skill'))
               SELECT s.name AS "name!", v.version AS "version!: u32", v.outside AS "outside!: bool",
                      n.withheld AS "withheld!: bool",
                      EXISTS (SELECT 1 FROM skill_reads WHERE run_id = ?1 AND version_id = v.id) AS "read!: bool",
                      EXISTS (SELECT 1 FROM effects WHERE run_id = ?1 AND kind = 'skill' AND item = v.id AND misled)
                        AS "misled!: bool"
               FROM seen n JOIN skill_versions v ON v.id = n.version JOIN skills s ON s.id = v.skill_id
               WHERE s.purged_at IS NULL ORDER BY s.name, v.version"#,
            run
        );
        let skills = skills.fetch_all(&mut *tx).await?;
        Ok(Traces { verdicts, memories, skills })
    }
}
