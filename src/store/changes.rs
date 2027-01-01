//! The log of what was changed in what Kuang has learned, and undoing it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

use super::{Store, dreams, judges, lineage, memories, purged, skills, sources, tasks};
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
    /// Of changes only: it has decided about what waited for the owner.
    Update,
    /// Of changes only: it has rejected what a text from outside had ordered.
    Judge,
    /// Of changes only: a loop of Kuang that acts by what it has counted.
    Regulator,
}

impl Source {
    /// Nobody has asked for what it does.
    /// A model chose the words, so without a quotation nothing shows that the owner has said it.
    pub(super) fn is_of_a_model(self) -> bool {
        matches!(self, Self::Chat | Self::Worker | Self::Harvest)
    }

    pub(super) fn is_automatic(self) -> bool {
        match self {
            Self::Owner | Self::Chat | Self::Worker | Self::Import => false,
            Self::Harvest | Self::Merge | Self::Draft | Self::Dream | Self::Update | Self::Judge | Self::Regulator => {
                true
            }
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
    /// Only what a judge or a loop has done with it by itself.
    Task,
    /// How strict saving from a source is. Only a loop changes that.
    Source,
    /// From which probability on a yes of the decision model counts for a question.
    Threshold,
    /// By which Kuang dreams.
    Recipe,
    /// What a dream expects.
    Forecast,
}

impl Kind {
    /// Changes of these can leave the same state twice, so the state does not tell whether there was a later one.
    fn has_steps(self) -> bool {
        matches!(self, Self::Task | Self::Source | Self::Threshold)
    }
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
    /// Of a merge: one has taken the place of the other because both cannot be true.
    pub is_contradiction: bool,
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
    /// Somebody has changed this task since, which the log does not have.
    TaskChanged(i64),
    /// Something that it was about was deleted for good.
    Gone,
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

    pub(super) fn by_judge(what: What, now: OffsetDateTime) -> Self {
        Self { what, by: Source::Judge, run: None, undoes: None, now }
    }

    pub(super) fn by_regulator(what: What, now: OffsetDateTime) -> Self {
        Self { what, by: Source::Regulator, run: None, undoes: None, now }
    }

    pub(super) fn by_update(what: What, now: OffsetDateTime) -> Self {
        Self { what, by: Source::Update, run: None, undoes: None, now }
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
            Kind::Task => tasks::set_standing(db, *item, after).await?,
            Kind::Source => sources::set_standing(db, *item, after, now).await?,
            Kind::Threshold => judges::set_standing(db, *item, after, now).await?,
            Kind::Recipe => dreams::set_recipe_standing(db, *item, after).await?,
            Kind::Forecast => dreams::set_forecast_standing(db, *item, after, now).await?,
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
            Kind::Version | Kind::Task | Kind::Source | Kind::Threshold | Kind::Recipe | Kind::Forecast => {}
        }
    }
    Ok(id)
}

/// What a page is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    /// With how strict saving them is.
    Memories,
    /// With their versions.
    Skills,
    Tasks,
    /// From which probability on the decision model says yes.
    Checks,
    /// How Kuang dreams and what it expects by that. The memories that it dreams are with the others.
    Dreams,
}

impl Area {
    fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Memories => &["memory", "source"],
            Self::Skills => &["skill", "version"],
            Self::Tasks => &["task"],
            Self::Checks => &["threshold"],
            Self::Dreams => &["recipe", "forecast"],
        }
    }
}

/// A merge that has put a memory in the place of others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergedInto {
    pub change: i64,
    /// The one that has stayed or was made.
    pub memory: i64,
    /// It has stayed because the other one contradicts it.
    pub is_contradiction: bool,
}

impl Change {
    /// Of all that is in it.
    pub fn area(&self) -> Area {
        match self.items.first().map(|changed| changed.kind) {
            Some(Kind::Memory | Kind::Source) => Area::Memories,
            Some(Kind::Task) => Area::Tasks,
            Some(Kind::Threshold) => Area::Checks,
            Some(Kind::Recipe | Kind::Forecast) => Area::Dreams,
            Some(Kind::Skill | Kind::Version) | None => Area::Skills,
        }
    }
}

impl Store {
    /// The newest first, at most `limit` that are older than the change `before`.
    pub async fn changes(&self, limit: u32, before: Option<i64>) -> Result<Vec<Change>, Error> {
        self.changes_where(None, limit, before).await
    }

    /// As [`Store::changes`], of one area.
    pub async fn changes_in(&self, area: Area, limit: u32, before: Option<i64>) -> Result<Vec<Change>, Error> {
        self.changes_where(Some(area), limit, before).await
    }

    pub async fn change(&self, id: i64) -> Result<Option<Change>, Error> {
        let before = id.checked_add(1);
        Ok(self.changes(1, before).await?.pop().filter(|change| change.id == id))
    }

    async fn changes_where(&self, area: Option<Area>, limit: u32, before: Option<i64>) -> Result<Vec<Change>, Error> {
        let kinds = area.map(|area| Json(area.kinds()));
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", what AS "what: What", by AS "by: Source", run_id, undoes,
                      (SELECT id FROM changes u WHERE u.undoes = c.id) AS "undone_by?: i64",
                      contradiction AS "is_contradiction!: bool",
                      created_at AS "created_at: OffsetDateTime"
               FROM changes c
               WHERE (?1 IS NULL OR id < ?1)
                 AND (?3 IS NULL OR EXISTS (SELECT 1 FROM changed WHERE change_id = c.id
                                              AND kind IN (SELECT value FROM json_each(?3))))
               ORDER BY id DESC LIMIT ?2"#,
            before,
            limit,
            kinds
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
                is_contradiction: row.is_contradiction,
                created_at: row.created_at,
                items: items(&mut tx, row.id).await?,
            });
        }
        Ok(changes)
    }

    /// Gives everything that the change touched the state from before, or changes nothing. What the change has added
    /// becomes deleted, and a version of a skill rejected. Nothing waits again: what did before the change is rejected
    /// then, unless the change was that. Undoing is a change too, so it can be undone in turn. Refused when a memory
    /// would come back that another one says already, or a version that is no longer approved.
    pub async fn undo(&self, change: i64, now: OffsetDateTime) -> Result<Undone, Error> {
        self.undo_in(change, now, "UTC").await
    }

    /// As [`Store::undo`]. A task that becomes active again is next due after `now`, by the clock of this time zone, and
    /// that is refused when it never is.
    pub async fn undo_in(&self, change: i64, now: OffsetDateTime, timezone: &str) -> Result<Undone, Error> {
        let mut tx = self.write().await?;
        let undone = undo(&mut tx, change, now, timezone).await?;
        if let Undone::Done(_) = undone {
            tx.commit().await?;
            self.nudge();
            self.nudge_librarian();
        }
        Ok(undone)
    }

    /// Undoes this change and then the merge behind it, which [`Store::merge_behind`] gives, or neither of them.
    /// Nothing when there is no such merge.
    pub async fn undo_with_merge(&self, change: i64, now: OffsetDateTime) -> Result<Option<Undone>, Error> {
        let mut tx = self.write().await?;
        let merge = merge_behind(&mut tx, change).await?;
        let mut undone = undo(&mut tx, change, now, "UTC").await?;
        if let Undone::Done(_) = undone {
            let Some(merge) = merge else { return Ok(None) };
            undone = undo(&mut tx, merge.change, now, "UTC").await?;
        }
        if let Undone::Done(_) = undone {
            tx.commit().await?;
            self.nudge_librarian();
        }
        Ok(Some(undone))
    }

    /// The merge by which the memory that this change took out of use had taken the place of others. Those are out of
    /// use too, so whoever has made the change may rather have wanted to undo that.
    pub async fn merge_behind(&self, change: i64) -> Result<Option<MergedInto>, Error> {
        merge_behind(&mut *self.pool.acquire().await?, change).await
    }

    /// For each of these memories that a merge has put in the place of others, that merge, unless it was ever undone.
    pub async fn merges_into(&self, memories: &[i64]) -> Result<Vec<MergedInto>, Error> {
        merges_into(&mut *self.pool.acquire().await?, memories).await
    }

    /// For each of these changes that a later one keeps from being undone, that one. As [`Store::undo`] finds it.
    pub async fn later_changes(&self, changes: &[i64]) -> Result<HashMap<i64, i64>, Error> {
        let changes = Json(changes);
        // The state of a row is what its last change has left.
        let rows = sqlx::query!(
            r#"SELECT c.change_id AS "change!", c.kind AS "kind: Kind", c.item AS "item!", c.before AS "before: Json<Value>",
                      c.after AS "after: Json<Value>", l.change_id AS "last!", l.after AS "present: Json<Value>"
               FROM changed c JOIN changed l ON l.kind = c.kind AND l.item = c.item
               WHERE c.change_id IN (SELECT value FROM json_each(?)) AND l.change_id > c.change_id
                 AND l.change_id = (SELECT MAX(change_id) FROM changed WHERE kind = c.kind AND item = c.item)"#,
            changes
        )
        .fetch_all(&self.pool)
        .await?;
        let mut later = HashMap::new();
        for row in rows {
            let before = row.before.map(|before| before.0);
            if row.kind.has_steps() {
                let mut db = self.pool.acquire().await?;
                if let Some(last) =
                    later_step(&mut db, row.change, row.kind, row.item, before.as_ref(), &row.after.0).await?
                {
                    later.insert(row.change, last);
                }
                continue;
            }
            if !is_in_place(row.kind, before.as_ref(), &row.after.0, &row.present.0)? {
                let last = later.entry(row.change).or_insert(row.last);
                *last = row.last.max(*last);
            }
        }
        Ok(later)
    }

    /// The last change of this row that is newer than `after`.
    pub(crate) async fn changed_after(&self, kind: Kind, item: i64, after: i64) -> Result<Option<i64>, Error> {
        let last = last_change(&mut *self.pool.acquire().await?, kind, item).await?;
        Ok(last.filter(|last| *last > after))
    }

    /// Nothing before the first one.
    pub(crate) async fn newest_change(&self) -> Result<i64, Error> {
        let newest = sqlx::query_scalar!(r#"SELECT COALESCE(MAX(id), 0) AS "newest!: i64" FROM changes"#);
        Ok(newest.fetch_one(&self.pool).await?)
    }
}

async fn merge_behind(db: &mut SqliteConnection, change: i64) -> Result<Option<MergedInto>, Error> {
    let left = sqlx::query_scalar!(
        r#"SELECT item AS "item!" FROM changed WHERE change_id = ? AND kind = 'memory'
             AND before ->> 'state' = 'active' AND after ->> 'state' IN ('waiting','rejected','deleted')"#,
        change
    )
    .fetch_all(&mut *db)
    .await?;
    let merge = merges_into(db, &left).await?.pop();
    Ok(merge.filter(|merge| merge.change < change))
}

async fn merges_into(db: &mut SqliteConnection, memories: &[i64]) -> Result<Vec<MergedInto>, Error> {
    let memories = Json(memories);
    Ok(sqlx::query_as!(
        MergedInto,
        r#"SELECT c.item AS "memory!: i64", MAX(c.change_id) AS "change!: i64",
                  h.contradiction AS "is_contradiction!: bool"
           FROM changed c JOIN changes h ON h.id = c.change_id
           WHERE c.kind = 'memory' AND c.item IN (SELECT value FROM json_each(?)) AND h.what = 'merged'
             AND c.after ->> 'state' = 'active' AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = h.id)
           GROUP BY c.item"#,
        memories
    )
    .fetch_all(db)
    .await?)
}

/// As [`Store::undo`], within a transaction that is to be dropped when it is refused.
pub(super) async fn undo(
    db: &mut SqliteConnection,
    change: i64,
    now: OffsetDateTime,
    timezone: &str,
) -> Result<Undone, Error> {
    let changed = items(db, change).await?;
    if changed.is_empty() {
        return Ok(Undone::NotUndoable);
    }
    if let Some(refused) = undone_before(db, change).await? {
        return Ok(refused);
    }
    for changed in &changed {
        if purged::is_purged(db, changed.kind, changed.item).await? {
            return Ok(Undone::Gone);
        }
    }
    let mut later = None;
    let mut back = Vec::with_capacity(changed.len());
    for Changed { kind, item, before, after } in changed {
        let present = match kind {
            Kind::Memory => memories::standing(db, item).await?,
            Kind::Skill => skills::standing(db, item).await?,
            Kind::Version => skills::version_standing(db, item).await?,
            Kind::Task => tasks::standing(db, item).await?,
            Kind::Source => sources::standing(db, item).await?,
            Kind::Threshold => judges::standing(db, item).await?,
            Kind::Recipe => dreams::recipe_standing(db, item).await?,
            Kind::Forecast => dreams::forecast_standing(db, item).await?,
        };
        if kind.has_steps()
            && let Some(last) = later_step(db, change, kind, item, before.as_ref(), &after).await?
        {
            return Ok(Undone::Later(last));
        }
        let was_left = before.as_ref() == Some(&after);
        let in_place = match &present {
            Some(present) => is_in_place(kind, before.as_ref(), &after, present)?,
            None => false,
        };
        let Some(present) = present.filter(|_| in_place) else {
            if kind == Kind::Task {
                return Ok(Undone::TaskChanged(item));
            }
            later = later.max(last_change(db, kind, item).await?);
            continue;
        };
        let restored = match (before, kind) {
            _ if was_left => present.clone(),
            (Some(before), Kind::Memory) => memories::brought_back(&before, &after)?,
            (Some(before), Kind::Skill) => skills::brought_back(db, item, before).await?,
            (Some(before), Kind::Version) => skills::version_brought_back(&before, &after)?,
            (Some(before), Kind::Task) => tasks::brought_back(&before, &after, &present)?,
            (Some(before), Kind::Source | Kind::Threshold | Kind::Recipe | Kind::Forecast) => before,
            // No change of the log adds one of these.
            (None, Kind::Task | Kind::Source | Kind::Threshold) => return Err(Error::Impossible),
            (None, Kind::Memory) => memories::taken_back(&after)?,
            (None, Kind::Skill) => skills::taken_back()?,
            (None, Kind::Version) => skills::version_taken_back(&after)?,
            (None, Kind::Recipe | Kind::Forecast) => dreams::taken_back(kind),
        };
        back.push(Changed { kind, item, before: Some(present), after: restored });
    }
    if let Some(later) = later {
        return Ok(Undone::Later(later));
    }
    let what = sqlx::query_scalar!(r#"SELECT what AS "what: What" FROM changes WHERE id = ?"#, change);
    // Whoever undoes that a dream was taken back wants that one again.
    if what.fetch_one(&mut *db).await? == What::Merged {
        leave_out_lost_dreams(db, &mut back).await?;
    }
    let mut due = Vec::new();
    for changed in back.iter().filter(|changed| changed.kind == Kind::Task) {
        due.extend(tasks::due_again(db, changed, now, timezone).await?);
    }
    let new = NewChange { undoes: Some(change), ..NewChange::by_owner(What::Undone, now) };
    let undone = record(db, new, &back).await?;
    for (task, next) in due {
        tasks::set_due(db, task, next).await?;
    }
    Ok(Undone::Done(undone))
}

/// A dream goes with what it was made from. If that was taken back while the dream was merged into another one, undoing the
/// merge would bring it back alone.
async fn leave_out_lost_dreams(db: &mut SqliteConnection, back: &mut [Changed]) -> Result<(), Error> {
    let mut active = Vec::new();
    for changed in back.iter().filter(|changed| changed.kind == Kind::Memory) {
        let was_active = changed.before.as_ref().map(memories::is_active).transpose()?.unwrap_or(false);
        if !was_active && memories::is_active(&changed.after)? {
            active.push(changed.item);
        }
    }
    if active.is_empty() {
        return Ok(());
    }
    let lost = lineage::lost_their_source(db, &active, &active).await?;
    for changed in back.iter_mut().filter(|changed| changed.kind == Kind::Memory && lost.contains(&changed.item)) {
        changed.after = memories::taken_back(&changed.after)?;
    }
    Ok(())
}

/// Whether a row is still as the change has left it. One that was left waiting is, if it was rejected since: nothing
/// waits again, so no undoing could bring that back.
fn is_in_place(kind: Kind, before: Option<&Value>, after: &Value, present: &Value) -> Result<bool, Error> {
    if kind == Kind::Task {
        return Ok(before.is_some_and(|before| tasks::is_in_place(before, after, present)));
    }
    if kind == Kind::Memory && before == Some(after) {
        return memories::is_in_place(present, after);
    }
    let was_rejected = match kind {
        Kind::Memory => memories::rejected_since(after, present)?,
        Kind::Version => skills::rejected_since(after, present)?,
        Kind::Skill | Kind::Task | Kind::Source | Kind::Threshold | Kind::Recipe | Kind::Forecast => false,
    };
    Ok(present == after || was_rejected)
}

/// The last later change that still counts and has changed the same of a row as this one. The state alone does not tell:
/// two pauses of a task for the same reason leave the same, and so do a step up and one down again.
async fn later_step(
    db: &mut SqliteConnection,
    change: i64,
    kind: Kind,
    item: i64,
    before: Option<&Value>,
    after: &Value,
) -> Result<Option<i64>, Error> {
    let rows = sqlx::query!(
        r#"SELECT h.id AS "id!", h.undoes, c.before AS "before: Json<Value>", c.after AS "after: Json<Value>"
           FROM changed c JOIN changes h ON h.id = c.change_id
           WHERE c.kind = ? AND c.item = ? AND c.change_id > ? ORDER BY c.change_id DESC"#,
        kind,
        item,
        change
    );
    let rows = rows.fetch_all(db).await?;
    let undone: HashMap<i64, i64> = rows.iter().filter_map(|row| Some((row.id, row.undoes?))).collect();
    let counts = |id: i64| {
        let (mut first, mut is_undoing) = (id, false);
        while let Some(before) = undone.get(&first).filter(|before| **before > change) {
            (first, is_undoing) = (*before, !is_undoing);
        }
        !is_undoing && !undone.values().any(|undone| *undone == id)
    };
    let last = rows.iter().find(|row| {
        let of = row.before.as_ref().map(|before| &before.0);
        counts(row.id) && (kind != Kind::Task || tasks::change_the_same((before, after), (of, &row.after.0)))
    });
    Ok(last.map(|row| row.id))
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

pub(super) async fn last_change(db: &mut SqliteConnection, kind: Kind, item: i64) -> Result<Option<i64>, Error> {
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
