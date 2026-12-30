//! For the commands that use the data of the server from outside its systemd unit.

use std::fs::File;
use std::path::{Path, PathBuf};

use oc_kit::config::OcConfig;

use crate::config::APP;
use crate::error::Error;
use crate::sandbox::policy;

/// What stands before a command that is to have the user and the data directory of the service.
pub const AS_THE_SERVICE: &str = "systemd-run --pty --wait -p DynamicUser=yes -p User=kuang -p StateDirectory=kuang";
const DATA_OF_SERVICE: &str = "/var/lib/kuang";

/// Whether systemd has given this process its data directory.
pub fn is_the_service() -> bool {
    std::env::var_os("STATE_DIRECTORY").is_some()
}

/// The data directory of the server that this config is for, and whether that is the one of the service, which only its
/// unit can use.
pub fn data_of_server(cfg: &OcConfig, config: Option<&Path>) -> (PathBuf, bool) {
    let root = rustix::process::geteuid().is_root();
    if cfg.data_dir.is_none() && !is_the_service() && not_of_this_user(config, root).is_some() {
        return (DATA_OF_SERVICE.into(), true);
    }
    (cfg.data_dir(APP), is_the_service())
}

/// An error if there is no database in `data` because the server that this config is for has it elsewhere. An account
/// in a database that the server does not use would look as if it had been created.
pub fn belongs_here(cfg: &OcConfig, data: &Path, config: Option<&Path>) -> Result<(), Error> {
    let named = cfg.data_dir.is_some() || is_the_service();
    let root = rustix::process::geteuid().is_root();
    if let Some(reason) = not_of_this_user(config, root).filter(|_| !named) {
        let (data, command) = (data.display(), in_the_unit(config));
        return Err(Error::Config(format!(
            "There is no database in {data}, and {reason}; run this instead:\n{command}"
        )));
    }
    let in_unit = is_the_service();
    // While the service runs, root can read its credentials too, so being readable proves nothing for them.
    let of_service = |key: &Path| key.starts_with("/run/credentials");
    let foreign = |key: &PathBuf| File::open(key).is_err() || (of_service(key) && !in_unit);
    let Some(key) = policy::secret_files(config)?.into_iter().find(foreign) else { return Ok(()) };
    let advice = if !of_service(&key) {
        "run the command as the user who runs the Kuang server.".to_owned()
    } else if in_unit {
        "start the service once and repeat the command.".to_owned()
    } else {
        format!("run this instead:\n{}", in_the_unit(config))
    };
    let why = if of_service(&key) { "belongs to the service" } else { "cannot be read by this user" };
    Err(Error::Config(format!("There is no database in {}, and {} {why}; {advice}", data.display(), key.display())))
}

/// Why the default data directory is not the one of the server that this config is for.
fn not_of_this_user(config: Option<&Path>, root: bool) -> Option<String> {
    let of_system = |file: &&Path| {
        file.starts_with("/etc/kuang") || file.canonicalize().is_ok_and(|real| real.starts_with("/etc/kuang"))
    };
    match config.filter(of_system) {
        Some(file) => Some(format!("{} belongs to the service", file.display())),
        None => root.then(|| "the service does not run as root".to_owned()),
    }
}

/// This command, as the user and with the data directory of the service.
fn in_the_unit(config: Option<&Path>) -> String {
    let full = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_owned()).display().to_string();
    let program = std::env::current_exe().unwrap_or_else(|_| APP.into());
    let mut words = vec![quoted(&program.display().to_string())];
    let mut path_follows = false;
    for argument in std::env::args_os().skip(1) {
        let argument = argument.to_string_lossy();
        let word = match (config, argument.strip_prefix("--config=")) {
            (Some(file), Some(_)) => format!("--config={}", full(file)),
            (Some(file), None) if path_follows => full(file),
            _ => argument.to_string(),
        };
        path_follows = argument == "--config";
        // systemd puts variables into the arguments, whatever the shell has quoted.
        words.push(quoted(&word.replace('$', "$$")));
    }
    format!("{AS_THE_SERVICE} {}", words.join(" "))
}

/// As one word for the shell.
pub fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_=+:,./@%".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_the_config_of_the_system_point_to_the_service() {
        let reason = |config: &str, root| not_of_this_user(Some(Path::new(config)), root);
        assert_eq!(
            reason("/etc/kuang/config.toml", false).as_deref(),
            Some("/etc/kuang/config.toml belongs to the service")
        );
        assert!(reason("/home/alice/kuang.toml", true).is_some());
        assert!(not_of_this_user(None, true).is_some());
        for own in ["/home/alice/kuang.toml", "/etc/kuang-alice/config.toml", "config.toml"] {
            assert_eq!(reason(own, false), None);
        }
        assert_eq!(not_of_this_user(None, false), None);
    }
}
