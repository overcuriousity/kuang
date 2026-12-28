//! The confirmed runs that skills are drafted from, and what became of them. A run is in one draft at most, so nothing
//! is made of it twice.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::changes::Source;
use super::harvests::again_at;
use super::skills::{self, AddedVersion, NewVersion, Versioned};
use super::{Store, Usage};
use crate::error::Error;
use crate::memory::valid::{SkillText, typed};
use crate::tools::defs::{APPEND_MEMORY, RECALL, SKILL};

/// The tools with which a run only manages Kuang itself. Their calls are no step of the work.
pub(crate) const NO_STEPS: [&str; 3] = [APPEND_MEMORY, RECALL, SKILL];
/// With fewer calls there is no procedure.
const FEWEST_CALLS: i64 = 3;

/// A confirmed run, and what it was for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmed {
    pub run: i64,
    pub aim: String,
}

/// Runs that a model is asked about together.
#[derive(Debug, Clone)]
pub struct Group {
    /// The newest first.
    pub runs: Vec<Confirmed>,
    /// Where it is kept that a model has failed with them before.
    pub draft: Option<i64>,
    /// How often that was their fault.
    pub tries: u32,
}

/// Runs that a model has failed with and that are due again.
#[derive(Debug, Clone)]
pub enum Tried {
    Again(Group),
    /// One of them is no longer confirmed, so [`Store::release_draft`] has to set the others free.
    Broken(i64),
}

/// What the answer of a model has led to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drafted {
    Saved(Box<Versioned>),
    /// There was nothing to learn, it is known, or the owner does not want it.
    Nothing,
    /// Nothing was saved, because one of the runs is no longer confirmed or was drafted from in the meantime.
    Outdated,
}

impl Store {
    /// The confirmed runs of this user that have ended since then, did enough and are in no draft, the newest first.
    pub async fn runs_to_draft_from(&self, username: &str, since: OffsetDateTime) -> Result<Vec<Confirmed>, Error> {
        let no_steps = Json(NO_STEPS);
        let rows = sqlx::query!(
            r#"SELECT id AS "id!: i64", aim AS "aim!: String" FROM confirmed_runs r
               WHERE username = ?1 COLLATE NOCASE AND julianday(ended_at) >= julianday(?2)
                 AND NOT EXISTS (SELECT 1 FROM draft_runs WHERE run_id = r.id)
                 -- As `has_run` says it.
                 AND (SELECT COUNT(*) FROM steps
                      WHERE run_id = r.id AND kind = 'tool' AND name NOT IN (SELECT value FROM json_each(?3))
                        AND (status = 'done' OR name = 'execute_shell' AND status = 'failed' AND outside)) >= ?4
               ORDER BY id DESC"#,
            username,
            since,
            no_steps,
            FEWEST_CALLS
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| Confirmed { run: row.id, aim: typed(&row.aim).to_owned() }).collect())
    }

    /// The next runs that a model has failed with, once their pause is over.
    pub async fn tried_draft(&self, now: OffsetDateTime) -> Result<Option<Tried>, Error> {
        let mut tx = self.pool.begin().await?;
        let Some(draft) = sqlx::query!(
            r#"SELECT id AS "id!", tries AS "tries: u32" FROM drafts
               WHERE status = 'trying' AND julianday(again_at) <= julianday(?) ORDER BY again_at, id LIMIT 1"#,
            now
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let rows = sqlx::query!(
            r#"SELECT d.run_id, r.aim AS "aim?: String"
               FROM draft_runs d LEFT JOIN confirmed_runs r ON r.id = d.run_id
               WHERE d.draft_id = ? ORDER BY d.run_id DESC"#,
            draft.id
        )
        .fetch_all(&mut *tx)
        .await?;
        let confirmed = |(run, aim): (i64, Option<String>)| Some(Confirmed { run, aim: typed(&aim?).to_owned() });
        let runs: Option<Vec<_>> = rows.into_iter().map(|row| confirmed((row.run_id, row.aim))).collect();
        Ok(Some(match runs {
            Some(runs) => Tried::Again(Group { runs, draft: Some(draft.id), tries: draft.tries }),
            None => Tried::Broken(draft.id),
        }))
    }

    /// Forgets that a model has failed with these runs, so that they can be in another draft.
    pub async fn release_draft(&self, draft: i64) -> Result<(), Error> {
        let mut tx = self.write().await?;
        sqlx::query!(
            "DELETE FROM draft_runs WHERE draft_id = (SELECT id FROM drafts WHERE id = ? AND status = 'trying')",
            draft
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!("DELETE FROM drafts WHERE id = ? AND status = 'trying'", draft).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Notes that a model gave nothing that can be used for these runs, so that they are tried again after a pause, or
    /// passed over when that has counted the third time. Gives where that is kept, or nothing, with nothing saved, when
    /// the runs can no longer be drafted from together.
    pub async fn fail_draft(
        &self,
        group: &Group,
        counts: bool,
        backend: Option<&str>,
        usage: Usage,
        now: OffsetDateTime,
    ) -> Result<Option<i64>, Error> {
        let mut tx = self.write().await?;
        if !stands(&mut tx, group).await? {
            return Ok(None);
        }
        let tries = i64::from(group.tries) + i64::from(counts);
        let again_at = again_at(tries, now);
        let status = if again_at.is_some() { "trying" } else { "failed" };
        let end = End { status, version: None, tries, again_at };
        let draft = write(&mut tx, group, end, backend, usage, now).await?;
        tx.commit().await?;
        Ok(Some(draft))
    }

    /// Saves what a model has learned from these runs, nothing or a skill, and that they are done with, all at once.
    ///
    /// The skill is from outside if one of the runs was. One that the owner has deleted or refused does not come back,
    /// and neither does its text under another name.
    pub async fn end_draft(
        &self,
        group: &Group,
        learned: Option<SkillText>,
        backend: &str,
        usage: Usage,
        now: OffsetDateTime,
    ) -> Result<Drafted, Error> {
        let mut tx = self.write().await?;
        if !stands(&mut tx, group).await? {
            return Ok(Drafted::Outdated);
        }
        let saved = match learned {
            Some(text) if !is_refused(&mut tx, &text).await? => {
                let SkillText { name, summary, documentation } = text;
                let outside = is_outside(&mut tx, group).await?;
                let version = NewVersion { name, summary, documentation, source: Source::Draft, outside, asked: None };
                match skills::add(&mut tx, version, now).await? {
                    AddedVersion::New(saved) => Some(saved),
                    AddedVersion::Known(_) => None,
                }
            }
            _ => None,
        };
        let version = saved.as_ref().map(|saved| saved.version.id);
        let status = if version.is_some() { "done" } else { "nothing" };
        let end = End { status, version, tries: i64::from(group.tries), again_at: None };
        write(&mut tx, group, end, Some(backend), usage, now).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(saved.map_or(Drafted::Nothing, |saved| Drafted::Saved(Box::new(saved))))
    }
}

struct End {
    status: &'static str,
    version: Option<i64>,
    tries: i64,
    again_at: Option<OffsetDateTime>,
}

fn ids(group: &Group) -> Json<Vec<i64>> {
    Json(group.runs.iter().map(|confirmed| confirmed.run).collect())
}

/// Whether all of the runs are still confirmed, and in no other draft.
async fn stands(db: &mut SqliteConnection, group: &Group) -> Result<bool, Error> {
    let runs = ids(group);
    let free = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM confirmed_runs r LEFT JOIN draft_runs d ON d.run_id = r.id
           WHERE r.id IN (SELECT value FROM json_each(?1)) AND d.draft_id IS ?2
             AND (?2 IS NULL OR EXISTS (SELECT 1 FROM drafts WHERE id = ?2 AND status = 'trying'))"#,
        runs,
        group.draft
    )
    .fetch_one(db)
    .await?;
    Ok(usize::try_from(free).is_ok_and(|free| free == group.runs.len()))
}

async fn is_outside(db: &mut SqliteConnection, group: &Group) -> Result<bool, Error> {
    let runs = ids(group);
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM runs WHERE id IN (SELECT value FROM json_each(?1)) AND outside)
               OR EXISTS (SELECT 1 FROM skill_reads x JOIN skill_versions v ON v.id = x.version_id
                          WHERE x.run_id IN (SELECT value FROM json_each(?1)) AND v.outside) AS "outside!: bool""#,
        runs
    )
    .fetch_one(db)
    .await?)
}

/// Whether the owner has deleted the skill of this name or one with this text, or has refused each version of it.
async fn is_refused(db: &mut SqliteConnection, text: &SkillText) -> Result<bool, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM skills s WHERE s.name = ?1 AND (s.state = 'deleted' OR s.version_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM skill_versions WHERE skill_id = s.id AND state = 'waiting')))
             OR EXISTS (SELECT 1 FROM skill_versions v JOIN skills s ON s.id = v.skill_id
                        WHERE s.state = 'deleted' AND v.documentation = ?2) AS "refused!: bool""#,
        text.name,
        text.documentation
    )
    .fetch_one(db)
    .await?)
}

/// In the place of what is kept about earlier tries, if there is something. Gives where it is kept.
async fn write(
    db: &mut SqliteConnection,
    group: &Group,
    end: End,
    backend: Option<&str>,
    usage: Usage,
    now: OffsetDateTime,
) -> Result<i64, Error> {
    let End { status, version, tries, again_at } = end;
    let tokens = i64::from(usage.input) + i64::from(usage.output);
    let (now, again_at) = (now.to_offset(UtcOffset::UTC), again_at.map(|time| time.to_offset(UtcOffset::UTC)));
    if let Some(draft) = group.draft {
        sqlx::query!(
            "UPDATE drafts SET status = ?, version_id = ?, backend = COALESCE(?, backend), tokens = tokens + ?,
                               tries = ?, again_at = ?, created_at = ?
             WHERE id = ?",
            status,
            version,
            backend,
            tokens,
            tries,
            again_at,
            now,
            draft
        )
        .execute(db)
        .await?;
        return Ok(draft);
    }
    let draft = sqlx::query!(
        "INSERT INTO drafts (status, version_id, backend, tokens, tries, again_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        status,
        version,
        backend,
        tokens,
        tries,
        again_at,
        now
    )
    .execute(&mut *db)
    .await?
    .last_insert_rowid();
    let runs = ids(group);
    sqlx::query!("INSERT INTO draft_runs (run_id, draft_id) SELECT value, ?2 FROM json_each(?1)", runs, draft)
        .execute(db)
        .await?;
    Ok(draft)
}
