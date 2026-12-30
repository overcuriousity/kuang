//! The chats of the messengers, each with a thread of its own.

use oc_kit::OcError;
use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::threads::unused_name;
use super::{Origin, Store};
use crate::channels::{Arrived, ChannelName, ChatKind};
use crate::config::GUESTS;
use crate::error::Error;
use crate::tools::path::readable;

/// Of a chat, in the name of its thread.
const NAME_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    pub id: i64,
    pub channel: ChannelName,
    pub address: String,
    /// Who could read there when it was made. A chat that has others now is another one, with another thread.
    pub kind: ChatKind,
    pub thread: i64,
}

/// A chat as the owner is shown it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownChat {
    pub chat: Chat,
    /// Of its thread, which begins with that of the messenger.
    pub name: String,
    /// How many entries of the outbox wait.
    pub waiting: u32,
    /// Why the first of them has not gone, and when it is tried again.
    pub error: Option<String>,
    pub next_at: Option<OffsetDateTime>,
}

/// A chat for which something waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub chat: i64,
    pub channel: ChannelName,
    pub kind: ChatKind,
    /// Not before this time, and at once without one.
    pub at: Option<OffsetDateTime>,
}

impl Store {
    pub async fn chat(&self, id: i64) -> Result<Chat, Error> {
        find(&mut *self.pool.acquire().await?, id).await
    }

    pub async fn known_chats(&self) -> Result<Vec<KnownChat>, Error> {
        let rows = sqlx::query!(
            r#"SELECT c.id AS "id!", c.channel AS "channel: ChannelName", c.address, c.kind AS "kind: ChatKind",
                      c.thread_id AS thread, t.name, w.count AS "waiting: u32", o.error AS "error?",
                      o.next_at AS "next_at?: OffsetDateTime"
               FROM chats c JOIN threads t ON t.id = c.thread_id
               LEFT JOIN (SELECT chat_id, MIN(id) AS first, COUNT(*) AS count FROM outbox
                          WHERE state IN ('waiting','sending') GROUP BY chat_id) w ON w.chat_id = c.id
               LEFT JOIN outbox o ON o.id = w.first
               ORDER BY c.id"#
        )
        .fetch_all(&self.pool)
        .await?;
        let known = rows.into_iter().map(|row| KnownChat {
            chat: Chat { id: row.id, channel: row.channel, address: row.address, kind: row.kind, thread: row.thread },
            name: row.name,
            waiting: row.waiting.unwrap_or_default(),
            error: row.error,
            next_at: row.next_at,
        });
        Ok(known.collect())
    }

    pub(crate) async fn last_sender(&self, chat: i64) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar!("SELECT sender FROM received WHERE chat_id = ? ORDER BY id DESC LIMIT 1", chat)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Finds the chats that had an address by which the messenger does not go any more. One that is there under the new
    /// one already stays as it is, and so does the old one then.
    pub(crate) async fn readdress(&self, channel: ChannelName, old: &str, new: &str) -> Result<(), Error> {
        let mut tx = self.write().await?;
        sqlx::query!("UPDATE OR IGNORE chats SET address = ? WHERE channel = ? AND address = ?", new, channel, old)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The account that has the chats of everyone but the owner. It is made when there is none.
    pub async fn guests_account(&self) -> Result<i64, Error> {
        let mut tx = self.write().await?;
        let guests = guests_account(&mut tx).await?;
        tx.commit().await?;
        Ok(guests)
    }

    /// The chats in which a run works or is about to, without those in which one waits for the owner.
    pub async fn chats_at_work(&self) -> Result<Vec<Chat>, Error> {
        let open = sqlx::query!(
            r#"SELECT c.id AS chat, r.id = (SELECT MIN(id) FROM runs WHERE thread_id = r.thread_id
                                            AND status IN ('queued','running','waiting')) AS "is_first!: bool",
                      EXISTS (SELECT 1 FROM steps s WHERE s.run_id = r.id AND s.status = 'waiting') AS "waits!: bool"
               FROM runs r INDEXED BY runs_open JOIN chats c ON c.thread_id = r.thread_id
               WHERE r.status IN ('queued','running','waiting')"#
        )
        .fetch_all(&self.pool)
        .await?;
        let mut chats = Vec::new();
        for row in open.into_iter().filter(|row| row.is_first && !row.waits) {
            chats.push(self.chat(row.chat).await?);
        }
        Ok(chats)
    }

    async fn owner_account(&self, db: &mut SqliteConnection) -> Result<i64, Error> {
        let owner = &*self.owner;
        sqlx::query_scalar!(r#"SELECT id AS "id!" FROM oc_users WHERE username = ? AND disabled_at IS NULL"#, owner)
            .fetch_optional(db)
            .await?
            .ok_or_else(|| {
                Error::Config(format!(
                    "There is no account for app.owner; create it with `kuang user add {owner} --admin`."
                ))
            })
    }

    /// The chat that the message is from. The first message makes it, with its thread.
    pub(super) async fn chat_of(
        &self,
        db: &mut SqliteConnection,
        channel: ChannelName,
        arrived: &Arrived,
        now: OffsetDateTime,
    ) -> Result<i64, Error> {
        let known = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM chats WHERE channel = ? AND address = ? AND kind = ?"#,
            channel,
            arrived.address,
            arrived.kind
        )
        .fetch_optional(&mut *db)
        .await?;
        if let Some(known) = known {
            return Ok(known);
        }
        let user = match arrived.kind {
            ChatKind::Owner => self.owner_account(db).await?,
            ChatKind::Guest | ChatKind::Group => guests_account(db).await?,
        };
        let origin = match channel {
            ChannelName::Matrix => Origin::Matrix,
            ChannelName::Signal => Origin::Signal,
        };
        // Others can choose it, and it is shown among the names of the owner's threads.
        let name = Some(readable(&arrived.chat_name)).filter(|name| !name.is_empty());
        let name: String = name.unwrap_or_else(|| readable(&arrived.address)).chars().take(NAME_CHARS).collect();
        let name = unused_name(db, user, &format!("{}: {name}", channel.title())).await?;
        let alone = arrived.kind == ChatKind::Group;
        let thread = sqlx::query!(
            "INSERT INTO threads (user_id, name, origin, alone, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            user,
            name,
            origin,
            alone,
            now,
            now
        )
        .execute(&mut *db)
        .await?
        .last_insert_rowid();
        let chat = sqlx::query!(
            "INSERT INTO chats (channel, address, kind, thread_id, created_at) VALUES (?, ?, ?, ?, ?)",
            channel,
            arrived.address,
            arrived.kind,
            thread,
            now
        )
        .execute(db)
        .await?;
        Ok(chat.last_insert_rowid())
    }
}

pub(super) async fn find(db: &mut SqliteConnection, id: i64) -> Result<Chat, Error> {
    sqlx::query_as!(
        Chat,
        r#"SELECT id AS "id!", channel AS "channel: ChannelName", address, kind AS "kind: ChatKind", thread_id AS thread
           FROM chats WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?
    .ok_or(Error::Kit(OcError::NotFound))
}

/// Refused when somebody has an account of this name who can sign in, because they would read what all guests write.
async fn guests_account(db: &mut SqliteConnection) -> Result<i64, Error> {
    let now = OffsetDateTime::now_utc();
    sqlx::query!(
        "INSERT INTO oc_users (username, display_name, is_admin, created_at) VALUES (?, 'Guests', 0, ?)
         ON CONFLICT (username) DO NOTHING",
        GUESTS,
        now
    )
    .execute(&mut *db)
    .await?;
    let account = sqlx::query!(
        r#"SELECT id AS "id!",
                  password_hash IS NOT NULL OR EXISTS (SELECT 1 FROM oc_oidc_identities WHERE user_id = oc_users.id)
                  OR EXISTS (SELECT 1 FROM oc_passkeys WHERE user_id = oc_users.id) AS "is_used!: bool"
           FROM oc_users WHERE username = ?"#,
        GUESTS
    )
    .fetch_one(db)
    .await?;
    if account.is_used {
        return Err(Error::Config(format!(
            "Somebody can sign in to the account {GUESTS}, which Kuang needs for its guests; give theirs another name."
        )));
    }
    Ok(account.id)
}
