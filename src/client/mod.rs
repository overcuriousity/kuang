//! The terminal client. It knows the server's address and a token, and only talks to the JSON API.

mod chat;
mod config;
mod connections;
mod file;
mod follow;
mod http;
mod loops;
mod memory;
mod night;
mod skills;
mod status;
mod tasks;
pub mod terminal;
mod watch;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Subcommand;
use serde::Deserialize;

use config::Login;
use http::Server;
use terminal::{Interrupts, Screen};

const TOKEN_BYTES: u64 = 4096;

#[derive(Subcommand)]
pub enum Command {
    /// Connect this computer to a server, with a token from its account page.
    Login {
        /// The address of the server, such as https://kuang.example.org
        url: String,
        /// Accept an address without https, for a network you trust.
        #[arg(long)]
        allow_plain_http: bool,
    },
    /// Remove the address and the token from this computer.
    Logout,
    /// Talk to Kuang. With a message, print the answer and exit.
    ///
    /// Text piped in without MESSAGE counts as your own words, so pipe text from elsewhere together with a MESSAGE.
    Chat {
        /// Open or create the thread of this name instead of the last one used in a terminal.
        #[arg(long, value_name = "NAME")]
        thread: Option<String>,
        message: Option<String>,
    },
    /// Save a file that came with a conversation. Nothing is ever written over.
    File {
        /// The number of the file, which `kuang chat` shows.
        id: i64,
        /// The place for it, or a folder, instead of its own name in the current one.
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// List the active and the paused tasks of all threads. For the owner only.
    Tasks {
        /// List the completed ones too.
        #[arg(long)]
        all: bool,
        /// Print the answer of the server as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show how Matrix and Signal are, with their chats and what was not sent. For the owner only.
    Connections {
        /// Print the answer of the server as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List, search or change the memories. For the owner only.
    Memory {
        #[command(subcommand)]
        action: Option<memory::Action>,
        /// Print the answer of the server as JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// List the skills, or show and change one. For the owner only.
    Skills {
        #[command(subcommand)]
        action: Option<skills::Action>,
        /// Print the answer of the server as JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Show what Kuang measures of its own work and what it has changed by that. For the owner only.
    Loops {
        /// Print the answer of the server as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Do now what is otherwise done at night, and wait for it for up to 2 hours. For the owner only.
    Night {
        /// Print the answer of the server as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the version, the model servers and the context of the last terminal thread.
    Status {
        /// Print the answer of the server as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Failed(String),
    /// Nothing was sent.
    #[error("{0}")]
    Unreached(String),
    /// The server may have got what was sent.
    #[error("{0}")]
    Broken(String),
    #[error("{sentence}")]
    Refused { status: u16, sentence: String },
    #[error("Interrupted.")]
    Interrupted,
    /// Whoever read the output has gone.
    #[error("The output was closed.")]
    Closed,
}

impl Error {
    /// Whether the same request can work in a moment, for instance once the server has started again.
    fn may_pass(&self) -> bool {
        match self {
            Self::Unreached(_) | Self::Broken(_) => true,
            Self::Refused { status, .. } => *status >= 500 || matches!(status, 408 | 429),
            _ => false,
        }
    }
}

/// How a command ended when nothing went wrong with the command itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    /// The screen already says why.
    Failed,
    Cancelled,
}

const INTERRUPTED: u8 = 130;

pub fn run(command: Command) -> ExitCode {
    // One thread besides this one, so that Ctrl-C is heard also while this one is stuck.
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            terminal::say(&format!("Kuang cannot start: {error}."));
            return ExitCode::FAILURE;
        }
    };
    let ended = runtime.block_on(carry_out(command));
    // A read of the standard input may still be under way, and it cannot be stopped.
    runtime.shutdown_background();
    match ended {
        Ok(Outcome::Done) => ExitCode::SUCCESS,
        Ok(Outcome::Failed) | Err(Error::Closed) => ExitCode::FAILURE,
        Ok(Outcome::Cancelled) | Err(Error::Interrupted) => ExitCode::from(INTERRUPTED),
        Err(error) => {
            terminal::say(&error.to_string());
            if matches!(error, Error::Usage(_)) { ExitCode::from(2) } else { ExitCode::FAILURE }
        }
    }
}

async fn carry_out(command: Command) -> Result<Outcome, Error> {
    let mut interrupts = Interrupts::new()?;
    match command {
        Command::Chat { thread, message } => return chat::chat(thread, message, &mut interrupts).await,
        Command::Login { url, allow_plain_http } => {
            interrupts.guard(login(&url, allow_plain_http)).await?;
        }
        Command::Logout => logout()?,
        Command::File { id, output } => interrupts.guard(file::file(id, output)).await?,
        Command::Tasks { all, json } => interrupts.guard(tasks::tasks(all, json)).await?,
        Command::Connections { json } => interrupts.guard(connections::connections(json)).await?,
        Command::Memory { action, json } => interrupts.guard(memory::memory(action, json)).await?,
        Command::Skills { action, json } => interrupts.guard(skills::skills(action, json)).await?,
        Command::Loops { json } => interrupts.guard(loops::loops(json)).await?,
        Command::Night { json } => interrupts.guard(night::night(json)).await?,
        Command::Status { json } => interrupts.guard(status::status(json)).await?,
    }
    Ok(Outcome::Done)
}

#[derive(Deserialize)]
struct Me {
    username: String,
}

async fn login(url: &str, allow_plain_http: bool) -> Result<(), Error> {
    let server = config::address(url, allow_plain_http)?;
    let origin = http::name(&server);
    let token = if std::io::stdin().is_terminal() {
        terminal::hidden_line(&format!("Token from the account page of {origin}: ")).await?
    } else {
        terminal::piped(TOKEN_BYTES).await?.unwrap_or_default().lines().next().unwrap_or_default().to_owned()
    };
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(Error::Usage("No token was given; create one on the account page of the server.".into()));
    }
    let login = Login { server, token, allow_plain_http };
    let me: Me = Server::new(&login)?.me().await?;
    login.save()?;
    Screen::new().print(&format!("Signed in to {origin} as {}.\n", terminal::one_line(&me.username)))
}

fn logout() -> Result<(), Error> {
    let sentence = if config::remove()? {
        "Signed out. The token itself stays valid until you revoke it on the account page.\n"
    } else {
        "This computer was not signed in.\n"
    };
    Screen::new().print(sentence)
}
