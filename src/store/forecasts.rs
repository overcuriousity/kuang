//! Predictions: what they are checked with, what the checks have found, and which ones a prompt had.

use jiff::civil::Date;
use serde_json::json;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::Store;
use super::changes::{Changed, Kind, NewChange, What, record};
use super::dreams::ForecastState;
use crate::dream::Form;
use crate::dream::forecasts::Named;
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::evolution::rules::{Checked, FORECAST_DAYS, FORECAST_OLDEST, outlook};

/// What comes so soon after Kuang has said something by itself counts as an answer to that.
const ANSWERS_WITHIN: Duration = Duration::HOUR;

/// One that is not dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct Forecast {
    pub id: i64,
    pub form: Form,
    pub state: ForecastState,
    pub created_at: OffsetDateTime,
    /// The last day that was looked at, also if that does not count.
    pub checked_until: Option<Date>,
    /// At the last look. Nothing before the first one by the clock that the owner has now.
    pub certainty: Option<f64>,
}

/// A message of the owner.
#[derive(Debug, Clone)]
pub(crate) struct Wrote {
    /// When it was sent, which is earlier than when it came if the server was off.
    pub(crate) at: OffsetDateTime,
    /// Nothing unless it was asked for.
    pub(crate) content: Option<String>,
    pub(crate) thread: i64,
    pub(crate) run: i64,
    /// It came in the hour after Kuang has said something by itself in the same chat, so it is most often an answer to that.
    pub(crate) is_answer: bool,
}

struct Row {
    id: i64,
    form: Json<Form>,
    state: ForecastState,
    created_at: OffsetDateTime,
    checked_until: Option<String>,
    certainty: Option<f64>,
}

impl TryFrom<Row> for Forecast {
    type Error = Error;

    fn try_from(row: Row) -> Result<Self, Error> {
        let checked_until = row.checked_until.map(|day| day.parse()).transpose().map_err(|_| Error::Impossible)?;
        let Row { id, form, state, created_at, certainty, .. } = row;
        Ok(Self { id, form: form.0, state, created_at, checked_until, certainty })
    }
}

impl Store {
    /// The messages that this user has typed in any chat and that have come since then. Commands and the answers to questions
    /// for approval are no messages, and what Kuang writes in the user's place is hidden.
    pub(crate) async fn wrote_since(
        &self,
        username: &str,
        since: OffsetDateTime,
        with_content: bool,
    ) -> Result<Vec<Wrote>, Error> {
        let rows = sqlx::query!(
            r#"SELECT m.created_at AS "came_at: OffsetDateTime", CASE WHEN ?3 THEN m.content END AS "content: String",
                      m.thread_id AS thread, m.run_id AS run,
                      (SELECT MIN(sent_at) FROM received WHERE message_id = m.id) AS "sent_at: OffsetDateTime",
                      (SELECT p.ended_at FROM runs p INDEXED BY runs_told
                       WHERE p.thread_id = m.thread_id AND (p.kind = 'notice' OR p.hops > 0) AND julianday(p.ended_at) <=
                         julianday(COALESCE((SELECT MIN(sent_at) FROM received WHERE message_id = m.id), m.created_at))
                       ORDER BY julianday(p.ended_at) DESC LIMIT 1) AS "told_at: OffsetDateTime"
               FROM messages m INDEXED BY messages_said CROSS JOIN runs r ON r.id = m.run_id
               CROSS JOIN threads t ON t.id = m.thread_id CROSS JOIN oc_users u ON u.id = t.user_id
               WHERE m.role = 'user' AND NOT m.hidden AND julianday(m.created_at) >= julianday(?1)
                 AND r.kind = 'chat' AND NOT r.for_case AND t.origin <> 'worker' AND u.username = ?2 COLLATE NOCASE"#,
            since,
            username,
            with_content
        );
        let rows = rows.fetch_all(&self.pool).await?.into_iter();
        let wrote = rows.map(|row| {
            let at = row.sent_at.map_or(row.came_at, |sent| sent.min(row.came_at));
            let is_answer = row.told_at.is_some_and(|told| at - told < ANSWERS_WITHIN);
            Wrote { at, content: row.content, thread: row.thread, run: row.run, is_answer }
        });
        Ok(wrote.collect())
    }

    /// When the owner has written since then, without answers to what Kuang has said by itself.
    pub(crate) async fn owner_wrote_since(&self, since: OffsetDateTime) -> Result<Vec<OffsetDateTime>, Error> {
        let owner = &*self.owner;
        let wrote = self.wrote_since(owner, since, false).await?.into_iter();
        Ok(wrote.filter(|wrote| !wrote.is_answer).map(|wrote| wrote.at).collect())
    }

    /// When this user has added a task without a model.
    pub(crate) async fn tasks_by_hand(
        &self,
        username: &str,
        since: OffsetDateTime,
    ) -> Result<Vec<OffsetDateTime>, Error> {
        let added = sqlx::query_scalar!(
            r#"SELECT k.created_at AS "at: OffsetDateTime" FROM tasks k INDEXED BY tasks_by_hand
               CROSS JOIN threads t ON t.id = k.thread_id CROSS JOIN oc_users u ON u.id = t.user_id
               WHERE k.asked_run IS NULL AND julianday(k.created_at) >= julianday(?) AND u.username = ? COLLATE NOCASE"#,
            since,
            username
        );
        Ok(added.fetch_all(&self.pool).await?)
    }

    /// All that are checked, whether they are kept or not.
    pub async fn open_forecasts(&self) -> Result<Vec<Forecast>, Error> {
        let rows = sqlx::query_as!(
            Row,
            r#"SELECT id AS "id!", form AS "form: Json<Form>", state AS "state: ForecastState",
                      created_at AS "created_at: OffsetDateTime", checked_until, certainty
               FROM forecasts INDEXED BY forecasts_open WHERE state <> 'dropped' ORDER BY id"#
        );
        rows.fetch_all(&self.pool).await?.into_iter().map(Forecast::try_from).collect()
    }

    /// How many are neither kept nor dropped yet.
    pub(crate) async fn undecided_forecasts(&self) -> Result<usize, Error> {
        let open = self.open_forecasts().await?;
        Ok(open.iter().filter(|forecast| forecast.state == ForecastState::Checking).count())
    }

    /// What the newest of these say.
    pub(crate) async fn expected_texts(&self, most: usize) -> Result<Vec<String>, Error> {
        let open = self.open_forecasts().await?.into_iter().rev();
        Ok(open.take(most).map(|forecast| forecast.form.text).collect())
    }

    /// What is expected, and what was until it was dropped not long ago. None of it is to be expected anew.
    pub(crate) async fn known_forms(&self, now: OffsetDateTime) -> Result<Vec<Form>, Error> {
        let since = now - Duration::days(i64::from(FORECAST_DAYS));
        let forms = sqlx::query_scalar!(
            r#"SELECT form AS "form!: Json<Form>" FROM forecasts INDEXED BY forecasts_open WHERE state <> 'dropped'
               UNION ALL SELECT form FROM forecasts INDEXED BY forecasts_dropped
               WHERE dropped_at IS NOT NULL AND julianday(dropped_at) >= julianday(?)"#,
            since
        );
        Ok(forms.fetch_all(&self.pool).await?.into_iter().map(|form| form.0).collect())
    }

    /// Notes what this day has shown of these predictions, or that it does not count, and keeps or drops those of which that is
    /// certain enough by now. One that the owner has undone something about begins anew with the days after that.
    pub(crate) async fn save_checks(
        &self,
        day: Date,
        checks: &[(i64, Option<Checked>)],
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<(), Error> {
        let (date, day) = (day, day.to_string());
        let mut tx = self.write().await?;
        for (forecast, check) in checks {
            let open = sqlx::query!(
                r#"UPDATE forecasts SET checked_until = ?1
                   WHERE id = ?2 AND state <> 'dropped' AND (checked_until IS NULL OR checked_until < ?1)
                   RETURNING state AS "state!: ForecastState", created_at AS "created_at!: OffsetDateTime", counts_after"#,
                day,
                forecast
            );
            // It was dropped or checked meanwhile.
            let Some(open) = open.fetch_optional(&mut *tx).await? else { continue };
            let undone = last_undone(&mut tx, *forecast).await?.map(|at| zoned(at, timezone).0.date().to_string());
            // Both are dates as ISO 8601 has them, so the later one is the greater text.
            let after = open.counts_after.max(undone);
            if let Some(Checked { hit, others_hit, others }) = check {
                sqlx::query!(
                    "INSERT INTO forecast_days (forecast_id, day, hit, others_hit, others) VALUES (?, ?, ?, ?, ?)",
                    forecast,
                    day,
                    hit,
                    others_hit,
                    others
                )
                .execute(&mut *tx)
                .await?;
                let checks = counted(&mut tx, *forecast, after.as_deref().unwrap_or_default()).await?;
                if let Some(outlook) = outlook(&checks, open.state == ForecastState::Kept) {
                    let certainty = outlook.certainty;
                    sqlx::query!("UPDATE forecasts SET certainty = ? WHERE id = ?", certainty, forecast)
                        .execute(&mut *tx)
                        .await?;
                    tracing::debug!(forecast, certainty, "the checks of a prediction were looked at");
                    if outlook.is_dropped || outlook.is_kept {
                        let after = if outlook.is_dropped { ForecastState::Dropped } else { ForecastState::Kept };
                        decide(&mut tx, *forecast, open.state, after, now).await?;
                        continue;
                    }
                }
            }
            let began = after.map(|day| day.parse()).transpose().map_err(|_| Error::Impossible)?;
            let began: Date = began.unwrap_or_else(|| zoned(open.created_at, timezone).0.date());
            let age = date.since(began).map_err(|_| Error::Impossible)?.get_days();
            if open.state == ForecastState::Checking && age >= FORECAST_OLDEST {
                decide(&mut tx, *forecast, open.state, ForecastState::Dropped, now).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// To be called before days are looked at by this clock. If it is not the one from before, all begins anew with the days
    /// after this one, because the times of a prediction are others now.
    pub(crate) async fn check_by_clock_of(&self, timezone: &str, today: Date) -> Result<(), Error> {
        let today = today.to_string();
        sqlx::query!(
            "UPDATE forecasts SET timezone = ?1, certainty = CASE WHEN timezone IS NULL THEN certainty END,
                                  counts_after = CASE WHEN timezone IS NULL THEN counts_after ELSE ?2 END,
                                  checked_until = CASE WHEN timezone IS NULL THEN checked_until ELSE ?2 END
             WHERE state <> 'dropped' AND timezone IS NOT ?1",
            timezone,
            today
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Which prompts have named it for a day from this one on.
    pub(crate) async fn named_since(&self, forecast: i64, since: Date) -> Result<Vec<Named>, Error> {
        let since = since.to_string();
        let rows = sqlx::query!(
            "SELECT r.thread_id AS thread, e.run_id AS \"run!\", e.day FROM expected e INDEXED BY expected_forecast
             CROSS JOIN runs r ON r.id = e.run_id WHERE e.forecast_id = ? AND e.day >= ?",
            forecast,
            since
        );
        let rows = rows.fetch_all(&self.pool).await?.into_iter();
        let named = |day: String| day.parse().map_err(|_| Error::Impossible);
        rows.map(|row| Ok(Named { thread: row.thread, run: row.run, day: named(row.day)? })).collect()
    }

    /// Notes what the prompt of the run expects, in this order, each with the day on which its period begins.
    pub(crate) async fn expect(&self, run: i64, expected: &[(Forecast, Date)]) -> Result<(), Error> {
        let mut tx = self.write().await?;
        // A stop can have come before the run was noted as looked up.
        sqlx::query!("DELETE FROM expected WHERE run_id = ?", run).execute(&mut *tx).await?;
        for ((forecast, day), place) in expected.iter().zip(0_i64..) {
            let day = day.to_string();
            sqlx::query!(
                "INSERT INTO expected (run_id, forecast_id, place, day) VALUES (?, ?, ?, ?)",
                run,
                forecast.id,
                place,
                day
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// What the prompt of the run expects, without what was dropped since.
    pub(crate) async fn expected_by(&self, run: i64) -> Result<Vec<(Form, Date)>, Error> {
        expected(&mut *self.pool.acquire().await?, run, false).await
    }
}

/// What the prompt of the run was given, each with the day on which its period begins.
pub(super) async fn expected(
    db: &mut SqliteConnection,
    run: i64,
    with_dropped: bool,
) -> Result<Vec<(Form, Date)>, Error> {
    let rows = sqlx::query!(
        r#"SELECT f.form AS "form: Json<Form>", e.day FROM expected e JOIN forecasts f ON f.id = e.forecast_id
           WHERE e.run_id = ? AND (? OR f.state = 'kept') ORDER BY e.place"#,
        run,
        with_dropped
    );
    let rows = rows.fetch_all(db).await?.into_iter();
    rows.map(|row| Ok((row.form.0, row.day.parse().map_err(|_| Error::Impossible)?))).collect()
}

/// When the owner has last undone something about it.
async fn last_undone(db: &mut SqliteConnection, forecast: i64) -> Result<Option<OffsetDateTime>, Error> {
    let undone = sqlx::query_scalar!(
        r#"SELECT c.created_at AS "at: OffsetDateTime" FROM changed x CROSS JOIN changes c ON c.id = x.change_id
           WHERE x.kind = 'forecast' AND x.item = ? AND c.what = 'undone' ORDER BY x.change_id DESC LIMIT 1"#,
        forecast
    );
    Ok(undone.fetch_optional(db).await?)
}

/// The checks of the days after this one, the oldest first.
async fn counted(db: &mut SqliteConnection, forecast: i64, after: &str) -> Result<Vec<Checked>, Error> {
    Ok(sqlx::query_as!(
        Checked,
        r#"SELECT hit AS "hit: bool", others_hit AS "others_hit: u32", others AS "others: u32"
           FROM forecast_days WHERE forecast_id = ? AND day > ? ORDER BY day"#,
        forecast,
        after
    )
    .fetch_all(db)
    .await?)
}

/// `after` is no state to check in.
async fn decide(
    db: &mut SqliteConnection,
    forecast: i64,
    state: ForecastState,
    after: ForecastState,
    now: OffsetDateTime,
) -> Result<(), Error> {
    if after == state {
        return Ok(());
    }
    tracing::info!(forecast, ?after, "the checks have decided about a prediction");
    let what = if after == ForecastState::Kept { What::Approved } else { What::Rejected };
    let (before, after) = (Some(json!({"state": state})), json!({"state": after}));
    let now = now.to_offset(UtcOffset::UTC);
    let changed = Changed { kind: Kind::Forecast, item: forecast, before, after };
    record(db, NewChange::by_regulator(what, now), &[changed]).await?;
    Ok(())
}
