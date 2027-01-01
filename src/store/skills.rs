//! Skills: procedures under a name, each with its versions. The text of a version never changes, and one at a time is in
//! use. Only that one is given to a model. The owner alone has any.

use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{Sqlite, SqliteConnection, Transaction};
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

use super::changes::{Changed, Kind, NewChange, Source, What, before_last, record};
use super::decisions::{self, About, Judged};
use super::index::{Indexed, drop_words, set_words};
use super::memories::Asked;
use super::{Store, Verdict, origins, purged};
use crate::error::Error;
use crate::memory::valid::first_line;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum SkillState {
    Active,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum VersionState {
    /// For the owner's approval, from before an update: no version is made like this any more. No model is given it.
    Waiting,
    /// It is or was in use, or can be.
    Approved,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub id: i64,
    pub name: String,
    pub state: SkillState,
    /// The version in use. Of a deleted skill, the one that was. Nothing while no version is in use.
    pub current: Option<SkillVersion>,
    /// How many versions wait from before an update.
    pub waiting: u32,
    /// Of the version in use.
    pub rate: Rate,
    /// It has failed too often and is out of use until it gets another version.
    pub suspended: Option<Suspended>,
}

/// What the loop of skills had counted of the last version when it took the skill out of use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Suspended {
    pub failed: u32,
    pub uses: u32,
}

impl Suspended {
    /// For the owner.
    pub fn told(self) -> String {
        let Self { failed, uses } = self;
        format!(
            "Suspended, because it failed in {failed} of {uses} runs and other texts did not help. It is used again once new \
             confirmed work gives it another version, or you do."
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillVersion {
    pub id: i64,
    pub skill_id: i64,
    /// Counted for each skill from 1.
    pub version: u32,
    pub summary: String,
    pub documentation: String,
    pub state: VersionState,
    pub source: Source,
    /// It was written with content from outside in view, or after a version that was and that nobody had cleared. That
    /// stays so when the owner takes over its text.
    pub outside: bool,
    /// A loop has had it written in place of one that failed.
    pub revised: bool,
    pub run_id: Option<i64>,
    pub created_at: OffsetDateTime,
}

impl SkillVersion {
    /// Who has written it. What a loop has had written is kept as a draft with a mark, until the owner takes it over.
    pub fn author(&self) -> Source {
        if self.revised && self.source != Source::Owner { Source::Regulator } else { self.source }
    }
}

/// How the runs have ended that read a version. Those without a clear verdict do not count, nor does one that has saved
/// a newer version, because it did not go by this one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rate {
    pub met: u32,
    pub not_met: u32,
}

/// The texts are redacted, and have passed [`crate::memory::valid::skill`].
#[derive(Debug, Clone)]
pub struct NewVersion {
    pub name: String,
    /// Without one, the first line of the documentation stands in for it.
    pub summary: Option<String>,
    pub documentation: String,
    pub source: Source,
    /// Content from outside was in view.
    pub outside: bool,
    /// The call that saves it, if one does.
    pub asked: Option<Asked>,
}

/// A version with its skill as that is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Versioned {
    pub skill: Skill,
    pub version: SkillVersion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddedVersion {
    /// Also when the same call comes again, or when the text of a model has become the owner's.
    New(Versioned),
    /// This one has the same text. Something automatic is also given one that is not in use.
    Known(Versioned),
}

impl AddedVersion {
    /// What an answer about it is saved with.
    pub(super) fn about(&self) -> About {
        match self {
            Self::New(saved) => About::Skill(Some(saved.version.id)),
            Self::Known(_) => About::Skill(None),
        }
    }
}

/// A run that has read a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reader {
    pub run: i64,
    /// The newest that it has read.
    pub version: u32,
    pub verdict: Verdict,
    pub at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SkillFilter {
    pub state: Option<SkillState>,
    /// Only those with a version that can be read.
    pub usable: bool,
    /// Nothing for all of them.
    pub limit: Option<u32>,
}

/// What a change can change of a skill. Saved as JSON in the log, so a change of its form needs a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Standing {
    state: SkillState,
    version_id: Option<i64>,
}

/// As [`Standing`], of a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct VersionStanding {
    state: VersionState,
    /// The owner can take over the text of a model.
    source: Source,
}

impl Store {
    /// Adds a version, which is in use at once, and the skill if there is none of this name. Nothing is added if the
    /// version in use has the same text; from the owner, that makes it the owner's. A deleted skill comes back with the
    /// new version, but not with its earlier text.
    pub async fn add_version(&self, version: NewVersion, now: OffsetDateTime) -> Result<AddedVersion, Error> {
        self.add_judged_version(version, None, now).await
    }

    /// As [`Store::add_version`], with what a judge has said about it before.
    pub async fn add_judged_version(
        &self,
        version: NewVersion,
        judged: Option<&Judged>,
        now: OffsetDateTime,
    ) -> Result<AddedVersion, Error> {
        self.add_version_by(version.source, version, judged, now).await
    }

    /// As [`Store::add_version`], for a call that the owner has approved. The change is the owner's then, which clears
    /// the version.
    pub(crate) async fn add_approved_version(
        &self,
        version: NewVersion,
        now: OffsetDateTime,
    ) -> Result<AddedVersion, Error> {
        self.add_version_by(Source::Owner, version, None, now).await
    }

    async fn add_version_by(
        &self,
        by: Source,
        version: NewVersion,
        judged: Option<&Judged>,
        now: OffsetDateTime,
    ) -> Result<AddedVersion, Error> {
        let mut tx = self.write().await?;
        if let Some(asked) = &version.asked
            && let Some(before) = saved_by(&mut tx, asked.run, asked.message, &asked.call).await?
        {
            return Ok(AddedVersion::New(before));
        }
        let run = version.asked.as_ref().map(|asked| asked.run);
        if let Some(run) = run.filter(|_| by != Source::Owner) {
            origins::check_learnable(&mut tx, run, version.outside).await?;
        }
        let added = add(&mut tx, by, version, now).await?;
        let known = match &added {
            AddedVersion::Known(Versioned { version, .. }) if version.state == VersionState::Approved => Some(version),
            AddedVersion::New(_) | AddedVersion::Known(_) => None,
        };
        // The owner has read or written this text, so that the one that is there needs no judge either.
        if by == Source::Owner
            && let Some(known) = known
            && is_uncleared(&mut tx, known.id).await?
        {
            let item = changed_version(known, known.state, known.source)?;
            record(&mut tx, NewChange { run, ..NewChange::by_owner(What::Approved, now) }, &[item]).await?;
        }
        if let Some(judged) = judged {
            let about = known.map_or(added.about(), |known| About::Skill(Some(known.id)));
            decisions::save(&mut tx, judged, about, run, now).await?;
        }
        tx.commit().await?;
        self.nudge_librarian();
        Ok(added)
    }

    /// Puts an approved version in use, by its number within the skill. False when there is none, when it is in use
    /// already, or when the skill is deleted.
    pub async fn choose_version(&self, skill: i64, version: u32) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(skill) = find(&mut tx, skill).await?.filter(Skill::is_active) else { return Ok(false) };
        let versions = versions_of(&mut tx, skill.id).await?;
        let wanted = |of: &&SkillVersion| of.version == version && of.state == VersionState::Approved;
        let Some(version) = versions.iter().find(wanted).filter(|of| Some(of.id) != skill.standing().version_id) else {
            return Ok(false);
        };
        let item = changed(&skill, Standing { version_id: Some(version.id), ..skill.standing() })?;
        self.record_by_owner(tx, What::Chosen, &[item]).await
    }

    /// Decides about one version that waits from before an update: the newest of a skill is put in use, and those
    /// before it are rejected first. It is rejected too if the version in use is newer or has the same text. One that
    /// the owner had taken out of use, after which it waited again, is rejected before all others and does not count.
    /// False when none waits. What waits for a deleted skill does so until that is brought back.
    pub(crate) async fn use_waiting_version(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let next = sqlx::query!(
            r#"SELECT v.id AS "id!", EXISTS (
                 SELECT 1 FROM changed c JOIN skill_versions o ON o.id = c.item
                 WHERE c.kind = 'version' AND o.skill_id = v.skill_id
                   AND o.summary = v.summary AND o.documentation = v.documentation
                   AND c.change_id = (SELECT MAX(change_id) FROM changed WHERE kind = 'version' AND item = v.id)
                   AND c.before ->> 'state' = 'approved' AND c.after ->> 'state' <> 'approved'
               ) AS "taken_back!: bool"
               FROM skill_versions v JOIN skills s ON s.id = v.skill_id
               WHERE v.state = 'waiting' AND s.state = 'active' ORDER BY v.skill_id, 2 DESC, v.version LIMIT 1"#
        );
        let Some(next) = next.fetch_optional(&mut *tx).await? else { return Ok(false) };
        let Versioned { skill, version } = versioned(&mut tx, next.id).await?;
        let gives_way = next.taken_back
            || skill.waiting > 1
            || skill.current.as_ref().is_some_and(|current| {
                current.version > version.version
                    || (&current.summary, &current.documentation) == (&version.summary, &version.documentation)
            });
        let (what, items) = if gives_way {
            (What::Rejected, vec![changed_version(&version, VersionState::Rejected, version.source)?])
        } else {
            let in_use = changed(&skill, Standing { version_id: Some(version.id), ..skill.standing() })?;
            (What::Approved, vec![changed_version(&version, VersionState::Approved, version.source)?, in_use])
        };
        record(&mut tx, NewChange::by_update(what, now), &items).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Its versions stay. False when it is not active.
    pub async fn delete_skill(&self, id: i64) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(skill) = find(&mut tx, id).await?.filter(Skill::is_active) else { return Ok(false) };
        let item = changed(&skill, Standing { state: SkillState::Deleted, ..skill.standing() })?;
        self.record_by_owner(tx, What::Deleted, &[item]).await
    }

    /// Brings a deleted skill back with the version that was in use. If that was taken back, another one can be chosen.
    /// False when it is not deleted, or when it has no version but rejected ones.
    pub async fn restore_skill(&self, id: i64) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if purged::is_purged(&mut tx, Kind::Skill, id).await? {
            return Ok(false);
        }
        let deleted = |skill: &Skill| !skill.is_active();
        let Some(skill) = find(&mut tx, id).await?.filter(deleted) else { return Ok(false) };
        if versions_of(&mut tx, id).await?.iter().all(|version| version.state == VersionState::Rejected) {
            return Ok(false);
        }
        let item = changed(&skill, Standing { state: SkillState::Active, ..skill.standing() })?;
        self.record_by_owner(tx, What::Restored, &[item]).await
    }

    async fn record_by_owner(
        &self,
        mut tx: Transaction<'static, Sqlite>,
        what: What,
        items: &[Changed],
    ) -> Result<bool, Error> {
        record(&mut tx, NewChange::by_owner(what, OffsetDateTime::now_utc()), items).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Whatever its state is. Names are the same whatever their case.
    pub async fn skill(&self, name: &str) -> Result<Option<Skill>, Error> {
        let mut tx = self.pool.begin().await?;
        named(&mut tx, name).await
    }

    /// As [`Store::skill`], by number. Nothing for one that was deleted for good.
    pub async fn skill_with_id(&self, id: i64) -> Result<Option<Skill>, Error> {
        let mut tx = self.pool.begin().await?;
        if purged::is_purged(&mut tx, Kind::Skill, id).await? {
            return Ok(None);
        }
        find(&mut tx, id).await
    }

    /// By name.
    pub async fn skills(&self, filter: &SkillFilter) -> Result<Vec<Skill>, Error> {
        let mut tx = self.pool.begin().await?;
        let limit = filter.limit.map_or(-1, i64::from);
        let ids = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM skills
               WHERE purged_at IS NULL AND (?1 IS NULL OR state = ?1) AND (NOT ?2 OR (state = 'active' AND version_id IS NOT NULL))
               ORDER BY name LIMIT ?3"#,
            filter.state,
            filter.usable,
            limit
        )
        .fetch_all(&mut *tx)
        .await?;
        all(&mut tx, ids).await
    }

    /// Those with a version in use that the owner has written, the newest of these first, by their numbers.
    pub(crate) async fn newest_skills_of_owner(&self, most: u32) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT s.id AS "id!" FROM skills s JOIN skill_versions v ON v.id = s.version_id
               WHERE s.state = 'active' AND v.source = 'owner' ORDER BY v.id DESC LIMIT ?"#,
            most
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The versions that were written with content from outside in view and that a model can have been given: in a
    /// prompt, in what it has read, or in what it has found, which nothing keeps. Those are all that were approved once,
    /// because a conversation still has what it was given when the approval is undone.
    pub(crate) async fn versions_from_outside(&self) -> Result<Vec<SkillVersion>, Error> {
        Ok(sqlx::query_as!(
            SkillVersion,
            r#"SELECT id AS "id!", skill_id, version AS "version: u32", summary, documentation,
                      state AS "state: VersionState", source AS "source: Source", outside AS "outside: bool",
                      revised AS "revised: bool", run_id,
                      created_at AS "created_at: OffsetDateTime"
               FROM skill_versions v
               WHERE outside AND documentation <> ''
                 AND EXISTS (SELECT 1 FROM changed WHERE kind = 'version' AND item = v.id
                                                                 AND after ->> 'state' = 'approved')"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The newest first.
    pub async fn versions(&self, skill: i64) -> Result<Vec<SkillVersion>, Error> {
        versions_of(&mut *self.pool.acquire().await?, skill).await
    }

    /// Whatever its state is.
    pub async fn version(&self, id: i64) -> Result<Option<SkillVersion>, Error> {
        find_version(&mut *self.pool.acquire().await?, id).await
    }

    /// The last runs that have read a version of this skill, the newest first.
    pub async fn readers(&self, skill: i64, most: u32) -> Result<Vec<Reader>, Error> {
        Ok(sqlx::query_as!(
            Reader,
            r#"SELECT r.id AS "run!", MAX(v.version) AS "version!: u32", r.verdict AS "verdict!: Verdict",
                      r.created_at AS "at!: OffsetDateTime"
               FROM skill_versions v JOIN skill_reads x ON x.version_id = v.id JOIN runs r ON r.id = x.run_id
               WHERE v.skill_id = ? AND NOT r.for_case GROUP BY r.id ORDER BY r.id DESC LIMIT ?"#,
            skill,
            most
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Gives the skill if it has a version in use, and notes that the run has read that.
    pub async fn read_skill(&self, run: i64, name: &str) -> Result<Option<Skill>, Error> {
        let mut tx = self.write().await?;
        let Some(skill) = named(&mut tx, name).await?.filter(Skill::is_active) else { return Ok(None) };
        let Some(current) = &skill.current else { return Ok(None) };
        sqlx::query!("INSERT OR IGNORE INTO skill_reads (run_id, version_id) VALUES (?, ?)", run, current.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(skill))
    }
}

impl Skill {
    pub fn is_active(&self) -> bool {
        self.state == SkillState::Active
    }

    fn standing(&self) -> Standing {
        Standing { state: self.state, version_id: self.current.as_ref().map(|version| version.id) }
    }
}

impl SkillVersion {
    fn standing(&self) -> VersionStanding {
        VersionStanding { state: self.state, source: self.source }
    }

    pub fn waits(&self) -> bool {
        self.state == VersionState::Waiting
    }
}

/// For a transaction that saves more than the version.
pub(super) async fn add(
    db: &mut SqliteConnection,
    by: Source,
    new: NewVersion,
    now: OffsetDateTime,
) -> Result<AddedVersion, Error> {
    let there = named(db, &new.name).await?;
    let is_active = there.as_ref().is_some_and(Skill::is_active);
    let in_use = there.as_ref().filter(|_| is_active).and_then(|skill| skill.current.clone());
    let versions = match &there {
        Some(skill) => versions_of(db, skill.id).await?,
        None => Vec::new(),
    };
    let summary = new.summary.clone().unwrap_or_else(|| first_line(&new.documentation));
    // Without a summary, nothing is said against the one that is there.
    let same = |of: &&SkillVersion| {
        of.documentation == new.documentation && new.summary.as_ref().is_none_or(|summary| of.summary == *summary)
    };
    let known = if let Some(current) = in_use.as_ref().filter(same) {
        Some(current)
    } else if new.source.is_automatic() {
        // Nobody has asked for what was replaced, rejected or deleted to come back.
        versions.iter().find(same)
    } else if is_active && new.source == Source::Owner {
        versions.iter().filter(|version| version.waits()).find(same)
    } else {
        None
    };
    if let Some((skill, version)) = there.clone().zip(known) {
        if new.source == Source::Owner && (version.source, version.state) != (Source::Owner, VersionState::Approved) {
            return taken_over(db, &skill, version, now).await.map(AddedVersion::New);
        }
        return Ok(AddedVersion::Known(Versioned { skill, version: version.clone() }));
    }

    let waiting: Vec<&SkillVersion> =
        versions.iter().filter(|version| is_active && version.waits()).filter(same).collect();
    let follows_outside = waiting.iter().any(|version| version.outside)
        || match &in_use {
            Some(current) => is_uncleared(db, current.id).await?,
            None => false,
        }
        || match &new.asked {
            Some(asked) => has_read_uncleared(db, &[asked.run]).await?,
            None => false,
        };
    // What a model writes after it has read such a text can be that text again. What the owner writes is the owner's.
    let outside = new.outside || new.source != Source::Owner && follows_outside;
    let state = VersionState::Approved;
    let id = match &there {
        Some(skill) => skill.id,
        None => insert_skill(db, &new.name, now).await?,
    };
    let number = versions.first().map_or(1, |newest| newest.version + 1);
    let version =
        insert_version(db, id, number, &NewVersion { summary: Some(summary), outside, ..new.clone() }, state, now)
            .await?;

    let after = Standing { state: SkillState::Active, version_id: Some(version) };
    let added = Changed {
        kind: Kind::Version,
        item: version,
        before: None,
        after: written(VersionStanding { state, source: new.source })?,
    };
    let mut items = vec![added];
    // There is nothing left for the owner to decide about one from before an update with the same text.
    for waiting in waiting {
        items.push(changed_version(waiting, VersionState::Approved, waiting.source)?);
    }
    match &there {
        None => items.push(Changed { kind: Kind::Skill, item: id, before: None, after: written(after)? }),
        Some(skill) if skill.standing() != after => items.push(changed(skill, after)?),
        Some(_) => {}
    }
    let run = new.asked.as_ref().map(|asked| asked.run);
    let what = if is_active { What::Edited } else { What::Added };
    record(db, NewChange { what, by, run, undoes: None, now }, &items).await?;
    versioned(db, version).await.map(AddedVersion::New)
}

/// The owner has written what a model had saved, so that is the owner's now, and in use.
async fn taken_over(
    db: &mut SqliteConnection,
    skill: &Skill,
    version: &SkillVersion,
    now: OffsetDateTime,
) -> Result<Versioned, Error> {
    let mut items = vec![changed_version(version, VersionState::Approved, Source::Owner)?];
    let after = Standing { version_id: Some(version.id), ..skill.standing() };
    if skill.standing() != after {
        items.push(changed(skill, after)?);
    }
    record(db, NewChange::by_owner(What::Edited, now), &items).await?;
    versioned(db, version.id).await
}

/// Whether it may say what a text from outside wants.
pub(super) async fn is_uncleared(db: &mut SqliteConnection, version: i64) -> Result<bool, Error> {
    let uncleared =
        sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM uncleared_versions WHERE id = ?) AS "is!: bool""#, version);
    Ok(uncleared.fetch_one(db).await?)
}

/// Whether the conversation of one of these runs has read a version that is not cleared. A chat and all of its workers are one
/// conversation, because what the chat knows is told to them, and what they answer comes back into it.
pub(super) async fn has_read_uncleared(db: &mut SqliteConnection, runs: &[i64]) -> Result<bool, Error> {
    let runs = Json(runs);
    Ok(sqlx::query_scalar!(
        r#"WITH these(id) AS (SELECT value FROM json_each(?)),
                chats(id) AS (
                  SELECT thread_id FROM runs WHERE id IN these
                  UNION SELECT f.thread_id FROM workers w JOIN workflows f ON f.id = w.workflow_id
                        WHERE w.run_id IN these),
                conversations(id) AS (
                  SELECT id FROM chats
                  UNION SELECT r.thread_id FROM workflows f JOIN workers w ON w.workflow_id = f.id
                        JOIN runs r ON r.id = w.run_id WHERE f.thread_id IN chats)
           SELECT EXISTS (SELECT 1 FROM skill_reads x JOIN runs r ON r.id = x.run_id
                          WHERE r.thread_id IN conversations
                            AND x.version_id IN (SELECT id FROM uncleared_versions)) AS "read!: bool""#,
        runs
    )
    .fetch_one(db)
    .await?)
}

/// How the skill was before a new version brought it back. Nothing if it was not deleted, or if the owner has brought it
/// back.
async fn deleted_before(db: &mut SqliteConnection, skill: i64) -> Result<Option<Standing>, Error> {
    let last = sqlx::query!(
        r#"SELECT c.before AS "before!: Json<Value>", h.what AS "what: What"
           FROM changed c JOIN changes h ON h.id = c.change_id
           WHERE c.kind = 'skill' AND c.item = ? AND c.before ->> 'state' = 'deleted'
             -- Since then it was suspended, and is that again.
             AND NOT EXISTS (SELECT 1 FROM acts a WHERE a.loop = 'skills' AND a.item = c.item AND a.act = 'suspend'
                                                    AND a.change_id > c.change_id)
           ORDER BY c.change_id DESC LIMIT 1"#,
        skill
    )
    .fetch_optional(db)
    .await?;
    last.filter(|last| last.what != What::Restored).map(|last| read(&last.before)).transpose()
}

/// Its state counts only once `record` has it.
async fn insert_skill(db: &mut SqliteConnection, name: &str, now: OffsetDateTime) -> Result<i64, Error> {
    let now = now.to_offset(UtcOffset::UTC);
    let added = sqlx::query!("INSERT INTO skills (name, state, created_at) VALUES (?, 'active', ?)", name, now);
    Ok(added.execute(db).await?.last_insert_rowid())
}

/// As [`insert_skill`].
async fn insert_version(
    db: &mut SqliteConnection,
    skill: i64,
    number: u32,
    new: &NewVersion,
    state: VersionState,
    now: OffsetDateTime,
) -> Result<i64, Error> {
    let now = now.to_offset(UtcOffset::UTC);
    let (run, message, call) = match &new.asked {
        Some(Asked { run, message, call }) => (Some(run), Some(message), Some(call)),
        None => (None, None, None),
    };
    Ok(sqlx::query!(
        "INSERT INTO skill_versions (skill_id, version, summary, documentation, state, source, outside, run_id,
                                     asked_message, asked_call, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        skill,
        number,
        new.summary,
        new.documentation,
        state,
        new.source,
        new.outside,
        run,
        message,
        call,
        now
    )
    .execute(db)
    .await?
    .last_insert_rowid())
}

/// What this call has saved before.
pub(super) async fn saved_by(
    db: &mut SqliteConnection,
    run: i64,
    message: i64,
    call: &str,
) -> Result<Option<Versioned>, Error> {
    let id = sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM skill_versions WHERE run_id = ? AND asked_message = ? AND asked_call = ?"#,
        run,
        message,
        call
    )
    .fetch_optional(&mut *db)
    .await?;
    match id {
        Some(id) => versioned(db, id).await.map(Some),
        None => Ok(None),
    }
}

pub(super) async fn versioned(db: &mut SqliteConnection, version: i64) -> Result<Versioned, Error> {
    let version = find_version(db, version).await?.ok_or(Error::Impossible)?;
    let skill = find(db, version.skill_id).await?.ok_or(Error::Impossible)?;
    Ok(Versioned { skill, version })
}

async fn named(db: &mut SqliteConnection, name: &str) -> Result<Option<Skill>, Error> {
    let id = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM skills WHERE name = ? AND purged_at IS NULL"#, name)
        .fetch_optional(&mut *db)
        .await?;
    match id {
        Some(id) => find(db, id).await,
        None => Ok(None),
    }
}

async fn all(db: &mut SqliteConnection, ids: Vec<i64>) -> Result<Vec<Skill>, Error> {
    let mut skills = Vec::with_capacity(ids.len());
    for id in ids {
        skills.extend(find(db, id).await?);
    }
    Ok(skills)
}

pub(super) async fn find(db: &mut SqliteConnection, id: i64) -> Result<Option<Skill>, Error> {
    let Some(row) = sqlx::query!(
        r#"SELECT s.id AS "id!", name, state AS "state: SkillState", version_id,
                  (SELECT COUNT(*) FROM skill_versions WHERE skill_id = s.id AND state = 'waiting') AS "waiting!: u32",
                  (SELECT COUNT(*) FROM skill_reads x JOIN runs r ON r.id = x.run_id
                   WHERE x.version_id = s.version_id AND r.verdict = 'met'
                     AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
                     AND NOT EXISTS (SELECT 1 FROM skill_versions n WHERE n.run_id = r.id AND n.skill_id = s.id
                                                                      AND n.id > x.version_id)) AS "met!: u32",
                  (SELECT COUNT(*) FROM skill_reads x JOIN runs r ON r.id = x.run_id
                   WHERE x.version_id = s.version_id AND r.verdict = 'not_met'
                     AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
                     AND NOT EXISTS (SELECT 1 FROM skill_versions n WHERE n.run_id = r.id AND n.skill_id = s.id
                                                                      AND n.id > x.version_id)) AS "not_met!: u32",
                  d.measured ->> 'bad' AS "failed?: f64", d.measured ->> 'uses' AS "uses?: u32"
           FROM skills s LEFT JOIN suspended_skills d ON d.id = s.id WHERE s.id = ?"#,
        id
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    let current = match row.version_id {
        Some(version) => find_version(db, version).await?,
        None => None,
    };
    let rate = Rate { met: row.met, not_met: row.not_met };
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a count of runs")]
    let suspended = row.failed.zip(row.uses).map(|(failed, uses)| Suspended { failed: failed as u32, uses });
    Ok(Some(Skill { id: row.id, name: row.name, state: row.state, current, waiting: row.waiting, rate, suspended }))
}

pub(super) async fn find_version(db: &mut SqliteConnection, id: i64) -> Result<Option<SkillVersion>, Error> {
    Ok(sqlx::query_as!(
        SkillVersion,
        r#"SELECT id AS "id!", skill_id, version AS "version: u32", summary, documentation,
                  state AS "state: VersionState", source AS "source: Source", outside AS "outside: bool",
                      revised AS "revised: bool", run_id,
                  created_at AS "created_at: OffsetDateTime"
           FROM skill_versions WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?)
}

/// The newest first.
pub(super) async fn versions_of(db: &mut SqliteConnection, skill: i64) -> Result<Vec<SkillVersion>, Error> {
    Ok(sqlx::query_as!(
        SkillVersion,
        r#"SELECT id AS "id!", skill_id, version AS "version: u32", summary, documentation,
                  state AS "state: VersionState", source AS "source: Source", outside AS "outside: bool",
                      revised AS "revised: bool", run_id,
                  created_at AS "created_at: OffsetDateTime"
           FROM skill_versions WHERE skill_id = ? ORDER BY version DESC"#,
        skill
    )
    .fetch_all(db)
    .await?)
}

fn changed(skill: &Skill, after: Standing) -> Result<Changed, Error> {
    let before = Some(written(skill.standing())?);
    Ok(Changed { kind: Kind::Skill, item: skill.id, before, after: written(after)? })
}

/// Another version in use, or none.
pub(super) fn switched(skill: &Skill, version: Option<i64>) -> Result<Changed, Error> {
    changed(skill, Standing { version_id: version, ..skill.standing() })
}

fn changed_version(version: &SkillVersion, state: VersionState, source: Source) -> Result<Changed, Error> {
    let before = Some(written(version.standing())?);
    Ok(Changed { kind: Kind::Version, item: version.id, before, after: written(VersionStanding { state, source })? })
}

/// What rejecting this version changes, which gives way to the one before it that can be in use, if there is one. If the
/// skill was suspended before, it is so again. Nothing if it is not the one in use.
pub(super) async fn rejected(
    db: &mut SqliteConnection,
    skill: i64,
    version: i64,
) -> Result<Option<Vec<Changed>>, Error> {
    let Some(skill) = find(db, skill).await?.filter(Skill::is_active) else { return Ok(None) };
    let Some(current) = skill.current.as_ref().filter(|current| current.id == version) else { return Ok(None) };
    let versions = versions_of(db, skill.id).await?;
    let before = versions.iter().find(|of| of.version < current.version && of.state == VersionState::Approved);
    let before = if was_suspended(db, skill.id).await? { None } else { before };
    let after = Standing { version_id: before.map(|version| version.id), ..skill.standing() };
    Ok(Some(vec![changed_version(current, VersionState::Rejected, current.source)?, changed(&skill, after)?]))
}

/// Whether it was suspended until its last change.
async fn was_suspended(db: &mut SqliteConnection, skill: i64) -> Result<bool, Error> {
    let before = before_last(db, Kind::Skill, skill).await?.as_ref().map(read::<Standing>).transpose()?;
    if before != Some(Standing { state: SkillState::Active, version_id: None }) {
        return Ok(false);
    }
    let is_there = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM acts WHERE loop = 'skills' AND item = ? AND act = 'suspend') AS "is!: bool""#,
        skill
    );
    Ok(is_there.fetch_one(db).await?)
}

fn written(standing: impl Serialize) -> Result<Value, Error> {
    serde_json::to_value(standing).map_err(|error| OcError::internal(error).into())
}

fn read<'a, T: Deserialize<'a>>(standing: &'a Value) -> Result<T, Error> {
    T::deserialize(standing).map_err(|error| OcError::internal(error).into())
}

pub(super) async fn standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    find(db, id).await?.map(|skill| written(skill.standing())).transpose()
}

pub(super) async fn version_standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    find_version(db, id).await?.map(|version| written(version.standing())).transpose()
}

/// Only for `record`. The words of a skill are in the index exactly while a version is in use, and are those of it.
pub(super) async fn set_standing(db: &mut SqliteConnection, id: i64, standing: &Value) -> Result<(), Error> {
    let Standing { state, version_id } = read(standing)?;
    // It is of the text of the version before. That there is one for another version cannot be seen later.
    sqlx::query!(
        "DELETE FROM vectors WHERE kind = 'skill' AND item = ?1
           AND (SELECT version_id FROM skills WHERE id = ?1) IS NOT ?2",
        id,
        version_id
    )
    .execute(&mut *db)
    .await?;
    sqlx::query!("UPDATE skills SET state = ?, version_id = ? WHERE id = ?", state, version_id, id)
        .execute(&mut *db)
        .await?;
    // The same text as `reset_index` and `missing_vectors` take.
    let text = sqlx::query_scalar!(
        r#"SELECT s.name || char(10) || v.summary || char(10) || v.documentation AS "text!: String"
           FROM skills s JOIN skill_versions v ON v.id = s.version_id WHERE s.id = ? AND s.state = 'active'"#,
        id
    )
    .fetch_optional(&mut *db)
    .await?;
    match text {
        Some(text) => set_words(db, Indexed::Skill, id, &text).await,
        None => drop_words(db, Indexed::Skill, id).await,
    }
}

/// Only for `record`.
pub(super) async fn set_version_standing(db: &mut SqliteConnection, id: i64, standing: &Value) -> Result<(), Error> {
    let VersionStanding { state, source } = read(standing)?;
    sqlx::query!("UPDATE skill_versions SET state = ?, source = ? WHERE id = ?", state, source, id).execute(db).await?;
    Ok(())
}

/// What becomes of a skill that was so before a change which is undone. One that was deleted, and that only the version
/// brought back which is taken out of use now, is deleted again.
pub(super) async fn brought_back(db: &mut SqliteConnection, id: i64, before: Value) -> Result<Value, Error> {
    let Standing { state: SkillState::Active, version_id: None } = read(&before)? else { return Ok(before) };
    let Some(skill) = find(db, id).await?.filter(Skill::is_active) else { return Ok(before) };
    let deleted = if skill.waiting == 0 { deleted_before(db, id).await? } else { None };
    deleted.map_or(Ok(before), written)
}

/// As [`brought_back`], of a version. Nothing waits any more: it is rejected then, unless that is what is undone.
pub(super) fn version_brought_back(before: &Value, after: &Value) -> Result<Value, Error> {
    let (before, after): (VersionStanding, VersionStanding) = (read(before)?, read(after)?);
    let state = match (before.state, after.state) {
        (VersionState::Waiting, VersionState::Rejected) => VersionState::Approved,
        (VersionState::Waiting, _) => VersionState::Rejected,
        (state, _) => state,
    };
    written(VersionStanding { state, ..before })
}

/// Whether a version that a change has left waiting is as it was, but for having been rejected.
pub(super) fn rejected_since(after: &Value, present: &Value) -> Result<bool, Error> {
    let (after, present): (VersionStanding, VersionStanding) = (read(after)?, read(present)?);
    let rejected = VersionStanding { state: VersionState::Rejected, ..after };
    Ok(after.state == VersionState::Waiting && present == rejected)
}

/// What becomes of a skill when the change that added it is undone.
pub(super) fn taken_back() -> Result<Value, Error> {
    written(Standing { state: SkillState::Deleted, version_id: None })
}

/// As [`taken_back`], of a version.
pub(super) fn version_taken_back(standing: &Value) -> Result<Value, Error> {
    written(VersionStanding { state: VersionState::Rejected, ..read(standing)? })
}

/// Refuses a change that puts a version in use which is not approved. An undo could, when what it goes back to was taken
/// back in between.
pub(super) async fn check_in_use(db: &mut SqliteConnection, skill: i64) -> Result<(), Error> {
    let Some(Skill { name, current: Some(version), .. }) = find(db, skill).await? else { return Ok(()) };
    if version.state == VersionState::Approved && version.skill_id == skill {
        return Ok(());
    }
    let sentence = format!("Version {} of the skill {name} was rejected, so it cannot be in use.", version.version);
    Err(OcError::Unprocessable(sentence).into())
}
