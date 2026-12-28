//! The log of what was changed in what Kuang has learned, and undoing it.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

use super::{Store, memories, skills};
use crate::error::Error;

/// Who made something, and who changed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Owner,
    Chat,
    Worker,
    Harvest,
    Merge,
    /// Of skills only.
    Draft,
    Dream,
    Import,
}

impl Source {
    /// Nobody has asked for what it does.
    pub(super) fn is_automatic(self) -> bool {
        match self {
            Self::Owner | Self::Chat | Self::Worker | Self::Import => false,
            Self::Harvest | Self::Merge | Self::Draft | Self::Dream => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// Also when the owner has said what was known already, which makes that stated.
    Added,
    Edited,
    Merged,
    Approved,
    Rejected,
    Deleted,
    Restored,
    /// An earlier version of a skill is in use again.
    Chosen,
    Undone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Memory,
    Skill,
    /// Of a skill.
    Version,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub id: i64,
    pub what: What,
    pub by: Source,
    /// Nothing when no run has led to it.
    pub run_id: Option<i64>,
    pub undoes: Option<i64>,
    pub undone_by: Option<i64>,
    pub created_at: OffsetDateTime,
    pub items: Vec<Changed>,
}

/// What a change did to one row.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    pub kind: Kind,
    pub item: i64,
    /// Nothing when the change has made the row.
    pub before: Option<Value>,
    pub after: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undone {
    /// By this change.
    Done(i64),
    /// This later change has to be undone first.
    Later(i64),
    /// There is no such change, or it is undone already.
    NotUndoable,
}

pub(super) struct NewChange {
    pub(super) what: What,
    pub(super) by: Source,
    pub(super) run: Option<i64>,
    pub(super) undoes: Option<i64>,
    pub(super) now: OffsetDateTime,
}

impl NewChange {
    pub(super) fn by_owner(what: What, now: OffsetDateTime) -> Self {
        Self { what, by: Source::Owner, run: None, undoes: None, now }
    }
}

/// Gives each row the state that it has after the change, and logs that. Nothing else may change the state of a row.
/// One that the change has made is there already. `before` has to be read in the same transaction.
pub(super) async fn record(db: &mut SqliteConnection, change: NewChange, items: &[Changed]) -> Result<i64, Error> {
    let now = change.now.to_offset(UtcOffset::UTC);
    let id = sqlx::query!(
        "INSERT INTO changes (what, by, run_id, undoes, created_at) VALUES (?, ?, ?, ?, ?)",
        change.what,
        change.by,
        change.run,
        change.undoes,
        now
    )
    .execute(&mut *db)
    .await?
    .last_insert_rowid();
    for Changed { kind, item, before, after } in items {
        match kind {
            Kind::Memory => memories::set_standing(db, *item, after).await?,
            Kind::Skill => skills::set_standing(db, *item, after).await?,
            Kind::Version => skills::set_version_standing(db, *item, after).await?,
        }
        let (before, after) = (before.as_ref().map(Json), Json(after));
        sqlx::query!(
            "INSERT INTO changed (change_id, kind, item, before, after) VALUES (?, ?, ?, ?, ?)",
            id,
            kind,
            item,
            before,
            after
        )
        .execute(&mut *db)
        .await?;
    }
    // Only now, because one row can make room for another.
    for changed in items {
        match changed.kind {
            Kind::Memory => memories::check_alone(db, changed).await?,
            Kind::Skill => skills::check_in_use(db, changed.item).await?,
            // Whatever takes one back that is in use changes its skill too.
            Kind::Version => {}
        }
    }
    Ok(id)
}

impl Store {
    /// The newest first, at most `limit` that are older than the change `before`.
    pub async fn changes(&self, limit: u32, before: Option<i64>) -> Result<Vec<Change>, Error> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", what AS "what: What", by AS "by: Source", run_id, undoes,
                      (SELECT id FROM changes u WHERE u.undoes = c.id) AS "undone_by?: i64",
                      created_at AS "created_at: OffsetDateTime"
               FROM changes c WHERE ?1 IS NULL OR id < ?1 ORDER BY id DESC LIMIT ?2"#,
            before,
            limit
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut changes = Vec::with_capacity(rows.len());
        for row in rows {
            changes.push(Change {
                id: row.id,
                what: row.what,
                by: row.by,
                run_id: row.run_id,
                undoes: row.undoes,
                undone_by: row.undone_by,
                created_at: row.created_at,
                items: items(&mut tx, row.id).await?,
            });
        }
        Ok(changes)
    }

    /// Gives everything that the change touched the state from before, or changes nothing. What the change has added
    /// becomes deleted, and a version of a skill rejected. Undoing is a change too, so it can be undone in turn. Refused
    /// when a memory would come back that another one says already, or a version that is no longer approved.
    pub async fn undo(&self, change: i64, now: OffsetDateTime) -> Result<Undone, Error> {
        let mut tx = self.write().await?;
        let changed = items(&mut tx, change).await?;
        if changed.is_empty() {
            return Ok(Undone::NotUndoable);
        }
        if let Some(refused) = undone_before(&mut tx, change).await? {
            return Ok(refused);
        }
        let mut later = None;
        let mut back = Vec::with_capacity(changed.len());
        for Changed { kind, item, before, after } in changed {
            let present = match kind {
                Kind::Memory => memories::standing(&mut tx, item).await?,
                Kind::Skill => skills::standing(&mut tx, item).await?,
                Kind::Version => skills::version_standing(&mut tx, item).await?,
            };
            let was_left = before.as_ref() == Some(&after);
            let in_place = match (&present, kind) {
                (Some(present), Kind::Memory) if was_left => memories::is_in_place(present, &after)?,
                _ => present.as_ref() == Some(&after),
            };
            let Some(present) = present.filter(|_| in_place) else {
                later = later.max(last_change(&mut tx, kind, item).await?);
                continue;
            };
            let restored = match (before, kind) {
                _ if was_left => present.clone(),
                (Some(before), _) => before,
                (None, Kind::Memory) => memories::taken_back(&after)?,
                (None, Kind::Skill) => skills::taken_back()?,
                (None, Kind::Version) => skills::version_taken_back(&after)?,
            };
            back.push(Changed { kind, item, before: Some(present), after: restored });
        }
        if let Some(later) = later {
            return Ok(Undone::Later(later));
        }
        let new = NewChange { undoes: Some(change), ..NewChange::by_owner(What::Undone, now) };
        let undone = record(&mut tx, new, &back).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(Undone::Done(undone))
    }
}

/// Why the change cannot be undone, if it was undone before. When that was undone in turn, the change counts again, and
/// the last one of the row is what can be undone.
async fn undone_before(db: &mut SqliteConnection, change: i64) -> Result<Option<Undone>, Error> {
    let (mut last, mut counts) = (change, true);
    while let Some(next) = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM changes WHERE undoes = ?"#, last)
        .fetch_optional(&mut *db)
        .await?
    {
        (last, counts) = (next, !counts);
    }
    Ok(match (last == change, counts) {
        (true, _) => None,
        (false, true) => Some(Undone::Later(last)),
        (false, false) => Some(Undone::NotUndoable),
    })
}

async fn last_change(db: &mut SqliteConnection, kind: Kind, item: i64) -> Result<Option<i64>, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT MAX(change_id) AS "last?: i64" FROM changed WHERE kind = ? AND item = ?"#,
        kind,
        item
    )
    .fetch_one(db)
    .await?)
}

/// What the row was before the last change of it. Nothing for a row that is as it was made.
pub(super) async fn before_last(db: &mut SqliteConnection, kind: Kind, item: i64) -> Result<Option<Value>, Error> {
    let last = sqlx::query_scalar!(
        r#"SELECT before AS "before: Json<Value>" FROM changed WHERE kind = ? AND item = ?
           ORDER BY change_id DESC LIMIT 1"#,
        kind,
        item
    )
    .fetch_optional(db)
    .await?;
    Ok(last.flatten().map(|before| before.0))
}

async fn items(db: &mut SqliteConnection, change: i64) -> Result<Vec<Changed>, Error> {
    let rows = sqlx::query!(
        r#"SELECT kind AS "kind: Kind", item, before AS "before: Json<Value>", after AS "after: Json<Value>"
           FROM changed WHERE change_id = ? ORDER BY kind, item"#,
        change
    )
    .fetch_all(db)
    .await?;
    let read = rows.into_iter().map(|row| Changed {
        kind: row.kind,
        item: row.item,
        before: row.before.map(|before| before.0),
        after: row.after.0,
    });
    Ok(read.collect())
}
