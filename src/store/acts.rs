//! What loops do by themselves, each with what it has measured, and what is still to be weighed.

use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::changes::{Changed, NewChange, What, record};
use crate::error::Error;
use crate::evolution::rules::Act;

/// A loop, by the name that its rows have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub(crate) enum Loop {
    Memories,
    /// Where memories come from.
    Sources,
    Tasks,
    Skills,
    Judges,
    /// Recipes, and what dreams have written.
    Dreams,
}

pub(super) struct NewAct<'a> {
    pub(super) of: Loop,
    /// Nothing if it is about no row.
    pub(super) item: Option<i64>,
    pub(super) act: Act,
    /// The counts, the line and the certainty.
    pub(super) measured: &'a Value,
}

/// Saves the act, and with it what it changes, in the transaction of the caller. All that a loop does goes through here.
/// Nothing in place of a change is an act that the log of changes has no row for.
pub(super) async fn save(
    db: &mut SqliteConnection,
    NewAct { of, item, act, measured }: NewAct<'_>,
    change: Option<(What, &[Changed])>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let change = match change {
        Some((what, items)) => Some(record(db, NewChange::by_regulator(what, now), items).await?),
        None => None,
    };
    save_changed(db, NewAct { of, item, act, measured }, change, now).await
}

/// As [`save`], if the change is in the log already.
pub(super) async fn save_changed(
    db: &mut SqliteConnection,
    NewAct { of, item, act, measured }: NewAct<'_>,
    change: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let (measured, now) = (Json(measured), now.to_offset(UtcOffset::UTC));
    sqlx::query!(
        "INSERT INTO acts (loop, item, act, measured, change_id, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        of,
        item,
        act,
        measured,
        change,
        now
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn next_to_weigh(db: &mut SqliteConnection, of: Loop) -> Result<Option<i64>, Error> {
    let next = sqlx::query_scalar!("SELECT item FROM to_weigh WHERE loop = ? ORDER BY item LIMIT 1", of);
    Ok(next.fetch_optional(db).await?)
}

/// To be called in the transaction that has read what is weighed, so that nothing new is lost.
pub(super) async fn weighed(db: &mut SqliteConnection, of: Loop, item: i64) -> Result<(), Error> {
    sqlx::query!("DELETE FROM to_weigh WHERE loop = ? AND item = ?", of, item).execute(db).await?;
    Ok(())
}
