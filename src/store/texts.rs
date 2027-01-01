//! What a task has said before, and which runs have led to what it says.

use std::collections::BTreeSet;

use sqlx::SqliteConnection;
use sqlx::types::Json;

use super::Store;
use super::tasks::{TaskRow, find};
use crate::error::Error;

/// The runs that a text of a task came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Led {
    pub(crate) runs: Vec<i64>,
    /// Those of them that a loop went by when it wrote what a worker is to do.
    pub(crate) by_loop: Vec<i64>,
    /// These are all of them.
    pub(crate) is_known: bool,
}

/// What a worker was to do before.
#[derive(Debug, Clone)]
pub(crate) struct Earlier {
    pub(crate) text: String,
    /// As [`super::Task::is_uncleared`] said of it.
    pub(crate) outside: bool,
    pub(crate) led: Led,
}

impl Store {
    /// The runs that have led to what the task says now: those that last gave it its texts, and, if a loop has written what
    /// a worker is to do, all that the loop went by.
    pub(crate) async fn led_to(&self, task: i64) -> Result<Led, Error> {
        let mut tx = self.pool.begin().await?;
        let Some(task) = find(&mut tx, task).await? else { return Ok(Led::default()) };
        led_to(&mut tx, &task).await
    }
}

pub(super) async fn led_to(db: &mut SqliteConnection, task: &TaskRow) -> Result<Led, Error> {
    let parts = [Some(task.content_run), task.prompt.as_ref().map(|_| task.prompt_run)];
    let parts: Vec<Option<i64>> = parts.into_iter().flatten().collect();
    let work = task.work();
    let by_loop = sqlx::query_scalar!(
        r#"SELECT json_extract(a.measured, '$.from') AS "runs!: Json<Vec<i64>>"
           FROM acts a JOIN changed c ON c.change_id = a.change_id AND c.kind = 'task' AND c.item = a.item
           WHERE a.loop = 'tasks' AND a.item = ?1 AND a.act = 'rewrite' AND a.measured ->> 'from' IS NOT NULL
             AND COALESCE(c.after ->> 'prompt', c.after ->> 'content') = ?2"#,
        task.id,
        work
    );
    let by_loop: Vec<i64> = by_loop.fetch_all(db).await?.into_iter().flat_map(|runs| runs.0).collect();
    let runs: BTreeSet<i64> = parts.iter().flatten().chain(&by_loop).copied().collect();
    Ok(Led { runs: runs.into_iter().collect(), by_loop, is_known: parts.iter().all(Option::is_some) })
}

/// Keeps what the task has said until now. To be called before it gets another text.
pub(super) async fn keep(db: &mut SqliteConnection, task: &TaskRow) -> Result<(), Error> {
    let Led { runs, is_known, .. } = led_to(db, task).await?;
    let (text, outside, runs) = (task.work(), task.is_uncleared(), Json(runs));
    sqlx::query!(
        "INSERT INTO task_texts (task_id, text, outside, runs, is_known, last_run)
         VALUES (?, ?, ?, ?, ?, (SELECT COALESCE(MAX(id), 0) FROM runs))",
        task.id,
        text,
        outside,
        runs,
        is_known
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The owner has changed the task, so what was tried before says nothing any more.
pub(super) async fn forget(db: &mut SqliteConnection, task: i64) -> Result<(), Error> {
    sqlx::query!("DELETE FROM task_texts WHERE task_id = ?", task).execute(db).await?;
    Ok(())
}

/// A loop has put another text in the place of the last one.
pub(super) async fn replaced_by_loop(db: &mut SqliteConnection, task: i64) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE task_texts SET by_loop = 1 WHERE id = (SELECT MAX(id) FROM task_texts WHERE task_id = ?)",
        task
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The newest first.
pub(super) async fn earlier(db: &mut SqliteConnection, task: i64) -> Result<Vec<Earlier>, Error> {
    let rows = sqlx::query!(
        r#"SELECT text, outside AS "outside: bool", runs AS "runs: Json<Vec<i64>>", is_known AS "is_known: bool"
           FROM task_texts WHERE task_id = ? ORDER BY id DESC"#,
        task
    );
    let rows = rows.fetch_all(db).await?.into_iter();
    let earlier = rows.map(|row| Earlier {
        text: row.text,
        outside: row.outside,
        led: Led { runs: row.runs.0, by_loop: Vec::new(), is_known: row.is_known },
    });
    Ok(earlier.collect())
}

/// How often a loop has given the task another text since a run of it has reached its aim, by a word that counts.
pub(super) async fn rewrites(db: &mut SqliteConnection, task: i64) -> Result<u32, Error> {
    let rewrites = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count!: u32" FROM task_texts t
           WHERE t.task_id = ? AND t.by_loop AND NOT EXISTS (
             SELECT 1 FROM workflows f JOIN workers w ON w.workflow_id = f.id JOIN runs r ON r.id = w.run_id
             WHERE f.task_id = t.task_id AND w.parent_run IS NULL AND r.id > t.last_run AND r.verdict = 'met'
               AND NOT EXISTS (SELECT 1 FROM doubtful_runs WHERE id = r.id))"#,
        task
    );
    Ok(rewrites.fetch_one(db).await?)
}
