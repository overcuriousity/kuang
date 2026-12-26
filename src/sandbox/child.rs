use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

use landlock::{
    ABI, Access, AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr, RulesetCreated,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal, WaitOptions};
use seccompiler::{
    SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule, TargetArch,
};

use super::policy::{Policy, kernel_abi};
use super::{Op, Report, Request};

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// `kuang sandbox-run`: starts `sandbox-exec` and outlives everything it leaves behind.
/// Standard input is the control pipe: one message, then silence until it closes.
pub fn supervise() -> ExitCode {
    close_fds::set_fds_cloexec(3, &[]);
    let Ok(mut control) = control() else { return ExitCode::FAILURE };
    let report = match supervised(&mut control) {
        Ok(code) => Report { code, refused: None },
        Err(sentence) => Report { code: None, refused: Some(sentence) },
    };
    // The server may be gone, and then nobody needs the report.
    let _ = serde_json::to_writer(&mut control, &report);
    ExitCode::SUCCESS
}

/// Standard input itself is replaced when a program starts; this copy closes at that moment.
fn control() -> io::Result<UnixStream> {
    io::stdin().as_fd().try_clone_to_owned().map(UnixStream::from)
}

fn supervised(control: &mut UnixStream) -> Result<Option<i32>, String> {
    let message = message(control).ok_or("This command is for Kuang's own use.")?;
    let failed = |e: io::Error| format!("The sandbox could not be started: {e}.");
    children("self").map_err(|_| "This kernel does not list child processes, which the sandbox needs.")?;
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).map_err(|e| failed(e.into()))?;

    let (mut ours, theirs) = UnixStream::pair().map_err(failed)?;
    let child =
        Command::new("/proc/self/exe").arg("sandbox-exec").stdin(OwnedFd::from(theirs)).spawn().map_err(failed)?;
    let refusal = std::thread::spawn(move || {
        let mut sentence = String::new();
        let _ = ours.write_all(&message);
        let _ = ours.shutdown(Shutdown::Write);
        let _ = ours.read_to_string(&mut sentence);
        sentence
    });
    let code = wait(&child, control);
    kill_all();
    match refusal.join() {
        Ok(sentence) if sentence.is_empty() => Ok(code),
        Ok(sentence) => Err(sentence),
        Err(_) => Err("The sandbox stopped unexpectedly. Try again.".into()),
    }
}

fn message(control: &mut UnixStream) -> Option<Vec<u8>> {
    let mut length = [0; 8];
    control.read_exact(&mut length).ok()?;
    let length = u64::from_le_bytes(length);
    let mut message = Vec::new();
    control.take(length).read_to_end(&mut message).ok()?;
    (message.len() as u64 == length).then_some(message)
}

/// Returns when the child has exited or the control pipe has closed, whichever comes first.
fn wait(child: &Child, control: &UnixStream) -> Option<i32> {
    let child = Pid::from_child(child);
    let exited = rustix::process::pidfd_open(child, PidfdFlags::empty()).ok()?;
    let mut watched = [PollFd::new(control, PollFlags::IN), PollFd::new(&exited, PollFlags::IN)];
    // Orphans end up here while the command runs, and would use up process ids if nobody reaped them.
    let pause = Timespec { tv_sec: 0, tv_nsec: 100_000_000 };
    loop {
        while let Ok(Some((pid, status))) = rustix::process::wait(WaitOptions::NOHANG) {
            if pid == child {
                return status.exit_status();
            }
        }
        match rustix::event::poll(&mut watched, Some(&pause)) {
            Err(e) if e != Errno::INTR => return None,
            _ if !watched[0].revents().is_empty() => return None,
            _ => {}
        }
    }
}

/// Orphans become children of this process, so its descendants are everything the command
/// started, whatever session or process group it moved to.
fn kill_all() {
    loop {
        // Killing at once would lose against a fork bomb: every kill makes room for a new process.
        let mut stopped = HashSet::new();
        let all = loop {
            let all = descendants();
            let before = stopped.len();
            for pid in &all {
                if stopped.insert(*pid) {
                    let _ = rustix::process::kill_process(*pid, Signal::STOP);
                }
            }
            if stopped.len() == before {
                break all;
            }
        };
        for pid in all {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
        }
        loop {
            match rustix::process::wait(WaitOptions::NOHANG) {
                Err(Errno::CHILD) => return,
                Ok(None) => break,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn descendants() -> Vec<Pid> {
    let mut found = children("self").unwrap_or_default();
    let mut next = 0;
    while let Some(pid) = found.get(next) {
        found.extend(children(&pid.to_string()).unwrap_or_default());
        next += 1;
    }
    found
}

fn children(of: &str) -> io::Result<Vec<Pid>> {
    let mut found = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{of}/task"))? {
        let list = std::fs::read_to_string(task?.path().join("children"))?;
        found.extend(list.split_whitespace().filter_map(|pid| Pid::from_raw(pid.parse().ok()?)));
    }
    Ok(found)
}

/// `kuang sandbox-exec`: gives up every right the policy does not grant, then does the operation.
pub fn confined() -> ExitCode {
    let Ok(mut control) = control() else { return ExitCode::FAILURE };
    match prepare(&mut control) {
        Ok((op, workspace, content)) => {
            let done = match op {
                Op::Shell { command } => shell(&command, &workspace),
                Op::Read { path, max_bytes } => read(&workspace.join(path), max_bytes),
                Op::Write { path } => write(&workspace.join(path), &content),
            };
            match done {
                Ok(()) => ExitCode::SUCCESS,
                Err(sentence) => {
                    eprintln!("{sentence}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(sentence) => {
            let _ = control.write_all(sentence.as_bytes());
            ExitCode::FAILURE
        }
    }
}

fn prepare(control: &mut UnixStream) -> Result<(Op, PathBuf, Vec<u8>), String> {
    let garbled = || "This command is for Kuang's own use.".to_owned();
    let mut message = Vec::new();
    control.read_to_end(&mut message).map_err(|_| garbled())?;
    let end = message.iter().position(|b| *b == b'\n').ok_or_else(garbled)?;
    let content = message.split_off(end + 1);
    let Request { mut policy, workspace, op } = serde_json::from_slice(&message).map_err(|_| garbled())?;
    // A new session has no terminal, so a command cannot type into the one the server runs in.
    rustix::process::setsid().map_err(|e| format!("The sandbox could not be started: {e}."))?;
    if !matches!(op, Op::Shell { .. }) {
        // File operations also run as root, where Landlock does not protect /proc/<pid>/environ.
        policy.read.retain(|p| !p.starts_with("/proc"));
    }
    confine_files(&policy)?;
    if !policy.network {
        block_network().map_err(|e| format!("The network could not be switched off: {e}."))?;
    }
    Ok((op, workspace, content))
}

fn confine_files(policy: &Policy) -> Result<(), String> {
    let abi = kernel_abi();
    if abi == ABI::Unsupported || (abi < ABI::V6 && !policy.allow_weaker) {
        return Err("This kernel cannot confine file access; use Linux 6.12 or later with Landlock switched on.".into());
    }
    let status = ruleset(policy, abi)
        .and_then(RulesetCreated::restrict_self)
        .map_err(|e| format!("The sandbox could not be applied: {e}."))?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err("The sandbox could not be applied in full, so nothing was run.".into());
    }
    Ok(())
}

fn ruleset(policy: &Policy, abi: ABI) -> Result<RulesetCreated, landlock::RulesetError> {
    let mut ruleset =
        Ruleset::default().set_compatibility(CompatLevel::HardRequirement).handle_access(AccessFs::from_all(abi))?;
    if abi >= ABI::V6 {
        ruleset = ruleset.scope(Scope::from_all(abi))?;
    }
    let mut created = ruleset.create()?;
    for (paths, access) in [(&policy.read, AccessFs::from_read(abi)), (&policy.write, AccessFs::from_all(abi))] {
        for path in paths {
            // Leaving a path out only takes rights away.
            if let Some((fd, is_dir)) = open_rule(path) {
                let access: BitFlags<AccessFs> = if is_dir { access } else { access & AccessFs::from_file(abi) };
                created = created.add_rule(PathBeneath::new(fd, access))?;
            }
        }
    }
    Ok(created)
}

/// The policy holds resolved paths, so a symlink here was put in by an earlier command to widen the sandbox.
fn open_rule(path: &Path) -> Option<(OwnedFd, bool)> {
    let flags = OFlags::PATH | OFlags::CLOEXEC;
    let fd = rustix::fs::openat2(CWD, path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS).ok()?;
    let kind = rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&fd).ok()?.st_mode);
    Some((fd, kind.is_dir()))
}

/// Landlock would leave UDP open.
fn block_network() -> Result<(), Box<dyn std::error::Error>> {
    // On x86_64 the same calls exist a second time under the x32 numbers. Calls through the
    // 32-bit entry have another architecture, and the filter kills the process for those.
    let entries: &[i64] = if cfg!(target_arch = "x86_64") { &[0, 0x4000_0000] } else { &[0] };
    let mut rules = BTreeMap::new();
    for entry in entries {
        let not_unix =
            SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, u64::try_from(libc::AF_UNIX)?)?;
        rules.insert(entry | libc::SYS_socket, vec![SeccompRule::new(vec![not_unix])?]);
        // io_uring opens sockets without calling socket().
        rules.insert(entry | libc::SYS_io_uring_setup, Vec::new());
    }
    let refuse = SeccompAction::Errno(u32::try_from(libc::EPERM)?);
    let arch = TargetArch::try_from(std::env::consts::ARCH)?;
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, refuse, arch)?;
    let program: seccompiler::BpfProgram = filter.try_into()?;
    seccompiler::apply_filter(&program)?;
    Ok(())
}

fn shell(command: &str, workspace: &Path) -> Result<(), String> {
    let error = Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .env_clear()
        .env("PATH", PATH)
        .env("HOME", workspace)
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb")
        .env("TMPDIR", "/tmp")
        .current_dir(workspace)
        .stdin(Stdio::null())
        .exec();
    Err(format!("The command could not be started: {error}."))
}

fn read(path: &Path, max_bytes: u64) -> Result<(), String> {
    // Without O_NONBLOCK, opening a named pipe waits for a writer.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| sentence(path, &e))?;
    regular(path, &file.metadata().map_err(|e| sentence(path, &e))?)?;
    // One byte more than asked for tells the server that the file goes on.
    io::copy(&mut file.take(max_bytes.saturating_add(1)), &mut io::stdout().lock()).map_err(|e| sentence(path, &e))?;
    Ok(())
}

fn write(path: &Path, content: &[u8]) -> Result<(), String> {
    // The rename would replace a symlink; the file it points to is what the caller means.
    let target = if path.is_symlink() { path.canonicalize().map_err(|e| sentence(path, &e))? } else { path.to_owned() };
    let permissions = match target.metadata() {
        Ok(meta) => {
            regular(path, &meta)?;
            Some(meta.permissions())
        }
        Err(_) => None,
    };
    let (Some(folder), Some(_)) = (target.parent(), target.file_name()) else {
        return Err(format!("{} is not a file name.", path.display()));
    };
    std::fs::create_dir_all(folder).map_err(|e| sentence(path, &e))?;
    let part = folder.join(format!(".kuang-{}.part", std::process::id()));
    let file = OpenOptions::new().write(true).create_new(true).open(&part).map_err(|e| sentence(path, &e))?;
    fill(file, content, permissions).and_then(|()| std::fs::rename(&part, &target)).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        sentence(path, &e)
    })
}

fn fill(mut file: File, content: &[u8], permissions: Option<Permissions>) -> io::Result<()> {
    file.write_all(content)?;
    permissions.map_or(Ok(()), |p| file.set_permissions(p))
}

fn regular(path: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    if meta.is_file() {
        Ok(())
    } else if meta.is_dir() {
        Err(format!("{} is a folder, not a file.", path.display()))
    } else {
        Err(format!("{} is not a regular file.", path.display()))
    }
}

fn sentence(path: &Path, error: &io::Error) -> String {
    let path = path.display();
    match error.kind() {
        ErrorKind::NotFound => format!("{path} does not exist."),
        ErrorKind::PermissionDenied => format!("Access to {path} is not allowed."),
        _ => format!("{path} could not be used: {error}."),
    }
}
