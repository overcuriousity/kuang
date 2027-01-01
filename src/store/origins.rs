//! Where something that was learned came from, and taking back all that came from there.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use oc_kit::OcError;
use sqlx::types::Json;
use sqlx::{Acquire, Sqlite, SqliteConnection, Transaction};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};
use url::Url;

use super::changes::{Kind, NewChange, Source, Undone, What, record, undo};
use super::memories::MemoryState;
use super::skills::VersionState;
use super::tasks::{self, TaskRow};
use super::{RunKind, Store, TaskStatus, lineage, memories, runs, texts};
use crate::error::Error;
use crate::evolution::odds::{Counts, better};
use crate::evolution::rules::{SOURCE_CERTAINTY, SOURCE_DAYS, SOURCE_FEWEST};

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
    /// A sentence for the owner: when something can be learned from there again.
    pub again: &'static str,
}

const NOT_FROM_THE_RUN: &str = "Nothing more is learned from this run.";
const NOT_WHILE_THE_SAME: &str = "Nothing is learned from there again while it says the same.";
/// It was read before its text was noted.
const WHEN_READ_AGAIN: &str =
    "What it said then was not noted, so something can be learned from there when it is read again.";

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

    /// As [`check_learnable`], before anybody is asked about what the run wants to save.
    pub(crate) async fn check_learnable(&self, run: i64, outside: bool) -> Result<(), Error> {
        check_learnable(&mut *self.pool.begin().await?, run, outside).await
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
        // Before the transaction, because that holds up whoever writes, and there can be very many.
        let named = match origin {
            Origin::Page(address) => {
                self.saved_as(Read::Page, address, |saved| page_address(saved).as_deref() == Some(address)).await?
            }
            Origin::File(path) => {
                let path = exact(&mut *self.pool.acquire().await?, path, workspace).await?;
                self.saved_as(Read::File, &path, |saved| file_address(saved, workspace) == path).await?
            }
            Origin::Run(_) => BTreeSet::new(),
        };
        let mut tx = self.write().await?;
        let (view, is_noted) = match origin {
            Origin::Page(_) => self.had_in_view(&mut tx, Read::Page, &named, now).await?,
            Origin::File(_) => self.had_in_view(&mut tx, Read::File, &named, now).await?,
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
                (in_view(&mut tx, vec![(*run, None)], false).await?, true)
            }
        };
        let is_run = matches!(origin, Origin::Run(_));
        let again = match origin {
            Origin::Run(_) => NOT_FROM_THE_RUN,
            _ if is_noted => NOT_WHILE_THE_SAME,
            _ => WHEN_READ_AGAIN,
        };
        let mut taken = TakenBack { again, ..TakenBack::default() };
        let (found, by_source) = learned(&mut tx, &view, is_run).await?;
        for (change, things) in found.into_iter().rev() {
            match taken_back(&mut tx, change, now, timezone).await? {
                None => taken.back.extend(things),
                Some(why) => taken.left.extend(things.into_iter().map(|thing| Left { thing, why: why.clone() })),
            }
        }
        // What was dreamt of something that stays goes too, because it can still say what came from there.
        let from_there: Vec<i64> = by_source.iter().flat_map(|of| of.memories.iter().copied()).collect();
        for dream in lineage::dreamt_of(&mut tx, &from_there).await? {
            let Some(gone) = memories::retired(&mut tx, dream.id).await? else { continue };
            record(&mut tx, NewChange::by_owner(What::Deleted, now), &[gone]).await?;
            let (text, outside) = (dream.content, dream.outside);
            taken.back.push(Thing { kind: Kind::Memory, item: dream.id, text, outside });
        }
        for task in all_tasks(&mut tx).await? {
            take_back_task(&mut tx, task, &view, is_run, now, &mut taken).await?;
        }
        for from in by_source {
            if let Some(thing) = loosen(&mut tx, from, now, timezone).await? {
                taken.back.push(thing);
            }
        }
        unlearn(&mut tx, &view, is_run).await?;
        tx.commit().await?;
        self.nudge();
        self.nudge_librarian();
        Ok(taken)
    }

    /// All ways in which this address was saved: before an update also others than the one in which it is now.
    async fn saved_as(
        &self,
        kind: Read,
        address: &str,
        is_it: impl Fn(&str) -> bool,
    ) -> Result<BTreeSet<String>, Error> {
        let saved = sqlx::query_scalar!(
            r#"SELECT DISTINCT address AS "address!: String" FROM readings WHERE kind = ?1
               UNION
               SELECT workspace_path FROM files WHERE ?1 = 'file' AND workspace_path IS NOT NULL"#,
            kind
        );
        let saved = saved.fetch_all(&self.pool).await?;
        Ok(saved.into_iter().filter(|saved| is_it(saved)).chain([address.to_owned()]).collect())
    }

    /// The runs that had something in view that was read at such an address, and whether its text was always noted. Notes that
    /// it is taken back.
    async fn had_in_view(
        &self,
        db: &mut SqliteConnection,
        kind: Read,
        named: &BTreeSet<String>,
        now: OffsetDateTime,
    ) -> Result<(View, bool), Error> {
        let is_it = |address: &str| named.contains(address);
        let names = Json(named);
        let rows = sqlx::query!(
            r#"WITH readers(run) AS MATERIALIZED (
                 SELECT run_id FROM readings WHERE kind = ?1 AND address IN (SELECT value FROM json_each(?2))
                 UNION
                 SELECT m.run_id FROM files f JOIN messages m ON m.id = f.message_id
                 WHERE ?1 = 'file' AND f.workspace_path IN (SELECT value FROM json_each(?2)))
               SELECT r.run_id AS "run!: i64", r.address AS "address!: String", r.sha256,
                      r.created_at AS "created_at!: OffsetDateTime"
               FROM readers x CROSS JOIN readings r ON r.run_id = x.run AND r.kind = ?1
               UNION ALL
               SELECT m.run_id, f.workspace_path, f.sha256, m.created_at
               FROM readers x CROSS JOIN messages m ON m.run_id = x.run JOIN files f ON f.message_id = m.id
               WHERE ?1 = 'file' AND f.workspace_path IS NOT NULL"#,
            kind,
            names
        );
        let rows = rows.fetch_all(&mut *db).await?;
        // A page that was led to from another address is known by both, in whichever order the run has read them. Its text
        // was then in view since the first time.
        let meant: BTreeSet<_> =
            rows.iter().filter(|row| is_it(&row.address)).map(|row| (row.run, row.sha256.clone())).collect();
        let (mut seeds, mut is_noted) = (Vec::new(), true);
        for row in rows {
            let is_named = is_it(&row.address);
            let of = (row.run, row.sha256);
            if !is_named && (of.1.is_none() || !meant.contains(&of)) {
                continue;
            }
            seeds.push((row.run, Some(row.created_at)));
            let sha256 = of.1;
            is_noted &= sha256.is_some();
            // Also as it was saved before an update.
            let plain = if kind == Read::Page { page_address(&row.address) } else { None };
            for address in plain.iter().filter(|plain| **plain != row.address).chain([&row.address]) {
                sqlx::query!(
                    "INSERT OR IGNORE INTO taken_back (kind, address, sha256, created_at) VALUES (?, ?, ?, ?)",
                    kind,
                    address,
                    sha256,
                    now
                )
                .execute(&mut *db)
                .await?;
            }
        }
        if seeds.is_empty() {
            return Err(refused(match kind {
                Read::Page => "No run has read a page at this address. Check it against the run that you have in mind.",
                Read::File => "No run has read this file. Give its path in the workspace.",
            }));
        }
        Ok((in_view(db, seeds, true).await?, is_noted))
    }
}

/// What the owner has taken back of what a run has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// All of it: the run itself, or one that it is a worker of.
    Run,
    /// A page or a file that it has in view.
    Read,
}

async fn gone(db: &mut SqliteConnection, run: i64) -> Result<Option<Gone>, Error> {
    let of = sqlx::query!(
        r#"WITH RECURSIVE led(run) AS (
             SELECT ?1 UNION SELECT w.parent_run FROM led JOIN workers w ON w.run_id = led.run WHERE w.parent_run IS NOT NULL)
           SELECT EXISTS (SELECT 1 FROM led CROSS JOIN taken_back t ON t.kind = 'run' AND t.address = CAST(led.run AS TEXT))
                    AS "is_run!: bool",
                  EXISTS (SELECT 1 FROM taken_back WHERE kind IN ('page','file')) AS "is_any_read!: bool""#,
        run
    );
    let of = of.fetch_one(&mut *db).await?;
    if of.is_run || !of.is_any_read {
        return Ok(of.is_run.then_some(Gone::Run));
    }
    let behind = Json(behind(db, run).await?);
    // Of what was read before its text was noted, nobody can say whether it is the same when it is read again.
    let seeds = sqlx::query!(
        r#"SELECT r.run_id AS "run!: i64", r.created_at AS "at!: OffsetDateTime"
           FROM json_each(?1) n CROSS JOIN readings r ON r.run_id = n.value
           CROSS JOIN taken_back t ON t.kind = r.kind AND t.address = r.address
           WHERE r.sha256 = t.sha256
             OR t.sha256 IS NULL AND r.sha256 IS NULL AND julianday(r.created_at) <= julianday(t.created_at)
           UNION ALL
           SELECT m.run_id, m.created_at
           FROM json_each(?1) n CROSS JOIN messages m ON m.run_id = n.value CROSS JOIN files f ON f.message_id = m.id
           CROSS JOIN taken_back t ON t.kind = 'file' AND t.address = f.workspace_path AND t.sha256 = f.sha256"#,
        behind
    );
    let seeds: Vec<_> = seeds.fetch_all(&mut *db).await?.into_iter().map(|row| (row.run, Some(row.at))).collect();
    Ok(in_view(db, seeds, true).await?.contains_key(&run).then_some(Gone::Read))
}

/// Refuses to save anything from a run that the owner has taken back, or from a worker of it, and, if it is marked as
/// `outside`, from one that has something in view that they have taken everything back from. To be called in the
/// transaction that saves it, because they can do so while a judge is asked.
pub(super) async fn check_learnable(db: &mut SqliteConnection, run: i64, outside: bool) -> Result<(), Error> {
    match gone(db, run).await? {
        Some(Gone::Run) => Err(refused(
            "The user has taken back what came from this run, so nothing of it is saved. Go on without saving it.",
        )),
        Some(Gone::Read) if outside => Err(refused(
            "The user has taken back what was learned from a page or a file that you have read, so nothing of this \
             conversation is saved. Go on without saving it.",
        )),
        _ => Ok(()),
    }
}

/// Notes that nothing is learned from a run that ends after all that it has was taken back. To be called in the transaction
/// that ends it: what ended before, [`Store::undo_from`] has noted, and nothing is learned from a run that goes on.
pub(super) async fn note_ended(db: &mut SqliteConnection, run: i64) -> Result<(), Error> {
    if let Some(gone) = gone(db, run).await? {
        unlearn(db, &View::from([(run, None)]), gone == Gone::Run).await?;
    }
    Ok(())
}

async fn unlearn(db: &mut SqliteConnection, view: &View, said: bool) -> Result<(), Error> {
    let listed = listed(view)?;
    sqlx::query!(
        "INSERT INTO unlearned_runs (run_id, said) SELECT value ->> 0, ?2 FROM json_each(?1) WHERE TRUE
         ON CONFLICT (run_id) DO UPDATE SET said = said OR excluded.said",
        listed,
        said
    )
    .execute(db)
    .await?;
    Ok(())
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
    // From which run on up to which one each part of a conversation is done with.
    let mut parts: Vec<(i64, std::ops::RangeInclusive<i64>)> = Vec::new();
    while !open.is_empty() {
        // The first runs come first, so that the others are in such a part already.
        open.sort_unstable();
        let mut new = View::new();
        for (run, since) in open.drain(..) {
            let is_known = match view.get(&run) {
                None => false,
                Some(None) => true,
                Some(Some(known)) => since.is_some_and(|since| since >= *known),
            };
            if !is_known {
                view.insert(run, since);
                new.insert(run, since);
            }
        }
        let listed = listed(&new)?;
        let workers = sqlx::query_scalar!(
            r#"WITH seen(run, since) AS (SELECT value ->> 0, value ->> 1 FROM json_each(?))
               SELECT w.run_id AS "run!" FROM seen n CROSS JOIN workers w ON w.parent_run = n.run
               CROSS JOIN runs r ON r.id = w.run_id
               WHERE n.since IS NULL OR julianday(r.created_at) >= julianday(n.since)"#,
            listed
        );
        open.extend(workers.fetch_all(&mut *db).await?.into_iter().map(|run| (run, None)));
        if !later {
            continue;
        }
        let reports = sqlx::query!(
            r#"WITH seen(run) AS (SELECT value ->> 0 FROM json_each(?))
               SELECT f.report_run AS "run!: i64", r.ended_at AS "ended_at: OffsetDateTime"
               FROM seen n CROSS JOIN workers w ON w.run_id = n.run CROSS JOIN workflows f ON f.id = w.workflow_id
               CROSS JOIN runs r ON r.id = w.run_id
               WHERE f.report_run IS NOT NULL"#,
            listed
        );
        open.extend(reports.fetch_all(&mut *db).await?.into_iter().map(|report| (report.run, report.ended_at)));
        let threads = sqlx::query!(
            r#"WITH seen(run) AS (SELECT value ->> 0 FROM json_each(?))
               SELECT r.id AS "run!: i64", r.thread_id FROM seen n CROSS JOIN runs r ON r.id = n.run ORDER BY r.id"#,
            listed
        );
        for row in threads.fetch_all(&mut *db).await? {
            let (run, thread) = (row.run, row.thread_id);
            if parts.iter().any(|(of, part)| *of == thread && part.contains(&run)) {
                continue;
            }
            // One that greets after `/new` has nothing of those before it.
            let greeting = sqlx::query_scalar!(
                r#"SELECT id AS "id!" FROM runs n INDEXED BY runs_thread
                   WHERE thread_id = ? AND id > ? AND kind <> 'notice' AND kind = 'chat' AND hops = 0
                     AND (SELECT hidden FROM messages WHERE run_id = n.id ORDER BY id LIMIT 1)
                   ORDER BY id LIMIT 1"#,
                thread,
                run
            );
            let last = greeting.fetch_optional(&mut *db).await?.map_or(i64::MAX, |greeting| greeting - 1);
            let after = sqlx::query_scalar!(
                r#"SELECT id AS "id!" FROM runs INDEXED BY runs_thread
                   WHERE thread_id = ? AND id > ? AND id <= ? AND kind <> 'notice'"#,
                thread,
                run,
                last
            );
            open.extend(after.fetch_all(&mut *db).await?.into_iter().map(|run| (run, None)));
            parts.push((thread, run..=last));
        }
    }
    Ok(view)
}

/// A view as one argument of a query.
type Listed = Json<Vec<(i64, Option<String>)>>;

fn listed(view: &View) -> Result<Listed, Error> {
    let one = |(run, since): (&i64, &Option<OffsetDateTime>)| {
        let since = since.map(|since| since.format(&Rfc3339).map_err(OcError::internal)).transpose()?;
        Ok((*run, since))
    };
    Ok(Json(view.iter().map(one).collect::<Result<_, Error>>()?))
}

/// The run itself and all that it can have in view something of: the other way round than [`in_view`], and without the times.
/// So only these have to be looked at for a single run, however much was ever taken back.
async fn behind(db: &mut SqliteConnection, run: i64) -> Result<BTreeSet<i64>, Error> {
    let (mut known, mut open) = (BTreeSet::new(), vec![run]);
    while let Some(run) = open.pop() {
        if !known.insert(run) {
            continue;
        }
        let thread = sqlx::query_scalar!("SELECT thread_id FROM runs WHERE id = ?", run);
        let thread = thread.fetch_one(&mut *db).await?;
        let greeting = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs n INDEXED BY runs_thread
               WHERE thread_id = ? AND id <= ? AND kind <> 'notice' AND kind = 'chat' AND hops = 0
                 AND (SELECT hidden FROM messages WHERE run_id = n.id ORDER BY id LIMIT 1)
               ORDER BY id DESC LIMIT 1"#,
            thread,
            run
        );
        let first = greeting.fetch_optional(&mut *db).await?.unwrap_or_default();
        let before = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs INDEXED BY runs_thread
               WHERE thread_id = ? AND id BETWEEN ? AND ? AND kind <> 'notice'"#,
            thread,
            first,
            run
        );
        known.extend(before.fetch_all(&mut *db).await?);
        let from = sqlx::query_scalar!(
            r#"SELECT w.parent_run AS "run!: i64" FROM runs r INDEXED BY runs_thread CROSS JOIN workers w ON w.run_id = r.id
               WHERE r.thread_id = ?1 AND r.id BETWEEN ?2 AND ?3 AND r.kind <> 'notice' AND w.parent_run IS NOT NULL
               UNION
               SELECT w.run_id FROM runs r INDEXED BY runs_thread
               CROSS JOIN workflows f INDEXED BY workflows_report ON f.report_run = r.id
               CROSS JOIN workers w ON w.workflow_id = f.id
               WHERE r.thread_id = ?1 AND r.id BETWEEN ?2 AND ?3 AND r.kind <> 'notice'"#,
            thread,
            first,
            run
        );
        open.extend(from.fetch_all(&mut *db).await?);
    }
    Ok(known)
}

/// What one source has saved from there.
struct FromSource {
    source: Source,
    memories: Vec<i64>,
    versions: Vec<i64>,
}

/// The one of this source, which is added if there is none.
fn of(all: &mut Vec<FromSource>, source: Source) -> &mut FromSource {
    let at = all.iter().position(|of| of.source == source).unwrap_or_else(|| {
        all.push(FromSource { source, memories: Vec::new(), versions: Vec::new() });
        all.len() - 1
    });
    &mut all[at]
}

/// The changes that have added something from there, with what that was, and the same by the sources.
type Found = (BTreeMap<i64, Vec<Thing>>, Vec<FromSource>);

async fn learned(db: &mut SqliteConnection, view: &View, is_run: bool) -> Result<Found, Error> {
    let mut things = Vec::new();
    let mut by_source = Vec::new();
    let listed = listed(view)?;
    let memories = sqlx::query!(
        r#"WITH seen(run, since) AS MATERIALIZED (SELECT value ->> 0, value ->> 1 FROM json_each(?1))
           SELECT m.id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                  outside AS "outside: bool", purged_at IS NOT NULL AS "is_purged!: bool"
           FROM memories m CROSS JOIN seen n ON n.run = m.run_id
           WHERE source <> 'owner' AND (?2 OR outside AND NOT stated AND source <> 'harvest')
             AND (n.since IS NULL OR julianday(created_at) >= julianday(n.since))
           ORDER BY m.id"#,
        listed,
        is_run
    );
    for row in memories.fetch_all(&mut *db).await? {
        of(&mut by_source, row.source).memories.push(row.id);
        let is_out = matches!(row.state, MemoryState::Deleted | MemoryState::Rejected);
        if !is_out || row.is_purged {
            things.push(Thing { kind: Kind::Memory, item: row.id, text: row.content, outside: row.outside });
        }
    }
    let versions = sqlx::query!(
        r#"WITH seen(run, since) AS MATERIALIZED (SELECT value ->> 0, value ->> 1 FROM json_each(?1)),
             led(version, run) AS (
               SELECT id, run_id FROM skill_versions WHERE run_id IS NOT NULL
               UNION ALL SELECT d.version_id, r.run_id FROM drafts d CROSS JOIN draft_runs r ON r.draft_id = d.id
               WHERE d.version_id IS NOT NULL
               UNION ALL SELECT a.measured ->> 'to', j.value FROM acts a, json_each(a.measured, '$.failed') j
               WHERE a.loop = 'skills' AND a.act = 'rewrite'
               UNION ALL SELECT a.measured ->> 'to', a.measured ->> 'succeeded' FROM acts a
               WHERE a.loop = 'skills' AND a.act = 'rewrite')
           SELECT DISTINCT v.id AS "id!", s.name, v.source AS "source: Source", v.state AS "state: VersionState",
                  v.outside AS "outside: bool", s.purged_at IS NOT NULL AS "is_purged!: bool"
           FROM led l CROSS JOIN seen n ON n.run = l.run CROSS JOIN skill_versions v ON v.id = l.version
           JOIN skills s ON s.id = v.skill_id
           WHERE v.source <> 'owner' AND (?2 OR v.outside)
             AND (n.since IS NULL OR julianday(v.created_at) >= julianday(n.since))
           ORDER BY v.id"#,
        listed,
        is_run
    );
    for row in versions.fetch_all(&mut *db).await? {
        of(&mut by_source, row.source).versions.push(row.id);
        if row.state != VersionState::Rejected || row.is_purged {
            things.push(Thing { kind: Kind::Version, item: row.id, text: row.name, outside: row.outside });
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
        (_, Source::Owner) => format!("You have changed it since, by change {later}."),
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
    if !is_run && !task.outside {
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
    let is_from_there = |run: &i64| view.contains_key(run);
    let led = texts::led_to(db, &task).await?;
    if !is_added_there && !led.runs.iter().any(is_from_there) {
        return Ok(());
    }
    if is_added_there {
        // A text that a loop has written comes from what it went by.
        let of_work =
            |run: Option<i64>| run.as_ref().is_some_and(is_from_there) || led.by_loop.iter().any(is_from_there);
        let content = task.content_run.as_ref().is_some_and(is_from_there) || task.prompt.is_none() && of_work(None);
        if !content || task.prompt.is_some() && !of_work(task.prompt_run) {
            let why = "Its text was changed since. Delete it yourself if you do not want it.".to_owned();
            taken.left.push(Left { thing, why });
            return Ok(());
        }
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
    if view_since.is_some() && led.runs.iter().all(|run| Some(*run) == added_by || !is_from_there(run)) {
        return Ok(());
    }
    // Without a run it is the owner's own, if they have added the task.
    let is_known = |earlier: &texts::Earlier| earlier.led.is_known || added_by.is_none() && !earlier.outside;
    let clean = |earlier: &texts::Earlier| is_known(earlier) && !earlier.led.runs.iter().any(is_from_there);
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

/// Takes back the last step by which saving from this source became stricter, if without the runs that had something of this
/// it would not have been taken. Only runs are left out that the step has counted, as [`Store::withheld_effect`] does.
async fn loosen(
    tx: &mut Transaction<'static, Sqlite>,
    FromSource { source, memories, versions }: FromSource,
    now: OffsetDateTime,
    timezone: &str,
) -> Result<Option<Thing>, Error> {
    let step = sqlx::query!(
        r#"SELECT s.id AS "id!", a.change_id AS "change!: i64", a.created_at AS "created_at: OffsetDateTime", a.act,
                  a.measured ->> 'good' AS "good!: f64", a.measured ->> 'bad' AS "bad!: f64",
                  a.measured ->> 'good_without' AS "good_without!: f64", a.measured ->> 'bad_without' AS "bad_without!: f64",
                  a.measured ->> 'since' AS "since: OffsetDateTime",
                  (SELECT c.created_at FROM changed x JOIN changes c ON c.id = x.change_id
                   WHERE x.kind = 'source' AND x.item = s.id AND c.id < a.change_id ORDER BY c.id DESC LIMIT 1)
                    AS "last?: OffsetDateTime"
           FROM stricter s JOIN acts a ON a.loop = 'sources' AND a.item = s.id
           WHERE s.source = ? AND a.change_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = a.change_id)
           ORDER BY a.id DESC LIMIT 1"#,
        source
    );
    let Some(step) = step.fetch_optional(&mut **tx).await?.filter(|step| step.act == "stricter") else {
        return Ok(None);
    };
    let since = step.since.unwrap_or(step.created_at - Duration::days(SOURCE_DAYS.into()));
    let (memories, versions) = (Json(memories), Json(versions));
    let had = sqlx::query!(
        r#"SELECT COALESCE(SUM(good), 0) AS "good!: f64", COALESCE(SUM(NOT good), 0) AS "bad!: f64" FROM (
             SELECT r.verdict = 'met' AS good
             FROM runs r INDEXED BY runs_judged CROSS JOIN shown s ON s.run_id = r.id
             LEFT JOIN memories m ON s.kind = 'memory' AND m.id = s.item
             LEFT JOIN skill_versions v ON s.kind = 'skill' AND v.id = s.version_id
             WHERE r.verdict IN ('met','not_met') AND julianday(r.ended_at) >= julianday(?1)
               AND julianday(r.ended_at) <= julianday(?2) AND r.kind <> 'nightly'
               AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
               AND s.could_be_withheld AND COALESCE(m.source, v.source) = ?3
               AND (?4 IS NULL OR julianday(COALESCE(m.created_at, v.created_at)) >= julianday(?4))
             GROUP BY r.id
             HAVING NOT MAX(s.source_withheld)
                AND MAX(COALESCE(m.id IN (SELECT value FROM json_each(?5)), v.id IN (SELECT value FROM json_each(?6)))))"#,
        since,
        step.created_at,
        source,
        step.last,
        memories,
        versions
    );
    let had = had.fetch_one(&mut **tx).await?;
    if had.good + had.bad == 0.0 {
        return Ok(None);
    }
    let with = Counts { good: (step.good - had.good).max(0.0), bad: (step.bad - had.bad).max(0.0) };
    let without = Counts { good: step.good_without, bad: step.bad_without };
    let is_enough = with.good + with.bad >= f64::from(SOURCE_FEWEST);
    if is_enough && better(with, without) >= SOURCE_CERTAINTY
        || taken_back(tx, step.change, now, timezone).await?.is_some()
    {
        return Ok(None);
    }
    let text = "How strict saving is".to_owned();
    Ok(Some(Thing { kind: Kind::Source, item: step.id, text, outside: false }))
}
