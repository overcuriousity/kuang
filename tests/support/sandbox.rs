#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use kuang::Error;
use kuang::config::SandboxSettings;
use kuang::sandbox::{Finished, Op, Sandbox, policy};
use tokio_util::sync::CancellationToken;

pub struct Place {
    _dir: tempfile::TempDir,
    pub config: PathBuf,
    pub database: PathBuf,
    pub workspace: PathBuf,
    pub sandbox: Sandbox,
}

pub fn place() -> Place {
    place_with(|_| SandboxSettings::default())
}

pub fn place_with(settings: impl FnOnce(&Path) -> SandboxSettings) -> Place {
    // Not in /tmp, where commands may do as they like.
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let data = dir.path().join("data");
    let workspace = data.join("workspace");
    let config = dir.path().join("etc/config.toml");
    let database = data.join("kuang.sqlite");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir(dir.path().join("etc")).unwrap();
    std::fs::write(&config, "secret-config").unwrap();
    std::fs::write(&database, "secret-data").unwrap();
    let settings = settings(dir.path());
    let policy = policy::build(&settings, &workspace, &policy::protected(&data, Some(&config))).unwrap();
    let sandbox = Sandbox::new(env!("CARGO_BIN_EXE_kuang").into(), policy, workspace.clone());
    Place { _dir: dir, config, database, workspace, sandbox }
}

impl Place {
    pub async fn op(&self, op: Op, stdin: &[u8]) -> Result<Finished, Error> {
        self.sandbox.run(op, stdin, Duration::from_secs(20), &CancellationToken::new()).await
    }

    pub async fn shell(&self, command: &str) -> Finished {
        self.op(Op::Shell { command: command.into() }, b"").await.unwrap()
    }

    /// The same command without the sandbox, to show that only the sandbox stops it.
    pub fn unconfined(&self, command: &str) -> bool {
        self.unconfined_output(command).status.success()
    }

    pub fn unconfined_output(&self, command: &str) -> std::process::Output {
        let mut shell = std::process::Command::new("/bin/sh");
        shell.arg("-c").arg(command).current_dir(&self.workspace).output().unwrap()
    }
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A sleep of about a minute that no other test uses.
pub fn unique_sleep() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!("sleep 60.{}{:03}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

pub fn running(command: &str) -> usize {
    pids(command).len()
}

pub fn pids(command: &str) -> Vec<u32> {
    let wanted = format!("{}\0", command.replace(' ', "\0"));
    let all = std::fs::read_dir("/proc").unwrap().filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok());
    all.filter(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| line == wanted.as_bytes()))
        .collect()
}

pub fn parent(pid: u32) -> u32 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit(')').next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap()
}

pub async fn until_running(command: &str, count: usize) {
    let start = Instant::now();
    while running(command) != count {
        assert!(start.elapsed() < Duration::from_secs(10), "expected {count} of {command}, found {}", running(command));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
