//! What is known of the files of a conversation. Their bytes are kept under their hash.

use oc_kit::OcError;
use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::{ImageRef, NewMessage, Run, StepEnd, StepStatus, Store, View, runs};
use crate::error::Error;
use crate::files::Saved;

/// A file that came with a message or that a call has sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFile {
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    pub sha256: String,
    /// Where tools find it, if it is there for them.
    pub workspace_path: Option<String>,
}

/// One that is in the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptFile {
    pub id: i64,
    pub run: i64,
    /// The message that it came with.
    pub message: Option<i64>,
    /// The call that has sent it.
    pub step: Option<i64>,
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    pub sha256: String,
    /// What the model has said about it.
    pub caption: Option<String>,
}

/// What a file belongs to.
#[derive(Debug, Clone, Copy)]
pub(super) enum Of {
    Message(i64),
    Step(i64),
}

impl Store {
    /// Ends a step as done and saves the file that it has sent, both or neither, so that a call that was cut off has
    /// sent none. False, with nothing saved, when the step has already ended.
    pub async fn end_step_with_file(
        &self,
        step: i64,
        end: StepEnd,
        messages: Vec<NewMessage>,
        file: &NewFile,
    ) -> Result<bool, Error> {
        if end.status != StepStatus::Done {
            return Err(Error::Impossible);
        }
        let mut tx = self.write().await?;
        let Some(closed) = runs::close_step(&mut tx, step, end, messages, None).await? else { return Ok(false) };
        insert(&mut tx, closed.thread, Of::Step(step), file, OffsetDateTime::now_utc()).await?;
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(true)
    }

    /// The name, type and hash of a file in this thread.
    pub(crate) async fn file_in(&self, thread: i64, file: i64) -> Result<Saved, Error> {
        sqlx::query_as!(
            Saved,
            r#"SELECT name, mime, bytes AS "bytes: u64", sha256 FROM files WHERE id = ? AND thread_id = ?"#,
            file,
            thread
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Kit(OcError::NotFound))
    }

    /// A file in a thread of this user.
    pub async fn file(&self, user: i64, file: i64) -> Result<KeptFile, Error> {
        sqlx::query_as!(
            KeptFile,
            r#"SELECT f.id AS "id!", COALESCE(m.run_id, s.run_id) AS "run!: i64", f.message_id AS message,
                      f.step_id AS step, f.name, f.mime, f.bytes AS "bytes: u64", f.sha256,
                      json_extract(s.input, '$.caption') AS "caption: String"
               FROM files f JOIN threads t ON t.id = f.thread_id
               LEFT JOIN messages m ON m.id = f.message_id LEFT JOIN steps s ON s.id = f.step_id
               WHERE f.id = ? AND t.user_id = ?"#,
            file,
            user
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Kit(OcError::NotFound))
    }

    pub async fn files_of_run(&self, run: &Run) -> Result<Vec<KeptFile>, Error> {
        self.files_between(run.thread_id, run.id, run.id).await
    }

    /// Those of the runs of the thread from `first` to `last`, by run.
    pub(super) async fn files_between(&self, thread: i64, first: i64, last: i64) -> Result<Vec<KeptFile>, Error> {
        // From the runs to the files, because a thread can have many files and a page shows few of its runs.
        Ok(sqlx::query_as!(
            KeptFile,
            r#"SELECT f.id AS "id!: i64", r.id AS "run!: i64", f.message_id AS "message: i64", f.step_id AS "step: i64",
                      f.name AS "name!: String", f.mime AS "mime!: String", f.bytes AS "bytes!: u64",
                      f.sha256 AS "sha256!: String", NULL AS "caption: String"
               FROM runs r CROSS JOIN messages m ON m.run_id = r.id CROSS JOIN files f ON f.message_id = m.id
               WHERE r.thread_id = ?1 AND r.id BETWEEN ?2 AND ?3
               UNION ALL
               SELECT f.id, r.id, f.message_id, f.step_id, f.name, f.mime, f.bytes, f.sha256,
                      json_extract(s.input, '$.caption')
               FROM runs r CROSS JOIN steps s ON s.run_id = r.id CROSS JOIN files f ON f.step_id = s.id
               WHERE r.thread_id = ?1 AND r.id BETWEEN ?2 AND ?3
               ORDER BY 2, 1"#,
            thread,
            first,
            last
        )
        .fetch_all(&self.pool)
        .await?)
    }
}

/// The images of what a model is shown of the runs of the thread from `first` to `last`, each with its message.
pub(super) async fn images_between(
    db: &mut SqliteConnection,
    thread: i64,
    first: i64,
    last: i64,
) -> Result<Vec<(i64, ImageRef)>, Error> {
    let rows = sqlx::query!(
        r#"SELECT m.id AS "message!", f.name, f.sha256, f.workspace_path
           FROM messages m CROSS JOIN files f ON f.message_id = m.id
           WHERE m.thread_id = ? AND m.run_id BETWEEN ? AND ? AND m.archived_at IS NULL AND f.mime LIKE 'image/%'
           ORDER BY f.id"#,
        thread,
        first,
        last
    )
    .fetch_all(db)
    .await?;
    let image = |name, sha256, workspace_path| ImageRef { name, sha256, workspace_path, view: View::Unread };
    Ok(rows.into_iter().map(|row| (row.message, image(row.name, row.sha256, row.workspace_path))).collect())
}

pub(super) async fn insert(
    db: &mut SqliteConnection,
    thread: i64,
    of: Of,
    file: &NewFile,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let bytes = i64::try_from(file.bytes).map_err(|_| Error::Impossible)?;
    let (message, step) = match of {
        Of::Message(message) => (Some(message), None),
        Of::Step(step) => (None, Some(step)),
    };
    sqlx::query!(
        "INSERT INTO files (thread_id, message_id, step_id, name, mime, bytes, sha256, workspace_path, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        thread,
        message,
        step,
        file.name,
        file.mime,
        bytes,
        file.sha256,
        file.workspace_path,
        now
    )
    .execute(db)
    .await?;
    Ok(())
}
