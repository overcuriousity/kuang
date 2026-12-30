//! What `check-config` says of the messengers. It neither signs in nor sends anything, and changes no data.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustix::process::geteuid;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::timeout;

#[cfg(feature = "matrix")]
use super::matrix;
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
            Some(matrix) => of_matrix(matrix, data).await,
            None => Vec::new(),
        }
    };
    let signal = async {
        match &settings.signal {
            Some(signal) => {
                let program = Program { command: &signal.command, of_service, open: open_folders(settings, data) };
                of_signal(signal, &data.join(FOLDER), program).await
            }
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
async fn of_matrix(_: &config::Matrix, _: &Path) -> Vec<String> {
    vec!["This build of Kuang has no Matrix, so [app.matrix] does nothing.".to_owned()]
}

#[cfg(feature = "matrix")]
async fn of_matrix(config: &config::Matrix, data: &Path) -> Vec<String> {
    let has_password = config.password.as_ref().is_some_and(|password| !password.expose().trim().is_empty());
    let session = data.join(matrix::FOLDER).join(matrix::SESSION);
    // One that cannot be looked for here is no fault.
    let is_new = fs::metadata(session).is_err_and(|error| error.kind() == ErrorKind::NotFound);
    let locked_out = (!has_password && is_new).then(|| {
        "Kuang has to sign in to Matrix; set app.matrix.password. Later the saved session is enough.".to_owned()
    });
    homeserver(config).await.into_iter().chain(locked_out).collect()
}

#[cfg(feature = "matrix")]
async fn homeserver(config: &config::Matrix) -> Option<String> {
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

/// The folders that commands of the agent can write to. Whatever is in them can be another program at the next start.
fn open_folders(settings: &Settings, data: &Path) -> Vec<PathBuf> {
    let folders = [Path::new("/tmp").to_owned(), data.join("workspace")];
    folders.iter().chain(&settings.sandbox.write_paths).filter_map(|folder| folder.canonicalize().ok()).collect()
}

struct Program<'a> {
    command: &'a Path,
    of_service: bool,
    open: Vec<PathBuf>,
}

async fn of_signal(config: &config::Signal, folder: &Path, program: Program<'_>) -> Vec<String> {
    let account = &config.account;
    let unregistered = match is_registered(folder, account) {
        Some(true) => None,
        Some(false) => Some(format!(
            "The number {account} is not registered with signal-cli; register it with `{}`. The README has more.",
            command_line(config, folder, program.of_service, "register")
        )),
        None => Some(format!(
            "Whether {account} is registered with signal-cli could not be checked, because its files in {} cannot be \
             read.",
            folder.display()
        )),
    };
    let problem = program.problem(folder).await;
    problem.into_iter().chain(unregistered).collect()
}

impl Program<'_> {
    async fn problem(&self, folder: &Path) -> Option<String> {
        // Those of the service, whoever asks.
        let folders =
            if self.of_service { signal::PATH.into() } else { std::env::var_os("PATH").unwrap_or(signal::PATH.into()) };
        let file = signal::found(self.command, &folders);
        let real = file.as_ref().and_then(|file| file.canonicalize().ok());
        let seen = [Some(self.command), file.as_deref(), real.as_deref()];
        if let Some(path) = seen.into_iter().flatten().find(|path| self.of_service && is_in_a_home(path)) {
            return Some(format!(
                "The service cannot see {}, because it is in a home directory; move it, such as into /opt.",
                path.display()
            ));
        }
        let Some(real) = real else {
            let is_there = self.command.components().count() > 1 && self.command.exists();
            return Some(if is_there { not_runnable(self.command) } else { not_found(self.command) });
        };
        let open = self.open.iter().any(|open| real.starts_with(open)).then(|| {
            format!(
                "Commands of the agent can change {}, which Kuang runs outside of the sandbox; move it, such as into \
                 /opt.",
                real.display()
            )
        });
        if open.is_some() {
            return open;
        }
        if geteuid().is_root() && !only_root_can_change(&real) {
            return Some(format!(
                "{} was not asked for its version, because this is root and others can change it; give it and its \
                 folders to root.",
                real.display()
            ));
        }
        self.version(&real, folder).await
    }

    /// What is wrong with it, if anything is.
    async fn version(&self, real: &Path, folder: &Path) -> Option<String> {
        let mut command = Command::new(real);
        signal::clean(&mut command, folder);
        if self.of_service {
            command.env("PATH", signal::PATH).env_remove("JAVA_HOME");
        }
        // By its own name, because some programs that start others go by that.
        let command = command.arg0(self.command).arg("--version").stdin(Stdio::null()).kill_on_drop(true);
        let output = match timeout(VERSION_LIMIT, command.output()).await {
            Ok(Ok(output)) => Some(output),
            Ok(Err(_)) => return Some(not_runnable(self.command)),
            Err(_) => None,
        };
        let said = output.filter(|output| output.status.success()).map(|output| output.stdout);
        let said = said.map(|said| String::from_utf8_lossy(&said).into_owned());
        match said.as_deref().and_then(|said| said.trim().strip_prefix("signal-cli ")) {
            Some(version) => too_old(version),
            None => Some(format!("{} --version does not work; start it by hand to see why.", self.command.display())),
        }
    }
}

/// What `ProtectHome=` hides.
fn is_in_a_home(path: &Path) -> bool {
    ["/home", "/root", "/run/user"].iter().any(|home| path.starts_with(home))
}

fn only_root_can_change(path: &Path) -> bool {
    path.ancestors().all(|part| {
        let by_others = |meta: &fs::Metadata| {
            let (mode, is_of_root) = (meta.mode(), meta.uid() == 0);
            !is_of_root || mode & 0o002 != 0 || (mode & 0o020 != 0 && meta.gid() != 0)
        };
        part.metadata().is_ok_and(|meta| !by_others(&meta))
    })
}

/// Nothing if that cannot be read here. `signal-cli` itself would write into the folder.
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn what_others_than_root_can_change_is_known() {
        assert!(only_root_can_change(Path::new("/usr/bin/env")));
        // Everybody can write to the folder above.
        let folder = tempfile::tempdir().unwrap();
        assert!(!only_root_can_change(folder.path()));
        assert!(!only_root_can_change(Path::new("/no/such/program")));
    }

    #[test]
    fn homes_are_known() {
        for path in ["/home/you/signal-cli", "/root/bin/signal-cli", "/run/user/1000/signal-cli"] {
            assert!(is_in_a_home(Path::new(path)), "{path}");
        }
        assert!(!is_in_a_home(Path::new("/opt/home/signal-cli")) && !is_in_a_home(Path::new("/homes/signal-cli")));
    }
}
