//! What was deleted so long ago that nobody can bring it back: the row stays, without its text.

use oc_kit::trash::TRASH_RETENTION;
use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};

use super::Store;
use super::changes::Kind;
use super::texts;
use crate::error::Error;
use crate::memory::valid::purged_sameness;

/// How many of them in one transaction.
const MOST: i64 = 50;

impl Store {
    /// Takes the text of memories that were deleted long enough ago, and of those whose place such a one had taken, because
    /// they can only come back by way of it. The hash of what each said stays, so that no job saves it again.
    pub(crate) async fn purge_memories(&self, now: OffsetDateTime) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let (before, now) = (now - TRASH_RETENTION, now.to_offset(UtcOffset::UTC));
        let old = sqlx::query!(
            r#"SELECT id AS "id!", sameness FROM memories m
               WHERE state = 'deleted' AND purged_at IS NULL AND julianday(COALESCE(
                   (SELECT h.created_at FROM changed c JOIN changes h ON h.id = c.change_id
                    WHERE c.kind = 'memory' AND c.item = m.id ORDER BY c.change_id DESC LIMIT 1), m.created_at))
                 <= julianday(?1)
               UNION ALL
               SELECT m.id, m.sameness FROM memories m JOIN memories n ON n.id = m.replaced_by
               WHERE m.state = 'replaced' AND m.purged_at IS NULL AND n.purged_at IS NOT NULL
               LIMIT ?2"#,
            before,
            MOST
        );
        let old = old.fetch_all(&mut *tx).await?;
        for row in &old {
            let sameness = purged_sameness(&row.sameness);
            sqlx::query!(
                "UPDATE memories SET content = '', quote = NULL, sameness = ?, purged_at = ? WHERE id = ?",
                sameness,
                now,
                row.id
            )
            .execute(&mut *tx)
            .await?;
            forget_vector(&mut tx, "memory", row.id).await?;
        }
        tx.commit().await?;
        Ok(old.len())
    }

    /// The same of skills with all of their versions. A new one can have the name then.
    pub(crate) async fn purge_skills(&self, now: OffsetDateTime) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let (before, now) = (now - TRASH_RETENTION, now.to_offset(UtcOffset::UTC));
        let old = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM skills s
               WHERE state = 'deleted' AND purged_at IS NULL AND julianday(COALESCE(
                   (SELECT h.created_at FROM changed c JOIN changes h ON h.id = c.change_id
                    WHERE c.kind = 'skill' AND c.item = s.id ORDER BY c.change_id DESC LIMIT 1), s.created_at))
                 <= julianday(?1)
               LIMIT ?2"#,
            before,
            MOST
        );
        let old = old.fetch_all(&mut *tx).await?;
        for id in &old {
            sqlx::query!("UPDATE skill_versions SET summary = '', documentation = '' WHERE skill_id = ?", id)
                .execute(&mut *tx)
                .await?;
            forget_vector(&mut tx, "skill", *id).await?;
            // No name can have brackets.
            sqlx::query!("UPDATE skills SET name = '(deleted ' || id || ')', purged_at = ? WHERE id = ?", now, id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(old.len())
    }

    /// The same of tasks, also in the log. One whose worker is still at it stays until that has ended.
    pub(crate) async fn purge_tasks(&self, now: OffsetDateTime) -> Result<usize, Error> {
        let mut tx = self.write().await?;
        let (before, now) = (now - TRASH_RETENTION, now.to_offset(UtcOffset::UTC));
        let old = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tasks t INDEXED BY tasks_deleted
               WHERE status = 'deleted' AND purged_at IS NULL AND julianday(deleted_at) <= julianday(?1)
                 AND NOT EXISTS (SELECT 1 FROM workflows WHERE task_id = t.id AND status = 'open')
               LIMIT ?2"#,
            before,
            MOST
        );
        let old = old.fetch_all(&mut *tx).await?;
        for id in &old {
            sqlx::query!(
                "UPDATE tasks SET content = '', prompt = NULL, last_result = NULL, reason = NULL, schedule = NULL,
                                  next_at = NULL, purged_at = ? WHERE id = ?",
                now,
                id
            )
            .execute(&mut *tx)
            .await?;
            texts::forget(&mut tx, *id).await?;
            forget_logged(&mut tx, *id).await?;
        }
        tx.commit().await?;
        Ok(old.len())
    }
}

/// By it one could still tell what a text was about.
async fn forget_vector(db: &mut SqliteConnection, kind: &str, item: i64) -> Result<(), Error> {
    sqlx::query!("DELETE FROM vectors WHERE kind = ? AND item = ?", kind, item).execute(db).await?;
    Ok(())
}

/// The log has what a task said before and after a change.
async fn forget_logged(db: &mut SqliteConnection, task: i64) -> Result<(), Error> {
    let rows = sqlx::query!(
        r#"SELECT change_id, before AS "before: Json<Value>", after AS "after: Json<Value>" FROM changed
           WHERE kind = 'task' AND item = ?"#,
        task
    );
    let without_text = |mut standing: Value| {
        for name in ["content", "prompt", "reason"] {
            if standing[name].is_string() {
                standing[name] = "".into();
            }
        }
        Json(standing)
    };
    for row in rows.fetch_all(&mut *db).await? {
        let (before, after) = (row.before.map(|before| without_text(before.0)), without_text(row.after.0));
        sqlx::query!(
            "UPDATE changed SET before = ?, after = ? WHERE change_id = ? AND kind = 'task' AND item = ?",
            before,
            after,
            row.change_id,
            task
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Whether this was deleted for good, so that no undoing can bring it back.
pub(super) async fn is_purged(db: &mut SqliteConnection, kind: Kind, item: i64) -> Result<bool, Error> {
    let purged = match kind {
        Kind::Memory => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM memories WHERE id = ? AND purged_at IS NOT NULL) AS "is!: bool""#,
                item
            )
            .fetch_one(db)
            .await?
        }
        Kind::Skill => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM skills WHERE id = ? AND purged_at IS NOT NULL) AS "is!: bool""#,
                item
            )
            .fetch_one(db)
            .await?
        }
        Kind::Version => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM skill_versions v JOIN skills s ON s.id = v.skill_id
                              WHERE v.id = ? AND s.purged_at IS NOT NULL) AS "is!: bool""#,
                item
            )
            .fetch_one(db)
            .await?
        }
        Kind::Task => {
            sqlx::query_scalar!(
                r#"SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ? AND purged_at IS NOT NULL) AS "is!: bool""#,
                item
            )
            .fetch_one(db)
            .await?
        }
        Kind::Source | Kind::Threshold | Kind::Recipe | Kind::Forecast => false,
    };
    Ok(purged)
}
