//! What is deleted once it was kept for long enough. Each call is one small transaction.
//!
//! No row goes that has the highest number of its table: SQLite would give that number again, and whatever notes how far it
//! has come would pass over the new row.

use oc_kit::trash::TRASH_RETENTION;
use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::Store;
use super::failing::MOST_READS;
use crate::error::Error;
use crate::evolution::rules::TASK_MISSED_IN_A_ROW;

/// Runs, of which each can have many steps.
const RUNS: i64 = 20;
/// Rows of any other table.
const ROWS: i64 = 200;

/// A run that has been kept for long enough.
struct Old {
    id: i64,
    thread: i64,
    /// Of a worker. Its conversation is hidden, so it goes too.
    is_worker: bool,
}

/// The runs that something still needs, as numbers for an `IN`. What depends on the number of the run alone is asked in the
/// queries themselves.
///
/// These are the runs that a skill in use or a case is made of, those that have read the version in use and that a revision
/// can be written from, the last ones of a task, and those that a judge will be shown who is still to say whether a text
/// from outside has ordered a memory, a version or a task. What can still be brought back needs them as what is in use does.
struct Needed(Json<Vec<i64>>);

impl Store {
    /// Takes the steps of runs that ended before this, with what a judge was shown, and the whole conversation of a worker
    /// once its workflow has ended before. Gives how many runs. Answers of a worker that have a check stay with that.
    pub(crate) async fn empty_runs(&self, before: OffsetDateTime, now: OffsetDateTime) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let Needed(needed) = needed(&mut tx, now).await?;
        let old = sqlx::query_as!(
            Old,
            r#"SELECT r.id AS "id!", r.thread_id AS "thread!", w.run_id IS NOT NULL AS "is_worker!: bool"
               FROM runs r INDEXED BY runs_full
               LEFT JOIN workers w ON w.run_id = r.id LEFT JOIN workflows f ON f.id = w.workflow_id
               LEFT JOIN runs p ON p.id = w.parent_run
               WHERE r.ended_at IS NOT NULL AND r.emptied_at IS NULL AND julianday(r.ended_at) <= julianday(?1)
                 AND (w.run_id IS NULL OR f.status = 'ended' AND julianday(f.ended_at) <= julianday(?1))
                 -- It has yet to take the report.
                 AND (p.id IS NULL OR p.ended_at IS NOT NULL)
                 AND r.id NOT IN (SELECT value FROM json_each(?2))
                 AND NOT EXISTS (SELECT 1 FROM asked_runs WHERE run_id = r.id AND NOT done
                                   AND topic IN ('follow_up','answered','used','caused','case'))
                 AND r.id <> COALESCE((SELECT run_id FROM steps ORDER BY id DESC LIMIT 1), 0)
                 AND r.id <> COALESCE((SELECT run_id FROM messages ORDER BY id DESC LIMIT 1), 0)
               ORDER BY julianday(r.ended_at), r.id LIMIT ?3"#,
            before,
            needed,
            RUNS
        );
        let old = old.fetch_all(&mut *tx).await?;
        let now = now.to_offset(UtcOffset::UTC);
        for Old { id, thread, is_worker } in &old {
            // The row stays until its checks go, which refer to it.
            sqlx::query!("UPDATE evidence SET text = '' WHERE step_id IN (SELECT id FROM steps WHERE run_id = ?)", id)
                .execute(&mut *tx)
                .await?;
            sqlx::query!(
                "DELETE FROM evidence WHERE step_id IN (SELECT id FROM steps WHERE run_id = ?)
                   AND NOT EXISTS (SELECT 1 FROM checks WHERE evidence_id = evidence.id)",
                id
            )
            .execute(&mut *tx)
            .await?;
            // By the calls after a correction it is known which answer stands, and the correction itself counts for a skill.
            sqlx::query!(
                "DELETE FROM steps WHERE run_id = ?1
                   AND seq < COALESCE((SELECT seq FROM steps WHERE run_id = ?1 AND corrected), 9223372036854775807)
                   AND NOT EXISTS (SELECT 1 FROM checks WHERE step_id = steps.id)
                   AND NOT EXISTS (SELECT 1 FROM evidence WHERE step_id = steps.id)
                   AND NOT EXISTS (SELECT 1 FROM files WHERE step_id = steps.id)",
                id
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query!("UPDATE steps SET input = '{}', output = NULL, why = NULL WHERE run_id = ?", id)
                .execute(&mut *tx)
                .await?;
            if *is_worker {
                sqlx::query!(
                    "DELETE FROM messages WHERE run_id = ?
                       AND NOT EXISTS (SELECT 1 FROM checks WHERE message_id = messages.id)
                       AND NOT EXISTS (SELECT 1 FROM files WHERE message_id = messages.id)",
                    id
                )
                .execute(&mut *tx)
                .await?;
                sqlx::query!("DELETE FROM summaries WHERE thread_id = ?", thread).execute(&mut *tx).await?;
                sqlx::query!("UPDATE workers SET context = NULL WHERE run_id = ?", id).execute(&mut *tx).await?;
            }
            sqlx::query!("UPDATE runs SET emptied_at = ? WHERE id = ?", now, id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(old.len())
    }

    /// Takes the checks of runs that ended before this and have no steps any more. Gives how many runs.
    pub(crate) async fn delete_checks(&self, before: OffsetDateTime, now: OffsetDateTime) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let Needed(needed) = needed(&mut tx, now).await?;
        let old = sqlx::query_as!(
            Old,
            r#"SELECT r.id AS "id!", r.thread_id AS "thread!",
                      EXISTS (SELECT 1 FROM workers WHERE run_id = r.id) AS "is_worker!: bool"
               FROM runs r INDEXED BY runs_emptied
               WHERE r.emptied_at IS NOT NULL AND NOT r.unchecked AND julianday(r.ended_at) <= julianday(?1)
                 AND r.id NOT IN (SELECT value FROM json_each(?2))
                 AND NOT EXISTS (SELECT 1 FROM asked_runs WHERE run_id = r.id AND NOT done
                                   AND topic IN ('follow_up','answered','used','caused','case'))
                 -- While they are measured. Otherwise nothing ever takes it up.
                 AND NOT ((SELECT measures FROM followed)
                          AND EXISTS (SELECT 1 FROM to_weigh WHERE loop = 'judges' AND item = r.id))
                 AND r.id <> COALESCE((SELECT run_id FROM checks ORDER BY id DESC LIMIT 1), 0)
                 AND r.id <> COALESCE((SELECT run_id FROM steps ORDER BY id DESC LIMIT 1), 0)
                 AND r.id <> COALESCE((SELECT run_id FROM messages ORDER BY id DESC LIMIT 1), 0)
               ORDER BY julianday(r.ended_at), r.id LIMIT ?3"#,
            before,
            needed,
            RUNS
        );
        let old = old.fetch_all(&mut *tx).await?;
        for Old { id, is_worker, .. } in &old {
            sqlx::query!("DELETE FROM checks WHERE step_id IN (SELECT id FROM steps WHERE run_id = ?)", id)
                .execute(&mut *tx)
                .await?;
            sqlx::query!("DELETE FROM evidence WHERE step_id IN (SELECT id FROM steps WHERE run_id = ?)", id)
                .execute(&mut *tx)
                .await?;
            // Nobody reads the answer of a worker any more, so it does not matter which one stands.
            sqlx::query!(
                "DELETE FROM steps WHERE run_id = ?1 AND NOT corrected AND (?2 OR seq < COALESCE(
                     (SELECT seq FROM steps WHERE run_id = ?1 AND corrected), 9223372036854775807))
                   AND NOT EXISTS (SELECT 1 FROM files WHERE step_id = steps.id)",
                id,
                is_worker
            )
            .execute(&mut *tx)
            .await?;
            if *is_worker {
                // As above, so that no reference to one can stop the night.
                sqlx::query!(
                    "DELETE FROM messages WHERE run_id = ?
                       AND NOT EXISTS (SELECT 1 FROM checks WHERE message_id = messages.id)
                       AND NOT EXISTS (SELECT 1 FROM files WHERE message_id = messages.id)",
                    id
                )
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query!("UPDATE runs SET unchecked = 1 WHERE id = ?", id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(old.len())
    }

    /// Nobody is asked any more about runs that ended before this, nor whose failure a skill has caused if they ended before
    /// the other. A judge that never answers would keep them for good.
    pub(crate) async fn end_old_questions(
        &self,
        before: OffsetDateTime,
        caused_before: OffsetDateTime,
    ) -> Result<usize, Error> {
        let done = sqlx::query!(
            "UPDATE asked_runs SET done = 1, again_at = NULL WHERE (topic, run_id) IN (
               SELECT a.topic, a.run_id FROM asked_runs a INDEXED BY asked_runs_open CROSS JOIN runs r ON r.id = a.run_id
               WHERE a.topic IN ('follow_up','answered','used','caused','case') AND NOT a.done
                 AND julianday(r.ended_at) <= julianday(IIF(a.topic = 'caused', ?, ?)) LIMIT ?)",
            caused_before,
            before,
            ROWS
        );
        Ok(count(done.execute(&self.pool).await?.rows_affected()))
    }

    /// Takes what has gone to a chat, or was given up, before this. Not while there is something that the chat was not told:
    /// what is there says that it was.
    pub(crate) async fn delete_sent(&self, before: OffsetDateTime) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let old = sqlx::query_scalar!(
            r#"SELECT o.id AS "id!" FROM outbox o INDEXED BY outbox_old JOIN chats c ON c.id = o.chat_id
               WHERE o.state IN ('sent','failed','discarded')
                 AND julianday(COALESCE(o.ended_at, o.created_at)) <= julianday(?1)
                 AND NOT EXISTS (SELECT 1 FROM runs INDEXED BY runs_open
                                 WHERE thread_id = c.thread_id AND status IN ('queued','running','waiting'))
                 AND NOT EXISTS (SELECT 1 FROM runs e INDEXED BY runs_ended
                                 WHERE e.thread_id = c.thread_id AND e.ended_at IS NOT NULL AND e.id > c.told_run)
                 AND NOT (o.kind = 'approval' AND EXISTS (SELECT 1 FROM steps WHERE id = o.item AND status = 'waiting'))
                 AND o.id < (SELECT MAX(id) FROM outbox)
               LIMIT ?2"#,
            before,
            ROWS
        );
        let old = old.fetch_all(&mut *tx).await?;
        for id in &old {
            sqlx::query!("DELETE FROM sent_parts WHERE outbox_id = ?", id).execute(&mut *tx).await?;
            sqlx::query!("DELETE FROM outbox WHERE id = ?", id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(old.len())
    }

    /// Takes the messages as they arrived before this, but not one that a thumb of the owner still stands for, nor the last
    /// of a chat: it says whose the chat is, and a messenger that reads backwards stops at it. The one that came last need
    /// not be the newest.
    pub(crate) async fn delete_received(&self, before: OffsetDateTime) -> Result<usize, Error> {
        let done = sqlx::query!(
            "DELETE FROM received WHERE id IN (
               SELECT r.id FROM received r INDEXED BY received_old
               WHERE r.state <> 'new' AND julianday(r.created_at) <= julianday(?1)
                 AND NOT EXISTS (SELECT 1 FROM thumbs WHERE received_id = r.id)
                 AND NOT EXISTS (SELECT 1 FROM early_reactions WHERE received_id = r.id)
                 AND r.id < (SELECT MAX(id) FROM received WHERE chat_id = r.chat_id)
                 AND julianday(r.sent_at) < (SELECT MAX(julianday(sent_at)) FROM received WHERE chat_id = r.chat_id)
               LIMIT ?2)",
            before,
            ROWS
        );
        Ok(count(done.execute(&self.pool).await?.rows_affected()))
    }

    /// Takes the rows of files that came or were sent before this. Their bytes are only looked for once no row names them.
    pub(crate) async fn delete_files(&self, before: OffsetDateTime) -> Result<usize, Error> {
        let done = sqlx::query!(
            "DELETE FROM files WHERE id IN (
               SELECT f.id FROM files f INDEXED BY files_old
               WHERE julianday(f.created_at) <= julianday(?1)
                 AND NOT EXISTS (SELECT 1 FROM outbox o JOIN chats c ON c.id = o.chat_id
                                 WHERE c.thread_id = f.thread_id AND o.kind = 'file' AND o.item = f.id
                                   AND o.state IN ('waiting','sending','failed'))
                 AND NOT EXISTS (SELECT 1 FROM runs INDEXED BY runs_open
                                 WHERE thread_id = f.thread_id AND status IN ('queued','running','waiting'))
                 -- Its workers have conversations of their own.
                 AND NOT EXISTS (SELECT 1 FROM workflows INDEXED BY workflows_open
                                 WHERE thread_id = f.thread_id AND status = 'open')
                 AND f.id < (SELECT MAX(id) FROM files)
               LIMIT ?2)",
            before,
            ROWS
        );
        Ok(count(done.execute(&self.pool).await?.rows_affected()))
    }

    /// Whether anything still names these bytes: a file of a conversation, or a message that is not dealt with yet.
    pub(crate) async fn has_content(&self, sha256: &str) -> Result<bool, Error> {
        let named = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM files WHERE sha256 = ?1)
                   OR EXISTS (SELECT 1 FROM received INDEXED BY received_new WHERE state = 'new' AND instr(heard, ?1))
                 AS "is_named!: bool""#,
            sha256
        );
        Ok(named.fetch_one(&self.pool).await?)
    }

    /// Whether a file of a conversation has its copy there.
    pub(crate) async fn has_copy(&self, workspace_path: &str) -> Result<bool, Error> {
        let named = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM files WHERE workspace_path = ?) AS "is_named!: bool""#,
            workspace_path
        );
        Ok(named.fetch_one(&self.pool).await?)
    }

    /// Whether the steps of the run were deleted. So was the conversation if it is a worker.
    pub(crate) async fn is_emptied(&self, run: i64) -> Result<bool, Error> {
        let emptied = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM runs WHERE id = ? AND emptied_at IS NOT NULL) AS "is_emptied!: bool""#,
            run
        );
        Ok(emptied.fetch_one(&self.pool).await?)
    }
}

async fn needed(db: &mut SqliteConnection, now: OffsetDateTime) -> Result<Needed, Error> {
    let last = TASK_MISSED_IN_A_ROW - 1;
    let recent = now - TRASH_RETENTION;
    let mut runs = sqlx::query_scalar!(
        r#"WITH RECURSIVE at_hand AS MATERIALIZED (
             SELECT id AS skill, version_id AS version FROM skills WHERE purged_at IS NULL AND version_id IS NOT NULL
             -- Those that undoing a change puts in use again. One that is suspended waits for that.
             UNION SELECT s.id, CAST(c.before ->> 'version_id' AS INTEGER) FROM skills s
               CROSS JOIN changed c INDEXED BY changed_item ON c.kind = 'skill' AND c.item = s.id
               JOIN changes h ON h.id = c.change_id
               WHERE s.purged_at IS NULL AND c.before ->> 'version_id' IS NOT NULL
                 AND (s.version_id IS NULL OR julianday(h.created_at) > julianday(?3))),
           tasks_at_hand AS MATERIALIZED (
             SELECT id, outside AND NOT cleared AS uncleared, content_run, prompt_run FROM tasks
             WHERE purged_at IS NULL AND (status <> 'completed' OR julianday(ended_at) > julianday(?3))),
           -- A dream is judged by what all had in view that it comes from, as `runs_behind_dream` finds them.
           behind_dreams(id) AS (
             SELECT m.id FROM dreamt d CROSS JOIN memories m ON m.id = d.item
               WHERE d.kind = 'memory' AND m.source = 'dream' AND m.purged_at IS NULL AND m.outside
                 AND NOT EXISTS (SELECT 1 FROM cleared_memories WHERE id = m.id)
             UNION SELECT m.id FROM behind_dreams b CROSS JOIN memories n ON n.id = b.id AND n.source IN ('dream','merge')
               CROSS JOIN memories m ON m.replaced_by = n.id
             UNION SELECT f.part FROM behind_dreams b CROSS JOIN merged_from f ON f.memory = b.id
             UNION SELECT f.memory_id FROM behind_dreams b CROSS JOIN dreamt d ON d.kind = 'memory' AND d.item = b.id
               CROSS JOIN dreamt_from f ON f.dream_id = d.dream_id AND f.is_source)
           SELECT x.run_id AS "run!: i64" FROM drafts d JOIN draft_runs x ON x.draft_id = d.id
           LEFT JOIN skill_versions v ON v.id = d.version_id LEFT JOIN skills s ON s.id = v.skill_id
           WHERE d.status = 'trying' OR s.id IS NOT NULL AND s.purged_at IS NULL AND (v.state <> 'rejected' OR EXISTS (
             SELECT 1 FROM changed c CROSS JOIN changes h ON h.id = c.change_id
             WHERE c.kind = 'version' AND c.item = v.id AND c.after ->> 'state' = 'rejected'
               AND julianday(h.created_at) > julianday(?3)))
           UNION SELECT run_id FROM cases INDEXED BY cases_active WHERE state = 'active' AND run_id IS NOT NULL
           UNION SELECT x.run_id FROM at_hand s CROSS JOIN skill_reads x ON x.version_id = s.version
             WHERE x.run_id > MAX(
               (SELECT run FROM skill_runs_after),
               COALESCE((SELECT run_id FROM skill_reads WHERE version_id = s.version
                         ORDER BY run_id DESC LIMIT 1 OFFSET ?1), 0))
           UNION SELECT v.run_id FROM at_hand s CROSS JOIN skill_versions v ON v.id = s.version
             WHERE v.run_id IS NOT NULL AND v.id IN (SELECT id FROM uncleared_versions)
           UNION SELECT CAST(j.value AS INTEGER) FROM at_hand s CROSS JOIN acts a ON a.loop = 'skills' AND a.item = s.skill
               AND a.act = 'rewrite' AND a.measured ->> 'to' = s.version, json_tree(a.measured) j
             WHERE s.version IN (SELECT id FROM uncleared_versions)
               AND (j.path = '$.failed' OR j.fullkey = '$.succeeded' AND j.value IS NOT NULL)
           UNION SELECT run_id FROM memories m
             WHERE purged_at IS NULL AND outside AND run_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM cleared_memories WHERE id = m.id)
           UNION SELECT m.run_id FROM behind_dreams b CROSS JOIN memories m ON m.id = b.id
             WHERE m.outside AND m.run_id IS NOT NULL AND m.source NOT IN ('dream','merge')
           UNION SELECT content_run FROM tasks_at_hand WHERE uncleared AND content_run IS NOT NULL
           UNION SELECT prompt_run FROM tasks_at_hand WHERE uncleared AND prompt_run IS NOT NULL
           UNION SELECT CAST(j.value AS INTEGER) FROM tasks_at_hand t CROSS JOIN acts a ON a.loop = 'tasks' AND a.item = t.id
               AND a.act = 'rewrite', json_each(a.measured, '$.from') j
             WHERE t.uncleared AND j.value IS NOT NULL
           -- One that is done once a month is judged by runs that are older than any other.
           UNION SELECT w.run_id FROM tasks_at_hand t CROSS JOIN workflows f INDEXED BY workflows_task ON f.task_id = t.id
               CROSS JOIN workers w ON w.workflow_id = f.id
             WHERE w.parent_run IS NULL AND f.id >= COALESCE(
               (SELECT id FROM workflows WHERE task_id = t.id ORDER BY id DESC LIMIT 1 OFFSET ?2), 0)"#,
        MOST_READS,
        last,
        recent
    )
    .fetch_all(&mut *db)
    .await?;
    let led = sqlx::query_scalar!(
        r#"SELECT x.runs AS "runs: Json<Value>" FROM task_texts x JOIN tasks t ON t.id = x.task_id
           WHERE t.purged_at IS NULL AND (t.status <> 'completed' OR julianday(t.ended_at) > julianday(?))"#,
        recent
    );
    for led in led.fetch_all(&mut *db).await? {
        runs.extend(led.0.as_array().into_iter().flatten().filter_map(Value::as_i64));
    }
    Ok(Needed(Json(runs)))
}

fn count(rows: u64) -> usize {
    usize::try_from(rows).unwrap_or(usize::MAX)
}
