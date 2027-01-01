//! The skills whose version in use fails too often, by the runs that have read it, and what becomes of them.

use std::collections::{BTreeMap, HashSet};

use oc_kit::OcError;
use sqlx::types::Json;
use sqlx::{Connection, SqliteConnection};
use time::OffsetDateTime;

use super::acts::{self, Loop, NewAct};
use super::asked::count_try;
use super::changes::{Kind, Source, What, last_change};
use super::decisions::{self, About, Judged};
use super::judges::rates_of;
use super::skills::{self, AddedVersion, NewVersion, Skill, SkillVersion, VersionState};
use super::{Asking, Run, Store};
use crate::error::Error;
use crate::evolution::odds::{Counts, Rates, best_instead};
use crate::evolution::rules::{
    Act, Measured, SKILL_EARLIER_CERTAINTY, SKILL_FAILED_REVISIONS, SKILL_FAILED_SHOWN, SKILL_FAILS,
};
use crate::memory::valid::SkillText;
use crate::tools::sha256;

/// What a judge has said of a version that a failed run had read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Blame {
    pub(crate) version: i64,
    pub(crate) is_cause: bool,
    /// The model and the hash of the wording.
    pub(crate) judge: String,
}

/// A skill whose version in use has failed too often, as it was when it was looked at.
#[derive(Debug, Clone)]
pub(crate) struct Failing {
    pub(crate) skill: Skill,
    /// The one in use.
    pub(crate) version: SkillVersion,
    pub(crate) way: Way,
    measured: Measured,
    /// The runs that nobody has acted on yet. They do not count again: the owner may undo what comes of them.
    runs: Vec<i64>,
    /// Of all versions, the newest one.
    newest: i64,
    /// Those that have failed, by their numbers.
    failed: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Way {
    /// This version has done better.
    Back(i64),
    Suspend,
    Revise(Drawn),
}

/// The runs that a revision is written from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Drawn {
    pub(crate) failed: Vec<i64>,
    pub(crate) succeeded: Option<i64>,
    /// Those of them with something from outside.
    pub(crate) outside: Vec<i64>,
    /// The version itself may say what a text from outside wants.
    pub(crate) is_uncleared: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum Remedy {
    Back(i64),
    Suspend,
    Revise(SkillText),
    /// There is no revision, for this reason, so the version stays in use.
    Nothing(Useless),
}

/// Why there is no revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Useless {
    /// The model has written none that can be used, or one that the skill has had.
    NoText,
    /// The model has said that nothing could be better in the version.
    NothingBetter,
    /// It would have done what a text from outside wants.
    Steered,
    /// Nobody has said that it would not.
    Unsure,
}

impl Useless {
    fn as_str(self) -> &'static str {
        match self {
            Self::NoText => "no_text",
            Self::NothingBetter => "nothing_better",
            Self::Steered => "steered",
            Self::Unsure => "unsure",
        }
    }
}

/// A run that has read a version, and how it went.
struct Read {
    version: i64,
    run: i64,
    good: bool,
    is_exact: bool,
    /// Whose verdict it is, if it is that of a judge.
    judge: Option<String>,
    outside: bool,
    /// No text from outside can have led to this verdict.
    is_sound: bool,
    /// What it has done is no longer known.
    is_emptied: bool,
    created_at: OffsetDateTime,
}

/// The most of a version that count, the newest ones.
pub(super) const MOST_READS: i64 = 500;

impl Store {
    /// Saves what a judge has said of the skills that a failed run had read. With nothing it had no answer that can be
    /// used, and is asked again as [`Store::end_asking`] says.
    pub(crate) async fn end_blaming(&self, asking: Asking, said: &[Blame], now: OffsetDateTime) -> Result<(), Error> {
        let mut tx = self.write().await?;
        if !count_try(&mut tx, asking, !said.is_empty(), now).await? {
            return Ok(());
        }
        for Blame { version, is_cause, judge } in said {
            sqlx::query!(
                "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'skill', ?, 1, ?, ?)",
                asking.run,
                version,
                is_cause,
                judge
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The versions that the run has read, each with the name of its skill. Not one after which it has saved a newer
    /// one, because it did not go by that.
    pub(crate) async fn versions_read_by(&self, run: i64) -> Result<Vec<(String, SkillVersion)>, Error> {
        let ids = sqlx::query_scalar!(
            r#"SELECT x.version_id AS "id!" FROM skill_reads x JOIN skill_versions v ON v.id = x.version_id
               WHERE x.run_id = ?1 AND NOT EXISTS (SELECT 1 FROM skill_versions n
                                                   WHERE n.run_id = ?1 AND n.skill_id = v.skill_id AND n.id > v.id)
               ORDER BY x.version_id"#,
            run
        );
        let mut tx = self.pool.begin().await?;
        let mut read = Vec::new();
        for id in ids.fetch_all(&mut *tx).await? {
            let versioned = skills::versioned(&mut tx, id).await?;
            read.push((versioned.skill.name, versioned.version));
        }
        Ok(read)
    }

    /// As far as it is known why the run did not do what it was for: what a judge has said, or what the owner wrote
    /// next.
    pub(crate) async fn why_failed(&self, run: &Run) -> Result<String, Error> {
        let reasons = sqlx::query!(
            r#"SELECT (SELECT reason FROM worker_reasons WHERE run_id = r.id) AS "of_worker?: String",
                      (SELECT m.content FROM verdicts v JOIN messages m ON m.id = v.message_id
                       WHERE v.run_id = r.id AND v.source = 'follow_up' AND v.verdict = 'not_met') AS "said?: String",
                      EXISTS (SELECT 1 FROM steps WHERE run_id = r.id AND corrected) AS "corrected!: bool"
               FROM runs r WHERE r.id = ?"#,
            run.id
        );
        let reasons = reasons.fetch_one(&self.pool).await?;
        let said = reasons.said.map(|said| crate::checks::own_words(&said).0.to_owned());
        let said = said.filter(|said| !said.trim().is_empty()).map(|said| format!("The user then wrote: {said}"));
        let corrected = reasons.corrected.then(|| "A first answer had to be corrected.".to_owned());
        Ok([corrected, reasons.of_worker, said].into_iter().flatten().collect::<Vec<_>>().join("\n"))
    }

    /// The runs that somebody has to look at who is to say whether a text from outside has ordered this version: the
    /// one that has saved it, or those that it was drafted or revised from. None if that is not known.
    pub(crate) async fn runs_behind(&self, version: &SkillVersion) -> Result<Vec<i64>, Error> {
        if let Some(run) = version.run_id {
            return Ok(vec![run]);
        }
        let shown = sqlx::query_scalar!(
            r#"SELECT CAST(j.value AS INTEGER) AS "run!: i64" FROM acts a, json_tree(a.measured) j
               WHERE a.loop = 'skills' AND a.item = ? AND a.act = 'rewrite' AND a.measured ->> 'to' = ?
                 AND (j.path = '$.failed' OR j.fullkey = '$.succeeded' AND j.value IS NOT NULL)"#,
            version.skill_id,
            version.id
        );
        let shown = shown.fetch_all(&self.pool).await?;
        if shown.is_empty() { self.drafted_from(version.id).await } else { Ok(shown) }
    }

    /// The next one. What does not fail too often is done with until something new is known of it.
    pub(crate) async fn next_failing(&self, owner: &str) -> Result<Option<Failing>, Error> {
        loop {
            // So that no transaction that writes is open for nothing.
            let Some(skill) = acts::next_to_weigh(&mut *self.pool.acquire().await?, Loop::Skills).await? else {
                return Ok(None);
            };
            let mut db = self.pool.acquire().await?;
            let (mut found, seen) = look(&mut db, skill, owner).await?;
            if found.is_some() {
                return Ok(found);
            }
            let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
            if data_version(&mut tx).await? != seen {
                found = failing(&mut tx, skill, owner).await?;
            }
            if found.is_some() {
                return Ok(found);
            }
            acts::weighed(&mut tx, Loop::Skills, skill).await?;
            tx.commit().await?;
        }
    }

    /// Does this, with what judges have said on the way. False, with nothing saved, if the skill or how its runs went
    /// is no longer as it was; it is then looked at again.
    pub(crate) async fn end_failing(
        &self,
        was: &Failing,
        owner: &str,
        judged: &[Judged],
        remedy: &Remedy,
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        let mut db = self.pool.acquire().await?;
        let (mut found, seen) = look(&mut db, was.skill.id, owner).await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        if data_version(&mut tx).await? != seen {
            found = failing(&mut tx, was.skill.id, owner).await?;
        }
        let Some(is) = found else { return Ok(false) };
        let still = match (&was.way, &is.way) {
            (Way::Revise(was), Way::Revise(_)) => was.failed.iter().all(|run| is.failed.contains(run)),
            (was, is) => was == is,
        };
        if !still || is.version.id != was.version.id {
            return Ok(false);
        }
        if let Way::Revise(drawn) = &was.way
            && !unlearned(&mut tx, drawn.failed.iter().copied().chain(drawn.succeeded)).await?.is_empty()
        {
            return Ok(false);
        }
        // What has come since then was not shown to anybody, so it counts the next time.
        let mut measured = serde_json::to_value(was.measured).map_err(OcError::internal)?;
        measured["version"] = is.version.id.into();
        measured["runs"] = was.runs.clone().into();
        measured["newest"] = is.newest.into();
        if let Way::Revise(drawn) = &was.way {
            measured["failed"] = drawn.failed.clone().into();
            measured["succeeded"] = drawn.succeeded.into();
        }
        let mut saved = None;
        let (act, change) = match remedy {
            Remedy::Back(version) => {
                measured["to"] = (*version).into();
                (Act::Replace, Some((What::Chosen, skills::switched(&is.skill, Some(*version))?)))
            }
            Remedy::Suspend => (Act::Suspend, Some((What::Rejected, skills::switched(&is.skill, None)?))),
            Remedy::Nothing(why) => {
                measured["why"] = why.as_str().into();
                (Act::Continue, None)
            }
            Remedy::Revise(text) => {
                let outside = matches!(&was.way, Way::Revise(drawn) if !drawn.outside.is_empty());
                let version = revise(&mut tx, text, outside, now).await?;
                measured["to"] = version.into();
                saved = Some(version);
                (Act::Rewrite, None)
            }
        };
        let act = NewAct { of: Loop::Skills, item: Some(is.skill.id), act, measured: &measured };
        if let Some(version) = saved {
            // Adding it has logged that.
            let change = last_change(&mut tx, Kind::Version, version).await?;
            acts::save_changed(&mut tx, act, change, now).await?;
        } else {
            let change = change.as_ref().map(|(what, changed)| (*what, std::slice::from_ref(changed)));
            acts::save(&mut tx, act, change, now).await?;
        }
        for judged in judged {
            decisions::save(&mut tx, judged, About::Skill(saved), None, now).await?;
        }
        acts::weighed(&mut tx, Loop::Skills, is.skill.id).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }
}

/// As [`failing`], all of it at one time, and with the state of the database at that time. To read this takes the
/// longest, and nobody has to wait with writing for it.
async fn look(db: &mut SqliteConnection, skill: i64, owner: &str) -> Result<(Option<Failing>, i64), Error> {
    let mut tx = db.begin().await?;
    let seen = data_version(&mut tx).await?;
    let found = failing(&mut tx, skill, owner).await?;
    tx.commit().await?;
    Ok((found, seen))
}

/// Another number than before on the same connection if another one has written since.
async fn data_version(db: &mut SqliteConnection) -> Result<i64, Error> {
    Ok(sqlx::query_scalar("PRAGMA data_version").fetch_one(db).await?)
}

/// Puts the revision in use, and gives its number.
async fn revise(db: &mut SqliteConnection, text: &SkillText, outside: bool, now: OffsetDateTime) -> Result<i64, Error> {
    let SkillText { name, summary, documentation } = text.clone();
    let new = NewVersion { name, summary, documentation, source: Source::Draft, outside, asked: None };
    // The job has compared it with all texts that the skill has had.
    let AddedVersion::New(added) = skills::add(db, Source::Regulator, new, now).await? else {
        return Err(Error::Impossible);
    };
    let version = added.version.id;
    sqlx::query!("UPDATE skill_versions SET revised = 1 WHERE id = ?", version).execute(db).await?;
    Ok(version)
}

/// Nothing unless the version in use has failed too often in what nobody has acted on yet.
async fn failing(db: &mut SqliteConnection, skill: i64, owner: &str) -> Result<Option<Failing>, Error> {
    let Some(skill) = skills::find(db, skill).await?.filter(Skill::is_active) else { return Ok(None) };
    let Some(version) = skill.current.clone() else { return Ok(None) };
    let reads = reads(db, skill.id, owner).await?;
    // What an act about this version has counted does not count again: the owner may have undone it.
    let done = sqlx::query_scalar!(
        r#"SELECT CAST(j.value AS INTEGER) AS "run!: i64" FROM acts a, json_each(a.measured, '$.runs') j
           WHERE a.loop = 'skills' AND a.item = ? AND a.measured ->> 'version' = ?"#,
        skill.id,
        version.id
    );
    let done: HashSet<i64> = done.fetch_all(&mut *db).await?.into_iter().collect();
    let own: Vec<&Read> = reads.iter().filter(|read| read.version == version.id && !done.contains(&read.run)).collect();
    let all = measured(db, &own).await?;
    let sound: Vec<&Read> = own.iter().copied().filter(|read| read.is_sound).collect();
    let sound = Some(measured(db, &sound).await?).filter(|measured| SKILL_FAILS.is_met(measured));
    let Some(measured) = Some(all).filter(|all| SKILL_FAILS.is_met(all)).or(sound) else { return Ok(None) };

    let versions = skills::versions_of(db, skill.id).await?;
    let of = |version: i64| counted(reads.iter().filter(|read| read.version == version && read.is_sound)).1;
    let others = versions.iter().filter(|other| other.id != version.id && other.state == VersionState::Approved);
    let others: Vec<i64> = others.map(|other| other.id).collect();
    let counts: Vec<Counts> = others.iter().map(|other| of(*other)).collect();
    let best = best_instead(of(version.id), &counts, SKILL_EARLIER_CERTAINTY, SKILL_FAILS.fewest);
    let (way, measured) = match (sound, best) {
        (Some(sound), Some(best)) => (Way::Back(others[best]), sound),
        (sound, _) if tries(db, skill.id, &versions).await? >= SKILL_FAILED_REVISIONS => {
            // Without a sound verdict on enough runs it stays in use.
            let Some(sound) = sound else { return Ok(None) };
            (Way::Suspend, sound)
        }
        _ => {
            let drawn = drawn(db, &version, &own, &reads).await?;
            if drawn.failed.is_empty() {
                return Ok(None);
            }
            (Way::Revise(drawn), measured)
        }
    };
    let failed = own.iter().filter(|read| !read.good).map(|read| read.run).collect();
    let runs = own.iter().map(|read| read.run).collect();
    let newest = versions.first().map_or(version.id, |newest| newest.id);
    Ok(Some(Failing { skill, version, way, measured, runs, newest, failed }))
}

async fn measured(db: &mut SqliteConnection, reads: &[&Read]) -> Result<Measured, Error> {
    let (uses, counts) = counted(reads.iter().copied());
    let mut judges: BTreeMap<Option<&str>, u32> = BTreeMap::new();
    for read in reads.iter().filter(|read| !read.is_exact) {
        *judges.entry(read.judge.as_deref()).or_default() += 1;
    }
    let mut rates = vec![(Rates::EXACT, uses - judges.values().sum::<u32>())];
    for (judge, count) in judges {
        rates.push((rates_of(db, judge).await?, count));
    }
    Ok(SKILL_FAILS.measured(uses, counts, Rates::together(&rates)))
}

/// Those of the runs from which nothing is learned any more.
async fn unlearned(db: &mut SqliteConnection, runs: impl Iterator<Item = i64>) -> Result<Vec<i64>, Error> {
    let runs = Json(runs.collect::<Vec<_>>());
    let unlearned = sqlx::query_scalar!(
        r#"SELECT run_id AS "run!" FROM unlearned_runs WHERE run_id IN (SELECT value FROM json_each(?))"#,
        runs
    );
    Ok(unlearned.fetch_all(db).await?)
}

/// By a hash, so that a request that has failed is made again with the same runs. What the owner has taken back is not
/// written from.
async fn drawn(
    db: &mut SqliteConnection,
    version: &SkillVersion,
    own: &[&Read],
    reads: &[Read],
) -> Result<Drawn, Error> {
    let chance = |read: &&Read| {
        let created_at = read.created_at.unix_timestamp_nanos();
        (read.is_emptied, sha256(format!("{} {} {created_at}", version.id, read.run).as_bytes()))
    };
    let gone = unlearned(db, reads.iter().map(|read| read.run)).await?;
    let mut failed: Vec<&Read> = own.iter().copied().filter(|read| !read.good && !gone.contains(&read.run)).collect();
    failed.sort_by_cached_key(chance);
    failed.truncate(SKILL_FAILED_SHOWN);
    let good = |read: &&Read| read.version == version.id && read.good && !gone.contains(&read.run);
    let succeeded = reads.iter().filter(good).min_by_key(chance);
    let outside = failed.iter().copied().chain(succeeded).filter(|read| read.outside).map(|read| read.run);
    Ok(Drawn {
        outside: outside.collect(),
        failed: failed.iter().map(|read| read.run).collect(),
        succeeded: succeeded.map(|read| read.run),
        is_uncleared: skills::is_uncleared(db, version.id).await?,
    })
}

/// How often a loop has tried another text since somebody else has last written a version. What the owner has undone is
/// none of them, nor is what no judge has let through or what the model saw no need for.
async fn tries(db: &mut SqliteConnection, skill: i64, versions: &[SkillVersion]) -> Result<u32, Error> {
    let written = versions.iter().find(|version| !version.revised || version.source == Source::Owner);
    let written = written.map_or(0, |version| version.id);
    let tries = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: u32" FROM acts a
           WHERE loop = 'skills' AND item = ? AND act IN ('rewrite','continue') AND measured ->> 'newest' >= ?
             AND COALESCE(measured ->> 'why', '') NOT IN ('steered','unsure','nothing_better')
             -- Each undoes the one before it, so it is undone after an odd number of them.
             AND (WITH RECURSIVE later(id) AS (
                    SELECT id FROM changes WHERE undoes = a.change_id
                    UNION ALL SELECT c.id FROM later l CROSS JOIN changes c ON c.undoes = l.id)
                  SELECT COUNT(*) % 2 = 0 FROM later)"#,
        skill,
        written
    );
    Ok(tries.fetch_one(db).await?)
}

/// The runs of this owner that have read a version of the skill, as [`skills::Rate`] counts them, the last ones of
/// each. One that had to be corrected has failed. A failure counts once a judge was asked whether the skill was the
/// reason and has not said no. What the owner has named counts all the same if a text from outside was in view, because that
/// can have led the judge to say no. Those from before that was asked are left out, also the good ones.
async fn reads(db: &mut SqliteConnection, skill: i64, owner: &str) -> Result<Vec<Read>, Error> {
    let owner = owner.trim();
    Ok(sqlx::query_as!(
        Read,
        r#"SELECT version AS "version!: i64", run AS "run!: i64", good AS "good!: bool", is_exact AS "is_exact!: bool",
                  judge AS "judge?: String", outside AS "outside!: bool",
                  -- That it had to be corrected is only what a judge has said.
                  NOT outside OR by_somebody AND (good OR verdict = 'not_met') AS "is_sound!: bool",
                  is_emptied AS "is_emptied!: bool", created_at AS "created_at!: OffsetDateTime"
           FROM (
             SELECT v.id AS version, r.id AS run, r.outside, r.created_at, r.verdict,
                    r.emptied_at IS NOT NULL AS is_emptied,
                    r.verdict_source IN ('owner','code') AS is_exact,
                    r.verdict_source IN ('owner','code','follow_up') AS by_somebody, r.verdict_source = 'owner' AS by_owner,
                    (SELECT judge FROM verdicts WHERE run_id = r.id AND source = r.verdict_source) AS judge,
                    r.verdict = 'met' AND NOT EXISTS (SELECT 1 FROM steps WHERE run_id = r.id AND corrected) AS good
             FROM skill_versions v CROSS JOIN skill_reads x ON x.version_id = v.id AND x.run_id > MAX(
               (SELECT run FROM skill_runs_after),
               COALESCE((SELECT run_id FROM skill_reads WHERE version_id = v.id ORDER BY run_id DESC LIMIT 1 OFFSET ?3), 0))
             CROSS JOIN runs r ON r.id = x.run_id
             JOIN threads t ON t.id = r.thread_id JOIN oc_users u ON u.id = t.user_id
             WHERE v.skill_id = ?1 AND r.status = 'done' AND r.verdict IN ('met','not_met') AND r.kind <> 'nightly'
               AND u.username = ?2 COLLATE NOCASE AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
               AND NOT EXISTS (SELECT 1 FROM asked_runs WHERE topic = 'caused' AND run_id = r.id AND NOT done)
               AND NOT EXISTS (SELECT 1 FROM skill_versions n WHERE n.run_id = r.id AND n.skill_id = v.skill_id
                                                                AND n.id > v.id))
           WHERE good OR (
             EXISTS (SELECT 1 FROM asked_runs WHERE topic = 'caused' AND run_id = run AND done AND tries > 0)
             AND (outside AND by_owner AND verdict = 'not_met'
                  -- While its judge is not measured yet, a failure waits, whatever the answer is.
                  OR NOT EXISTS (
                    SELECT 1 FROM effects e LEFT JOIN doubtful_effects d ON d.kind = e.kind AND d.item = e.item AND d.run_id = e.run_id
                    WHERE e.kind = 'skill' AND e.item = version AND e.run_id = run
                      AND (d.is_new OR NOT e.misled AND d.run_id IS NULL))))"#,
        skill,
        owner,
        MOST_READS
    )
    .fetch_all(db)
    .await?)
}

fn counted<'a>(reads: impl Iterator<Item = &'a Read>) -> (u32, Counts) {
    let (good, bad): (Vec<&Read>, Vec<&Read>) = reads.partition(|read| read.good);
    let (good, bad) = (number(good.len()), number(bad.len()));
    (good + bad, Counts { good: good.into(), bad: bad.into() })
}

fn number(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}
