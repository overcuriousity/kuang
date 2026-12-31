use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use landlock::{ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, Scope};
use serde::{Deserialize, Serialize};

use crate::config::{APP, SandboxSettings};
use crate::error::Error;

/// The first version that also blocks signals to the server.
pub const FULL_ABI: i32 = 6;

// `/etc` is listed file by file, because Landlock cannot take a file back out of an allowed folder.
const READ: [&str; 23] = [
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/proc",
    "/etc/passwd",
    "/etc/group",
    "/etc/hosts",
    "/etc/resolv.conf",
    "/etc/nsswitch.conf",
    "/etc/localtime",
    "/etc/os-release",
    "/etc/services",
    "/etc/protocols",
    "/etc/mime.types",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/alternatives",
    "/etc/pki",
];
/// What a program needs to start at all.
const PROGRAMS: [&str; 9] = [
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/alternatives",
];
const READ_RUN: &str = "/run/systemd/resolve";
/// Where commands put what is temporary, unless [`Policy::with_temporary`] says otherwise.
const TEMPORARY: &str = "/tmp";
const WRITE: [&str; 7] = [TEMPORARY, "/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom", "/dev/tty"];

/// Every path is absolute and free of symlinks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub network: bool,
    pub allow_weaker: bool,
    /// What commands find as TMPDIR.
    pub temporary: PathBuf,
}

impl Policy {
    /// With this folder in the place of `/tmp`, so that a command finds nothing there of others and leaves them nothing. It
    /// has to be there, and is absolute and free of symlinks.
    pub(crate) fn with_temporary(mut self, folder: PathBuf) -> Self {
        let common = present(&[TEMPORARY]);
        self.write.retain(|path| !common.contains(path));
        self.write.push(folder.clone());
        self.temporary = folder;
        self
    }

    /// For a program that only turns its input into its output.
    pub(super) fn of_a_filter(&self) -> Self {
        let write = present(&["/dev/null"]);
        Self {
            read: present(&PROGRAMS),
            write,
            network: false,
            allow_weaker: self.allow_weaker,
            temporary: TEMPORARY.into(),
        }
    }
}

fn present(list: &[&str]) -> Vec<PathBuf> {
    list.iter().filter_map(|path| Path::new(path).canonicalize().ok()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unavailable {
    #[error("Commands are off because Kuang runs as root; start it as an ordinary user.")]
    AsRoot,
    #[error("{}", old_kernel(*.abi))]
    OldKernel { abi: i32 },
}

fn old_kernel(abi: i32) -> &'static str {
    if abi < 1 {
        "Commands and file tools are off because this kernel has no Landlock; use Linux 6.12 or later with Landlock switched on."
    } else {
        "Commands and file tools are off because this kernel cannot fully confine them; use Linux 6.12 or later, or set \
         app.sandbox.allow_weaker to true."
    }
}

pub fn unavailable(euid: u32, abi: i32, allow_weaker: bool) -> Option<Unavailable> {
    if euid == 0 { Some(Unavailable::AsRoot) } else { unconfinable(abi, allow_weaker) }
}

/// Why this kernel can run nothing in the sandbox, not even reading and writing files.
pub fn unconfinable(abi: i32, allow_weaker: bool) -> Option<Unavailable> {
    let enough = abi >= FULL_ABI || (allow_weaker && abi >= 1);
    (!enough).then_some(Unavailable::OldKernel { abi })
}

/// The highest Landlock version this kernel offers, counted up to `FULL_ABI`.
pub fn kernel_abi() -> ABI {
    // V4 added only network rules, which are not used here, so it counts as V3.
    [ABI::V6, ABI::V5, ABI::V3, ABI::V2, ABI::V1]
        .into_iter()
        .find(|abi| {
            let files = Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(AccessFs::from_all(*abi));
            let all = if *abi == ABI::V6 { files.and_then(|r| r.scope(Scope::from_all(*abi))) } else { files };
            all.and_then(Ruleset::create).is_ok()
        })
        .unwrap_or(ABI::Unsupported)
}

/// What commands must never reach: the data directory, the configuration and the service's credentials.
pub fn protected(data_dir: &Path, config_file: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = vec![data_dir.to_owned()];
    if let Some(file) = config_file {
        let link = std::path::absolute(file).ok();
        let target = file.canonicalize().ok();
        paths.extend([link, target].into_iter().flatten().filter_map(|f| f.parent().map(Path::to_owned)));
    }
    paths.extend(std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from));
    paths
}

/// The files that `file://` settings and `KUANG__..._FILE` variables take their values from.
pub fn secret_files(config_file: Option<&Path>) -> Result<Vec<PathBuf>, Error> {
    // Read as plain values, the settings still hold the addresses and not what is in the files.
    let settings: serde_json::Value = oc_kit::config::load_for_check(APP, config_file)?;
    let mut files = Vec::new();
    let mut open = vec![&settings];
    while let Some(value) = open.pop() {
        match value {
            serde_json::Value::String(text) => files.extend(text.strip_prefix("file://").map(PathBuf::from)),
            serde_json::Value::Array(values) => open.extend(values),
            serde_json::Value::Object(values) => open.extend(values.values()),
            _ => {}
        }
    }
    let prefix = format!("{}__", APP.to_ascii_uppercase());
    files.extend(std::env::vars_os().filter_map(|(key, value)| {
        let key = key.to_str()?;
        (key.starts_with(&prefix) && key.ends_with("_FILE")).then(|| value.into())
    }));
    Ok(files)
}

/// The workspace may lie inside a protected path and need not exist yet.
pub fn build(settings: &SandboxSettings, workspace: &Path, protected: &[PathBuf]) -> Result<Policy, Error> {
    let workspace = resolve(workspace)?;
    let protected = protected.iter().map(|p| resolve(p)).collect::<Result<Vec<_>, _>>()?;
    let exposed_by = |path: &Path| protected.iter().find(|p| p.starts_with(path));

    let mut read = present(&READ);
    read.extend(present(&[READ_RUN]));
    let mut write = present(&WRITE);
    write.push(workspace.clone());
    for path in read.iter().chain(&write) {
        if let Some(secret) = exposed_by(path) {
            return Err(Error::Config(format!(
                "Commands can use everything in {}, so {} must be moved out of it.",
                path.display(),
                secret.display()
            )));
        }
    }

    for (key, configured, list) in
        [("read_paths", &settings.read_paths, &mut read), ("write_paths", &settings.write_paths, &mut write)]
    {
        for path in configured {
            if !path.is_absolute() {
                return Err(Error::Config(format!(
                    "app.sandbox.{key} has {}; write the full path, starting with a slash.",
                    path.display()
                )));
            }
            let resolved = resolve(path)?;
            let inside = protected.iter().find(|p| resolved.starts_with(p));
            if let Some(secret) = exposed_by(&resolved).or(inside)
                && !resolved.starts_with(&workspace)
            {
                return Err(Error::Config(format!(
                    "app.sandbox.{key} has {}, which would let commands reach {}; choose another path.",
                    path.display(),
                    secret.display()
                )));
            }
            list.push(resolved);
        }
    }
    let (network, allow_weaker) = (settings.network, settings.allow_weaker);
    Ok(Policy { read, write, network, allow_weaker, temporary: TEMPORARY.into() })
}

/// Follows symlinks as far as the path exists and keeps the rest as written.
pub(crate) fn resolve(path: &Path) -> Result<PathBuf, Error> {
    let unusable = |why: &str| Error::Config(format!("The path {} cannot be used: {why}.", path.display()));
    let mut existing = std::path::absolute(path).map_err(|e| unusable(&e.to_string()))?;
    let mut missing = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(base) => return Ok(missing.iter().rev().fold(base, |p, name| p.join(name))),
            // What this user cannot look into, a command cannot reach either.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {
                if existing.is_symlink() {
                    return Err(unusable(if e.kind() == ErrorKind::NotFound {
                        "it goes through a link to something that does not exist"
                    } else {
                        "it goes through a link into a folder that this user may not look into"
                    }));
                }
                let Some(name) = existing.file_name() else {
                    return Err(unusable("it goes up from a folder that does not exist"));
                };
                missing.push(name.to_owned());
                existing.pop();
            }
            Err(e) => return Err(unusable(&e.to_string())),
        }
    }
}
