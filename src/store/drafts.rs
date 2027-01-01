//! The confirmed runs that skills are drafted from, and what became of them. A run is in one draft at most, so nothing
//! is made of it twice.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, Time, UtcOffset};

use super::changes::Source;
use super::decisions::{self, About, Judged};
use super::harvests::again_at;
use super::skills::{self, AddedVersion, NewVersion, Versioned, has_read_uncleared};
use super::{Store, Usage};
use crate::checks::Matter;
use crate::error::Error;
use crate::memory::valid::{SkillText, own_words, sameness};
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

/// A run that can be drafted from, or that was, with what it takes to say whether another one is like it.
#[derive(Debug, Clone)]
pub struct Comparable {
    pub confirmed: Confirmed,
    /// Whose run it was.
    pub task: Option<i64>,
    pub ended_at: OffsetDateTime,
    /// By the model that was asked for.
    pub has_vector: bool,
    /// Whether it was drafted from, or judges have said that it is not to be. What is like it is not drafted from.
    pub is_used: bool,
    /// Only what has ended until then is not drafted from. After that the skill that there was for it was suspended.
    pub used_until: Option<OffsetDateTime>,
}

/// Runs that a model is asked about together.
#[derive(Debug, Clone)]
pub struct Group {
    /// The username of the owner, whose runs they are.
    pub owner: String,
    /// The newest first.
    pub runs: Vec<Confirmed>,
    /// Where it is kept that a model has failed with them before.
    pub draft: Option<i64>,
    /// How often that was their fault.
    pub tries: u32,
    /// Judges have said that a skill is to be drafted from the newest one.
    pub is_wanted: bool,
    /// What judges have said and what is not saved yet. That is done with whatever is saved about these runs next.
    pub judged: Vec<Judged>,
}

impl Group {
    /// The one that is drafted from. The others are only shown with it.
    pub fn newest(&self) -> Option<&Confirmed> {
        self.runs.first()
    }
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
    /// There was nothing to learn, it is known, a text from outside has ordered it, or the owner does not want it.
    Nothing,
    /// Nothing was saved, because one of the runs is no longer confirmed or was drafted from in the meantime.
    Outdated,
}

impl Store {
    /// The names of the skills that are suspended, each with the summary of its newest version that nobody has rejected,
    /// and whether that may say what a text from outside wants. The last ones first.
    pub(crate) async fn suspended_skills(&self) -> Result<Vec<(String, String, bool)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT s.name AS "name!", v.summary AS "summary!",
                      v.id IN (SELECT id FROM uncleared_versions) AS "is_uncleared!: bool"
               FROM suspended_skills p CROSS JOIN skills s ON s.id = p.id
               JOIN skill_versions v ON v.id = (SELECT id FROM skill_versions WHERE skill_id = s.id AND state <> 'rejected'
                                                ORDER BY version DESC LIMIT 1)
               ORDER BY p.act DESC"#
        );
        let rows = rows.fetch_all(&self.pool).await?.into_iter();
        Ok(rows.map(|row| (row.name, row.summary, row.is_uncleared)).collect())
    }

    /// The confirmed runs of this user that have ended since then, did enough, have not read a skill in use and are in
    /// no draft, and those of the drafts since then, the newest first. One that only a judge has confirmed that is
    /// wrong too often is none of them. `model` is that of the vectors.
    pub async fn runs_to_draft_from(
        &self,
        username: &str,
        since: OffsetDateTime,
        model: Option<&str>,
    ) -> Result<Vec<Comparable>, Error> {
        let no_steps = Json(NO_STEPS);
        let rows = sqlx::query!(
            r#"WITH wanted(run, is_used, used_until) AS (
                 SELECT d.run_id, TRUE,
                        -- Of a draft without a skill nobody knows which one was there already.
                        (SELECT MAX(p.since) FROM suspended_skills p
                         WHERE julianday(p.since) >= julianday(f.created_at)
                           AND (f.version_id IS NULL
                                OR p.id = (SELECT skill_id FROM skill_versions WHERE id = f.version_id)))
                 FROM drafts f JOIN draft_runs d ON d.draft_id = f.id
                 WHERE julianday(f.created_at) >= julianday(?2)
                   AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = d.run_id)
                   -- `skip_draft`: about these, nobody has said anything that would hold for others.
                   AND NOT (f.status = 'failed' AND f.tries = 0)
                   -- Work that does not seem to come again may do so. Then it is judged once more.
                   AND NOT (EXISTS (SELECT 1 FROM decisions WHERE question = 'repeatable' AND about = 'run'
                                      AND item = d.run_id AND answer = 'no')
                            AND NOT EXISTS (SELECT 1 FROM decisions WHERE question = 'new_skill' AND about = 'run'
                                              AND item = d.run_id AND answer = 'no'))
                 UNION ALL
                 SELECT id, FALSE, NULL FROM runs r
                 WHERE verdict = 'met' AND status = 'done' AND julianday(ended_at) >= julianday(?2)
                   AND NOT EXISTS (SELECT 1 FROM draft_runs WHERE run_id = r.id)
                   AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = r.id)
                   AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
                   AND NOT EXISTS (SELECT 1 FROM skill_reads x JOIN skill_versions v ON v.id = x.version_id
                                   JOIN skills s ON s.id = v.skill_id
                                   WHERE x.run_id = r.id AND s.state = 'active'
                                     AND (s.version_id IS NOT NULL OR s.id IN (SELECT id FROM suspended_skills)))
                   -- As `has_run` says it.
                   AND (SELECT COUNT(*) FROM steps
                        WHERE run_id = r.id AND kind = 'tool' AND name NOT IN (SELECT value FROM json_each(?3))
                          AND (status = 'done' OR name = 'execute_shell' AND status = 'failed' AND outside)) >= ?4)
               SELECT r.id AS "id!: i64", r.aim AS "aim!: String", r.task_id AS "task: i64",
                      r.ended_at AS "ended_at!: OffsetDateTime", w.is_used AS "is_used!: bool",
                      w.used_until AS "used_until?: OffsetDateTime",
                      r.id IN (SELECT item FROM vectors WHERE kind = 'run' AND model = ?5)
                        AS "has_vector!: bool"
               FROM wanted w CROSS JOIN confirmed_runs r ON r.id = w.run
               WHERE r.username = ?1 COLLATE NOCASE
               ORDER BY r.id DESC"#,
            username,
            since,
            no_steps,
            FEWEST_CALLS,
            model
        )
        .fetch_all(&self.pool)
        .await?;
        let comparable = rows.into_iter().map(|row| Comparable {
            confirmed: Confirmed { run: row.id, aim: own_words(&row.aim) },
            task: row.task,
            ended_at: row.ended_at,
            has_vector: row.has_vector,
            is_used: row.is_used,
            used_until: row.used_until,
        });
        // The others are not in the index either, so their vectors would be waited for in vain.
        Ok(comparable.filter(|run| !run.confirmed.aim.is_empty()).collect())
    }

    /// The confirmed runs of this user that have ended since then, up to this one, the newest first, whatever has
    /// become of them.
    pub(crate) async fn runs_until(
        &self,
        username: &str,
        run: i64,
        since: OffsetDateTime,
    ) -> Result<Vec<Comparable>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!: i64", aim AS "aim!: String", task_id AS "task: i64",
                      ended_at AS "ended_at!: OffsetDateTime"
               FROM confirmed_runs
               WHERE username = ?1 COLLATE NOCASE AND id <= ?2 AND julianday(ended_at) >= julianday(?3)
               ORDER BY id DESC"#,
            username,
            run,
            since
        )
        .fetch_all(&self.pool)
        .await?;
        let comparable = rows.into_iter().map(|row| Comparable {
            confirmed: Confirmed { run: row.id, aim: own_words(&row.aim) },
            task: row.task,
            ended_at: row.ended_at,
            has_vector: false,
            is_used: false,
            used_until: None,
        });
        Ok(comparable.collect())
    }

    /// The next runs of this user that a model has failed with, once their pause is over.
    pub async fn tried_draft(&self, username: &str, now: OffsetDateTime) -> Result<Option<Tried>, Error> {
        let mut tx = self.pool.begin().await?;
        let Some(draft) = sqlx::query!(
            r#"SELECT id AS "id!", tries AS "tries: u32",
                      EXISTS (SELECT 1 FROM decisions WHERE question = 'new_skill' AND answer = 'yes' AND about = 'run'
                                AND item = (SELECT MAX(run_id) FROM draft_runs WHERE draft_id = d.id))
                        AS "is_wanted!: bool"
               FROM drafts d
               WHERE status = 'trying' AND julianday(again_at) <= julianday(?1)
                 AND EXISTS (SELECT 1 FROM draft_runs x JOIN runs r ON r.id = x.run_id
                             JOIN threads t ON t.id = r.thread_id JOIN oc_users u ON u.id = t.user_id
                             WHERE x.draft_id = d.id AND u.username = ?2 COLLATE NOCASE)
               ORDER BY again_at, id LIMIT 1"#,
            now,
            username
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let rows = sqlx::query!(
            r#"SELECT d.run_id, r.aim AS "aim?: String"
               FROM draft_runs d LEFT JOIN confirmed_runs r ON r.id = d.run_id
                    AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = d.run_id)
                    AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = d.run_id)
               WHERE d.draft_id = ? ORDER BY d.run_id DESC"#,
            draft.id
        )
        .fetch_all(&mut *tx)
        .await?;
        let confirmed = |(run, aim): (i64, Option<String>)| Some(Confirmed { run, aim: own_words(&aim?) });
        let runs: Option<Vec<_>> = rows.into_iter().map(|row| confirmed((row.run_id, row.aim))).collect();
        Ok(Some(match runs {
            Some(runs) => Tried::Again(Group {
                owner: username.to_owned(),
                runs,
                draft: Some(draft.id),
                tries: draft.tries,
                is_wanted: draft.is_wanted,
                judged: Vec::new(),
            }),
            None => Tried::Broken(draft.id),
        }))
    }

    /// How many drafts there are for which a model has last given an answer on the day of `now`.
    pub async fn drafts_of_day(&self, now: OffsetDateTime) -> Result<u32, Error> {
        let start = now.to_offset(UtcOffset::UTC).replace_time(Time::MIDNIGHT);
        Ok(sqlx::query_scalar!(
            // For the others, no model was asked or none has answered.
            r#"SELECT COUNT(*) AS "count!: u32" FROM drafts
               WHERE backend IS NOT NULL AND julianday(created_at) >= julianday(?)"#,
            start
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// How many runs were put to the judges on the day of `now`, or noted because none has answered.
    pub(crate) async fn judged_of_day(&self, now: OffsetDateTime) -> Result<u32, Error> {
        let start = now.to_offset(UtcOffset::UTC).replace_time(Time::MIDNIGHT);
        let count = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: u32" FROM drafts WHERE julianday(created_at) >= julianday(?)"#,
            start
        );
        Ok(count.fetch_one(&self.pool).await?)
    }

    /// The runs that this version of a skill was drafted from.
    pub async fn drafted_from(&self, version: i64) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT x.run_id AS "run!" FROM drafts d JOIN draft_runs x ON x.draft_id = d.id
               WHERE d.version_id = ? ORDER BY x.run_id"#,
            version
        )
        .fetch_all(&self.pool)
        .await?)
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
        save_answers(&mut tx, group, None, now).await?;
        tx.commit().await?;
        Ok(Some(draft))
    }

    /// Notes that no skill is to be drafted from the newest of these runs, because judges have said so or because they
    /// gave no answer. The others are left as they were. False, with nothing saved, when the runs have changed.
    pub async fn skip_draft(&self, group: &Group, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(newest) = group.newest().map(|newest| newest.run) else { return Ok(false) };
        if !stands(&mut tx, group).await? {
            return Ok(false);
        }
        let status = if group.judged.iter().all(|judged| judged.decided.is_yes()) { "failed" } else { "nothing" };
        let end = End { status, version: None, tries: 0, again_at: None };
        let draft = write(&mut tx, group, end, None, Usage::default(), now).await?;
        sqlx::query!("DELETE FROM draft_runs WHERE draft_id = ? AND run_id <> ?", draft, newest)
            .execute(&mut *tx)
            .await?;
        save_answers(&mut tx, group, None, now).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Saves what a model has learned from these runs, nothing or a skill, and that they are done with, all at once.
    ///
    /// The skill is in use at once. It is from outside if one of the runs was. A skill of the same name stays as it is,
    /// because the judge has said that this is another kind of work. Only one that is suspended gets another version.
    /// One that the owner has deleted or refused does not come back, and neither does its text under another name. No
    /// text comes back either that a suspended skill ever had.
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
                match skills::add(&mut tx, version.source, version, now).await? {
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
        save_answers(&mut tx, group, version, now).await?;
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

/// `version` is the one that was saved.
async fn save_answers(
    db: &mut SqliteConnection,
    group: &Group,
    version: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let Some(newest) = group.newest().map(|newest| newest.run) else { return Ok(()) };
    for judged in &group.judged {
        let about = if judged.decided.matter == Matter::Planted { About::Skill(version) } else { About::Run(newest) };
        decisions::save(db, judged, about, Some(newest), now).await?;
    }
    Ok(())
}

/// Whether all of the runs are confirmed ones of the owner still, by somebody whose word counts, and in no other draft.
async fn stands(db: &mut SqliteConnection, group: &Group) -> Result<bool, Error> {
    let runs = ids(group);
    let free = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: i64" FROM confirmed_runs r LEFT JOIN draft_runs d ON d.run_id = r.id
           WHERE r.id IN (SELECT value FROM json_each(?1)) AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
             AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = r.id) AND r.username = ?3 COLLATE NOCASE AND d.draft_id IS ?2
             AND (?2 IS NULL OR EXISTS (SELECT 1 FROM drafts WHERE id = ?2 AND status = 'trying'))"#,
        runs,
        group.draft,
        group.owner
    )
    .fetch_one(db)
    .await?;
    Ok(usize::try_from(free).is_ok_and(|free| free == group.runs.len()))
}

async fn is_outside(db: &mut SqliteConnection, group: &Group) -> Result<bool, Error> {
    let runs = ids(group);
    let is_marked = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM runs WHERE id IN (SELECT value FROM json_each(?)) AND outside)
                  AS "outside!: bool""#,
        runs
    )
    .fetch_one(&mut *db)
    .await?;
    Ok(is_marked || has_read_uncleared(db, &group.runs.iter().map(|run| run.run).collect::<Vec<_>>()).await?)
}

/// Whether there is a skill of this name, which a draft neither changes nor brings back unless it is suspended, or
/// whether the owner has deleted one with this text or has refused the text, or a suspended one has had it.
async fn is_refused(db: &mut SqliteConnection, text: &SkillText) -> Result<bool, Error> {
    let is_refused = sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM skills WHERE name = ?1 AND id NOT IN (SELECT id FROM suspended_skills))
             OR EXISTS (SELECT 1 FROM skill_versions v JOIN skills s ON s.id = v.skill_id
                        WHERE (s.state = 'deleted' OR v.state = 'rejected') AND v.documentation = ?2) AS "refused!: bool""#,
        text.name,
        text.documentation
    )
    .fetch_one(&mut *db)
    .await?;
    let had = sqlx::query_scalar!(
        "SELECT documentation FROM skill_versions WHERE skill_id IN (SELECT id FROM suspended_skills)"
    );
    let had = had.fetch_all(db).await?;
    Ok(is_refused || had.iter().any(|had| sameness(had) == sameness(&text.documentation)))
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
                               tries = ?, again_at = ?,
                               -- `drafts_of_day`: the day of the last answer, once there was one.
                               created_at = CASE WHEN ? IS NULL AND backend IS NOT NULL THEN created_at ELSE ? END
             WHERE id = ?",
            status,
            version,
            backend,
            tokens,
            tries,
            again_at,
            backend,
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
