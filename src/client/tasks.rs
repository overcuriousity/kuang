//! `kuang tasks`.

use serde::Deserialize;
use time::OffsetDateTime;

use super::Error;
use super::config::Login;
use super::http::Server;
use super::terminal::{Screen, one_line, safe_json};
use crate::engine::prompt::{shown, zoned};

#[derive(Deserialize)]
struct Task {
    id: i64,
    status: String,
    content: String,
    outside: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    next_at: Option<OffsetDateTime>,
    /// Of the server.
    timezone: String,
}

pub(super) async fn tasks(all: bool, json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let answer = server.tasks(all).await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    let tasks: Vec<Task> = serde_json::from_value(answer).map_err(|_| {
        Error::Failed(format!("{} runs another version of Kuang; --json shows its answer.", server.name()))
    })?;
    if tasks.is_empty() {
        let sentence = if all { "There are no tasks.\n" } else { "There are no active or paused tasks.\n" };
        return screen.print(sentence);
    }
    screen.print(&table(&tasks))
}

fn table(tasks: &[Task]) -> String {
    let mut rows = vec![["NUMBER", "STATE", "NEXT", "TEXT"].map(str::to_owned)];
    rows.extend(tasks.iter().map(|task| {
        let next = task.next_at.map_or_else(|| "-".to_owned(), |next| local(next, &task.timezone));
        let mark = if task.outside { ", from outside text" } else { "" };
        [task.id.to_string(), format!("{}{mark}", one_line(&task.status)), one_line(&next), one_line(&task.content)]
    }));
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or_default();
    let (number, state, next) = (width(0), width(1), width(2));
    let line = |[a, b, c, d]: &[String; 4]| format!("{a:<number$}  {b:<state$}  {c:<next$}  {d}\n");
    rows.iter().map(line).collect()
}

fn local(time: OffsetDateTime, timezone: &str) -> String {
    let (_, name) = zoned(time, timezone);
    format!("{} {name}", shown(time, timezone, "%Y-%m-%d %H:%M"))
}
