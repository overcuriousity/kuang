use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::{Message, NewMessage, Role, Run, Store, ToolCall};
use crate::error::Error;

impl Store {
    /// What the model sees in this run: a message queued behind it is left out.
    pub async fn context(&self, run: &Run) -> Result<Vec<Message>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                      tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                      outside AS "outside: bool", created_at AS "created_at: OffsetDateTime"
               FROM messages WHERE thread_id = ? AND run_id <= ? AND archived_at IS NULL ORDER BY run_id, id"#,
            run.thread_id,
            run.id
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| Message {
                id: r.id,
                thread_id: r.thread_id,
                run_id: r.run_id,
                role: r.role,
                content: r.content,
                tool_calls: r.tool_calls.map(|c| c.0).unwrap_or_default(),
                call_id: r.call_id,
                hidden: r.hidden,
                outside: r.outside,
                created_at: r.created_at,
            })
            .collect())
    }
}

pub(super) async fn insert(
    db: &mut SqliteConnection,
    thread: i64,
    run: i64,
    message: &NewMessage,
    run_outside: bool,
    now: OffsetDateTime,
) -> Result<i64, Error> {
    let tool_calls = (!message.tool_calls.is_empty()).then_some(Json(&message.tool_calls));
    let outside = message.outside || run_outside;
    let done = sqlx::query!(
        "INSERT INTO messages (thread_id, run_id, role, content, tool_calls, call_id, hidden, outside, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        thread,
        run,
        message.role,
        message.content,
        tool_calls,
        message.call_id,
        message.hidden,
        outside,
        now
    )
    .execute(db)
    .await?;
    Ok(done.last_insert_rowid())
}

/// Call ids without a result, matched in order because some servers repeat ids between answers.
pub(super) async fn open_calls(db: &mut SqliteConnection, thread: i64, run: i64) -> Result<Vec<String>, Error> {
    let rows = sqlx::query!(
        r#"SELECT tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id FROM messages
           WHERE thread_id = ? AND run_id = ? AND archived_at IS NULL ORDER BY id"#,
        thread,
        run
    )
    .fetch_all(db)
    .await?;
    let mut open = Vec::new();
    for row in rows {
        if let Some(Json(calls)) = row.tool_calls {
            open.extend(calls.into_iter().map(|c| c.id));
        } else if let Some(at) = row.call_id.and_then(|id| open.iter().position(|o| *o == id)) {
            open.remove(at);
        }
    }
    Ok(open)
}
