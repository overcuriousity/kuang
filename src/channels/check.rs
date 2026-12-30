//! What `check-config` says of the messengers. It neither signs in nor sends anything, and changes no data.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::time::timeout;

use super::signal::{self, FOLDER, command_line, not_found, not_runnable, too_old};
use crate::config::{self, Settings};
use crate::sandbox::is_installed;

/// Java starts slowly on a small machine.
const VERSION_LIMIT: Duration = Duration::from_secs(30);
#[cfg(feature = "matrix")]
const ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// One line for each thing that keeps a messenger from working, which the server starts without all the same. `data` is
/// the data directory of the server, and `of_service` whether only its unit can use that.
pub async fn warnings(settings: &Settings, data: &Path, of_service: bool) -> Vec<String> {
    let matrix = async {
        match &settings.matrix {
            Some(matrix) => of_matrix(matrix).await,
            None => None,
        }
    };
    let signal = async {
        match &settings.signal {
            Some(signal) => of_signal(signal, &data.join(FOLDER), of_service).await,
            None => Vec::new(),
        }
    };
    let (matrix, signal) = tokio::join!(matrix, signal);
    let converter = (settings.transcription.is_some() && !is_installed("ffmpeg")).then(|| {
        "The program ffmpeg was not found, so recordings are sent to the server as they have come, and not every \
         server can read them."
            .to_owned()
    });
    matrix.into_iter().chain(signal).chain(converter).collect()
}

#[cfg(not(feature = "matrix"))]
async fn of_matrix(_: &config::Matrix) -> Option<String> {
    Some("This build of Kuang has no Matrix, so [app.matrix] does nothing.".to_owned())
}

#[cfg(feature = "matrix")]
async fn of_matrix(config: &config::Matrix) -> Option<String> {
    let address = config.homeserver.as_str().trim_end_matches('/');
    let unlike = format!("{address} does not answer as a homeserver of Matrix does; check app.matrix.homeserver.");
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none());
    let Ok(client) = client.timeout(ANSWER_LIMIT).build() else { return Some(unlike) };
    let Ok(answer) = client.get(format!("{address}/_matrix/client/versions")).send().await else {
        return Some(format!(
            "The homeserver {address} cannot be reached; check app.matrix.homeserver and the connection to it."
        ));
    };
    let is_one =
        answer.status().is_success() && answer.json::<Value>().await.is_ok_and(|answer| answer["versions"].is_array());
    (!is_one).then_some(unlike)
}

async fn of_signal(config: &config::Signal, folder: &Path, of_service: bool) -> Vec<String> {
    let unregistered = (is_registered(folder, &config.account) == Some(false)).then(|| {
        format!(
            "The number {} is not registered with signal-cli; register it with `{}`. The README has more.",
            config.account,
            command_line(config, folder, of_service, "register")
        )
    });
    version(config, folder).await.into_iter().chain(unregistered).collect()
}

/// What is wrong with the program, if anything is.
async fn version(config: &config::Signal, folder: &Path) -> Option<String> {
    let mut command = Command::new(&config.command);
    signal::clean(&mut command, folder);
    let command = command.arg("--version").stdin(Stdio::null()).kill_on_drop(true);
    let output = match timeout(VERSION_LIMIT, command.output()).await {
        Ok(Ok(output)) => Some(output),
        // A folder of PATH that may not be read looks like a program that may not be run.
        Ok(Err(error)) if error.kind() == ErrorKind::NotFound || config.command.components().count() == 1 => {
            return Some(not_found(&config.command));
        }
        Ok(Err(_)) => return Some(not_runnable(&config.command)),
        Err(_) => None,
    };
    let said = output.filter(|output| output.status.success()).map(|output| output.stdout);
    let said = said.map(|said| String::from_utf8_lossy(&said).into_owned());
    match said.as_deref().and_then(|said| said.trim().strip_prefix("signal-cli ")) {
        Some(version) => too_old(version),
        None => Some(format!("{} --version does not work; start it by hand to see why.", config.command.display())),
    }
}

/// Nothing if that cannot be read here, which is no fault. `signal-cli` itself would write into the folder.
fn is_registered(folder: &Path, account: &str) -> Option<bool> {
    let data = folder.join("data");
    let read = |name: &str| fs::read_to_string(data.join(name));
    let accounts = match read("accounts.json") {
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(false),
        read => serde_json::from_str::<Value>(&read.ok()?).ok()?,
    };
    let ours = accounts["accounts"].as_array()?.iter().find(|one| one["number"] == account);
    let Some(ours) = ours else { return Some(false) };
    serde_json::from_str::<Value>(&read(ours["path"].as_str()?).ok()?).ok()?["registered"].as_bool()
}
