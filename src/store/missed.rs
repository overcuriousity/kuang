//! The tasks whose last runs have all missed their aim, and what becomes of them.

use serde_json::json;
use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::acts::{self, Loop, NewAct};
use super::changes::What;
use super::decisions::{self, About, Judged};
use super::tasks::{self, TaskRow, TaskStanding, find};
use super::{Changes, Store, Task, TaskMode, TaskStatus, firing};
use crate::error::Error;
use crate::evolution::rules::{Act, TASK_MISSED_IN_A_ROW};

/// A task as it was when it was looked at.
#[derive(Debug, Clone)]
pub(crate) struct Missed {
    pub(crate) task: Task,
    /// The last runs that have a verdict, the newest first.
    pub(crate) runs: Vec<i64>,
}

#[derive(Debug, Clone)]
pub(crate) enum Next {
    Continue,
    Rewrite(NewText),
    Pause,
}

/// What a worker is to do from now on.
#[derive(Debug, Clone)]
pub(crate) struct NewText {
    pub(crate) text: String,
    /// As those of a [`Task`].
    pub(crate) outside: bool,
    pub(crate) cleared: bool,
    /// The run that it was made of.
    pub(crate) run: i64,
}

impl Store {
    /// The next one of this owner. What has to be looked at only once more has missed its aim is done with.
    pub(crate) async fn next_missed(&self, owner: &str) -> Result<Option<Missed>, Error> {
        loop {
            // So that no transaction that writes is open for nothing.
            let Some(task) = acts::next_to_weigh(&mut *self.pool.acquire().await?, Loop::Tasks).await? else {
                return Ok(None);
            };
            let mut tx = self.write().await?;
            if let Some((task, runs)) = missed(&mut tx, task, owner).await? {
                return Ok(Some(Missed { task: task.into(), runs }));
            }
            acts::weighed(&mut tx, Loop::Tasks, task).await?;
            tx.commit().await?;
        }
    }

    /// Whether the owner has undone it when a loop gave the task this text.
    pub(crate) async fn was_undone(&self, task: i64, text: &str) -> Result<bool, Error> {
        let undone = sqlx::query_scalar!(
            r#"SELECT EXISTS (
                 SELECT 1 FROM changed c JOIN changes h ON h.id = c.change_id
                 WHERE c.kind = 'task' AND c.item = ? AND h.what = 'edited' AND h.by = 'regulator'
                   AND COALESCE(c.after ->> 'prompt', c.after ->> 'content') = ?
                   AND EXISTS (SELECT 1 FROM changes WHERE undoes = h.id)) AS "undone!: bool""#,
            task,
            text
        );
        Ok(undone.fetch_one(&self.pool).await?)
    }

    /// Saves what judges have said about it, with what comes of it, and tells the chat of the task unless it goes on as it
    /// is. Nothing is saved if the task or how its runs went is no longer as it was; it is then looked at again.
    pub(crate) async fn end_missed(
        &self,
        Missed { task, runs }: &Missed,
        owner: &str,
        judged: &[Judged],
        next: &Next,
        now: OffsetDateTime,
    ) -> Result<Changes, Error> {
        let mut tx = self.write().await?;
        let Some((present, _)) = missed(&mut tx, task.id, owner).await?.filter(|(present, still)| {
            still == runs
                && (&present.content, &present.prompt, present.mode) == (&task.content, &task.prompt, task.mode)
        }) else {
            return Ok(Changes::default());
        };
        for judged in judged {
            decisions::save(&mut tx, judged, About::Task(Some(task.id)), None, now).await?;
        }
        let why = format!("it missed its aim {TASK_MISSED_IN_A_ROW} times in a row");
        let (act, change) = match next {
            Next::Continue => (Act::Continue, None),
            Next::Rewrite(new) => (Act::Rewrite, Some((What::Edited, [present.changed(&present.rewritten(new))?]))),
            Next::Pause => (Act::Pause, Some((What::Rejected, [present.paused(&why)?]))),
        };
        let bad = runs.len();
        let measured =
            json!({"uses": bad, "good": 0, "bad": bad, "line": TASK_MISSED_IN_A_ROW, "certainty": null, "runs": runs});
        let new = NewAct { of: Loop::Tasks, item: Some(task.id), act, measured: &measured };
        acts::save(&mut tx, new, change.as_ref().map(|(what, items)| (*what, &items[..])), now).await?;
        acts::weighed(&mut tx, Loop::Tasks, task.id).await?;
        let id = task.id;
        let text = match next {
            Next::Continue => {
                tasks::set_counted(&mut tx, id, runs[0]).await?;
                None
            }
            Next::Rewrite(new) => Some(format!(
                "Task {id} has another text now, because {why}. Undo that on the page Tasks if you do not want it.\n\nNow: \
                 {}\n\nBefore: {}",
                new.text,
                present.work()
            )),
            Next::Pause => Some(format!(
                "Task {id} is paused, because {why}. Change it and resume it on the page Tasks or with /tasks resume {id} \
                 if you want it: {}",
                present.content
            )),
        };
        let changes = match (text, find(&mut tx, id).await?) {
            (Some(text), Some(after)) => {
                // The text before may have been marked when the new one is not.
                let mut subject = after.subject();
                subject.outside |= present.is_uncleared();
                firing::tell(&mut tx, &subject, text, now).await?
            }
            _ => Changes::default(),
        };
        tx.commit().await?;
        self.changed(true);
        Ok(changes)
    }
}

/// Nothing unless a worker of this owner does the task, and each of its last runs has missed the aim. Runs whose verdict
/// nobody knows neither count nor end the row.
async fn missed(db: &mut SqliteConnection, task: i64, owner: &str) -> Result<Option<(TaskRow, Vec<i64>)>, Error> {
    let user = sqlx::query!(
        "SELECT u.username, t.counted_run FROM tasks t JOIN threads h ON h.id = t.thread_id
           JOIN oc_users u ON u.id = h.user_id
         WHERE t.id = ?",
        task
    );
    let Some(of) = user.fetch_optional(&mut *db).await? else { return Ok(None) };
    let works = |task: &TaskRow| task.status == TaskStatus::Active && task.mode != TaskMode::Reminder;
    let Some(row) = find(db, task).await?.filter(works) else { return Ok(None) };
    if !of.username.eq_ignore_ascii_case(owner.trim()) {
        return Ok(None);
    }
    let runs = sqlx::query!(
        r#"SELECT r.id AS "id!", r.verdict IN ('not_met','blocked') AS "missed!: bool"
           FROM workflows f JOIN workers w ON w.workflow_id = f.id JOIN runs r ON r.id = w.run_id
           WHERE f.task_id = ? AND w.parent_run IS NULL AND r.id > ? AND r.status = 'done' AND r.verdict <> 'unknown'
           ORDER BY f.id DESC LIMIT ?"#,
        task,
        of.counted_run,
        TASK_MISSED_IN_A_ROW
    )
    .fetch_all(db)
    .await?;
    let is_row = runs.len() == TASK_MISSED_IN_A_ROW as usize && runs.iter().all(|run| run.missed);
    Ok(is_row.then(|| (row, runs.into_iter().map(|run| run.id).collect())))
}

impl TaskRow {
    /// What a worker is to do. Without a prompt, that is the content.
    fn work(&self) -> &str {
        self.prompt.as_deref().filter(|prompt| !prompt.trim().is_empty()).unwrap_or(&self.content)
    }

    fn rewritten(&self, NewText { text, outside, cleared, run }: &NewText) -> TaskStanding {
        let mut new = TaskStanding { outside: *outside, cleared: *cleared, ..self.standing() };
        if self.prompt.is_some() {
            (new.prompt, new.prompt_run) = (Some(text.clone()), Some(*run));
        } else {
            (new.content, new.content_run) = (text.clone(), Some(*run));
        }
        new
    }
}
