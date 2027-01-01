//! Where something that was learned came from, and taking back all that came from there.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use oc_kit::OcError;
use sqlx::types::Json;
use sqlx::{Acquire, Sqlite, SqliteConnection, Transaction};
use time::{OffsetDateTime, UtcOffset};
use url::Url;

use super::changes::{Kind, NewChange, Source, Undone, What, record, undo};
use super::memories::MemoryState;
use super::skills::VersionState;
use super::tasks::{self, TaskRow};
use super::{RunKind, Store, TaskStatus, runs, texts};
use crate::error::Error;
use crate::evolution::odds::{Counts, better};
use crate::evolution::rules::SOURCE_CERTAINTY;

/// What the owner can take everything back from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// By its address.
    Page(String),
    /// By its path in the workspace, or by its name alone.
    File(String),
    Run(i64),
}

/// Something that came from there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thing {
    pub kind: Kind,
    pub item: i64,
    /// The text of a memory or a task, and the name of a skill.
    pub text: String,
    pub outside: bool,
}

/// Something that stays as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub thing: Thing,
    /// A sentence for the owner.
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenBack {
    pub back: Vec<Thing>,
    pub left: Vec<Left>,
}

/// What was fetched or read, as it is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub(crate) enum Read {
    Page,
    File,
}

/// Since when each run had it in view. Nothing for all of the run.
type View = BTreeMap<i64, Option<OffsetDateTime>>;

/// The address of a page as it is compared: without the part behind `#`, which no server gets, and with everything that means
/// the same written in the same way. Nothing if it is no address.
pub(crate) fn page_address(text: &str) -> Option<String> {
    let mut url: Url = text.trim().parse().ok()?;
    url.set_fragment(None);
    Some(url.into())
}

/// The path of a file as it is compared, from the workspace on.
pub(crate) fn file_address(path: &str, workspace: &Path) -> String {
    let path = path.trim();
    let path = path.strip_prefix("~/").unwrap_or(path);
    let path = Path::new(path);
    let path = path.strip_prefix(workspace).unwrap_or(path);
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain.to_string_lossy().into_owned()
}

impl Store {
    /// Saves that the run has read this. To be called before the run goes on.
    pub(crate) async fn note_reading(
        &self,
        run: i64,
        kind: Read,
        addresses: &[String],
        sha256: &str,
    ) -> Result<(), Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        for address in addresses {
            sqlx::query!(
                "INSERT OR IGNORE INTO readings (run_id, kind, address, sha256, created_at) VALUES (?, ?, ?, ?, ?)",
                run,
                kind,
                address,
                sha256,
                now
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether the run has something in view that the owner has taken everything back from, and that says the same still.
    pub(crate) async fn is_taken_back(&self, run: i64) -> Result<bool, Error> {
        let mut tx = self.pool.begin().await?;
        let seeds = sqlx::query_scalar!(
            r#"SELECT r.run_id FROM taken_back t CROSS JOIN readings r INDEXED BY readings_address
                 ON r.kind = t.kind AND r.address = t.address
               WHERE t.sha256 IS NULL OR r.sha256 = t.sha256"#
        );
        let seeds = seeds.fetch_all(&mut *tx).await?;
        let seeds = seeds.into_iter().map(|run| (run, None)).collect();
        Ok(in_view(&mut tx, seeds, true).await?.contains_key(&run))
    }

    /// Takes back all that came from there, in one transaction, and says what had to stay. `origin` is as the addresses
    /// are saved. Refused with a sentence if no run is known to have had it.
    ///
    /// What the owner has said themselves does not come from a page, also if there was one in view. A run has led to all
    /// that was saved in it, by its workers, and by looking through it later.
    pub(crate) async fn undo_from(
        &self,
        origin: &Origin,
        workspace: &Path,
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<TakenBack, Error> {
        let now = now.to_offset(UtcOffset::UTC);
        let mut tx = self.write().await?;
        let view = match origin {
            Origin::Page(address) => {
                let same = |saved: &str| page_address(saved).as_deref() == Some(address);
                self.had_in_view(&mut tx, Read::Page, now, same).await?
            }
            Origin::File(path) => {
                let path = exact(&mut tx, path, workspace).await?;
                self.had_in_view(&mut tx, Read::File, now, |saved| file_address(saved, workspace) == path).await?
            }
            Origin::Run(run) => {
                let known = runs::find(&mut tx, *run).await?;
                if known.is_none_or(|run| run.kind == RunKind::Notice) {
                    return Err(refused(format!("There is no run {run} that could have led to anything.")));
                }
                sqlx::query!(
                    "INSERT OR IGNORE INTO taken_back (kind, address, created_at) VALUES ('run', ?, ?)",
                    run,
                    now
                )
                .execute(&mut *tx)
                .await?;
                in_view(&mut tx, vec![(*run, None)], false).await?
            }
        };
        let is_run = matches!(origin, Origin::Run(_));
        let mut taken = TakenBack::default();
        let (found, memories) = learned(&mut tx, &view, is_run).await?;
        for (change, things) in found.into_iter().rev() {
            match taken_back(&mut tx, change, now, timezone).await? {
                None => taken.back.extend(things),
                Some(why) => taken.left.extend(things.into_iter().map(|thing| Left { thing, why: why.clone() })),
            }
        }
        for task in all_tasks(&mut tx).await? {
            take_back_task(&mut tx, task, &view, is_run, now, &mut taken).await?;
        }
        for (source, memories) in memories {
            if let Some(thing) = loosen(&mut tx, source, &memories, now, timezone).await? {
                taken.back.push(thing);
            }
        }
        for run in view.keys() {
            sqlx::query!(
                "INSERT INTO unlearned_runs (run_id, said) VALUES (?1, ?2) ON CONFLICT (run_id) DO UPDATE SET said = said OR ?2",
                run,
                is_run
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.nudge();
        self.nudge_librarian();
        Ok(taken)
    }

    /// The runs that had something in view that was read at such an address. Notes that it is taken back.
    async fn had_in_view(
        &self,
        db: &mut SqliteConnection,
        kind: Read,
        now: OffsetDateTime,
        is_it: impl Fn(&str) -> bool,
    ) -> Result<View, Error> {
        let rows = sqlx::query!(
            r#"SELECT run_id AS "run!: i64", address AS "address!: String", sha256,
                      created_at AS "created_at!: OffsetDateTime" FROM readings WHERE kind = ?1
               UNION ALL
               SELECT m.run_id, f.workspace_path, f.sha256, m.created_at FROM files f JOIN messages m ON m.id = f.message_id
               WHERE ?1 = 'file' AND f.workspace_path IS NOT NULL"#,
            kind
        );
        let rows = rows.fetch_all(&mut *db).await?;
        let mut seeds = Vec::new();
        for row in rows.into_iter().filter(|row| is_it(&row.address)) {
            seeds.push((row.run, Some(row.created_at)));
            let address = match kind {
                Read::Page => page_address(&row.address).unwrap_or(row.address),
                Read::File => row.address,
            };
            sqlx::query!(
                "INSERT OR IGNORE INTO taken_back (kind, address, sha256, created_at) VALUES (?, ?, ?, ?)",
                kind,
                address,
                row.sha256,
                now
            )
            .execute(&mut *db)
            .await?;
        }
        if seeds.is_empty() {
            return Err(refused(match kind {
                Read::Page => "No run has read a page at this address. Check it against the run that you have in mind.",
                Read::File => "No run has read this file. Give its path in the workspace.",
            }));
        }
        in_view(db, seeds, true).await
    }
}

fn refused(sentence: impl Into<String>) -> Error {
    OcError::Unprocessable(sentence.into()).into()
}

/// The path of the one file that is meant.
async fn exact(db: &mut SqliteConnection, asked: &str, workspace: &Path) -> Result<String, Error> {
    let asked = file_address(asked, workspace);
    let paths = sqlx::query_scalar!(
        r#"SELECT address AS "address!: String" FROM readings WHERE kind = 'file'
           UNION SELECT workspace_path FROM files WHERE workspace_path IS NOT NULL AND message_id IS NOT NULL"#
    );
    let paths = paths.fetch_all(db).await?;
    let paths: BTreeSet<String> = paths.iter().map(|path| file_address(path, workspace)).collect();
    if paths.contains(&asked) || asked.contains('/') {
        return Ok(asked);
    }
    let end = format!("/{asked}");
    let named: Vec<String> = paths.into_iter().filter(|path| path.ends_with(&end)).collect();
    match &named[..] {
        [] => Ok(asked),
        [one] => Ok(one.clone()),
        several => Err(refused(format!("Several files have this name: {}. Give the path of one.", several.join(", ")))),
    }
}

/// These runs with those that had something of them in view: the later ones of the same conversation, the workers that they
/// have started, and what was given the reports of those. Without `later`, only the workers.
async fn in_view(
    db: &mut SqliteConnection,
    mut open: Vec<(i64, Option<OffsetDateTime>)>,
    later: bool,
) -> Result<View, Error> {
    let mut view = View::new();
    while let Some((run, since)) = open.pop() {
        let is_known = match view.get(&run) {
            None => false,
            Some(None) => true,
            Some(Some(known)) => since.is_some_and(|since| since >= *known),
        };
        if is_known {
            continue;
        }
        view.insert(run, since);
        let workers = sqlx::query_scalar!(
            r#"SELECT w.run_id AS "run!" FROM workers w JOIN runs r ON r.id = w.run_id
               WHERE w.parent_run = ?1 AND (?2 IS NULL OR julianday(r.created_at) >= julianday(?2))"#,
            run,
            since
        );
        open.extend(workers.fetch_all(&mut *db).await?.into_iter().map(|run| (run, None)));
        if !later {
            continue;
        }
        // One that greets after `/new` has nothing of those before it.
        let after = sqlx::query_scalar!(
            r#"SELECT r.id AS "id!" FROM runs o JOIN runs r ON r.thread_id = o.thread_id AND r.id > o.id
               WHERE o.id = ?1 AND r.kind <> 'notice' AND r.id < COALESCE((
                 SELECT MIN(n.id) FROM runs n WHERE n.thread_id = o.thread_id AND n.id > o.id AND n.kind = 'chat' AND n.hops = 0
                   AND (SELECT hidden FROM messages WHERE run_id = n.id ORDER BY id LIMIT 1)), r.id + 1)"#,
            run
        );
        open.extend(after.fetch_all(&mut *db).await?.into_iter().map(|run| (run, None)));
        let report = sqlx::query!(
            r#"SELECT f.report_run AS "run!: i64", r.ended_at AS "ended_at: OffsetDateTime"
               FROM workers w JOIN workflows f ON f.id = w.workflow_id JOIN runs r ON r.id = w.run_id
               WHERE w.run_id = ? AND f.report_run IS NOT NULL"#,
            run
        );
        open.extend(report.fetch_optional(&mut *db).await?.map(|report| (report.run, report.ended_at)));
    }
    Ok(view)
}

/// The changes that have added something from there, with what that was, and the memories by their sources.
type Found = (BTreeMap<i64, Vec<Thing>>, Vec<(Source, Vec<i64>)>);

async fn learned(db: &mut SqliteConnection, view: &View, is_run: bool) -> Result<Found, Error> {
    let mut things = Vec::new();
    let mut by_source: Vec<(Source, Vec<i64>)> = Vec::new();
    for (run, since) in view {
        let memories = sqlx::query!(
            r#"SELECT id, content, state AS "state: MemoryState", source AS "source: Source", outside AS "outside: bool",
                      purged_at IS NOT NULL AS "is_purged!: bool"
               FROM memories WHERE run_id = ?1 AND source <> 'owner'
                 AND (?3 OR outside AND NOT stated AND source <> 'harvest')
                 AND (?2 IS NULL OR julianday(created_at) >= julianday(?2))"#,
            run,
            since,
            is_run
        );
        for row in memories.fetch_all(&mut *db).await? {
            match by_source.iter_mut().find(|(source, _)| *source == row.source) {
                Some((_, memories)) => memories.push(row.id),
                None => by_source.push((row.source, vec![row.id])),
            }
            let is_out = matches!(row.state, MemoryState::Deleted | MemoryState::Rejected);
            if !is_out || row.is_purged {
                things.push(Thing { kind: Kind::Memory, item: row.id, text: row.content, outside: row.outside });
            }
        }
        let versions = sqlx::query!(
            r#"SELECT v.id AS "id!", s.name, v.state AS "state: VersionState", v.outside AS "outside: bool",
                      s.purged_at IS NOT NULL AS "is_purged!: bool"
               FROM skill_versions v JOIN skills s ON s.id = v.skill_id
               WHERE v.source <> 'owner' AND (?3 OR v.outside)
                 AND (?2 IS NULL OR julianday(v.created_at) >= julianday(?2))
                 AND (v.run_id = ?1
                   OR v.id IN (SELECT d.version_id FROM draft_runs r JOIN drafts d ON d.id = r.draft_id WHERE r.run_id = ?1)
                   OR v.id IN (SELECT a.measured ->> 'to' FROM acts a WHERE a.loop = 'skills' AND a.act = 'rewrite'
                                 AND (?1 IN (SELECT value FROM json_each(a.measured, '$.failed'))
                                      OR ?1 IN (SELECT value FROM json_each(a.measured, '$.succeeded')))))"#,
            run,
            since,
            is_run
        );
        for row in versions.fetch_all(&mut *db).await? {
            if row.state != VersionState::Rejected || row.is_purged {
                things.push(Thing { kind: Kind::Version, item: row.id, text: row.name, outside: row.outside });
            }
        }
    }
    let mut changes: BTreeMap<i64, Vec<Thing>> = BTreeMap::new();
    for thing in things {
        let added = sqlx::query_scalar!(
            r#"SELECT MIN(change_id) AS "id?: i64" FROM changed WHERE kind = ? AND item = ? AND before IS NULL"#,
            thing.kind,
            thing.item
        );
        if let Some(change) = added.fetch_one(&mut *db).await? {
            let of_change = changes.entry(change).or_default();
            if !of_change.contains(&thing) {
                of_change.push(thing);
            }
        }
    }
    Ok((changes, by_source))
}

/// Undoes the change, or leaves everything as it is and says why.
async fn taken_back(
    tx: &mut Transaction<'static, Sqlite>,
    change: i64,
    now: OffsetDateTime,
    timezone: &str,
) -> Result<Option<String>, Error> {
    let mut part = tx.begin().await?;
    let why = match undo(&mut part, change, now, timezone).await {
        Ok(Undone::Done(_)) => {
            part.commit().await?;
            return Ok(None);
        }
        Ok(Undone::Later(later)) => since(&mut part, later).await?,
        Ok(Undone::TaskChanged(_)) => "It was changed since.".to_owned(),
        Ok(Undone::Gone) => "It was deleted for good.".to_owned(),
        Ok(Undone::NotUndoable) => format!("Change {change} was undone before, and something has come of it since."),
        Err(Error::Kit(OcError::Unprocessable(sentence) | OcError::Conflict(sentence))) => sentence,
        Err(error) => return Err(error),
    };
    part.rollback().await?;
    Ok(Some(why))
}

/// What a later change has made of it.
async fn since(db: &mut SqliteConnection, later: i64) -> Result<String, Error> {
    let change = sqlx::query!(r#"SELECT what AS "what: What", by AS "by: Source" FROM changes WHERE id = ?"#, later);
    let change = change.fetch_one(db).await?;
    Ok(match (change.what, change.by) {
        (What::Merged, _) => format!("It was merged with others since. Undo change {later} first."),
        (_, Source::Owner) => format!("You have changed it since, by change {later}, so it was changed since."),
        (_, Source::Regulator) => format!("It was revised since, by change {later}. Undo that first."),
        _ => format!("It was changed since, by change {later}. Undo that first."),
    })
}

async fn all_tasks(db: &mut SqliteConnection) -> Result<Vec<TaskRow>, Error> {
    let ids = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM tasks WHERE status <> 'deleted' ORDER BY id"#);
    let mut tasks = Vec::new();
    for id in ids.fetch_all(&mut *db).await? {
        tasks.extend(tasks::find(db, id).await?);
    }
    Ok(tasks)
}

/// Deletes a task that was added there, and gives one that got its text there the last one that it had before.
async fn take_back_task(
    db: &mut SqliteConnection,
    task: TaskRow,
    view: &View,
    is_run: bool,
    now: OffsetDateTime,
    taken: &mut TakenBack,
) -> Result<(), Error> {
    let led = texts::led_to(db, &task).await?;
    if !led.runs.iter().any(|run| view.contains_key(run)) || !is_run && !task.outside {
        return Ok(());
    }
    let thing = Thing { kind: Kind::Task, item: task.id, text: task.work().to_owned(), outside: task.outside };
    let row = sqlx::query!(
        r#"SELECT asked_run, created_at AS "created_at: OffsetDateTime" FROM tasks WHERE id = ?"#,
        task.id
    );
    let row = row.fetch_one(&mut *db).await?;
    let (added_by, added) = (row.asked_run, row.created_at);
    let view_since = added_by.and_then(|run| view.get(&run));
    let is_added_there = view_since.is_some_and(|since| since.is_none_or(|since| added >= since));
    if is_added_there {
        let mut after = task.standing();
        after.status = TaskStatus::Deleted;
        let was = task.status;
        record(db, NewChange::by_owner(What::Deleted, now), &[task.changed(&after)?]).await?;
        sqlx::query!(
            "UPDATE tasks SET deleted_from = ?1, deleted_at = ?2, ended_at = COALESCE(ended_at, ?2) WHERE id = ?3",
            was,
            now,
            task.id
        )
        .execute(&mut *db)
        .await?;
        taken.back.push(thing);
        return Ok(());
    }
    // It was there before the page was read, and has said the same since.
    if view_since.is_some() && led.runs.iter().all(|run| Some(*run) == added_by || !view.contains_key(run)) {
        return Ok(());
    }
    let clean = |earlier: &texts::Earlier| !earlier.led.runs.iter().any(|run| view.contains_key(run));
    let earlier = texts::earlier(db, task.id).await?.into_iter().find(clean);
    let Some(earlier) = earlier else {
        let why = "What it said before is not known any more. Change it or delete it yourself.".to_owned();
        taken.left.push(Left { thing, why });
        return Ok(());
    };
    let mut after = task.standing();
    let led = earlier.led.runs.iter().max().copied();
    if after.prompt.is_some() {
        (after.prompt, after.prompt_run) = (Some(earlier.text), led);
    } else {
        (after.content, after.content_run) = (earlier.text, led);
    }
    (after.outside, after.cleared) = (earlier.outside, false);
    record(db, NewChange::by_owner(What::Edited, now), &[task.changed(&after)?]).await?;
    taken.back.push(thing);
    Ok(())
}

/// Takes back the last step by which saving from this source became stricter, if without the runs that had these memories it
/// would not have been taken.
async fn loosen(
    tx: &mut Transaction<'static, Sqlite>,
    source: Source,
    memories: &[i64],
    now: OffsetDateTime,
    timezone: &str,
) -> Result<Option<Thing>, Error> {
    let step = sqlx::query!(
        r#"SELECT s.id AS "id!", a.change_id AS "change!: i64", a.created_at AS "created_at: OffsetDateTime", a.act,
                  a.measured ->> 'good' AS "good!: f64", a.measured ->> 'bad' AS "bad!: f64",
                  a.measured ->> 'good_without' AS "good_without!: f64", a.measured ->> 'bad_without' AS "bad_without!: f64"
           FROM stricter s JOIN acts a ON a.loop = 'sources' AND a.item = s.id
           WHERE s.source = ? AND a.change_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = a.change_id)
           ORDER BY a.id DESC LIMIT 1"#,
        source
    );
    let Some(step) = step.fetch_optional(&mut **tx).await?.filter(|step| step.act == "stricter") else {
        return Ok(None);
    };
    let memories = Json(memories);
    let had = sqlx::query!(
        r#"SELECT COALESCE(SUM(verdict = 'met'), 0) AS "good!: f64", COALESCE(SUM(verdict = 'not_met'), 0) AS "bad!: f64"
           FROM runs WHERE julianday(ended_at) <= julianday(?1) AND id IN (
             SELECT run_id FROM shown WHERE kind = 'memory' AND could_be_withheld AND NOT withheld
               AND item IN (SELECT value FROM json_each(?2)))"#,
        step.created_at,
        memories
    );
    let had = had.fetch_one(&mut **tx).await?;
    if had.good + had.bad == 0.0 {
        return Ok(None);
    }
    let with = Counts { good: (step.good - had.good).max(0.0), bad: (step.bad - had.bad).max(0.0) };
    let without = Counts { good: step.good_without, bad: step.bad_without };
    if better(with, without) >= SOURCE_CERTAINTY || taken_back(tx, step.change, now, timezone).await?.is_some() {
        return Ok(None);
    }
    let text = "How strict saving is".to_owned();
    Ok(Some(Thing { kind: Kind::Source, item: step.id, text, outside: false }))
}
