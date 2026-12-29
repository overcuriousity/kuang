use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::threads::touch;
use super::workers::drop_in;
use super::{
    Answer, Conversation, Message, NewMessage, Role, Run, Step, StepEnd, StepKind, Store, Summary, ToolCall, files,
    may_have_run, runs,
};
use crate::engine::{TEXT_CUT_OFF, asks_to_go_on};
use crate::error::Error;

impl Store {
    /// What the model sees in this run: a message queued behind it is left out, and in a thread whose runs are alone all
    /// that is not its own.
    pub async fn context(&self, run: &Run) -> Result<Conversation, Error> {
        self.conversation(run.thread_id, run.id).await
    }

    /// The whole thread, with what is still queued in it. Of one whose runs are alone it has no messages, because the
    /// next run is given none of those that are there.
    pub async fn thread_context(&self, thread: i64) -> Result<Conversation, Error> {
        self.conversation(thread, i64::MAX).await
    }

    /// What a reader of the thread is shown, the oldest first, at most `limit` after the message `after`. That takes in
    /// what the model no longer sees, because shortening its context is no reason to take it from the reader.
    pub async fn visible_messages(&self, thread: i64, after: i64, limit: u32) -> Result<Vec<Message>, Error> {
        let rows = sqlx::query_as!(
            MessageRow,
            r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                      tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                      outside AS "outside: bool", correction AS "correction: bool", created_at AS "created_at: OffsetDateTime"
               FROM messages WHERE thread_id = ? AND id > ? AND NOT hidden ORDER BY id LIMIT ?"#,
            thread,
            after,
            limit
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Message::from).collect())
    }

    /// A message with the name of its thread.
    pub(crate) async fn message_in_thread(&self, id: i64) -> Result<Option<(Message, String)>, Error> {
        let row = sqlx::query_as!(
            MessageRow,
            r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                      tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                      outside AS "outside: bool", correction AS "correction: bool", created_at AS "created_at: OffsetDateTime"
               FROM messages WHERE id = ?"#,
            id
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let name =
            sqlx::query_scalar!("SELECT name FROM threads WHERE id = ?", row.thread_id).fetch_one(&self.pool).await?;
        Ok(Some((row.into(), name)))
    }

    /// The last visible message of the user up to this run of the thread. One queued behind it is left out,
    /// and so is what was said before the conversation was started over.
    pub async fn last_said(&self, thread: i64, run: i64) -> Result<Option<Message>, Error> {
        let row = sqlx::query_as!(
            MessageRow,
            r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                      tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                      outside AS "outside: bool", correction AS "correction: bool", created_at AS "created_at: OffsetDateTime"
               FROM messages WHERE thread_id = ?1 AND run_id <= ?2 AND role = 'user' AND NOT hidden
               -- A new conversation begins with a hidden message too, but is not about a report.
               AND run_id >= COALESCE((SELECT MAX(id) FROM runs WHERE thread_id = ?1 AND id <= ?2 AND kind = 'chat'
                 AND hops = 0 AND (SELECT hidden FROM messages m WHERE m.run_id = runs.id ORDER BY m.id LIMIT 1)), 0)
               ORDER BY run_id DESC, id DESC LIMIT 1"#,
            thread,
            run
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Message::from))
    }

    /// Every message of the run, in order, also those that are archived.
    pub async fn run_messages(&self, run: &Run) -> Result<Vec<Message>, Error> {
        of_run(&mut *self.pool.acquire().await?, run).await
    }

    /// Reads both parts at one moment, or a summary made in between would be missed or its messages seen twice.
    async fn conversation(&self, thread: i64, last_run: i64) -> Result<Conversation, Error> {
        let mut tx = self.pool.begin().await?;
        let user = sqlx::query_scalar!(
            "SELECT username FROM oc_users WHERE id = (SELECT user_id FROM threads WHERE id = ?)",
            thread
        )
        .fetch_one(&mut *tx)
        .await?;
        let alone = sqlx::query_scalar!(r#"SELECT alone AS "alone: bool" FROM threads WHERE id = ?"#, thread)
            .fetch_one(&mut *tx)
            .await?;
        // Whoever writes in a group is not shown what others have asked there.
        let first_run = if alone { last_run } else { 0 };
        let summary = sqlx::query_as!(
            Summary,
            r#"SELECT content, outside AS "outside: bool" FROM summaries WHERE thread_id = ? AND active AND NOT ?"#,
            thread,
            alone
        )
        .fetch_optional(&mut *tx)
        .await?;
        let rows = sqlx::query_as!(
            MessageRow,
            r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                      tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                      outside AS "outside: bool", correction AS "correction: bool", created_at AS "created_at: OffsetDateTime"
               FROM messages WHERE thread_id = ? AND run_id BETWEEN ? AND ? AND archived_at IS NULL
               ORDER BY run_id, id"#,
            thread,
            first_run,
            last_run
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut messages: Vec<Message> = rows.into_iter().map(Message::from).collect();
        for (of, image) in files::images_between(&mut tx, thread, first_run, last_run).await? {
            if let Some(message) = messages.iter_mut().find(|message| message.id == of) {
                message.images.push(image);
            }
        }
        Ok(Conversation { user, summary, messages })
    }

    /// Puts `summary` in the place of the first `count` messages of the thread, of which `last` is the last one, and
    /// of the summary before it. `step` is what made it, unless that was a command. False, with nothing changed, when
    /// the step has ended, one of the messages belongs to a run that has not, or they are no longer all there. Every
    /// other change of the summary takes some of them away.
    pub async fn compact(
        &self,
        step: Option<(i64, StepEnd)>,
        last: &Message,
        count: usize,
        summary: &Summary,
    ) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        if let Some((step, end)) = step
            && runs::close_step(&mut tx, step, end, Vec::new(), None).await?.is_none()
        {
            return Ok(false);
        }
        let archived = sqlx::query!(
            "UPDATE messages SET archived_at = ?1
             WHERE thread_id = ?2 AND archived_at IS NULL AND (run_id < ?3 OR (run_id = ?3 AND id <= ?4))
               AND NOT EXISTS (SELECT 1 FROM runs WHERE thread_id = ?2 AND id <= ?3
                               AND status IN ('queued','running','waiting'))",
            now,
            last.thread_id,
            last.run_id,
            last.id
        )
        .execute(&mut *tx)
        .await?;
        if archived.rows_affected() != count as u64 {
            return Ok(false);
        }
        drop_summary(&mut tx, last.thread_id).await?;
        sqlx::query!(
            "INSERT INTO summaries (thread_id, content, outside, created_at) VALUES (?, ?, ?, ?)",
            last.thread_id,
            summary.content,
            summary.outside,
            now
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Ends the translation of a call and puts what was made of it in the place of the call. False, with nothing
    /// changed, when the step has ended.
    pub async fn replace_call(
        &self,
        step: i64,
        end: StepEnd,
        message: i64,
        call: &ToolCall,
        calls: &[ToolCall],
    ) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if runs::close_step(&mut tx, step, end, Vec::new(), None).await?.is_none() {
            return Ok(false);
        }
        let saved = sqlx::query_scalar!(
            r#"SELECT tool_calls AS "tool_calls: Json<Vec<ToolCall>>" FROM messages WHERE id = ?"#,
            message
        )
        .fetch_one(&mut *tx)
        .await?;
        let mut saved = saved.map(|calls| calls.0).unwrap_or_default();
        let at = saved.iter().position(|saved| saved == call).ok_or(Error::Impossible)?;
        saved.splice(at..=at, calls.iter().cloned());
        let saved = Json(saved);
        sqlx::query!("UPDATE messages SET tool_calls = ? WHERE id = ?", saved, message).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Archives the conversation, drops its workers and queues the first run of a new one. Nothing is changed, and
    /// nothing returned, while a run of the thread has not ended.
    pub async fn start_over(&self, thread: i64, first: NewMessage) -> Result<Option<Run>, Error> {
        let mut tx = self.write().await?;
        let Some(run) = start_over(&mut tx, thread, &first).await? else { return Ok(None) };
        tx.commit().await?;
        self.nudge();
        Ok(Some(run))
    }
}

pub(super) async fn start_over(
    db: &mut SqliteConnection,
    thread: i64,
    first: &NewMessage,
) -> Result<Option<Run>, Error> {
    let now = OffsetDateTime::now_utc();
    let open = sqlx::query!(
        r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting') LIMIT 1"#,
        thread
    )
    .fetch_optional(&mut *db)
    .await?;
    if open.is_some() {
        return Ok(None);
    }
    sqlx::query!("UPDATE messages SET archived_at = ? WHERE thread_id = ? AND archived_at IS NULL", now, thread)
        .execute(&mut *db)
        .await?;
    drop_summary(db, thread).await?;
    drop_in(db, thread).await?;
    let run = runs::queue(db, thread, first, 0, now).await?;
    touch(db, thread, now).await?;
    Ok(Some(run))
}

pub(super) struct MessageRow {
    pub(super) id: i64,
    pub(super) thread_id: i64,
    pub(super) run_id: i64,
    pub(super) role: Role,
    pub(super) content: String,
    pub(super) tool_calls: Option<Json<Vec<ToolCall>>>,
    pub(super) call_id: Option<String>,
    pub(super) hidden: bool,
    pub(super) outside: bool,
    pub(super) correction: bool,
    pub(super) created_at: OffsetDateTime,
}

impl From<MessageRow> for Message {
    fn from(r: MessageRow) -> Self {
        Self {
            id: r.id,
            thread_id: r.thread_id,
            run_id: r.run_id,
            role: r.role,
            content: r.content,
            tool_calls: r.tool_calls.map(|c| c.0).unwrap_or_default(),
            call_id: r.call_id,
            hidden: r.hidden,
            outside: r.outside,
            correction: r.correction,
            images: Vec::new(),
            created_at: r.created_at,
        }
    }
}

/// Every message of the run, in order, also those that are archived.
pub(super) async fn of_run(db: &mut SqliteConnection, run: &Run) -> Result<Vec<Message>, Error> {
    let rows = sqlx::query_as!(
        MessageRow,
        r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                  tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                  outside AS "outside: bool", correction AS "correction: bool", created_at AS "created_at: OffsetDateTime"
           FROM messages WHERE thread_id = ? AND run_id = ? ORDER BY id"#,
        run.thread_id,
        run.id
    )
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Message::from).collect())
}

/// What the model has said since it last had a tool result, a message of the user or a report of its workers. An answer
/// that was cut off and continued is several messages, with hidden requests to go on between them.
pub(crate) fn answer(messages: Vec<Message>) -> Option<Answer> {
    let start = messages.iter().rposition(|message| match message.role {
        Role::Assistant => !message.tool_calls.is_empty(),
        Role::User => !(message.hidden && asks_to_go_on(&message.content)),
        Role::Tool => true,
    });
    let mut answer: Option<Answer> = None;
    let mut continued = false;
    for part in messages.into_iter().skip(start.map_or(0, |at| at + 1)) {
        if part.role == Role::User {
            continued |= part.content == TEXT_CUT_OFF;
            continue;
        }
        let answer = answer.get_or_insert_default();
        if !answer.text.is_empty() && !std::mem::take(&mut continued) {
            answer.text.push_str("\n\n");
        }
        answer.message = part.id;
        answer.text.push_str(&part.content);
    }
    if let Some(answer) = &mut answer {
        answer.continues = continued;
    }
    answer
}

/// The messages that the answer is made of whose last one this is.
pub(super) fn parts(of_run: &[Message], last: i64) -> Vec<i64> {
    let before = of_run.iter().rev().skip_while(|message| message.id != last);
    let of_answer = before.take_while(|message| match message.role {
        Role::Assistant => message.tool_calls.is_empty(),
        Role::User => message.hidden && asks_to_go_on(&message.content),
        Role::Tool => false,
    });
    of_answer.filter(|message| message.role == Role::Assistant).map(|message| message.id).collect()
}

/// Of a run that has ended. If a correction has led to no whole answer, the one before it stands, unless
/// `first_stands` says that it does not; see [`first_answer_stands`].
pub(crate) fn final_answer(messages: Vec<Message>, first_stands: bool) -> Option<Answer> {
    let correction = messages.iter().position(|message| message.correction).filter(|_| first_stands);
    let Some(at) = correction else { return answer(messages) };
    let is_unfinished = messages.last().is_some_and(|m| m.hidden && asks_to_go_on(&m.content));
    let before = messages[..at].to_vec();
    answer(messages).filter(|_| !is_unfinished).or_else(|| answer(before))
}

/// Whether an answer was corrected, and no call since may have changed something. After one that has, the answer can be
/// untrue in another way than its check says. `steps` are all those of the run.
pub(crate) fn first_answer_stands(steps: &[Step]) -> bool {
    let mut since = steps.iter().skip_while(|step| !step.corrected);
    since.next().is_some()
        && !since.any(|step| step.kind == StepKind::Tool && may_have_run(&step.name, step.status, step.outside))
}

/// It stays in the table, like the messages.
async fn drop_summary(db: &mut SqliteConnection, thread: i64) -> Result<(), Error> {
    sqlx::query!("UPDATE summaries SET active = 0 WHERE thread_id = ? AND active", thread).execute(db).await?;
    Ok(())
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
