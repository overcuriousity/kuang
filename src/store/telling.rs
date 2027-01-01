//! Tells the owner once a day what the loops have changed.

use oc_kit::OcError;
use sqlx::SqliteConnection;
use time::{OffsetDateTime, UtcOffset};

use super::overview::{ActRow, Loop, acts};
use super::{Changes, Store, firing};
use crate::engine::prompt::shown;
use crate::error::Error;
use crate::evolution::rules::Act;
use crate::evolution::told::{Told, told};

/// More are only counted.
const MOST: usize = 5;
/// As the local day is compared.
const DAY: &str = "%Y-%m-%d";

impl Store {
    /// Whether something was changed since the owner was last told, and they were not told on this local day.
    pub(crate) async fn is_something_to_tell(&self, now: OffsetDateTime, timezone: &str) -> Result<bool, Error> {
        let mut db = self.pool.acquire().await?;
        let Some(after) = told_until(&mut db, now, timezone).await? else { return Ok(false) };
        Ok(!new_acts(&mut db, after).await?.is_empty())
    }

    /// Writes into the chat that the owner has used last what the loops have changed since the last time. The message and
    /// the note of how far it goes are one transaction, so that nothing is told twice. Nothing if there is nothing to tell
    /// or the owner has written in no chat.
    pub(crate) async fn tell_acts(
        &self,
        owner: &str,
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<Option<Changes>, Error> {
        let now = now.to_offset(UtcOffset::UTC);
        let mut tx = self.write().await?;
        let Some(after) = told_until(&mut tx, now, timezone).await? else { return Ok(None) };
        let thread = sqlx::query_scalar!(
            r#"SELECT m.thread_id FROM messages m CROSS JOIN threads t ON t.id = m.thread_id JOIN oc_users u ON u.id = t.user_id
               WHERE m.role = 'user' AND NOT m.hidden AND t.origin <> 'worker' AND u.username = ? COLLATE NOCASE
               ORDER BY m.id DESC LIMIT 1"#,
            owner
        );
        let Some(thread) = thread.fetch_optional(&mut *tx).await? else { return Ok(None) };
        // What nobody has to be told goes by with it.
        let last = sqlx::query_scalar!(r#"SELECT COALESCE(MAX(id), 0) AS "id!: i64" FROM acts"#);
        let last = last.fetch_one(&mut *tx).await?;
        let new = new_acts(&mut tx, after).await?;
        if new.is_empty() {
            return Ok(None);
        }
        let changes = firing::notice(&mut tx, thread, "[LOOPS] The system tells the user:", text(new), now).await?;
        let run = changes
            .notices
            .first()
            .map(|notice| notice.run.id)
            .ok_or_else(|| Error::from(OcError::internal("the message about the loops has no run")))?;
        sqlx::query!("INSERT INTO told_acts (run_id, last_act, created_at) VALUES (?, ?, ?)", run, last, now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.changed(true);
        Ok(Some(changes))
    }
}

/// Whether the run is such a message. What the owner says after it or about it is not about an answer.
pub(super) async fn is_telling(db: &mut SqliteConnection, run: i64) -> Result<bool, Error> {
    let found = sqlx::query_scalar!(r#"SELECT EXISTS (SELECT 1 FROM told_acts WHERE run_id = ?) AS "is!: bool""#, run);
    Ok(found.fetch_one(db).await?)
}

/// The last act that the owner was told of, unless they were told on this local day already.
async fn told_until(db: &mut SqliteConnection, now: OffsetDateTime, timezone: &str) -> Result<Option<i64>, Error> {
    let last = sqlx::query!(
        r#"SELECT run_id, last_act, created_at AS "created_at: OffsetDateTime" FROM told_acts ORDER BY id DESC LIMIT 1"#
    );
    let last = last.fetch_one(db).await?;
    let is_today = last.run_id.is_some() && shown(last.created_at, timezone, DAY) == shown(now, timezone, DAY);
    Ok((!is_today).then_some(last.last_act))
}

/// Those that have changed something that still stands. None about a task, because its own chat was told at once, and none
/// about a guess that nothing has used, because there can be some each day and nobody misses one.
async fn new_acts(db: &mut SqliteConnection, after: i64) -> Result<Vec<ActRow>, Error> {
    let mut new = acts(db, after + 1, i64::MAX).await?;
    new.retain(|act| {
        let is_quiet = act.of == Loop::Tasks || act.of == Loop::Dreams && act.act == Act::Retire;
        act.change.is_some() && !act.is_undone && !is_quiet
    });
    Ok(new)
}

/// Without the names that a text from outside can have given, because the model reads it in the conversation too.
fn text(acts: Vec<ActRow>) -> String {
    let count = acts.len();
    // Its text is not in the message, because the model reads that too.
    let acts_on_memories = acts.iter().rev().take(MOST).any(|act| act.of == Loop::Memories);
    let line = |mut act: ActRow| {
        act.skill = act.skill.filter(|_| !act.is_outside);
        let Told { what, why } = told(&act);
        format!("\n- {what} {why}")
    };
    let lines: String = acts.into_iter().rev().take(MOST).map(line).collect();
    let more = match count.saturating_sub(MOST) {
        0 => String::new(),
        more => format!("\n- And {more} more."),
    };
    let which = if acts_on_memories { " The page Memories shows by the number which one it was." } else { "" };
    format!(
        "I have changed this by how my work went:\n{lines}{more}\n\nThe page Loops and the command /loops show why, and each \
         change can be undone.{which}"
    )
}
