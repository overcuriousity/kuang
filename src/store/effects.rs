//! What runs did with what their prompts were given, and what became of those from which it was left out.

use std::collections::HashMap;

use oc_kit::OcError;
use serde_json::json;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime};

use super::acts::{self, Loop, NewAct};
use super::asked::count_try;
use super::changes::{Source, What};
use super::{Asking, Store, memories};
use crate::error::Error;
use crate::evolution::odds::{Counts, Rates, better};
use crate::evolution::rules::{Act, Measured, Rule, SOURCE_CERTAINTY, SOURCE_DAYS, SOURCE_FEWEST, SOURCE_MOST_STEPS};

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
               WHERE r.verdict <> 'unknown' GROUP BY e.item"#,
            memories,
            OTHER_USES
        );
        let rows = rows.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|row| (row.item, Counts { good: row.good, bad: row.bad })).collect())
    }

    /// Weighs the next memory of which something new is known, and retires it if the rule holds. False if there is none.
    /// What it was retired for before does not count again, so one that somebody has brought back has another chance.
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
                acts::save(&mut tx, act, Some((What::Deleted, &[retired])), now).await?;
                tracing::info!(memory, "a memory that harms more often than it helps is retired");
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// By how many steps saving from this source is stricter.
    pub(crate) async fn strictness(&self, source: Source) -> Result<u32, Error> {
        let steps = sqlx::query_scalar!(r#"SELECT steps AS "steps: u32" FROM stricter WHERE source = ?"#, source);
        Ok(steps.fetch_optional(&self.pool).await?.unwrap_or(0))
    }

    /// Makes saving from this source one step stricter if runs with something from it do worse than those from which that
    /// was left out, and takes a step back if they do better. Only runs since the last step count.
    pub(crate) async fn weigh_source(&self, source: Source, now: OffsetDateTime) -> Result<(), Error> {
        let before = sqlx::query!(
            r#"SELECT steps AS "steps: u32", since AS "since: OffsetDateTime" FROM stricter WHERE source = ?"#,
            source
        );
        let before = before.fetch_optional(&self.pool).await?;
        let steps = before.as_ref().map_or(0, |before| before.steps);
        let earliest = now - Duration::days(SOURCE_DAYS.into());
        let since = before.map_or(earliest, |before| before.since.max(earliest));
        let (with, without) = self.withheld_effect(source, since).await?;
        if [with, without].iter().any(|counts| counts.good + counts.bad < f64::from(SOURCE_FEWEST)) {
            return Ok(());
        }
        let (harms, helps) = (better(with, without), better(without, with));
        let (act, steps, certainty) = if harms >= SOURCE_CERTAINTY && steps < SOURCE_MOST_STEPS {
            (Act::Stricter, steps + 1, harms)
        } else if helps >= SOURCE_CERTAINTY && steps > 0 {
            (Act::Looser, steps - 1, helps)
        } else {
            return Ok(());
        };
        let measured = json!({
            "source": source, "steps": steps, "good": with.good, "bad": with.bad, "good_without": without.good,
            "bad_without": without.bad, "line": SOURCE_CERTAINTY, "certainty": certainty,
        });
        let mut tx = self.write().await?;
        sqlx::query!("INSERT OR REPLACE INTO stricter (source, steps, since) VALUES (?, ?, ?)", source, steps, now)
            .execute(&mut *tx)
            .await?;
        acts::save(&mut tx, NewAct { of: Loop::Sources, item: None, act, measured: &measured }, None, now).await?;
        tx.commit().await?;
        tracing::info!(?source, steps, "how strict saving from this source is has changed");
        Ok(())
    }

    /// How the runs went that have ended since then and from whose prompt this source could be left out: those from which
    /// it was not, and those from which it was. Only the draw for the source counts, not those for single memories and
    /// skills, so each run is on one side. One that has found by itself what was left out counts on neither.
    pub async fn withheld_effect(&self, source: Source, since: OffsetDateTime) -> Result<(Counts, Counts), Error> {
        let row = sqlx::query!(
            r#"WITH of_source(run, good, withheld) AS (
                 SELECT r.id, r.verdict = 'met', MAX(s.source_withheld)
                 FROM runs r INDEXED BY runs_judged CROSS JOIN shown s ON s.run_id = r.id
                 LEFT JOIN memories m ON s.kind = 'memory' AND m.id = s.item
                 LEFT JOIN skill_versions v ON s.kind = 'skill' AND v.id = s.version_id
                 WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?) AND r.kind <> 'nightly'
                   AND s.could_be_withheld AND COALESCE(m.source, v.source) = ?
                   AND NOT EXISTS (SELECT 1 FROM shown f WHERE f.run_id = r.id AND f.found)
                 GROUP BY r.id)
               SELECT COUNT(*) FILTER (WHERE good AND NOT withheld) AS "good!: f64",
                      COUNT(*) FILTER (WHERE NOT good AND NOT withheld) AS "bad!: f64",
                      COUNT(*) FILTER (WHERE good AND withheld) AS "good_without!: f64",
                      COUNT(*) FILTER (WHERE NOT good AND withheld) AS "bad_without!: f64"
               FROM of_source"#,
            since,
            source
        );
        let row = row.fetch_one(&self.pool).await?;
        let with = Counts { good: row.good, bad: row.bad };
        Ok((with, Counts { good: row.good_without, bad: row.bad_without }))
    }
}

/// As [`Store::usefulness`] counts, but all of them, and without what a judge has said of misleading after text from
/// outside: that could have been written so that a true memory is retired. A use is one that says something for the memory or against it.
async fn uses(db: &mut SqliteConnection, memory: i64, rule: &Rule) -> Result<Uses, Error> {
    let row = sqlx::query!(
        r#"WITH used AS (
             SELECT r.id, e.relied AND r.verdict = 'met' AS good,
                    CASE WHEN e.misled AND NOT r.outside THEN 1.0 WHEN e.relied AND r.verdict = 'not_met' THEN 0.5
                         ELSE 0.0 END AS bad,
                    r.verdict_source IN ('owner','code') AS is_exact
             FROM effects e CROSS JOIN runs r ON r.id = e.run_id
             WHERE e.kind = 'memory' AND e.item = ?1 AND r.verdict <> 'unknown' AND e.run_id > (
               SELECT COALESCE(MAX(measured ->> 'last_run'), 0) FROM acts WHERE loop = 'memories' AND item = ?1))
           SELECT COUNT(*) AS "uses!: u32", COALESCE(SUM(good), 0) AS "good!: f64", COALESCE(SUM(bad), 0) AS "bad!: f64",
                  COUNT(*) FILTER (WHERE is_exact) AS "exact!: u32", COALESCE(MAX(id), 0) AS "last_run!: i64"
           FROM used WHERE good OR bad > 0"#,
        memory
    );
    let row = row.fetch_one(db).await?;
    let rates = Rates::together(&[(Rates::EXACT, row.exact), (Rates::ASSUMED, row.uses - row.exact)]);
    let measured = rule.measured(row.uses, Counts { good: row.good, bad: row.bad }, rates);
    Ok(Uses { measured, last_run: row.last_run })
}
