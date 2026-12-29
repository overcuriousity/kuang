//! `kuang tasks`.

use serde::Deserialize;
use time::OffsetDateTime;

use super::Error;
use super::config::Login;
use super::http::Server;
use super::terminal::{Screen, aligned, local, one_line, safe_json};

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
    let tasks: Vec<Task> = server.understood(answer)?;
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
        let mark = if task.outside { ", with text from a web page, a file or a command" } else { "" };
        [task.id.to_string(), format!("{}{mark}", one_line(&task.status)), one_line(&next), one_line(&task.content)]
    }));
    aligned(&rows)
}
