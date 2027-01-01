//! Recipes, how far the dreaming of a night has come, and what dreams have written. Dreams have no runs, so nothing that
//! counts runs ever sees one.

use std::collections::{BTreeMap, HashSet};

use jiff::civil::Date;
use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::changes::{Changed, Kind, NewChange, Source, What, record};
use super::memories::{self, Added, NewMemory};
use super::{Store, Usage, shown};
use crate::dream::recipes::{FIRST, Known, Recipe, RecipeSettings, Recipes};
use crate::dream::{Form, PhaseName, Written};
use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum RecipeState {
    Active,
    Replaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ForecastState {
    Checking,
    Kept,
    Dropped,
}

/// In characters. A dream is made from up to twelve memories, which have to fit a small model together.
const LONGEST: i64 = 500;

/// The request of a dream.
#[derive(Clone, Copy)]
pub(crate) struct DreamOf<'a> {
    pub night: &'a str,
    pub recipe: i64,
    /// The memories that the model was given.
    pub material: &'a [i64],
}

/// A memory that a dream can be made from.
#[derive(Debug, Clone)]
pub(crate) struct Dreamable {
    pub(crate) id: i64,
    pub(crate) content: String,
    pub(crate) is_dream: bool,
    /// It is from outside, and nothing has cleared it.
    pub(crate) is_marked: bool,
}

/// Saved as JSON in the log, so a change of its form needs a migration.
#[derive(Serialize, Deserialize)]
struct Standing<S> {
    state: S,
}

/// How far the dreaming of a night has come.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DreamNight {
    /// The recipes in their order. Nothing if they are still to be drawn.
    pub(crate) drawn: Option<Vec<i64>>,
    /// Of the next one.
    pub(crate) place: usize,
    /// That one was asked about already, and nothing is known of what came of it.
    pub(crate) asked: bool,
    /// So far, with those that failed or were given up.
    pub(crate) requests: u32,
    /// How often in a row no model was there.
    pub(crate) away: u32,
    /// Why there were fewer dreams than there could have been.
    pub(crate) why: Option<String>,
}

impl Store {
    /// Gives each phase that never had a recipe those that it begins with.
    pub async fn add_first_recipes(&self, now: OffsetDateTime) -> Result<(), Error> {
        let now = now.to_offset(UtcOffset::UTC);
        let mut tx = self.write().await?;
        let there = sqlx::query_scalar!(r#"SELECT DISTINCT phase AS "phase: PhaseName" FROM recipes"#);
        let there = there.fetch_all(&mut *tx).await?;
        for (phase, settings, why) in FIRST.iter().filter(|(phase, ..)| !there.contains(phase)) {
            let settings = Json(settings);
            sqlx::query!(
                "INSERT INTO recipes (phase, settings, prompt, state, why, created_at) VALUES (?, ?, '', 'active', ?, ?)",
                phase,
                settings,
                why,
                now
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// What is known of those in use of these phases, for a night with so many requests.
    pub async fn recipes(&self, phases: &[PhaseName], requests: u32) -> Result<Recipes, Error> {
        let phases = Json(phases);
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query!(
            r#"SELECT r.id AS "id!", r.phase AS "phase: PhaseName", r.settings AS "settings: Json<RecipeSettings>", r.prompt,
                      r.parent, r.why,
                      (SELECT COUNT(*) FROM dreams d JOIN dreamt w ON w.dream_id = d.id
                       WHERE d.recipe_id = r.id AND w.useful = 1) AS "useful!: u32",
                      (SELECT COUNT(*) FROM dreams d JOIN dreamt w ON w.dream_id = d.id
                       WHERE d.recipe_id = r.id AND w.useful = 0) AS "useless!: u32"
               FROM recipes r
               WHERE r.state = 'active' AND r.phase IN (SELECT value FROM json_each(?)) ORDER BY r.id"#,
            phases
        )
        .fetch_all(&mut *tx)
        .await?;
        let nights = sqlx::query!(
            r#"SELECT r.phase AS "phase!: PhaseName", MAX(d.night) AS "night!: String"
               FROM recipes r JOIN dreams d ON d.recipe_id = r.id GROUP BY r.phase"#
        );
        let mut last = BTreeMap::new();
        for row in nights.fetch_all(&mut *tx).await? {
            last.insert(row.phase, row.night.parse::<Date>().map_err(|_| Error::Impossible)?);
        }
        let known = rows.into_iter().map(|row| Known {
            recipe: Recipe {
                id: row.id,
                phase: row.phase,
                settings: row.settings.0,
                prompt: row.prompt,
                parent: row.parent,
                why: row.why,
            },
            useful: row.useful,
            useless: row.useless,
        });
        Ok(Recipes { requests, known: known.collect(), last })
    }

    pub(crate) async fn recipe_in_use(&self, id: i64) -> Result<Option<Recipe>, Error> {
        let row = sqlx::query!(
            r#"SELECT id AS "id!", phase AS "phase: PhaseName", settings AS "settings: Json<RecipeSettings>", prompt, parent, why
               FROM recipes WHERE id = ? AND state = 'active'"#,
            id
        );
        Ok(row.fetch_optional(&self.pool).await?.map(|row| Recipe {
            id: row.id,
            phase: row.phase,
            settings: row.settings.0,
            prompt: row.prompt,
            parent: row.parent,
            why: row.why,
        }))
    }

    /// The phase of a recipe and why there is that, for the log.
    pub(crate) async fn recipe_in_log(&self, id: i64) -> Result<(PhaseName, String), Error> {
        let row = sqlx::query!(r#"SELECT phase AS "phase: PhaseName", why FROM recipes WHERE id = ?"#, id);
        let row = row.fetch_one(&self.pool).await?;
        Ok((row.phase, row.why))
    }

    pub(crate) async fn forecast_text(&self, id: i64) -> Result<String, Error> {
        Ok(sqlx::query_scalar!("SELECT text FROM forecasts WHERE id = ?", id).fetch_one(&self.pool).await?)
    }

    pub(crate) async fn dream_night(&self, night: &str) -> Result<DreamNight, Error> {
        let row = sqlx::query!(
            r#"SELECT drawn AS "drawn: Json<Vec<i64>>", place, asked AS "asked: bool", requests AS "requests: u32",
                      away AS "away: u32", why
               FROM dream_nights WHERE night = ?"#,
            night
        );
        let Some(row) = row.fetch_optional(&self.pool).await? else { return Ok(DreamNight::default()) };
        Ok(DreamNight {
            drawn: row.drawn.map(|drawn| drawn.0),
            place: usize::try_from(row.place).map_err(|_| Error::Impossible)?,
            asked: row.asked,
            requests: row.requests,
            away: row.away,
            why: row.why,
        })
    }

    pub(crate) async fn draw_dreams(&self, night: &str, recipes: &[i64]) -> Result<(), Error> {
        let recipes = Json(recipes);
        sqlx::query!(
            "INSERT INTO dream_nights (night, drawn) VALUES (?, ?)
             ON CONFLICT (night) DO UPDATE SET drawn = excluded.drawn, place = 0, asked = 0",
            night,
            recipes
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Has the night draw anew for the requests that are left, and try again if no model was there.
    pub(crate) async fn dream_again(&self, night: &str) -> Result<(), Error> {
        let sql = sqlx::query!(
            "UPDATE dream_nights SET drawn = NULL, place = 0, asked = 0, away = 0, why = NULL WHERE night = ?",
            night
        );
        sql.execute(&self.pool).await?;
        Ok(())
    }

    /// To be called before a model is asked, so that what comes of it costs the night its request also after a kill.
    pub(crate) async fn begin_dream(&self, night: &str) -> Result<(), Error> {
        let sql = sqlx::query!("UPDATE dream_nights SET requests = requests + 1, asked = 1 WHERE night = ?", night);
        sql.execute(&self.pool).await?;
        Ok(())
    }

    /// Goes on with the next recipe without a request. The same reason is kept once.
    pub(crate) async fn pass_dream(&self, night: &str, why: Option<&str>) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE dream_nights SET place = place + 1, asked = 0,
                    why = CASE WHEN ?1 IS NULL OR instr(COALESCE(why, ''), ?1) THEN why ELSE COALESCE(why || ' ', '') || ?1 END
             WHERE night = ?2",
            why,
            night
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// No model was there, which was found out before the request. Gives how often in a row that was so.
    pub(crate) async fn miss_dream(&self, night: &str) -> Result<u32, Error> {
        let away = sqlx::query_scalar!(
            r#"UPDATE dream_nights SET away = away + 1 WHERE night = ? RETURNING away AS "away!: u32""#,
            night
        );
        Ok(away.fetch_one(&self.pool).await?)
    }

    /// What a dream can be made from. Dreams are only among them if they were of use, or guesses would be made of guesses.
    pub(crate) async fn dreamable(&self) -> Result<Vec<Dreamable>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", content, outside AS "outside: bool", source = 'dream' AS "is_dream!: bool" FROM memories m
               WHERE state = 'active' AND LENGTH(content) <= ?
                 AND (source <> 'dream' OR EXISTS (SELECT 1 FROM dreamt WHERE kind = 'memory' AND item = m.id AND useful = 1))
               ORDER BY id"#,
            LONGEST
        );
        let rows = rows.fetch_all(&self.pool).await?;
        let outside: Vec<i64> = rows.iter().filter(|row| row.outside).map(|row| row.id).collect();
        let marked: HashSet<i64> = self.uncleared_among(&outside).await?.into_iter().map(|(id, _)| id).collect();
        let of = rows.into_iter().map(|row| Dreamable {
            id: row.id,
            content: row.content,
            is_dream: row.is_dream,
            is_marked: marked.contains(&row.id),
        });
        Ok(of.collect())
    }

    /// How many dreams this recipe has had in this night.
    pub(crate) async fn dreams_by(&self, recipe: i64, night: &str) -> Result<i64, Error> {
        let count = sqlx::query_scalar!("SELECT COUNT(*) FROM dreams WHERE recipe_id = ? AND night = ?", recipe, night);
        Ok(count.fetch_one(&self.pool).await?)
    }

    /// What this phase has dreamt about in the nights after this one, whether anything came of it or not.
    pub(crate) async fn dreamt_from_since(&self, phase: PhaseName, night: &str) -> Result<HashSet<i64>, Error> {
        let memories = sqlx::query_scalar!(
            r#"SELECT DISTINCT f.memory_id AS "memory!" FROM dreams d JOIN recipes r ON r.id = d.recipe_id
               JOIN dreamt_from f ON f.dream_id = d.id WHERE d.night > ? AND r.phase = ?"#,
            night,
            phase
        );
        Ok(memories.fetch_all(&self.pool).await?.into_iter().collect())
    }

    /// What all memories say, whatever their state is: one that the owner has deleted is not to be dreamt again either.
    pub(crate) async fn known_texts(&self) -> Result<Vec<String>, Error> {
        let texts = sqlx::query_scalar!("SELECT content FROM memories WHERE purged_at IS NULL").fetch_all(&self.pool);
        Ok(texts.await?)
    }

    /// Notes a request without an answer, and gives how often in a row no model was there. If one was, the next recipe has
    /// its turn, because it may be the text that it cannot take. What it was made from is noted then too.
    pub(crate) async fn fail_dream(
        &self,
        of: DreamOf<'_>,
        backend: Option<&str>,
        is_away: bool,
        now: OffsetDateTime,
    ) -> Result<u32, Error> {
        let DreamOf { night, recipe, material } = of;
        let now = now.to_offset(UtcOffset::UTC);
        let mut tx = self.write().await?;
        let dream = sqlx::query!(
            "INSERT INTO dreams (recipe_id, night, status, backend, created_at) VALUES (?, ?, 'failed', ?, ?)",
            recipe,
            night,
            backend,
            now
        )
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        if !is_away {
            note_sources(&mut tx, dream, material).await?;
        }
        let away = sqlx::query_scalar!(
            r#"UPDATE dream_nights SET asked = 0, place = place + NOT ?1, away = CASE WHEN ?1 THEN away + 1 ELSE 0 END
               WHERE night = ?2 RETURNING away AS "away!: u32""#,
            is_away,
            night
        );
        let away = away.fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(away)
    }

    /// Saves a dream with all that it has written, and gives how much that was. What is known already is left out, and so is
    /// what was made from a memory that was taken out of use meanwhile. If nothing is left, all of the `material` is noted as
    /// what it was made from, so that it is known what was looked at in vain.
    pub(crate) async fn save_dream(
        &self,
        of: DreamOf<'_>,
        backend: &str,
        usage: Usage,
        written: &[Written],
        now: OffsetDateTime,
    ) -> Result<u32, Error> {
        let DreamOf { night, recipe, material } = of;
        let (at, tokens) = (now.to_offset(UtcOffset::UTC), i64::from(usage.input) + i64::from(usage.output));
        let mut tx = self.write().await?;
        let dream = sqlx::query!(
            "INSERT INTO dreams (recipe_id, night, status, backend, tokens, created_at) VALUES (?, ?, 'nothing', ?, ?, ?)",
            recipe,
            night,
            backend,
            tokens,
            at
        )
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        let mut saved = 0;
        for written in written {
            let (kind, item) = match written {
                Written::Memory { text, from, outside } => {
                    let Some(memory) = add_memory(&mut tx, text, from, *outside, now).await? else { continue };
                    note_sources(&mut tx, dream, from).await?;
                    ("memory", memory)
                }
                Written::Forecast(form) => ("forecast", add_forecast(&mut tx, form, now).await?),
            };
            sqlx::query!("INSERT INTO dreamt (dream_id, kind, item) VALUES (?, ?, ?)", dream, kind, item)
                .execute(&mut *tx)
                .await?;
            saved += 1;
        }
        if saved > 0 {
            sqlx::query!("UPDATE dreams SET status = 'done' WHERE id = ?", dream).execute(&mut *tx).await?;
        } else {
            note_sources(&mut tx, dream, material).await?;
        }
        sqlx::query!("UPDATE dream_nights SET place = place + 1, asked = 0, away = 0 WHERE night = ?", night)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // For its vector, and to compare it.
        self.nudge_librarian();
        Ok(saved)
    }
}

async fn note_sources(db: &mut SqliteConnection, dream: i64, memories: &[i64]) -> Result<(), Error> {
    let memories = Json(memories);
    sqlx::query!(
        "INSERT OR IGNORE INTO dreamt_from (dream_id, memory_id) SELECT ?, value FROM json_each(?)",
        dream,
        memories
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn add_memory(
    db: &mut SqliteConnection,
    text: &str,
    from: &[i64],
    outside: bool,
    now: OffsetDateTime,
) -> Result<Option<i64>, Error> {
    let ids = Json(from);
    let gone = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM json_each(?) f
                          WHERE NOT EXISTS (SELECT 1 FROM memories WHERE id = f.value AND state = 'active')) AS "gone!: bool""#,
        ids
    );
    if gone.fetch_one(&mut *db).await? {
        return Ok(None);
    }
    let new = NewMemory {
        content: text.to_owned(),
        source: Source::Dream,
        stated: false,
        outside: outside || !shown::uncleared_among(db, from).await?.is_empty(),
        quote: None,
        asked: None,
    };
    Ok(match memories::add(db, Source::Dream, new, None, None, now).await? {
        Added::New(memory) => Some(memory.id),
        Added::Known(_) => None,
    })
}

async fn add_forecast(db: &mut SqliteConnection, form: &Form, now: OffsetDateTime) -> Result<i64, Error> {
    let (json, at) = (Json(form), now.to_offset(UtcOffset::UTC));
    let sql = sqlx::query!(
        "INSERT INTO forecasts (form, text, state, created_at) VALUES (?, ?, 'checking', ?)",
        json,
        form.text,
        at
    );
    let item = sql.execute(&mut *db).await?.last_insert_rowid();
    let change = NewChange { what: What::Added, by: Source::Dream, run: None, undoes: None, now };
    let after = json!({"state": ForecastState::Checking});
    record(db, change, &[Changed { kind: Kind::Forecast, item, before: None, after }]).await?;
    Ok(item)
}

fn read<S: for<'de> Deserialize<'de>>(standing: &Value) -> Result<S, Error> {
    Ok(Standing::deserialize(standing).map_err(OcError::internal)?.state)
}

pub(super) async fn recipe_standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    let state = sqlx::query_scalar!(r#"SELECT state AS "state: RecipeState" FROM recipes WHERE id = ?"#, id);
    Ok(state.fetch_optional(db).await?.map(|state| json!({"state": state})))
}

/// Only for `record`.
pub(super) async fn set_recipe_standing(db: &mut SqliteConnection, id: i64, standing: &Value) -> Result<(), Error> {
    let state: RecipeState = read(standing)?;
    sqlx::query!("UPDATE recipes SET state = ? WHERE id = ?", state, id).execute(db).await?;
    Ok(())
}

pub(super) async fn forecast_standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    let state = sqlx::query_scalar!(r#"SELECT state AS "state: ForecastState" FROM forecasts WHERE id = ?"#, id);
    Ok(state.fetch_optional(db).await?.map(|state| json!({"state": state})))
}

/// Only for `record`.
pub(super) async fn set_forecast_standing(db: &mut SqliteConnection, id: i64, standing: &Value) -> Result<(), Error> {
    let state: ForecastState = read(standing)?;
    sqlx::query!("UPDATE forecasts SET state = ? WHERE id = ?", state, id).execute(db).await?;
    Ok(())
}

/// What is left of one whose making is undone.
pub(super) fn taken_back(kind: Kind) -> Value {
    if kind == Kind::Recipe {
        json!({"state": RecipeState::Replaced})
    } else {
        json!({"state": ForecastState::Dropped})
    }
}
