//! What is known of the files of a conversation. Their bytes are kept under their hash.

use sqlx::SqliteConnection;
use time::OffsetDateTime;

use crate::error::Error;

/// A file that came with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFile {
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    pub sha256: String,
    /// Where tools find it, if it is there for them.
    pub workspace_path: Option<String>,
}

pub(super) async fn insert(
    db: &mut SqliteConnection,
    thread: i64,
    message: i64,
    file: &NewFile,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let bytes = i64::try_from(file.bytes).map_err(|_| Error::Impossible)?;
    sqlx::query!(
        "INSERT INTO files (thread_id, message_id, name, mime, bytes, sha256, workspace_path, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        thread,
        message,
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
