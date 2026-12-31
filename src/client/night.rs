//! `kuang night`.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::Error;
use super::config::Login;
use super::http::Server;
use super::terminal::{Screen, one_line, safe_json};

#[derive(Deserialize)]
struct Night {
    done: BTreeMap<String, u64>,
    left: Vec<String>,
}

pub(super) async fn night(json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let answer = server.night().await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    let night: Night = server.understood(answer)?;
    screen.print(&night.text())
}

/// The name of a part of the night for people. A newer server may have others.
fn in_words(name: &str) -> String {
    let words = match name {
        "questions" => "Questions given up",
        "runs" => "Runs whose steps were deleted",
        "checks" => "Runs whose checks were deleted",
        "stale" => "Memories retired because nothing used them",
        "memories" => "Memories deleted for good",
        "skills" => "Skills deleted for good",
        "tasks" => "Tasks deleted for good",
        "sent" => "Sent messages deleted",
        "received" => "Received messages deleted",
        "files" => "Files deleted from conversations",
        "inbox" => "Copies deleted from the inbox",
        "contents" => "Contents of files deleted",
        "notes" => "Notes of workers deleted",
        "pairs" => "Pairs of memories compared",
        other => return one_line(other),
    };
    words.to_owned()
}

impl Night {
    fn text(&self) -> String {
        let mut lines: Vec<String> =
            self.done.iter().map(|(name, count)| format!("{}: {count}", in_words(name))).collect();
        lines.push(if self.left.is_empty() {
            "Nothing is due any more.".to_owned()
        } else {
            let left: Vec<String> = self.left.iter().map(|name| in_words(name)).collect();
            format!("Not done yet: {}. Kuang goes on in the night.", left.join(", "))
        });
        format!("{}\n", lines.join("\n"))
    }
}
