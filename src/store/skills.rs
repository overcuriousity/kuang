//! Skills: procedures under a name, each with its versions. The text of a version never changes, and one at a time is in
//! use. Only that one is given to a model. The owner alone has any.

use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{Sqlite, SqliteConnection, Transaction};
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

use super::changes::{Changed, Kind, NewChange, Source, WITH_OUTSIDE, What, record};
use super::decisions::{self, About, Judged};
use super::index::{Indexed, drop_words, set_words};
use super::memories::Asked;
use super::{Store, Verdict};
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
    /// The version in use. Of a deleted skill, the one that was. Nothing while no version has been approved.
    pub current: Option<SkillVersion>,
    /// How many versions wait for the owner's approval.
    pub waiting: u32,
    /// Of the version in use.
    pub rate: Rate,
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
    /// It was written with content from outside in view, or after a version that was. That stays so when the owner
    /// approves it.
    pub outside: bool,
    pub run_id: Option<i64>,
    pub created_at: OffsetDateTime,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhyItWaits {
    /// Nobody has asked for it.
    Draft,
    InUseFromOutside,
    /// The conversation had read a version from outside.
    ReadFromOutside,
    Outside,
    InUseOfOwner,
    /// The owner has undone the approval.
    TakenBack,
}

impl WhyItWaits {
    /// For the owner.
    pub fn in_words(self) -> &'static str {
        match self {
            Self::Draft => "because Kuang has drafted it by itself",
            Self::InUseFromOutside => {
                "because the version in use may have text from a web page, a file or a command in it"
            }
            Self::ReadFromOutside => {
                "because Kuang had read a skill that may have text from a web page, a file or a command in it"
            }
            Self::Outside => WITH_OUTSIDE,
            Self::InUseOfOwner => "because the version in use is yours",
            Self::TakenBack => "because you have undone its approval",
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
        let mut tx = self.write().await?;
        if let Some(asked) = &version.asked
            && let Some(before) = saved_by(&mut tx, asked.run, asked.message, &asked.call).await?
        {
            return Ok(AddedVersion::New(before));
        }
        let run = version.asked.as_ref().map(|asked| asked.run);
        let added = add(&mut tx, version, now).await?;
        if let Some(Judged { decided, wording }) = judged {
            decisions::save(&mut tx, decided, wording, added.about(), run, now).await?;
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

    /// Puts it in use too. False when it does not wait, or when its skill is deleted.
    pub async fn approve_version(&self, version: i64) -> Result<bool, Error> {
        self.approve_version_over(version, None).await
    }

    /// The same for someone who has compared it with the version in use, `in_use` or 0 for none. Refused when that is
    /// another one by now.
    pub async fn approve_version_over(&self, version: i64, in_use: Option<u32>) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(version) = find_version(&mut tx, version).await?.filter(SkillVersion::waits) else {
            return Ok(false);
        };
        let Some(skill) = find(&mut tx, version.skill_id).await?.filter(Skill::is_active) else {
            return Ok(false);
        };
        let present = skill.current.as_ref().map(|current| current.version);
        if in_use.is_some_and(|in_use| in_use != present.unwrap_or(0)) {
            let (name, number) = (&skill.name, version.version);
            let by_now = match present {
                Some(present) => format!("Version {present} of {name} is in use by now"),
                None => format!("No version of {name} is in use by now"),
            };
            let sentence = format!("{by_now}, so version {number} was not approved. Compare them first.");
            return Err(OcError::Conflict(sentence).into());
        }
        let items = [
            changed_version(&version, VersionState::Approved, version.source)?,
            changed(&skill, Standing { version_id: Some(version.id), ..skill.standing() })?,
        ];
        self.record_by_owner(tx, What::Approved, &items).await
    }

    /// A skill that was deleted before is deleted again with the last version that waited. False when it does not wait.
    pub async fn reject_version(&self, version: i64) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(version) = find_version(&mut tx, version).await?.filter(SkillVersion::waits) else {
            return Ok(false);
        };
        let mut items = vec![changed_version(&version, VersionState::Rejected, version.source)?];
        let skill = find(&mut tx, version.skill_id).await?.ok_or(Error::Impossible)?;
        if skill.is_active()
            && skill.current.is_none()
            && skill.waiting == 1
            && let Some(before) = deleted_before(&mut tx, skill.id).await?
        {
            items.push(changed(&skill, before)?);
        }
        self.record_by_owner(tx, What::Rejected, &items).await
    }

    /// Decides about one version that waits from before an update: the newest of a skill is put in use, and those
    /// before it are rejected first. It is rejected too if the version in use is newer or has the same text. False when
    /// none waits. What waits for a deleted skill does so until that is brought back.
    pub(crate) async fn use_waiting_version(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let id = sqlx::query_scalar!(
            r#"SELECT v.id AS "id!" FROM skill_versions v JOIN skills s ON s.id = v.skill_id
               WHERE v.state = 'waiting' AND s.state = 'active' ORDER BY v.skill_id, v.version LIMIT 1"#
        );
        let Some(id) = id.fetch_optional(&mut *tx).await? else { return Ok(false) };
        let Versioned { skill, version } = versioned(&mut tx, id).await?;
        let gives_way = skill.waiting > 1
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

    /// As [`Store::skill`], by number.
    pub async fn skill_with_id(&self, id: i64) -> Result<Option<Skill>, Error> {
        let mut tx = self.pool.begin().await?;
        find(&mut tx, id).await
    }

    /// By name.
    pub async fn skills(&self, filter: &SkillFilter) -> Result<Vec<Skill>, Error> {
        let mut tx = self.pool.begin().await?;
        let limit = filter.limit.map_or(-1, i64::from);
        let ids = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM skills
               WHERE (?1 IS NULL OR state = ?1) AND (NOT ?2 OR (state = 'active' AND version_id IS NOT NULL))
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
                      state AS "state: VersionState", source AS "source: Source", outside AS "outside: bool", run_id,
                      created_at AS "created_at: OffsetDateTime"
               FROM skill_versions v
               WHERE outside AND EXISTS (SELECT 1 FROM changed WHERE kind = 'version' AND item = v.id
                                                                 AND after ->> 'state' = 'approved')"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Whether the conversation in which the version was written has read one from outside.
    async fn follows_read_from_outside(&self, version: &SkillVersion) -> Result<bool, Error> {
        match version.run_id {
            Some(run) => has_read_outside(&mut *self.pool.acquire().await?, &[run]).await,
            None => Ok(false),
        }
    }

    /// The newest first.
    pub async fn versions(&self, skill: i64) -> Result<Vec<SkillVersion>, Error> {
        versions_of(&mut *self.pool.acquire().await?, skill).await
    }

    /// Whatever its state is.
    pub async fn version(&self, id: i64) -> Result<Option<SkillVersion>, Error> {
        find_version(&mut *self.pool.acquire().await?, id).await
    }

    /// Why a version of this skill waits for the owner, as things are now.
    pub async fn why_it_waits(&self, Versioned { skill, version }: &Versioned) -> Result<WhyItWaits, Error> {
        let in_use = skill.current.as_ref().filter(|_| skill.is_active());
        Ok(if version.source == Source::Draft {
            WhyItWaits::Draft
        } else if in_use.is_some_and(|current| current.outside) {
            WhyItWaits::InUseFromOutside
        } else if version.outside && self.follows_read_from_outside(version).await? {
            WhyItWaits::ReadFromOutside
        } else if version.outside {
            WhyItWaits::Outside
        } else if in_use.is_some_and(|current| current.source == Source::Owner) {
            WhyItWaits::InUseOfOwner
        } else {
            WhyItWaits::TakenBack
        })
    }

    /// The last runs that have read a version of this skill, the newest first.
    pub async fn readers(&self, skill: i64, most: u32) -> Result<Vec<Reader>, Error> {
        Ok(sqlx::query_as!(
            Reader,
            r#"SELECT r.id AS "run!", MAX(v.version) AS "version!: u32", r.verdict AS "verdict!: Verdict",
                      r.created_at AS "at!: OffsetDateTime"
               FROM skill_versions v JOIN skill_reads x ON x.version_id = v.id JOIN runs r ON r.id = x.run_id
               WHERE v.skill_id = ? GROUP BY r.id ORDER BY r.id DESC LIMIT ?"#,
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
    let follows_outside = in_use.iter().chain(waiting.iter().copied()).any(|version| version.outside)
        || match &new.asked {
            Some(asked) => has_read_outside(db, &[asked.run]).await?,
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
    record(db, NewChange { what, by: new.source, run, undoes: None, now }, &items).await?;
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

/// Whether the conversation of one of these runs has read a version from outside. A chat and all of its workers are one
/// conversation, because what the chat knows is told to them, and what they answer comes back into it.
pub(super) async fn has_read_outside(db: &mut SqliteConnection, runs: &[i64]) -> Result<bool, Error> {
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
           SELECT EXISTS (SELECT 1 FROM skill_versions v JOIN skill_reads x ON x.version_id = v.id
                          JOIN runs r ON r.id = x.run_id
                          WHERE v.outside AND r.thread_id IN conversations) AS "read!: bool""#,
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

async fn versioned(db: &mut SqliteConnection, version: i64) -> Result<Versioned, Error> {
    let version = find_version(db, version).await?.ok_or(Error::Impossible)?;
    let skill = find(db, version.skill_id).await?.ok_or(Error::Impossible)?;
    Ok(Versioned { skill, version })
}

async fn named(db: &mut SqliteConnection, name: &str) -> Result<Option<Skill>, Error> {
    let id =
        sqlx::query_scalar!(r#"SELECT id AS "id!" FROM skills WHERE name = ?"#, name).fetch_optional(&mut *db).await?;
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
                     AND NOT EXISTS (SELECT 1 FROM skill_versions n WHERE n.run_id = r.id AND n.skill_id = s.id
                                                                      AND n.id > x.version_id)) AS "met!: u32",
                  (SELECT COUNT(*) FROM skill_reads x JOIN runs r ON r.id = x.run_id
                   WHERE x.version_id = s.version_id AND r.verdict = 'not_met'
                     AND NOT EXISTS (SELECT 1 FROM skill_versions n WHERE n.run_id = r.id AND n.skill_id = s.id
                                                                      AND n.id > x.version_id)) AS "not_met!: u32"
           FROM skills s WHERE s.id = ?"#,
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
    Ok(Some(Skill { id: row.id, name: row.name, state: row.state, current, waiting: row.waiting, rate }))
}

pub(super) async fn find_version(db: &mut SqliteConnection, id: i64) -> Result<Option<SkillVersion>, Error> {
    Ok(sqlx::query_as!(
        SkillVersion,
        r#"SELECT id AS "id!", skill_id, version AS "version: u32", summary, documentation,
                  state AS "state: VersionState", source AS "source: Source", outside AS "outside: bool", run_id,
                  created_at AS "created_at: OffsetDateTime"
           FROM skill_versions WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?)
}

/// The newest first.
async fn versions_of(db: &mut SqliteConnection, skill: i64) -> Result<Vec<SkillVersion>, Error> {
    Ok(sqlx::query_as!(
        SkillVersion,
        r#"SELECT id AS "id!", skill_id, version AS "version: u32", summary, documentation,
                  state AS "state: VersionState", source AS "source: Source", outside AS "outside: bool", run_id,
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

fn changed_version(version: &SkillVersion, state: VersionState, source: Source) -> Result<Changed, Error> {
    let before = Some(written(version.standing())?);
    Ok(Changed { kind: Kind::Version, item: version.id, before, after: written(VersionStanding { state, source })? })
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
    let sentence = format!("Version {} of the skill {name} is not approved, so it cannot be in use.", version.version);
    Err(OcError::Unprocessable(sentence).into())
}
