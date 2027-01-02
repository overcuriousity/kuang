//! What the owner sees of dreaming: the recipes with their records, what the last night has dreamt, and the predictions.

use std::collections::BTreeMap;

use serde::Serialize;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime};
use utoipa::ToSchema;

use super::Store;
use super::dreams::ForecastState;
use super::memories::MemoryState;
use crate::dream::PhaseName;
use crate::dream::recipes::RecipeSettings;
use crate::error::Error;
use crate::evolution::rules::FORECAST_DAYS;

/// A recipe in use, with what became of its dreams.
#[derive(Debug, Clone)]
pub(crate) struct RecipeRow {
    pub(crate) id: i64,
    pub(crate) phase: PhaseName,
    pub(crate) settings: Json<RecipeSettings>,
    pub(crate) prompt: String,
    pub(crate) parent: Option<i64>,
    pub(crate) why: String,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) useful: u32,
    pub(crate) useless: u32,
    pub(crate) open: u32,
    pub(crate) empty: u32,
    pub(crate) refused: u32,
    /// The last change in the log about it.
    pub(crate) change: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NightOfDreams {
    /// The date on which it began.
    pub(crate) night: String,
    /// Nothing if Kuang never came to dreaming in it.
    pub(crate) requests: Option<u32>,
    /// How often in a row no model was there.
    pub(crate) away: u32,
    pub(crate) why: Option<String>,
    pub(crate) is_over: bool,
}

/// What came of one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DreamEnd {
    /// Something was saved.
    Done,
    /// The model has found nothing, or nothing new.
    Nothing,
    /// The answer had something in it, and nothing of that could be used.
    Refused,
    Failed,
    /// No model was there.
    Away,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Dream {
    pub id: i64,
    pub recipe: i64,
    pub phase: PhaseName,
    pub came: DreamEnd,
    /// Which one has answered.
    pub backend: Option<String>,
    pub tokens: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub wrote: Vec<Dreamt>,
}

/// Something that a dream has written, and what became of it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Dreamt {
    /// The number of a memory, unless it is a prediction.
    pub memory: Option<i64>,
    /// The number of a prediction.
    pub forecast: Option<i64>,
    pub text: String,
    /// Of a memory.
    pub state: Option<MemoryState>,
    /// Of a prediction.
    pub checks: Option<ForecastState>,
    /// Nothing while nobody knows, or if it says nothing about the recipe.
    pub useful: Option<bool>,
    /// Whether that will not be looked at any more.
    pub judged: bool,
    /// It was made with content from elsewhere than you in view.
    pub outside: bool,
}

/// A prediction with what its checks have found.
#[derive(Debug, Clone)]
pub(crate) struct ForecastRow {
    pub(crate) id: i64,
    pub(crate) text: String,
    pub(crate) state: ForecastState,
    pub(crate) certainty: Option<f64>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) days: u32,
    pub(crate) hits: u32,
    pub(crate) others: u32,
    pub(crate) others_hit: u32,
    pub(crate) change: Option<i64>,
}

impl Store {
    pub(crate) async fn recipes_in_use(&self) -> Result<Vec<RecipeRow>, Error> {
        Ok(sqlx::query_as!(
            RecipeRow,
            r#"SELECT r.id AS "id!", r.phase AS "phase: PhaseName", r.settings AS "settings: Json<RecipeSettings>", r.prompt,
                      r.parent, r.why, r.created_at AS "created_at: OffsetDateTime",
                      (SELECT COUNT(*) FROM dreams d CROSS JOIN judged_dreamt w ON w.dream_id = d.id
                       WHERE d.recipe_id = r.id AND w.useful = 1) AS "useful!: u32",
                      (SELECT COUNT(*) FROM dreams d CROSS JOIN judged_dreamt w ON w.dream_id = d.id
                       WHERE d.recipe_id = r.id AND w.useful = 0) AS "useless!: u32",
                      (SELECT COUNT(*) FROM dreams d CROSS JOIN dreamt w ON w.dream_id = d.id
                       WHERE d.recipe_id = r.id AND w.judged_at IS NULL) AS "open!: u32",
                      (SELECT COUNT(*) FROM dreams d
                       WHERE d.recipe_id = r.id AND d.status = 'nothing' AND NOT d.is_refused) AS "empty!: u32",
                      (SELECT COUNT(*) FROM dreams d WHERE d.recipe_id = r.id AND NOT d.is_away
                         AND (d.status = 'failed' OR d.is_refused)) AS "refused!: u32",
                      (SELECT MAX(change_id) FROM changed WHERE kind = 'recipe' AND item = r.id) AS "change: i64"
               FROM recipes r WHERE r.state = 'active' ORDER BY r.phase, r.id"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The last night that has begun, whether Kuang has dreamt in it or not.
    pub(crate) async fn last_night_of_dreams(&self) -> Result<Option<NightOfDreams>, Error> {
        let row = sqlx::query!(
            r#"WITH last(night) AS (
                 SELECT MAX(night) FROM (SELECT MAX(day) AS night FROM nights UNION ALL SELECT MAX(night) FROM dream_nights))
               SELECT l.night AS "night: String", d.requests AS "requests: u32", d.away AS "away: u32", d.why,
                      n.ended_at IS NOT NULL AS "is_over!: bool"
               FROM last l LEFT JOIN dream_nights d ON d.night = l.night LEFT JOIN nights n ON n.day = l.night"#
        );
        let row = row.fetch_one(&self.pool).await?;
        Ok(row.night.map(|night| NightOfDreams {
            night,
            requests: row.requests,
            away: row.away.unwrap_or_default(),
            why: row.why,
            is_over: row.is_over,
        }))
    }

    pub(crate) async fn dreams_of(&self, night: &str) -> Result<Vec<Dream>, Error> {
        let mut tx = self.pool.begin().await?;
        let dreams = sqlx::query!(
            r#"SELECT d.id AS "id!", d.recipe_id AS recipe, r.phase AS "phase: PhaseName", d.status, d.backend, d.tokens,
                      d.is_away AS "is_away: bool", d.is_refused AS "is_refused: bool",
                      d.created_at AS "created_at: OffsetDateTime"
               FROM recipes r CROSS JOIN dreams d ON d.recipe_id = r.id AND d.night = ? ORDER BY d.id"#,
            night
        );
        let dreams = dreams.fetch_all(&mut *tx).await?;
        let written = sqlx::query!(
            r#"SELECT w.dream_id AS dream, w.item, w.useful AS "useful: bool", w.judged_at IS NOT NULL AS "judged!: bool",
                      m.content AS "content?", m.state AS "state?: MemoryState", m.outside AS "outside?: bool",
                      f.text AS "text?", f.state AS "checks?: ForecastState"
               FROM recipes r CROSS JOIN dreams d ON d.recipe_id = r.id AND d.night = ?
               CROSS JOIN dreamt w ON w.dream_id = d.id
               LEFT JOIN memories m ON w.kind = 'memory' AND m.id = w.item
               LEFT JOIN forecasts f ON w.kind = 'forecast' AND f.id = w.item
               WHERE w.kind IN ('memory','forecast') ORDER BY w.kind DESC, w.item"#,
            night
        );
        let mut wrote: BTreeMap<i64, Vec<Dreamt>> = BTreeMap::new();
        for row in written.fetch_all(&mut *tx).await? {
            wrote.entry(row.dream).or_default().push(Dreamt {
                memory: row.state.and(row.item),
                forecast: row.checks.and(row.item),
                text: row.content.or(row.text).unwrap_or_default(),
                state: row.state,
                checks: row.checks,
                useful: row.useful,
                judged: row.judged,
                outside: row.outside.unwrap_or_default(),
            });
        }
        let dreams = dreams.into_iter().map(|row| Dream {
            id: row.id,
            recipe: row.recipe,
            phase: row.phase,
            came: match row.status.as_str() {
                "done" => DreamEnd::Done,
                "failed" if row.is_away => DreamEnd::Away,
                "failed" => DreamEnd::Failed,
                _ if row.is_refused => DreamEnd::Refused,
                _ => DreamEnd::Nothing,
            },
            backend: row.backend,
            tokens: row.tokens,
            created_at: row.created_at,
            wrote: wrote.remove(&row.id).unwrap_or_default(),
        });
        Ok(dreams.collect())
    }

    /// Those that are open, the kept ones first, and then what was dropped not long ago, the newest first.
    pub(crate) async fn forecasts_with_checks(&self, now: OffsetDateTime) -> Result<Vec<ForecastRow>, Error> {
        let since = now - Duration::days(i64::from(FORECAST_DAYS));
        Ok(sqlx::query_as!(
            ForecastRow,
            r#"WITH told(id) AS (
                 SELECT id FROM forecasts INDEXED BY forecasts_open WHERE state <> 'dropped'
                 UNION ALL SELECT id FROM forecasts INDEXED BY forecasts_dropped
                 WHERE dropped_at IS NOT NULL AND julianday(dropped_at) >= julianday(?))
               SELECT f.id AS "id!", f.text, f.state AS "state: ForecastState", f.certainty,
                      f.created_at AS "created_at: OffsetDateTime",
                      (SELECT COUNT(*) FROM forecast_days WHERE forecast_id = f.id) AS "days!: u32",
                      (SELECT COALESCE(SUM(hit), 0) FROM forecast_days WHERE forecast_id = f.id) AS "hits!: u32",
                      (SELECT COALESCE(SUM(others), 0) FROM forecast_days WHERE forecast_id = f.id) AS "others!: u32",
                      (SELECT COALESCE(SUM(others_hit), 0) FROM forecast_days WHERE forecast_id = f.id) AS "others_hit!: u32",
                      (SELECT MAX(change_id) FROM changed WHERE kind = 'forecast' AND item = f.id) AS "change: i64"
               FROM told t CROSS JOIN forecasts f ON f.id = t.id
               ORDER BY instr('kept checking dropped', f.state), f.id DESC"#,
            since
        )
        .fetch_all(&self.pool)
        .await?)
    }
}
