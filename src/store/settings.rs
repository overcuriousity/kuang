//! What a thread has of its own instead of what the configuration says.

use std::fmt;

use sqlx::SqliteConnection;

use super::Store;
use crate::config::Settings;
use crate::error::Error;

/// Nothing where the configuration counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadSettings {
    /// Asked before the others. It may no longer be configured.
    pub backend: Option<String>,
    pub language: Option<String>,
    /// Without workers.
    pub lite: Option<bool>,
    /// 0 is no limit.
    pub inline_rounds: Option<u32>,
    pub plain_calls: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingName {
    Backend,
    Language,
    Lite,
    InlineRounds,
    PlainCalls,
}

/// A setting as it counts in a thread. Its text is the line that a person is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub name: SettingName,
    /// In the form in which it is given.
    pub value: String,
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Thread,
    /// The key of the configuration.
    App(&'static str),
    BuiltIn,
    /// The thread has this backend, which is no longer configured.
    AppForLost(&'static str, String),
}

impl SettingName {
    pub const ALL: [Self; 5] = [Self::Backend, Self::Language, Self::Lite, Self::InlineRounds, Self::PlainCalls];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backend => "backend",
            Self::Language => "language",
            Self::Lite => "lite",
            Self::InlineRounds => "inline_rounds",
            Self::PlainCalls => "plain_calls",
        }
    }

    pub fn for_guests(self) -> bool {
        self == Self::Language
    }
}

impl ThreadSettings {
    /// Takes the value back when there is none. False, with nothing changed, for one that is not possible, except that
    /// the names of backends and languages are not known here.
    pub(crate) fn put(&mut self, name: SettingName, value: Option<&str>) -> bool {
        let flag = |value: &str| match value.to_lowercase().as_str() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        match name {
            SettingName::Backend => put(&mut self.backend, value, |value| Some(value.to_owned())),
            SettingName::Language => put(&mut self.language, value, |value| Some(value.to_lowercase())),
            SettingName::Lite => put(&mut self.lite, value, flag),
            SettingName::InlineRounds => put(&mut self.inline_rounds, value, |value| value.parse().ok()),
            SettingName::PlainCalls => put(&mut self.plain_calls, value, flag),
        }
    }

    pub(crate) fn setting(&self, name: SettingName, app: &Settings) -> Setting {
        let flag = |on: bool| if on { "on" } else { "off" }.to_owned();
        let known = |name: &&String| app.backends.iter().any(|backend| backend.name == **name);
        let (own, usual, source) = match name {
            SettingName::Backend => {
                let key = "app.roles.base";
                let source = match self.backend.as_ref().filter(|name| !known(name)) {
                    Some(lost) => Source::AppForLost(key, lost.clone()),
                    None => Source::App(key),
                };
                let first = app.roles.base.first().cloned().unwrap_or_default();
                (self.backend.as_ref().filter(known).cloned(), first, source)
            }
            SettingName::Language => (self.language.clone(), app.language.clone(), Source::App("app.language")),
            SettingName::Lite => (self.lite.map(flag), flag(false), Source::BuiltIn),
            SettingName::InlineRounds => (
                self.inline_rounds.map(|rounds| rounds.to_string()),
                app.workers.inline_rounds.to_string(),
                Source::App("app.workers.inline_rounds"),
            ),
            SettingName::PlainCalls => {
                (self.plain_calls.map(flag), flag(app.plain_calls.enabled), Source::App("app.plain_calls.enabled"))
            }
        };
        match own {
            Some(value) => Setting { name, value, source: Source::Thread },
            None => Setting { name, value: usual, source },
        }
    }
}

fn put<T>(setting: &mut Option<T>, value: Option<&str>, read: impl FnOnce(&str) -> Option<T>) -> bool {
    let new = value.map(read);
    if matches!(new, Some(None)) {
        return false;
    }
    *setting = new.flatten();
    true
}

impl fmt::Display for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} ({})", self.name.as_str(), self.value, self.source)
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Thread => f.write_str("set for this thread"),
            Self::App(key) => f.write_str(key),
            Self::BuiltIn => f.write_str("default"),
            Self::AppForLost(key, lost) => {
                write!(f, "{key}; {lost}, which is set for this thread, is no longer in app.backends")
            }
        }
    }
}

impl Store {
    /// Of a chat thread. Those of a worker are the ones of the chat it belongs to.
    pub async fn settings(&self, thread: i64) -> Result<ThreadSettings, Error> {
        find(&mut *self.pool.acquire().await?, thread).await
    }

    /// Changes one setting with `change`, whatever happens to the others at the same moment.
    pub async fn change_settings(
        &self,
        thread: i64,
        change: impl FnOnce(&mut ThreadSettings) + Send,
    ) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let mut settings = find(&mut tx, thread).await?;
        change(&mut settings);
        sqlx::query!(
            "INSERT OR REPLACE INTO thread_settings (thread_id, backend, language, lite, inline_rounds, plain_calls)
             VALUES (?, ?, ?, ?, ?, ?)",
            thread,
            settings.backend,
            settings.language,
            settings.lite,
            settings.inline_rounds,
            settings.plain_calls
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn find(db: &mut SqliteConnection, thread: i64) -> Result<ThreadSettings, Error> {
    let found = sqlx::query_as!(
        ThreadSettings,
        r#"SELECT backend, language, lite AS "lite: bool", inline_rounds AS "inline_rounds: u32",
                  plain_calls AS "plain_calls: bool"
           FROM thread_settings WHERE thread_id = ?"#,
        thread
    )
    .fetch_optional(db)
    .await?;
    Ok(found.unwrap_or_default())
}
