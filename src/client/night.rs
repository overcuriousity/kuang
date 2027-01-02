//! `kuang night`.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::Error;
use super::config::Login;
use super::http::Server;
use super::terminal::{Screen, one_line, safe_json};
use crate::evolution::night::in_words;

#[derive(Deserialize)]
struct Night {
    done: BTreeMap<String, u64>,
    left: Vec<String>,
    #[serde(default)]
    undreamt: Option<String>,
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

impl Night {
    fn text(&self) -> String {
        let mut lines: Vec<String> =
            self.done.iter().map(|(name, count)| format!("{}: {count}", one_line(in_words(name)))).collect();
        lines.extend(self.undreamt.as_deref().map(one_line));
        lines.push(if self.left.is_empty() {
            "Nothing is due any more.".to_owned()
        } else {
            let left: Vec<String> = self.left.iter().map(|name| one_line(in_words(name))).collect();
            format!("Not done yet: {}. Kuang goes on in the night.", left.join(", "))
        });
        format!("{}\n", lines.join("\n"))
    }
}
