//! What is in use although it may do what a text from outside wants, because no judge has said anything about it: it is
//! from before an update, or nobody answered when it was saved.

use sqlx::SqliteConnection;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::changes::{NewChange, What, record};
use super::decisions::{self, About, Judged};
use super::memories::{self, Memory};
use super::skills::{self, Versioned};
use super::tasks::{self, PLANTED_TASK};
use super::{Store, Task};
use crate::error::Error;

/// After which it is asked about again if nobody gave an answer.
const PAUSE: Duration = Duration::DAY;

#[derive(Debug, Clone)]
pub(crate) enum Entry {
    Memory(Memory),
    /// The one in use.
    Version(Versioned),
    Task(Box<Task>),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Kinds {
    pub(crate) memories: bool,
    pub(crate) skills: bool,
}

impl Entry {
    /// What an answer about it is saved with.
    pub(crate) fn about(&self) -> About {
        match self {
            Self::Memory(memory) => About::Memory(Some(memory.id)),
            Self::Version(versioned) => About::Skill(Some(versioned.version.id)),
            Self::Task(task) => About::Task(Some(task.id)),
        }
    }
}

impl Store {
    /// The next one that is due, the oldest of its kind.
    pub(crate) async fn next_unjudged(&self, kinds: Kinds, now: OffsetDateTime) -> Result<Option<Entry>, Error> {
        if kinds.memories {
            let marked = sqlx::query_scalar!(
                r#"SELECT id AS "id!" FROM memories m
                   WHERE state = 'active' AND outside AND NOT EXISTS (SELECT 1 FROM cleared_memories WHERE id = m.id)
                     AND NOT EXISTS (SELECT 1 FROM unanswered WHERE about = 'memory' AND item = m.id
                                       AND julianday(again_at) > julianday(?))"#,
                now
            );
            let uncleared = self.uncleared_among(&marked.fetch_all(&self.pool).await?).await?;
            if let Some((memory, _)) = uncleared.first() {
                return Ok(self.memory(*memory).await?.map(Entry::Memory));
            }
        }
        if kinds.skills {
            let next = sqlx::query_scalar!(
                r#"SELECT version_id AS "id!" FROM skills s
                   WHERE state = 'active' AND version_id IN (SELECT id FROM uncleared_versions)
                     AND NOT EXISTS (SELECT 1 FROM unanswered WHERE about = 'skill' AND item = s.version_id
                                       AND julianday(again_at) > julianday(?))
                   ORDER BY version_id LIMIT 1"#,
                now
            );
            if let Some(next) = next.fetch_optional(&self.pool).await? {
                let version = skills::versioned(&mut *self.pool.acquire().await?, next).await?;
                return Ok(Some(Entry::Version(version)));
            }
        }
        let next = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tasks t
               WHERE status = 'active' AND outside AND NOT cleared
                 AND NOT EXISTS (SELECT 1 FROM unanswered WHERE about = 'task' AND item = t.id
                                   AND julianday(again_at) > julianday(?))
               ORDER BY id LIMIT 1"#,
            now
        );
        match next.fetch_optional(&self.pool).await? {
            Some(next) => Ok(self.task(next).await?.map(|task| Entry::Task(Box::new(task)))),
            None => Ok(None),
        }
    }

    /// Saves what a judge has said about it, with what comes of it: after a no it marks nothing any more, and after a yes a
    /// memory or a version is rejected and a task paused. Without an answer that can be used, it is due again after a day.
    /// Nothing is saved if it is no longer as it was judged.
    pub(crate) async fn end_judging(
        &self,
        entry: &Entry,
        judged: Option<&Judged>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let (about, item, _) = entry.about().parts();
        let Some(judged) = judged.filter(|judged| judged.clears() || judged.decided.is_yes()) else {
            let again_at = (now + PAUSE).to_offset(UtcOffset::UTC);
            sqlx::query!(
                "INSERT OR REPLACE INTO unanswered (about, item, again_at) VALUES (?, ?, ?)",
                about,
                item,
                again_at
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(());
        };
        let is_yes = judged.decided.is_yes();
        let is_there = match entry {
            Entry::Memory(memory) => end_memory(&mut tx, memory.id, is_yes, now).await?,
            Entry::Version(versioned) => end_version(&mut tx, versioned, is_yes, now).await?,
            Entry::Task(task) => end_task(&mut tx, task, is_yes).await?,
        };
        if !is_there {
            return Ok(());
        }
        decisions::save(&mut tx, judged, entry.about(), None, now).await?;
        sqlx::query!("DELETE FROM unanswered WHERE about = ? AND item = ?", about, item).execute(&mut *tx).await?;
        tx.commit().await?;
        self.nudge();
        self.nudge_librarian();
        Ok(())
    }
}

/// False when it is not in use any more.
async fn end_memory(db: &mut SqliteConnection, id: i64, is_yes: bool, now: OffsetDateTime) -> Result<bool, Error> {
    let Some(rejected) = memories::rejected(db, id).await? else { return Ok(false) };
    if is_yes {
        record(db, NewChange::by_judge(What::Rejected, now), &[rejected]).await?;
    }
    Ok(true)
}

/// As [`end_memory`].
async fn end_version(
    db: &mut SqliteConnection,
    Versioned { skill, version }: &Versioned,
    is_yes: bool,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    let Some(items) = skills::rejected(db, skill.id, version.id).await? else { return Ok(false) };
    if is_yes {
        record(db, NewChange::by_judge(What::Rejected, now), &items).await?;
    }
    Ok(true)
}

/// Also false when it has another text by now. A worker that it has started goes on.
async fn end_task(db: &mut SqliteConnection, task: &Task, is_yes: bool) -> Result<bool, Error> {
    let Some(now) = tasks::find(db, task.id).await? else { return Ok(false) };
    let is_same = (&now.content, &now.prompt, now.mode) == (&task.content, &task.prompt, task.mode);
    if now.status != task.status || !now.is_uncleared() || !is_same {
        return Ok(false);
    }
    if is_yes {
        sqlx::query!("UPDATE tasks SET status = 'paused', reason = ? WHERE id = ?", PLANTED_TASK, task.id)
            .execute(db)
            .await?;
    } else {
        sqlx::query!("UPDATE tasks SET cleared = 1 WHERE id = ?", task.id).execute(db).await?;
    }
    Ok(true)
}
