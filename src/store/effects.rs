//! What runs did with what their prompts were given, and what became of those from which it was left out.

use std::collections::HashMap;

use sqlx::types::Json;
use time::{Duration, OffsetDateTime};

use super::Store;
use super::changes::Source;
use crate::error::Error;
use crate::evolution::odds::Counts;

impl Store {
    /// How often each of these memories has helped and how often it has harmed, by what is known of the runs now. One that
    /// an answer relied on without success counts half, because something else can have been the reason. Those that no run
    /// was asked about are missing.
    pub async fn usefulness(&self, memories: &[i64]) -> Result<HashMap<i64, Counts>, Error> {
        let memories = Json(memories);
        let rows = sqlx::query!(
            r#"SELECT e.item AS "item!", SUM(e.relied AND r.verdict = 'met') AS "good!: f64",
                      SUM(CASE WHEN e.misled THEN 1.0 WHEN e.relied AND r.verdict = 'not_met' THEN 0.5 ELSE 0.0 END)
                        AS "bad!: f64"
               FROM json_each(?) w CROSS JOIN effects e ON e.kind = 'memory' AND e.item = w.value
               CROSS JOIN runs r ON r.id = e.run_id
               WHERE r.verdict <> 'unknown' GROUP BY e.item"#,
            memories
        );
        let rows = rows.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|row| (row.item, Counts { good: row.good, bad: row.bad })).collect())
    }

    /// How the runs of the last days went whose prompt had a memory or skill from this source, and how those from which one
    /// was left out. A run of which both is true counts on both sides, and once on each.
    pub async fn withheld_effect(&self, source: Source, days: u32) -> Result<(Counts, Counts), Error> {
        let since = OffsetDateTime::now_utc() - Duration::days(days.into());
        let row = sqlx::query!(
            r#"WITH of_source(run, good, withheld) AS (
                 SELECT DISTINCT r.id, r.verdict = 'met', s.withheld
                 FROM runs r INDEXED BY runs_judged CROSS JOIN shown s ON s.run_id = r.id
                 LEFT JOIN memories m ON s.kind = 'memory' AND m.id = s.item
                 LEFT JOIN skill_versions v ON s.kind = 'skill' AND v.id = s.version_id
                 WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?) AND r.kind <> 'nightly'
                   AND COALESCE(m.source, v.source) = ?)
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
