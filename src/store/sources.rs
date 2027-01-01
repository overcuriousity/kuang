//! How strict saving is for each source of memories.

use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::Store;
use super::acts::{self, Loop, NewAct};
use super::changes::{Changed, Kind, Source, What};
use crate::error::Error;
use crate::evolution::odds::{Counts, better};
use crate::evolution::rules::{
    Act, SOURCE_CERTAINTY, SOURCE_DAYS, SOURCE_FEWEST, SOURCE_MOST_STEPS, SOURCE_STEP_REST_DAYS,
};

/// Saved as JSON in the log, so a change of its form needs a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Standing {
    steps: u32,
}

/// A source as a change has left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Strictness {
    pub source: Source,
    pub before: u32,
    pub steps: u32,
}

impl Strictness {
    /// A sentence for the owner.
    pub fn told(self) -> String {
        let Self { source, before, steps } = self;
        let from = match source {
            Source::Harvest => "finished conversations",
            Source::Chat => "chats",
            Source::Worker => "workers",
            _ => "elsewhere",
        };
        let how = if steps > before { "less" } else { "more" };
        let now = match steps {
            0 => "as at first".to_owned(),
            1 => "1 step stricter than at first".to_owned(),
            steps => format!("{steps} steps stricter than at first"),
        };
        format!("It saves {how} from {from} than before: {now}.")
    }
}

/// What is known of a source since its last step, which is all that counts for the next one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Weighed {
    pub(crate) steps: u32,
    /// When the last step was.
    pub(crate) last: Option<OffsetDateTime>,
    pub(crate) with: Counts,
    pub(crate) without: Counts,
}

impl Store {
    /// Only what was saved since the last step counts, because the rest was not saved by the threshold that is to be judged.
    pub(crate) async fn source_since_step(&self, source: Source, now: OffsetDateTime) -> Result<Weighed, Error> {
        let present = sqlx::query!(
            r#"SELECT steps AS "steps: u32", since AS "since: OffsetDateTime" FROM stricter WHERE source = ?"#,
            source
        );
        let present = present.fetch_optional(&self.pool).await?;
        let last = present.as_ref().and_then(|present| present.since);
        let earliest = now - Duration::days(SOURCE_DAYS.into());
        let since = last.map_or(earliest, |last| last.max(earliest));
        let (with, without) = self.withheld_effect(source, since, last).await?;
        Ok(Weighed { steps: present.map_or(0, |present| present.steps), last, with, without })
    }

    /// By how many steps saving from this source is stricter.
    pub(crate) async fn strictness(&self, source: Source) -> Result<u32, Error> {
        let steps = sqlx::query_scalar!(r#"SELECT steps AS "steps: u32" FROM stricter WHERE source = ?"#, source);
        Ok(steps.fetch_optional(&self.pool).await?.unwrap_or(0))
    }

    /// What a change has done to a source.
    pub(crate) async fn strictness_after(&self, changed: &Changed) -> Result<Strictness, Error> {
        let source =
            sqlx::query_scalar!(r#"SELECT source AS "source: Source" FROM stricter WHERE id = ?"#, changed.item);
        let source = source.fetch_one(&self.pool).await?;
        let before = changed.before.as_ref().ok_or(Error::Impossible)?;
        Ok(Strictness { source, before: read(before)?.steps, steps: read(&changed.after)?.steps })
    }

    /// Makes saving from this source one step stricter if runs with something from it do worse than those from which that
    /// was left out, and takes a step back if they do better.
    pub(crate) async fn weigh_source(&self, source: Source, now: OffsetDateTime) -> Result<(), Error> {
        let Weighed { steps, last, with, without } = self.source_since_step(source, now).await?;
        if last.is_some_and(|last| now < last + Duration::days(SOURCE_STEP_REST_DAYS.into())) {
            return Ok(());
        }
        if [with, without].iter().any(|counts| counts.good + counts.bad < f64::from(SOURCE_FEWEST)) {
            return Ok(());
        }
        let (harms, helps) = (better(with, without), better(without, with));
        let (act, after, certainty) = if harms >= SOURCE_CERTAINTY && steps < SOURCE_MOST_STEPS {
            (Act::Stricter, steps + 1, harms)
        } else if helps >= SOURCE_CERTAINTY && steps > 0 {
            (Act::Looser, steps - 1, helps)
        } else {
            return Ok(());
        };
        let measured = json!({
            "source": source, "steps": after, "good": with.good, "bad": with.bad, "good_without": without.good,
            "bad_without": without.bad, "line": SOURCE_CERTAINTY, "certainty": certainty,
        });
        let mut tx = self.write().await?;
        sqlx::query!("INSERT OR IGNORE INTO stricter (source, steps) VALUES (?, 0)", source).execute(&mut *tx).await?;
        let present = sqlx::query!(
            r#"SELECT id AS "id!", steps AS "steps: u32", since AS "since: OffsetDateTime" FROM stricter WHERE source = ?"#,
            source
        );
        let present = present.fetch_one(&mut *tx).await?;
        if (present.steps, present.since) != (steps, last) {
            // The owner has undone a step meanwhile.
            return Ok(());
        }
        let changed =
            Changed { kind: Kind::Source, item: present.id, before: Some(written(steps)?), after: written(after)? };
        let act = NewAct { of: Loop::Sources, item: Some(present.id), act, measured: &measured };
        acts::save(&mut tx, act, Some((What::Edited, &[changed])), now).await?;
        tx.commit().await?;
        tracing::info!(?source, steps = after, "how strict saving from this source is has changed");
        Ok(())
    }
}

fn written(steps: u32) -> Result<Value, Error> {
    serde_json::to_value(Standing { steps }).map_err(|error| OcError::internal(error).into())
}

fn read(standing: &Value) -> Result<Standing, Error> {
    Standing::deserialize(standing).map_err(|error| OcError::internal(error).into())
}

pub(super) async fn standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    let steps = sqlx::query_scalar!(r#"SELECT steps AS "steps: u32" FROM stricter WHERE id = ?"#, id);
    steps.fetch_optional(db).await?.map(written).transpose()
}

/// Only for `record`. What was saved before says nothing about how strict it is from here on, also when the owner has
/// undone a step.
pub(super) async fn set_standing(
    db: &mut SqliteConnection,
    id: i64,
    standing: &Value,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let (Standing { steps }, now) = (read(standing)?, now.to_offset(UtcOffset::UTC));
    sqlx::query!("UPDATE stricter SET steps = ?, since = ? WHERE id = ?", steps, now, id).execute(db).await?;
    Ok(())
}
