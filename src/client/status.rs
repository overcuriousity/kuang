//! `kuang status`.

use serde::Deserialize;

use super::Error;
use super::config::Login;
use super::http::Server;
use super::terminal::{Screen, one_line, safe_json};
use crate::config::Checks;
use crate::store::index::IndexStatus;

#[derive(Deserialize)]
struct Status {
    version: String,
    backends: Vec<Backend>,
    shell: Shell,
    /// An older server says nothing of them.
    checks: Option<Checks>,
    context_used: u32,
    context_size: u32,
    open_runs: u32,
    /// An older server says nothing of it.
    memory: Option<IndexStatus>,
}

#[derive(Deserialize)]
struct Backend {
    name: String,
    model: String,
    reachable: bool,
}

#[derive(Deserialize)]
struct Shell {
    available: bool,
    reason: Option<String>,
}

pub(super) async fn status(json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let thread = server.latest_thread().await?.map(|thread| thread.id);
    let answer = server.status(thread).await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    let status: Status = server.understood(answer)?;
    screen.print(&status.text())
}

impl Status {
    fn text(&self) -> String {
        let mut lines = vec![format!("Version: {}", self.version)];
        for Backend { name, model, reachable } in &self.backends {
            lines.push(format!("Backend {name}: {model}, {}reachable", if *reachable { "" } else { "not " }));
        }
        let off = self.shell.reason.as_deref().unwrap_or("not available");
        lines.push(format!("Shell: {}", if self.shell.available { "available" } else { off }));
        lines.extend(self.checks.as_ref().map(|checks| format!("Checks: {}", checks.in_words())));
        lines.push(format!("Context: {} of {} tokens", self.context_used, self.context_size));
        lines.push(format!("Open runs: {}", self.open_runs));
        lines.extend(self.memory.as_ref().map(|memory| format!("Memory: {}", memory.in_words())));
        lines.iter().map(|line| one_line(line) + "\n").collect()
    }
}
