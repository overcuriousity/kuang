use oc_kit::OcError;
use oc_kit::identity::users::{self, User};
use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::{Origin, Store, Thread};
use crate::error::Error;

impl Store {
    /// Opens the thread of this name or creates it. Without a name the thread is always new.
    /// Not for workers: what is opened by name must not be one of theirs.
    pub async fn thread(&self, user: i64, name: Option<&str>, origin: Origin) -> Result<Thread, Error> {
        if origin == Origin::Worker {
            return Err(Error::Impossible);
        }
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let name = match name {
            Some(name) => name.to_owned(),
            None => free_name(&mut tx, user, now).await?,
        };
        sqlx::query!(
            "INSERT INTO threads (user_id, name, origin, created_at, updated_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (user_id, name) WHERE origin <> 'worker' DO NOTHING",
            user,
            name,
            origin,
            now,
            now
        )
        .execute(&mut *tx)
        .await?;
        let thread = sqlx::query_as!(
            Thread,
            r#"SELECT id AS "id!", user_id, name, origin AS "origin: Origin",
                      created_at AS "created_at: OffsetDateTime", updated_at AS "updated_at: OffsetDateTime"
               FROM threads WHERE user_id = ? AND name = ? AND origin <> 'worker'"#,
            user,
            name
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(thread)
    }

    pub async fn latest_thread(&self, user: i64, origin: Origin) -> Result<Option<Thread>, Error> {
        // Stored times drop trailing zeros, so their text does not sort by time.
        Ok(sqlx::query_as!(
            Thread,
            r#"SELECT id AS "id!", user_id, name, origin AS "origin: Origin",
                      created_at AS "created_at: OffsetDateTime", updated_at AS "updated_at: OffsetDateTime"
               FROM threads WHERE user_id = ? AND origin = ? AND origin <> 'worker'
               ORDER BY julianday(updated_at) DESC, id DESC LIMIT 1"#,
            user,
            origin
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn threads(&self, user: i64) -> Result<Vec<Thread>, Error> {
        Ok(sqlx::query_as!(
            Thread,
            r#"SELECT id AS "id!", user_id, name, origin AS "origin: Origin",
                      created_at AS "created_at: OffsetDateTime", updated_at AS "updated_at: OffsetDateTime"
               FROM threads WHERE user_id = ? AND origin <> 'worker'
               ORDER BY julianday(updated_at) DESC, id DESC"#,
            user
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Not found when it is the thread of a worker, so that no way in leads to one.
    pub async fn owned_thread(&self, user: i64, id: i64) -> Result<Thread, Error> {
        sqlx::query_as!(
            Thread,
            r#"SELECT id AS "id!", user_id, name, origin AS "origin: Origin",
                      created_at AS "created_at: OffsetDateTime", updated_at AS "updated_at: OffsetDateTime"
               FROM threads WHERE id = ? AND user_id = ? AND origin <> 'worker'"#,
            id,
            user
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Kit(OcError::NotFound))
    }

    /// Whoever the thread belongs to, unless the account is disabled.
    pub(crate) async fn user_of(&self, thread: i64) -> Result<Option<User>, Error> {
        let user = sqlx::query_scalar!("SELECT user_id FROM threads WHERE id = ?", thread)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::Kit(OcError::NotFound))?;
        Ok(users::by_id(&self.pool, user).await?)
    }

    /// Whether anything from outside was ever in the thread, also in a conversation that was ended.
    pub(crate) async fn has_seen_outside(&self, thread: i64) -> Result<bool, Error> {
        let seen = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM runs r JOIN messages m ON m.run_id = r.id
                              WHERE r.thread_id = ?1 AND r.ended_at IS NOT NULL AND m.outside)
                   OR EXISTS (SELECT 1 FROM runs r JOIN messages m ON m.run_id = r.id
                              WHERE r.thread_id = ?1 AND r.status IN ('queued','running','waiting') AND m.outside)
                   AS "seen!: bool""#,
            thread
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(seen)
    }

    /// The chat threads of the user in which there is something after the last message that they have seen.
    pub async fn unread_threads(&self, user: i64) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM threads t WHERE user_id = ? AND origin <> 'worker'
               AND EXISTS (SELECT 1 FROM messages m WHERE m.thread_id = t.id AND m.id > t.seen_message
                           AND m.role = 'assistant' AND NOT m.hidden AND m.content <> '')"#,
            user
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The user has seen the thread up to this message. One that does not exist yet cannot have been seen.
    pub async fn see(&self, thread: i64, message: i64) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE threads SET seen_message = new.id
             FROM (SELECT MAX(id) AS id FROM messages
                   WHERE thread_id = ?1 AND id <= ?2 AND role = 'assistant' AND NOT hidden) new
             WHERE threads.id = ?1 AND seen_message < new.id",
            thread,
            message
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

async fn free_name(db: &mut SqliteConnection, user: i64, now: OffsetDateTime) -> Result<String, Error> {
    let base = format!(
        "Chat {}-{:02}-{:02} {:02}:{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute()
    );
    unused_name(db, user, &base).await
}

/// This name, or with a number after it when the user has a thread of that name.
pub(super) async fn unused_name(db: &mut SqliteConnection, user: i64, base: &str) -> Result<String, Error> {
    let mut name = base.to_owned();
    let mut n = 1;
    while sqlx::query!("SELECT id FROM threads WHERE user_id = ? AND name = ? AND origin <> 'worker'", user, name)
        .fetch_optional(&mut *db)
        .await?
        .is_some()
    {
        n += 1;
        name = format!("{base} ({n})");
    }
    Ok(name)
}

pub(super) async fn touch(db: &mut SqliteConnection, thread: i64, now: OffsetDateTime) -> Result<(), Error> {
    sqlx::query!("UPDATE threads SET updated_at = ? WHERE id = ?", now, thread).execute(db).await?;
    Ok(())
}
