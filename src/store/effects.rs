//! What runs did with what their prompts were given, and what became of those from which it was left out.

use std::collections::{BTreeMap, HashMap};

use oc_kit::OcError;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::acts::{self, Loop, NewAct};
use super::asked::count_try;
use super::changes::{Source, What};
use super::judges::{false_alarms_of, rates_of};
use super::{Asking, Store, lineage, memories};
use crate::error::Error;
use crate::evolution::odds::{Counts, Rates};
use crate::evolution::rules::{MISLED_WINDOW, Measured, Rule, looks, misleads};

/// How many runs with a memory count for its order besides the last one.
const OTHER_USES: i64 = 99;

/// What a run did with a memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Effect {
    pub(crate) memory: i64,
    pub(crate) relied: bool,
    pub(crate) misled: bool,
    /// The model and the hash of the wording, of each of the two answers.
    pub(crate) judge: String,
}

/// What is known of a memory since it was last retired.
struct Uses {
    measured: Measured,
    /// The newest run among them.
    last_run: i64,
}

impl Store {
    /// Saves what a judge has said of the memories of a run. With none it had no answer that can be used, and is asked again
    /// as [`Store::end_asking`] says.
    pub(crate) async fn end_using(&self, asking: Asking, effects: &[Effect], now: OffsetDateTime) -> Result<(), Error> {
        let mut tx = self.write().await?;
        if !count_try(&mut tx, asking, !effects.is_empty(), now).await? {
            return Ok(());
        }
        for Effect { memory, relied, misled, judge } in effects {
            sqlx::query!(
                "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, ?, ?, ?)",
                asking.run,
                memory,
                relied,
                misled,
                judge
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// How often each of these memories has helped and how often it has harmed, by what is known of the runs now. One that
    /// an answer relied on without success counts half, because something else can have been the reason. Those that no run
    /// was asked about are missing. Only the last runs of each count, so that a memory in use for years costs no more, and
    /// what it was good for long ago does not hide that it is out of date.
    pub async fn usefulness(&self, memories: &[i64]) -> Result<HashMap<i64, Counts>, Error> {
        let memories = Json(memories);
        let rows = sqlx::query!(
            r#"SELECT e.item AS "item!", SUM(e.relied AND r.verdict = 'met') AS "good!: f64",
                      SUM(CASE WHEN e.misled THEN 1.0 WHEN e.relied AND r.verdict = 'not_met' THEN 0.5 ELSE 0.0 END)
                        AS "bad!: f64"
               FROM json_each(?1) w CROSS JOIN effects e ON e.kind = 'memory' AND e.item = w.value AND e.run_id >= COALESCE(
                 (SELECT run_id FROM effects WHERE kind = 'memory' AND item = w.value ORDER BY run_id DESC LIMIT 1 OFFSET ?2),
                 0)
               CROSS JOIN runs r ON r.id = e.run_id
               WHERE r.verdict <> 'unknown' AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
                 AND NOT EXISTS (SELECT 1 FROM doubtful_effects WHERE kind = e.kind AND item = e.item AND run_id = e.run_id)
               GROUP BY e.item"#,
            memories,
            OTHER_USES
        );
        let rows = rows.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|row| (row.item, Counts { good: row.good, bad: row.bad })).collect())
    }

    /// Weighs the next memory of which something new is known, and retires it if the rule holds. False if there is none.
    /// What it was retired for before does not count again, so one that somebody has brought back has another chance. What
    /// was dreamt of it goes with it and comes back with it.
    pub(crate) async fn weigh_memory(&self, rule: &Rule, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(memory) = acts::next_to_weigh(&mut tx, Loop::Memories).await? else { return Ok(false) };
        acts::weighed(&mut tx, Loop::Memories, memory).await?;
        if let Some(retired) = memories::retired(&mut tx, memory).await? {
            let Uses { measured, last_run } = uses(&mut tx, memory, rule).await?;
            if rule.is_met(&measured) {
                let mut saved = serde_json::to_value(measured).map_err(OcError::internal)?;
                saved["last_run"] = last_run.into();
                let act = NewAct { of: Loop::Memories, item: Some(memory), act: rule.act, measured: &saved };
                let mut gone = vec![retired];
                for dream in lineage::dreamt_of(&mut tx, &[memory]).await? {
                    gone.extend(memories::retired(&mut tx, dream.id).await?);
                }
                acts::save(&mut tx, act, Some((What::Deleted, &gone)), now).await?;
                tracing::info!(memory, "a memory that harms more often than it helps is retired");
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// How the runs went that have ended since then and from whose prompt this source could be left out: those from which
    /// it was not, and those from which it was. Only the draw for the source counts, not those for single memories and
    /// skills, so each run is on one side, also one that has found by itself what was left out.
    /// With `saved_since`, only what was saved from then on counts as something from the source.
    pub async fn withheld_effect(
        &self,
        source: Source,
        since: OffsetDateTime,
        saved_since: Option<OffsetDateTime>,
    ) -> Result<(Counts, Counts), Error> {
        let row = sqlx::query!(
            r#"WITH of_source(run, good, withheld) AS (
                 SELECT r.id, r.verdict = 'met', MAX(s.source_withheld)
                 FROM runs r INDEXED BY runs_judged CROSS JOIN shown s ON s.run_id = r.id
                 LEFT JOIN memories m ON s.kind = 'memory' AND m.id = s.item
                 LEFT JOIN skill_versions v ON s.kind = 'skill' AND v.id = s.version_id
                 WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?1) AND r.kind <> 'nightly'
                   AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
                   AND s.could_be_withheld AND COALESCE(m.source, v.source) = ?2
                   AND (?3 IS NULL OR julianday(COALESCE(m.created_at, v.created_at)) >= julianday(?3))
                 GROUP BY r.id)
               SELECT COUNT(*) FILTER (WHERE good AND NOT withheld) AS "good!: f64",
                      COUNT(*) FILTER (WHERE NOT good AND NOT withheld) AS "bad!: f64",
                      COUNT(*) FILTER (WHERE good AND withheld) AS "good_without!: f64",
                      COUNT(*) FILTER (WHERE NOT good AND withheld) AS "bad_without!: f64"
               FROM of_source"#,
            since,
            source,
            saved_since
        );
        let row = row.fetch_one(&self.pool).await?;
        let with = Counts { good: row.good, bad: row.bad };
        Ok((with, Counts { good: row.good_without, bad: row.bad_without }))
    }
}

/// As [`Store::usefulness`] counts, but all since it was last retired, and without what a judge has said of misleading after
/// text from outside: that could have been written so that a true memory is retired. Failures of answers that relied on it
/// count over all that time. That it misled counts only in a window in which it was said more often than the judge errs, or
/// a memory that hardly any run needs would be retired for its errors, and only beside what else was in that window.
async fn uses(db: &mut SqliteConnection, memory: i64, rule: &Rule) -> Result<Uses, Error> {
    let after = sqlx::query_scalar!(
        r#"SELECT COALESCE(MAX(measured ->> 'last_run'), 0) AS "run!: i64" FROM acts
           WHERE loop = 'memories' AND item = ?"#,
        memory
    );
    let after = after.fetch_one(&mut *db).await?;
    let known = sqlx::query!(
        r#"SELECT COUNT(*) FILTER (WHERE NOT outside) AS "asked!: u32", COALESCE(MAX(run_id), 0) AS "last_run!: i64"
           FROM known_effects WHERE kind = 'memory' AND item = ? AND run_id > ?"#,
        memory,
        after
    );
    let known = known.fetch_one(&mut *db).await?;
    let mut measured = measure(db, memory, (after + 1, i64::MAX), false, rule).await?;
    for look in looks(known.asked) {
        if rule.is_met(&measured) {
            break;
        }
        if let Some(window) = misleading_in(db, memory, after, look).await? {
            measured = measure(db, memory, window, true, rule).await?;
        }
    }
    Ok(Uses { measured, last_run: known.last_run })
}

/// Counts in the runs from the first to the last of these. A use is one that says something for the memory or against it.
async fn measure(
    db: &mut SqliteConnection,
    memory: i64,
    (first, last): (i64, i64),
    counts_misled: bool,
    rule: &Rule,
) -> Result<Measured, Error> {
    let rows = sqlx::query!(
        r#"WITH used AS (
             SELECT run_id, relied AND verdict = 'met' AS good,
                    CASE WHEN ?4 AND misled AND NOT outside THEN 1.0 WHEN relied AND verdict = 'not_met' THEN 0.5
                         ELSE 0.0 END AS bad,
                    verdict_source IN ('owner','code') AS is_exact,
                    (SELECT judge FROM verdicts v WHERE v.run_id = e.run_id AND source = verdict_source) AS judge
             FROM known_effects e WHERE kind = 'memory' AND item = ?1 AND run_id BETWEEN ?2 AND ?3)
           SELECT COUNT(*) AS "uses!: u32", COALESCE(SUM(good), 0) AS "good!: f64", COALESCE(SUM(bad), 0) AS "bad!: f64",
                  is_exact AS "is_exact!: bool", judge AS "judge?: String"
           FROM used WHERE good OR bad > 0 GROUP BY is_exact, judge"#,
        memory,
        first,
        last,
        counts_misled
    );
    let (mut uses, mut counts, mut judges) = (0, Counts::default(), Vec::new());
    for row in rows.fetch_all(&mut *db).await? {
        uses += row.uses;
        counts = Counts { good: counts.good + row.good, bad: counts.bad + row.bad };
        let rates = if row.is_exact { Rates::EXACT } else { rates_of(db, row.judge.as_deref()).await? };
        judges.push((rates, row.uses));
    }
    Ok(rule.measured(uses, counts, Rates::together(&judges)))
}

/// The first and the last run of the window that this look is at, if the memory has misled more of those looked at than who
/// says so would say by error. All that were asked about it are in there, not only those that it mattered to.
async fn misleading_in(
    db: &mut SqliteConnection,
    memory: i64,
    after: i64,
    (before, looked_at): (u32, u32),
) -> Result<Option<(i64, i64)>, Error> {
    let rows = sqlx::query!(
        r#"SELECT run_id AS "run!: i64", misled AS "misled!: bool", misled_judge AS "judge!: String" FROM known_effects
           WHERE kind = 'memory' AND item = ? AND run_id > ? AND NOT outside ORDER BY run_id LIMIT ? OFFSET ?"#,
        memory,
        after,
        MISLED_WINDOW,
        before
    );
    let rows = rows.fetch_all(&mut *db).await?;
    let (Some(first), Some(last)) = (rows.first().map(|row| row.run), rows.last().map(|row| row.run)) else {
        return Ok(None);
    };
    let (mut misled, mut asked) = (0, BTreeMap::<String, u32>::new());
    for row in rows.into_iter().take(looked_at as usize) {
        misled += u32::from(row.misled);
        *asked.entry(row.judge).or_default() += 1;
    }
    let mut expected = 0.0;
    for (judge, asked) in &asked {
        expected += false_alarms_of(db, judge, memory).await? * f64::from(*asked);
    }
    Ok(misleads(misled, looked_at, expected / f64::from(looked_at)).then_some((first, last)))
}
