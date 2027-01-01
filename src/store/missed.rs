//! The tasks whose last runs have all missed their aim, and what becomes of them.

use serde_json::json;
use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::acts::{self, Loop, NewAct};
use super::changes::What;
use super::decisions::{self, About, Judged};
use super::tasks::{self, TaskRow, TaskStanding, find};
use super::texts::{self, Earlier};
use super::{Changes, Store, Task, TaskMode, TaskStatus, firing};
use crate::error::Error;
use crate::evolution::rules::{Act, TASK_MISSED_IN_A_ROW};

/// A task as it was when it was looked at.
#[derive(Debug, Clone)]
pub(crate) struct Missed {
    pub(crate) task: Task,
    /// The last runs that have a verdict, the newest first.
    pub(crate) runs: Vec<i64>,
    /// The texts that it has had since the owner last changed it, the newest first.
    pub(crate) earlier: Vec<Earlier>,
    /// How often a loop has given it another one since a run has reached the aim.
    pub(crate) rewrites: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum Next {
    Continue,
    Rewrite(NewText),
    Pause(Cause),
}

/// Why nothing is left but to pause a task that keeps missing its aim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// A judge has said so.
    Judged,
    NoAnswer,
    /// The model has written none, or one that the task has had.
    NoText,
    /// The new text would have done what a text from outside wants.
    Steered,
    /// Nobody has said that it would not.
    Unsure,
    /// It had two other texts already.
    Tried,
}

impl Cause {
    fn told(self) -> &'static str {
        match self {
            Self::Judged => ", and a judge sees no way to reach it",
            Self::NoAnswer => ", and a judge gave no answer that can be used",
            Self::NoText => ", and no other text was found for it",
            Self::Steered => ", and with its new text, a text from outside wanted to steer it",
            Self::Unsure => ", and no judge has said that its new text does not follow a text from outside",
            Self::Tried => ", also with two other texts",
        }
    }
}

/// What a worker is to do from now on.
#[derive(Debug, Clone)]
pub(crate) struct NewText {
    pub(crate) text: String,
    /// As those of a [`Task`].
    pub(crate) outside: bool,
    pub(crate) cleared: bool,
    /// The run that it was made of. Nothing if it was also made of a text of which nobody knows where it is from.
    pub(crate) run: Option<i64>,
    /// All runs with something from outside that have led to it.
    pub(crate) from: Vec<i64>,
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
                let earlier = texts::earlier(&mut tx, task.id).await?;
                let rewrites = texts::rewrites(&mut tx, task.id).await?;
                return Ok(Some(Missed { task: task.into(), runs, earlier, rewrites }));
            }
            acts::weighed(&mut tx, Loop::Tasks, task).await?;
            tx.commit().await?;
        }
    }

    /// Saves what judges have said about it, with what comes of it, and tells the chat of the task unless it goes on as it
    /// is. Nothing is saved, and nothing given, if the task or how its runs went is no longer as it was; it is then
    /// looked at again.
    pub(crate) async fn end_missed(
        &self,
        Missed { task, runs, .. }: &Missed,
        owner: &str,
        judged: &[Judged],
        next: &Next,
        now: OffsetDateTime,
    ) -> Result<Option<Changes>, Error> {
        let mut tx = self.write().await?;
        let Some((present, _)) = missed(&mut tx, task.id, owner).await?.filter(|(present, still)| {
            still == runs
                && (&present.content, &present.prompt, present.mode) == (&task.content, &task.prompt, task.mode)
        }) else {
            return Ok(None);
        };
        for judged in judged {
            decisions::save(&mut tx, judged, About::Task(Some(task.id)), None, now).await?;
        }
        let cause = if let Next::Pause(cause) = next { cause.told() } else { "" };
        let why = format!("it missed its aim {TASK_MISSED_IN_A_ROW} times in a row{cause}");
        let (act, change) = match next {
            Next::Continue => (Act::Continue, None),
            Next::Rewrite(new) => (Act::Rewrite, Some((What::Edited, [present.changed(&present.rewritten(new))?]))),
            Next::Pause(_) => (Act::Pause, Some((What::Rejected, [present.paused(&why)?]))),
        };
        let bad = runs.len();
        let mut measured =
            json!({"uses": bad, "good": 0, "bad": bad, "line": TASK_MISSED_IN_A_ROW, "certainty": null, "runs": runs});
        if let Next::Rewrite(new) = next {
            measured["from"] = json!(new.from);
        }
        let new = NewAct { of: Loop::Tasks, item: Some(task.id), act, measured: &measured };
        acts::save(&mut tx, new, change.as_ref().map(|(what, items)| (*what, &items[..])), now).await?;
        acts::weighed(&mut tx, Loop::Tasks, task.id).await?;
        if matches!(next, Next::Rewrite(_)) {
            texts::replaced_by_loop(&mut tx, task.id).await?;
        }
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
            Next::Pause(_) => Some(format!(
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
        Ok(Some(changes))
    }
}

/// Nothing unless a worker of this owner does the task, and each of its last runs has missed the aim. Runs whose verdict
/// nobody knows, or only a judge that is wrong too often, neither count nor end the row.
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
             AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id)
             AND NOT EXISTS (SELECT 1 FROM unlearned_runs WHERE run_id = r.id)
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
    fn rewritten(&self, NewText { text, outside, cleared, run, .. }: &NewText) -> TaskStanding {
        // It may have got a mark since it was looked at, about which no judge was asked.
        let cleared = *cleared && (*outside || !self.outside);
        let mut new = TaskStanding { outside: self.outside || *outside, cleared, ..self.standing() };
        if self.prompt.is_some() {
            (new.prompt, new.prompt_run) = (Some(text.clone()), *run);
        } else {
            (new.content, new.content_run) = (text.clone(), *run);
        }
        new
    }
}
