//! What became of what dreams have written, and the recipes that are replaced by that.

use std::collections::{BTreeSet, HashSet};

use jiff::civil::Date;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::acts::{self, Loop, NewAct};
use super::changes::{Changed, Kind, What};
use super::dreams::RecipeState;
use super::overview::Went;
use super::{Store, lineage, memories};
use crate::dream::PhaseName;
use crate::dream::recipes::{Recipe, RecipeSettings};
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::evolution::odds::Counts;
use crate::evolution::rules::{
    Act, DREAM_APART, DREAM_OPEN, DREAM_UNUSABLE, DREAM_UNUSED, Weakest, dream_mean, is_unusable, weakest,
};

/// In seconds.
const APART: i64 = DREAM_APART * 3600;

/// So long after a run what the owner writes next can still change how it went.
const SETTLES: Duration = Duration::DAY;

/// A recipe whose place another one is to have.
#[derive(Debug, Clone)]
pub(crate) struct Replacing {
    pub(crate) phase: PhaseName,
    pub(crate) gone: i64,
    /// The new one is a changed copy of it.
    pub(crate) best: Recipe,
    /// All that the phase has ever had.
    pub(crate) had: Vec<Had>,
    pub(crate) measured: Value,
}

#[derive(Debug, Clone)]
pub(crate) struct Had {
    pub(crate) settings: RecipeSettings,
    pub(crate) prompt: String,
    pub(crate) is_in_use: bool,
}

/// A recipe with what counts of its results.
struct Counted {
    recipe: Recipe,
    counts: Counts,
}

impl Store {
    /// Notes of what dreams have written whether it was of use, once for each, as soon as that is known. False if nothing new
    /// is known.
    ///
    /// A memory was of use if two runs that ended at least `DREAM_APART` hours apart relied on it and went well: a judge can
    /// be wrong about one, and about the next one for the same reason. It was of none if it was taken out of use, or if nothing good has used it for so many days; then it is retired too. A prediction
    /// was of use if it is kept.
    ///
    /// Two things can still change that: one that was of no use can turn out to be, if the owner has brought it back, and it
    /// is open again once one of the two runs is taken back.
    pub(crate) async fn judge_dreams(&self, now: OffsetDateTime, timezone: &str) -> Result<bool, Error> {
        let (at, settled) = (now.to_offset(UtcOffset::UTC), now - SETTLES);
        let mut tx = self.write().await?;
        let forecasts = sqlx::query!(
            "UPDATE dreamt INDEXED BY dreamt_open SET judged_at = ?, useful = (SELECT state = 'kept' FROM forecasts WHERE id = item)
             WHERE judged_at IS NULL AND kind = 'forecast'
               AND (SELECT state <> 'checking' FROM forecasts WHERE id = item)",
            at
        );
        let mut judged = forecasts.execute(&mut *tx).await?.rows_affected();
        let open_again = sqlx::query!(
            "UPDATE dreamt INDEXED BY dreamt_proved SET judged_at = NULL, useful = NULL, run_id = NULL, other_run_id = NULL
             WHERE run_id IS NOT NULL AND EXISTS (SELECT 1 FROM unlearned_runs u WHERE u.run_id = dreamt.run_id)"
        );
        judged += open_again.execute(&mut *tx).await?.rows_affected();
        let open_again_too = sqlx::query!(
            "UPDATE dreamt INDEXED BY dreamt_proved_too
             SET judged_at = NULL, useful = NULL, run_id = NULL, other_run_id = NULL
             WHERE other_run_id IS NOT NULL
               AND EXISTS (SELECT 1 FROM unlearned_runs u WHERE u.run_id = dreamt.other_run_id)"
        );
        judged += open_again_too.execute(&mut *tx).await?.rows_affected();
        let used = sqlx::query!(
            "UPDATE dreamt INDEXED BY dreamt_open SET judged_at = ?1, useful = 1, run_id = (
               SELECT run_id FROM (SELECT MIN(unixepoch(ended_at)), run_id FROM good_uses WHERE memory = dreamt.item AND julianday(ended_at) <= julianday(?2))),
             other_run_id = (
               SELECT run_id FROM (SELECT MAX(unixepoch(ended_at)), run_id FROM good_uses WHERE memory = dreamt.item AND julianday(ended_at) <= julianday(?2)))
             WHERE judged_at IS NULL AND kind = 'memory'
               AND (SELECT MAX(unixepoch(ended_at)) - MIN(unixepoch(ended_at)) >= ?3 FROM good_uses
                    WHERE memory = dreamt.item AND julianday(ended_at) <= julianday(?2))",
            at,
            settled,
            APART
        );
        judged += used.execute(&mut *tx).await?.rows_affected();
        let brought_back = sqlx::query!(
            "UPDATE dreamt INDEXED BY dreamt_useless SET judged_at = ?1, useful = 1, run_id = (
               SELECT run_id FROM (SELECT MIN(unixepoch(ended_at)), run_id FROM good_uses WHERE memory = dreamt.item AND julianday(ended_at) <= julianday(?2))),
             other_run_id = (
               SELECT run_id FROM (SELECT MAX(unixepoch(ended_at)), run_id FROM good_uses WHERE memory = dreamt.item AND julianday(ended_at) <= julianday(?2)))
             WHERE judged_at IS NOT NULL AND useful IS NOT 1 AND kind = 'memory'
               AND EXISTS (SELECT 1 FROM memories WHERE id = dreamt.item AND state = 'active')
               AND (SELECT MAX(unixepoch(ended_at)) - MIN(unixepoch(ended_at)) >= ?3 FROM good_uses
                    WHERE memory = dreamt.item AND julianday(ended_at) <= julianday(?2))",
            at,
            settled,
            APART
        );
        judged += brought_back.execute(&mut *tx).await?.rows_affected();
        judged += judge_gone(&mut tx, at).await?;
        let is_something = judged > 0 || retire_unused(&mut tx, now, timezone).await?;
        if is_something {
            tx.commit().await?;
        }
        Ok(is_something)
    }

    /// By which it is seen whether there can be something new to go by: the newest dream, and how much was judged.
    pub(crate) async fn dreams_so_far(&self) -> Result<(i64, i64), Error> {
        let row = sqlx::query!(
            r#"SELECT (SELECT COALESCE(MAX(id), 0) FROM dreams) AS "newest!: i64",
                      (SELECT COUNT(*) FROM dreamt WHERE judged_at IS NOT NULL) AS "judged!: i64""#
        );
        let row = row.fetch_one(&self.pool).await?;
        Ok((row.newest, row.judged))
    }

    /// The next recipe of one of these phases that is to be replaced.
    pub(crate) async fn next_replacing(
        &self,
        phases: &[PhaseName],
        now: OffsetDateTime,
    ) -> Result<Option<Replacing>, Error> {
        let mut tx = self.pool.begin().await?;
        for phase in phases {
            if let Some(found) = replacing(&mut tx, *phase, now).await? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Puts a new recipe in the place of the one that goes. False if one of the two is no longer in use.
    pub(crate) async fn replace_recipe(
        &self,
        Replacing { phase, gone, best, mut measured, .. }: Replacing,
        (settings, prompt, why): (RecipeSettings, &str, &str),
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        let (at, settings) = (now.to_offset(UtcOffset::UTC), Json(settings));
        let mut tx = self.write().await?;
        let in_use = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: i64" FROM recipes WHERE id IN (?, ?) AND state = 'active'"#,
            gone,
            best.id
        );
        if in_use.fetch_one(&mut *tx).await? != 2 {
            return Ok(false);
        }
        let new = sqlx::query!(
            "INSERT INTO recipes (phase, settings, prompt, parent, state, why, created_at)
             VALUES (?, ?, ?, ?, 'active', ?, ?)",
            phase,
            settings,
            prompt,
            best.id,
            why,
            at
        );
        let new = new.execute(&mut *tx).await?.last_insert_rowid();
        let [active, replaced] = [RecipeState::Active, RecipeState::Replaced].map(|state| json!({"state": state}));
        let items = [
            Changed { kind: Kind::Recipe, item: gone, before: Some(active.clone()), after: replaced },
            Changed { kind: Kind::Recipe, item: new, before: None, after: active },
        ];
        measured["phase"] = json!(phase);
        measured["gone"] = gone.into();
        measured["best"] = best.id.into();
        let act = NewAct { of: Loop::Dreams, item: Some(new), act: Act::Replace, measured: &measured };
        acts::save(&mut tx, act, Some((What::Added, &items)), now).await?;
        tx.commit().await?;
        tracing::info!(gone, new, why, "a recipe for dreams is replaced");
        Ok(true)
    }

    /// Of what dreams have written and what was judged since then, how much was of use.
    pub(crate) async fn useful_dreams(&self, since: OffsetDateTime) -> Result<Went, Error> {
        Ok(sqlx::query_as!(
            Went,
            r#"SELECT COUNT(*) AS "all!: u32", COALESCE(SUM(useful), 0) AS "well!: u32"
               FROM judged_dreamt WHERE julianday(judged_at) >= julianday(?)"#,
            since
        )
        .fetch_one(&self.pool)
        .await?)
    }
}

async fn judge(db: &mut SqliteConnection, memory: i64, useful: Option<bool>, at: OffsetDateTime) -> Result<(), Error> {
    sqlx::query!("UPDATE dreamt SET useful = ?, judged_at = ? WHERE kind = 'memory' AND item = ?", useful, at, memory)
        .execute(db)
        .await?;
    Ok(())
}

/// Those that were taken out of use, or that something contradicts. One that went with what it was made from says nothing
/// about its recipe. Nor does one that has become part of another memory, or that the owner has edited; that stays open,
/// because undoing it brings the dream back.
async fn judge_gone(db: &mut SqliteConnection, at: OffsetDateTime) -> Result<u64, Error> {
    let gone = sqlx::query_scalar!(
        r#"SELECT m.id AS "id!" FROM dreamt w INDEXED BY dreamt_open CROSS JOIN memories m ON m.id = w.item
           WHERE w.judged_at IS NULL AND w.kind = 'memory'
             AND (m.state IN ('deleted','rejected') OR m.state = 'replaced' AND (
               SELECT contradiction FROM changes
               WHERE id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = m.id)))
             -- It is not settled yet how that went.
             AND (SELECT MAX(unixepoch(ended_at)) - MIN(unixepoch(ended_at)) >= ?
                  FROM good_uses WHERE memory = m.id) IS NOT 1"#,
        APART
    );
    let gone = gone.fetch_all(&mut *db).await?;
    if gone.is_empty() {
        return Ok(0);
    }
    let lost: HashSet<i64> = lineage::lost_their_source(db, &gone, &[]).await?.into_iter().collect();
    for memory in &gone {
        judge(db, *memory, (!lost.contains(memory)).then_some(false), at).await?;
    }
    Ok(gone.len() as u64)
}

/// Retires the next dream that nothing good has relied on for so many days. Only days count on which that could have been
/// otherwise: a judge whose word counts was asked about the memories of a run, and Kuang has dreamt in the night before.
async fn retire_unused(db: &mut SqliteConnection, now: OffsetDateTime, timezone: &str) -> Result<bool, Error> {
    let shortest = now - Duration::days(i64::from(DREAM_UNUSED));
    // All of these times are saved in the same form, so the greatest text is the latest day.
    let open = sqlx::query!(
        r#"SELECT m.id AS "id!", MAX(m.created_at,
                    COALESCE((SELECT MAX(h.created_at) FROM changed c CROSS JOIN changes h ON h.id = c.change_id
                              WHERE c.kind = 'memory' AND c.item = m.id), ''),
                    COALESCE((SELECT MAX(ended_at) FROM good_uses WHERE memory = m.id), '')) AS "since!: OffsetDateTime"
           FROM dreamt w INDEXED BY dreamt_open CROSS JOIN memories m ON m.id = w.item
           WHERE w.judged_at IS NULL AND w.kind = 'memory' AND m.state = 'active' AND NOT m.stated
             -- That one only waits for what the owner writes next.
             AND (SELECT MAX(unixepoch(ended_at)) - MIN(unixepoch(ended_at)) >= ?
                  FROM good_uses WHERE memory = m.id) IS NOT 1"#,
        APART
    );
    let mut open = open.fetch_all(&mut *db).await?;
    open.retain(|row| row.since <= shortest);
    let Some(first) = open.iter().map(|row| row.since).min() else { return Ok(false) };
    let days = days_of_use(db, first, timezone).await?;
    let is_unused = |since: OffsetDateTime| {
        let day = zoned(since, timezone).0.date();
        days.range(day..).filter(|other| **other > day).count() >= DREAM_UNUSED as usize
    };
    let Some(row) = open.into_iter().find(|row| is_unused(row.since)) else { return Ok(false) };
    let Some(gone) = memories::retired(db, row.id).await? else { return Ok(false) };
    let measured = json!({"unused_days": (now - row.since).whole_days()});
    let act = NewAct { of: Loop::Dreams, item: Some(row.id), act: Act::Retire, measured: &measured };
    acts::save(db, act, Some((What::Deleted, &[gone])), now).await?;
    judge(db, row.id, Some(false), now.to_offset(UtcOffset::UTC)).await?;
    tracing::info!(memory = row.id, "a dream that nothing has used is retired");
    Ok(true)
}

/// By the clock of the owner.
async fn days_of_use(
    db: &mut SqliteConnection,
    since: OffsetDateTime,
    timezone: &str,
) -> Result<BTreeSet<Date>, Error> {
    let first = zoned(since, timezone).0.date().to_string();
    let nights = sqlx::query_scalar!(r#"SELECT night AS "night!" FROM dream_nights WHERE night >= ?"#, first);
    let nights: HashSet<String> = nights.fetch_all(&mut *db).await?.into_iter().collect();
    let runs = sqlx::query_scalar!(
        r#"SELECT ended_at AS "at!: OffsetDateTime" FROM runs r INDEXED BY runs_by_end WHERE ended_at IS NOT NULL
             AND julianday(ended_at) >= julianday(?)
             AND EXISTS (SELECT 1 FROM known_effects WHERE run_id = r.id AND kind = 'memory')"#,
        since
    );
    let used: BTreeSet<Date> = runs.fetch_all(db).await?.into_iter().map(|at| zoned(at, timezone).0.date()).collect();
    Ok(used.into_iter().filter(|day| nights.contains(&day.to_string())).collect())
}

async fn replacing(
    db: &mut SqliteConnection,
    phase: PhaseName,
    now: OffsetDateTime,
) -> Result<Option<Replacing>, Error> {
    // What is of use is known sooner than what is of none. So the results of the newest dreams look better than they are, and
    // a recipe that is new would always win. They wait until all from before them are there, but not for ever.
    let since = now - Duration::days(DREAM_OPEN);
    let rows = sqlx::query!(
        r#"WITH open(dream) AS (
             SELECT MIN(w.dream_id) FROM dreamt w INDEXED BY dreamt_open CROSS JOIN dreams d ON d.id = w.dream_id
             CROSS JOIN recipes r ON r.id = d.recipe_id
             WHERE w.judged_at IS NULL AND r.phase = ?1 AND julianday(d.created_at) >= julianday(?2) AND (w.kind <> 'memory'
               OR EXISTS (SELECT 1 FROM memories WHERE id = w.item AND state <> 'replaced')
                 AND NOT EXISTS (SELECT 1 FROM merged_from WHERE memory = w.item)))
           SELECT r.id AS "id!", r.settings AS "settings: Json<RecipeSettings>", r.prompt, r.parent, r.why,
                  r.state AS "state: RecipeState",
                  (SELECT COUNT(*) FROM dreams d CROSS JOIN judged_dreamt w ON w.dream_id = d.id WHERE d.recipe_id = r.id
                     AND w.useful = 1 AND d.id < COALESCE((SELECT dream FROM open), d.id + 1)) AS "useful!: u32",
                  (SELECT COUNT(*) FROM dreams d CROSS JOIN judged_dreamt w ON w.dream_id = d.id WHERE d.recipe_id = r.id
                     AND w.useful = 0 AND d.id < COALESCE((SELECT dream FROM open), d.id + 1)) AS "useless!: u32"
           FROM recipes r WHERE r.phase = ?1 ORDER BY r.id"#,
        phase,
        since
    );
    let (mut in_use, mut had, mut judged) = (Vec::new(), Vec::new(), 0);
    for row in rows.fetch_all(&mut *db).await? {
        judged += row.useful + row.useless;
        let is_in_use = row.state == RecipeState::Active;
        had.push(Had { settings: row.settings.0, prompt: row.prompt.clone(), is_in_use });
        if is_in_use {
            let (id, settings, prompt, parent, why) = (row.id, row.settings.0, row.prompt, row.parent, row.why);
            let recipe = Recipe { id, phase, settings, prompt, parent, why };
            let counts = Counts { good: row.useful.into(), bad: row.useless.into() };
            in_use.push(Counted { recipe, counts });
        }
    }
    // Also of one that was undone: what has led to it does not lead to another one. Unusable answers say nothing about results,
    // so these still count after them.
    let last = sqlx::query_scalar!(
        r#"SELECT COALESCE(MAX(measured ->> 'judged'), 0) AS "judged!: u32" FROM acts
           WHERE loop = 'dreams' AND act = 'replace' AND measured ->> 'unusable' IS NULL AND item IN (SELECT id FROM recipes WHERE phase = ?)"#,
        phase
    );
    let last = last.fetch_one(&mut *db).await?;
    let counts: Vec<Counts> = in_use.iter().map(|of| of.counts).collect();
    let found = match without_answers(db, phase, &in_use).await? {
        Some((place, best)) => Some((Weakest { place, best, certainty: 1.0 }, true)),
        None => weakest(&counts, judged.saturating_sub(last)).map(|found| (found, false)),
    };
    let Some((Weakest { place, best, certainty }, for_answers)) = found else { return Ok(None) };
    let gone = in_use[place].recipe.id;
    let newest = sqlx::query_scalar!(
        r#"SELECT COALESCE(MAX(id), 0) AS "id!: i64" FROM dreams INDEXED BY dreams_answered
           WHERE recipe_id = ? AND NOT is_away"#,
        gone
    );
    let of = |place: usize| (counts[place].good, counts[place].bad);
    let ((good, bad), (best_good, best_bad)) = (of(place), of(best));
    let mut measured = json!({
        "judged": judged, "good": good, "bad": bad, "best_good": best_good, "best_bad": best_bad,
        "last_dream": newest.fetch_one(&mut *db).await?,
    });
    if for_answers {
        measured["unusable"] = DREAM_UNUSABLE.into();
    } else {
        measured["certainty"] = certainty.into();
    }
    let best = in_use.swap_remove(best).recipe;
    Ok(Some(Replacing { phase, gone, best, had, measured }))
}

/// The place of a recipe that writes only what cannot be used, and that of the best among the others that wrote something
/// else in that time. Also if it is the best itself: it would have most of the requests, and nothing would come of the phase.
/// Not if so many answers in a row could come from the others too: then it is the memories or the model, and not the recipe.
async fn without_answers(
    db: &mut SqliteConnection,
    phase: PhaseName,
    in_use: &[Counted],
) -> Result<Option<(usize, usize)>, Error> {
    for (place, Counted { recipe, .. }) in in_use.iter().enumerate() {
        let last = sqlx::query!(
            r#"SELECT COUNT(*) AS "unusable!: u32", COALESCE(MIN(id), 0) AS "first!: i64"
               FROM dreams INDEXED BY dreams_answered
               WHERE recipe_id = ?1 AND NOT is_away AND (status <> 'nothing' OR is_refused) AND id > MAX(
                 (SELECT COALESCE(MAX(measured ->> 'last_dream'), 0) FROM acts
                  WHERE loop = 'dreams' AND act = 'replace' AND measured ->> 'gone' = ?1),
                 (SELECT COALESCE(MAX(id), 0) FROM dreams WHERE recipe_id = ?1 AND status = 'done'))"#,
            recipe.id
        );
        let last = last.fetch_one(&mut *db).await?;
        if last.unusable < DREAM_UNUSABLE {
            continue;
        }
        let others = sqlx::query!(
            r#"SELECT r.id AS "id!", SUM(d.status = 'done') AS "done!: u32", SUM(d.status <> 'done') AS "unfit!: u32"
               FROM recipes r CROSS JOIN dreams d INDEXED BY dreams_answered ON d.recipe_id = r.id
               WHERE r.phase = ? AND r.id <> ? AND NOT d.is_away AND (d.status <> 'nothing' OR d.is_refused) AND d.id > ?
               GROUP BY r.id"#,
            phase,
            recipe.id,
            last.first
        );
        let others = others.fetch_all(&mut *db).await?;
        let count = |of: fn(u32, u32) -> u32| others.iter().map(|row| f64::from(of(row.done, row.unfit))).sum();
        let of_others = Counts { good: count(|done, _| done), bad: count(|_, unfit| unfit) };
        if !is_unusable(last.unusable, of_others) {
            continue;
        }
        let wrote = |of: &Counted| others.iter().any(|row| row.id == of.recipe.id && row.done > 0);
        let wrote = in_use.iter().enumerate().filter(|(other, of)| *other != place && wrote(of));
        // The first one of those that are equal.
        let best = wrote.rev().max_by(|(_, a), (_, b)| dream_mean(a.counts).total_cmp(&dream_mean(b.counts)));
        if let Some((best, _)) = best {
            return Ok(Some((place, best)));
        }
    }
    Ok(None)
}
