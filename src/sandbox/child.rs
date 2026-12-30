use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use landlock::{
    ABI, Access, AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr, RulesetCreated,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{AtFlags, FileType, MemfdFlags, Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Resource, Rlimit, Signal, WaitOptions};
use seccompiler::{
    SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule, TargetArch,
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::domain::Domain;
use super::policy::{Policy, kernel_abi};
use super::{Failure, LEFT_RUNNING, NOT_FOUND, Op, Report, Request};
use crate::files::numbered;

pub(super) const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const LISTING_ATTEMPTS: u32 = 1000;
/// How many files of one name and one day are told apart.
const NUMBERS: u32 = 1000;
/// What a file is called until it is complete, around something that is different each time.
const PART_START: &str = ".kuang-";
const PART_END: &str = ".part";
/// In seconds; far more than any call may take.
const LEFT_AFTER: i64 = 60 * 60;
/// The memory that a filter can ask for. The libraries of a large one take some hundred MB of it before it begins.
const FILTER_BYTES: u64 = 2 << 30;
const X32: i64 = 0x4000_0000;
const PRIO_USER: i32 = 2;
const IOPRIO_WHO_USER: i32 = 3;

/// `kuang sandbox-run`: starts `sandbox-exec` and outlives everything it leaves behind.
/// Standard input is the control pipe: one message, then silence until it closes.
pub fn supervise() -> ExitCode {
    close_fds::set_fds_cloexec(3, &[]);
    let Ok(mut control) = control() else { return ExitCode::FAILURE };
    let report = match supervised(&mut control) {
        Ok(code) => Report { code, failure: None },
        Err(failure) => Report { code: None, failure: Some(failure) },
    };
    // The server may be gone, and then nobody needs the report.
    let _ = serde_json::to_writer(&mut control, &report);
    ExitCode::SUCCESS
}

/// Standard input itself is replaced when a program starts; this copy closes at that moment.
fn control() -> io::Result<UnixStream> {
    io::stdin().as_fd().try_clone_to_owned().map(UnixStream::from)
}

fn supervised(control: &mut UnixStream) -> Result<Option<i32>, Failure> {
    // The call was cancelled before all of the message arrived.
    let Some(message) = message(control) else { return Ok(None) };
    let failed = |e: io::Error| format!("The sandbox could not be started: {e}.");
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).map_err(|e| failed(e.into()))?;

    let domain = Domain::enter()?;
    if domain.is_none() {
        Kernel
            .children(None)
            .map_err(|_| "This kernel does not list child processes, which the sandbox needs.".to_owned())?;
    }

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
    let mut command = Some(Pid::from_child(&child));
    let code = wait(&mut command, control);
    match domain {
        Some(domain) => domain.kill(|| reap_all(&Kernel, &mut None)),
        None => kill_all(&Kernel, command).map_err(|_| Failure::started(LEFT_RUNNING))?,
    }
    match refusal.join() {
        Ok(sentence) if sentence.is_empty() => {
            code.map_err(|e| Failure::started(format!("The command could not be watched: {e}.")))
        }
        Ok(sentence) => Err(sentence.into()),
        Err(_) => Err(Failure::started("The sandbox stopped unexpectedly. Try again.")),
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
/// `command` becomes None once it is reaped, because its id may then belong to another process.
fn wait(command: &mut Option<Pid>, control: &UnixStream) -> io::Result<Option<i32>> {
    let Some(child) = *command else { return Ok(None) };
    let exited = rustix::process::pidfd_open(child, PidfdFlags::empty())?;
    let mut watched = [PollFd::new(control, PollFlags::IN), PollFd::new(&exited, PollFlags::IN)];
    // Orphans end up here while the command runs, and would use up process ids if nobody reaped them.
    let pause = Timespec { tv_sec: 0, tv_nsec: 100_000_000 };
    loop {
        while let Ok(Some((pid, status))) = rustix::process::wait(WaitOptions::NOHANG) {
            // A command that asks to be traced is reported here each time it stops.
            if pid == child && !status.stopped() {
                *command = None;
                return Ok(status.exit_status());
            }
        }
        match rustix::event::poll(&mut watched, Some(&pause)) {
            Err(e) if e != Errno::INTR => return Err(e.into()),
            _ if !watched[0].revents().is_empty() => return Ok(None),
            _ => {}
        }
    }
}

/// True when no child is left. Forgets the command once it is reaped.
fn reap_all(system: &impl Processes, command: &mut Option<Pid>) -> bool {
    loop {
        match system.reap() {
            Err(Errno::CHILD) => return true,
            Ok(None) => return false,
            Ok(ended) if ended == *command => *command = None,
            _ => {}
        }
    }
}

/// Lets the tests act out what a real process tree does only rarely.
trait Processes {
    /// None stands for this process.
    fn children(&self, of: Option<Pid>) -> io::Result<Vec<Pid>>;
    fn signal(&self, pid: Pid, signal: Signal);
    fn signal_group(&self, leader: Pid, signal: Signal);
    /// The next child that has ended; its id may belong to another process afterwards.
    fn reap(&self) -> Result<Option<Pid>, Errno>;
}

struct Kernel;

impl Processes for Kernel {
    fn children(&self, of: Option<Pid>) -> io::Result<Vec<Pid>> {
        let of = of.map_or("self".to_owned(), |pid| pid.to_string());
        let mut found = Vec::new();
        for task in std::fs::read_dir(format!("/proc/{of}/task"))? {
            let list = std::fs::read_to_string(task?.path().join("children"))?;
            found.extend(list.split_whitespace().filter_map(|pid| Pid::from_raw(pid.parse().ok()?)));
        }
        Ok(found)
    }

    // A process that has just ended cannot be signalled, and need not be.
    fn signal(&self, pid: Pid, signal: Signal) {
        let _ = rustix::process::kill_process(pid, signal);
    }

    fn signal_group(&self, leader: Pid, signal: Signal) {
        let _ = rustix::process::kill_process_group(leader, signal);
    }

    fn reap(&self) -> Result<Option<Pid>, Errno> {
        while let Some((pid, status)) = rustix::process::wait(WaitOptions::NOHANG)? {
            if !status.stopped() {
                return Ok(Some(pid));
            }
        }
        Ok(None)
    }
}

/// Orphans become children of this process, so its descendants are everything the command
/// started, whatever session or process group it moved to. For kernels without signal domains.
fn kill_all(system: &impl Processes, mut command: Option<Pid>) -> io::Result<()> {
    let mut failures = 0;
    loop {
        match stop_descendants(system) {
            Ok(all) => {
                for pid in all {
                    system.signal(pid, Signal::KILL);
                }
            }
            Err(e) if failures == LISTING_ATTEMPTS => return Err(e),
            Err(_) => {
                failures += 1;
                // Without a list, this still reaches the command and all of its group.
                if let Some(pid) = command {
                    system.signal_group(pid, Signal::KILL);
                    system.signal(pid, Signal::KILL);
                }
            }
        }
        if reap_all(system, &mut command) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Killing at once would lose against a fork bomb: every kill makes room for a new process.
fn stop_descendants(system: &impl Processes) -> io::Result<Vec<Pid>> {
    let mut stopped = HashSet::new();
    loop {
        let all = descendants(system)?;
        let before = stopped.len();
        for pid in &all {
            if stopped.insert(*pid) {
                system.signal(*pid, Signal::STOP);
            }
        }
        if stopped.len() == before {
            return Ok(all);
        }
    }
}

fn descendants(system: &impl Processes) -> io::Result<Vec<Pid>> {
    let mut found = system.children(None)?;
    let mut next = 0;
    while let Some(pid) = found.get(next) {
        // It may have ended, or hide from this process. Once it is killed, its children move up and
        // are found in the next round.
        found.extend(system.children(Some(*pid)).unwrap_or_default());
        next += 1;
    }
    Ok(found)
}

/// `kuang sandbox-exec`: gives up every right the policy does not grant, then does the operation.
pub fn confined() -> ExitCode {
    let Ok(mut control) = control() else { return ExitCode::FAILURE };
    let sentence = match prepare(&mut control) {
        // On standard error, this would look like the output of a command that ran.
        Ok((Op::Shell { command }, workspace, _)) => shell(&command, &workspace),
        Ok((Op::Read { path, max_bytes }, workspace, _)) => return ended(read(&workspace.join(path), max_bytes)),
        Ok((Op::Write { path }, workspace, content)) => return ended(write(&workspace.join(path), &content)),
        Ok((Op::Add { folder, name }, workspace, content)) => {
            return ended(add(&workspace, &folder, &name, &content).map(|name| println!("{name}")));
        }
        Ok((Op::Filter { program, args, .. }, _, input)) => match filter(&program, &args, &input) {
            Err(e) if e.kind() == ErrorKind::NotFound => return ExitCode::from(NOT_FOUND),
            Err(e) => format!("The program {program} could not be started: {e}."),
            Ok(never) => match never {},
        },
        Err(sentence) => sentence,
    };
    let _ = control.write_all(sentence.as_bytes());
    ExitCode::FAILURE
}

fn ended(done: Result<(), String>) -> ExitCode {
    let Err(sentence) = done else { return ExitCode::SUCCESS };
    eprintln!("{sentence}");
    ExitCode::FAILURE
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
    filter_calls(policy.network).map_err(|e| format!("The sandbox could not be applied: {e}."))?;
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
/// `openat2` could refuse links by itself, but systemd hides it from services with a dynamic user.
fn open_rule(path: &Path) -> Option<(OwnedFd, bool)> {
    let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut fd = rustix::fs::open("/", flags, Mode::empty()).ok()?;
    for name in path.strip_prefix("/").ok()?.components() {
        let Component::Normal(name) = name else { return None };
        // With these flags a link is opened itself, and nothing can be opened below it.
        fd = rustix::fs::openat(&fd, name, flags, Mode::empty()).ok()?;
    }
    let kind = FileType::from_raw_mode(rustix::fs::fstat(&fd).ok()?.st_mode);
    (!kind.is_symlink()).then_some((fd, kind.is_dir()))
}

/// Refuses what Landlock leaves open: calls that change another process of the same user without a
/// signal, Unix sockets of other programs (D-Bus would start programs outside the sandbox), and UDP.
fn filter_calls(network: bool) -> Result<(), Box<dyn std::error::Error>> {
    // The kernel reads all of these as 32-bit numbers and ignores the upper half of the register.
    let argument = |index, op, value: i32| {
        SeccompCondition::new(index, SeccompCmpArgLen::Dword, op, u64::from(value.cast_unsigned()))
    };
    let is = |index, value| argument(index, SeccompCmpOp::Eq, value);
    let is_not = |index, value| argument(index, SeccompCmpOp::Ne, value);
    // Zero means the caller itself, except that "all processes of the user" takes it too.
    let of_others = |all_of_user: i32| -> Result<_, seccompiler::BackendError> {
        Ok(vec![SeccompRule::new(vec![is_not(1, 0)?])?, SeccompRule::new(vec![is(0, all_of_user)?])?])
    };
    let first_not =
        |value| -> Result<_, seccompiler::BackendError> { Ok(vec![SeccompRule::new(vec![is_not(0, value)?])?]) };

    let sockets = if network { vec![SeccompRule::new(vec![is(0, libc::AF_UNIX)?])?] } else { Vec::new() };
    let refused = [
        (libc::SYS_prlimit64, first_not(0)?),
        (libc::SYS_setpriority, of_others(PRIO_USER)?),
        (libc::SYS_ioprio_set, of_others(IOPRIO_WHO_USER)?),
        (libc::SYS_sched_setscheduler, first_not(0)?),
        (libc::SYS_sched_setparam, first_not(0)?),
        (libc::SYS_sched_setattr, first_not(0)?),
        // This also stops pthread_setaffinity_np, which few programs use unless told to; allowing it
        // would let a command tie the server to one processor for good.
        (libc::SYS_sched_setaffinity, first_not(0)?),
        // An empty list refuses every call.
        (libc::SYS_socket, sockets),
        (libc::SYS_socketpair, first_not(libc::AF_UNIX)?),
        // It can open sockets without calling socket().
        (libc::SYS_io_uring_setup, Vec::new()),
    ];
    let mut rules = BTreeMap::new();
    for (call, conditions) in refused {
        // On x86_64 the same calls exist a second time under the x32 numbers. Calls through the
        // 32-bit entry have another architecture, and the filter kills the process for those.
        if cfg!(target_arch = "x86_64") {
            rules.insert(X32 | call, conditions.clone());
        }
        rules.insert(call, conditions);
    }
    let refuse = SeccompAction::Errno(u32::try_from(libc::EPERM)?);
    let arch = TargetArch::try_from(std::env::consts::ARCH)?;
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, refuse, arch)?;
    let program: seccompiler::BpfProgram = filter.try_into()?;
    seccompiler::apply_filter(&program)?;
    Ok(())
}

/// Returns only if the shell could not be started.
fn shell(command: &str, workspace: &Path) -> String {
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
    format!("The command could not be started: {error}.")
}

/// Returns only if the program could not be started.
fn filter(program: &str, args: &[String], input: &[u8]) -> io::Result<Infallible> {
    let mut file = File::from(rustix::fs::memfd_create("input", MemfdFlags::CLOEXEC)?);
    file.write_all(input)?;
    file.rewind()?;
    let limit = Rlimit { current: Some(FILTER_BYTES), maximum: Some(FILTER_BYTES) };
    rustix::process::setrlimit(Resource::As, limit)?;
    let mut command = Command::new(program);
    command.args(args).env_clear().env("PATH", PATH).env("HOME", "/").env("LANG", "C.UTF-8");
    Err(command.current_dir("/").stdin(file).exec())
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
    if let Ok(folder) = File::open(folder) {
        remove_leftovers(&folder);
    }
    let part = folder.join(part_name());
    let file = OpenOptions::new().write(true).create_new(true).open(&part).map_err(|e| sentence(path, &e))?;
    fill(file, content, permissions).and_then(|()| std::fs::rename(&part, &target)).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        sentence(path, &e)
    })
}

/// Every step starts from the opened folder, so a command that puts a link in its place meanwhile changes nothing.
fn add(workspace: &Path, folder: &str, name: &str, content: &[u8]) -> Result<String, String> {
    let failed = |e: Errno| sentence(&Path::new(folder).join(name), &e.into());
    let workspace = File::open(workspace).map_err(|e| sentence(workspace, &e))?;
    match rustix::fs::mkdirat(&workspace, folder, Mode::from_raw_mode(0o777)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(failed(e)),
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let within = rustix::fs::openat(&workspace, folder, flags, Mode::empty()).map_err(|e| match e {
        Errno::NOTDIR | Errno::LOOP => {
            format!("{folder} in the workspace is not a folder; move it away so that files can be put there.")
        }
        e => failed(e),
    })?;
    remove_leftovers(&within);
    let part = part_name();
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = rustix::fs::openat(&within, &part, flags, Mode::from_raw_mode(0o666)).map_err(failed)?;
    let placed = File::from(file).write_all(content).map_err(|e| sentence(&Path::new(folder).join(name), &e));
    let placed = placed.and_then(|()| {
        for number in 1..=NUMBERS {
            let name = numbered(name, number);
            // Unlike a rename, this never replaces what is there.
            match rustix::fs::linkat(&within, &part, &within, &name, AtFlags::empty()) {
                Ok(()) => return Ok(name),
                Err(Errno::EXIST) if holds(&within, &name, content) => return Ok(name),
                Err(Errno::EXIST) => {}
                Err(e) => return Err(failed(e)),
            }
        }
        Err(format!("There are too many files named {name} in {folder}; remove some of them."))
    });
    let _ = rustix::fs::unlinkat(&within, &part, AtFlags::empty());
    placed
}

/// Not the number of the process, because a killed one leaves its file and the numbers come again.
fn part_name() -> String {
    format!("{PART_START}{}{PART_END}", Uuid::new_v4().simple())
}

/// Removes what killed processes have left in the folder. That this fails is no reason not to write.
fn remove_leftovers(folder: &impl AsFd) {
    let Ok(entries) = rustix::fs::Dir::read_from(folder) else { return };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let middle = name.to_str().ok().and_then(|name| name.strip_prefix(PART_START)?.strip_suffix(PART_END));
        if !middle.is_some_and(|middle| !middle.is_empty() && middle.bytes().all(|byte| byte.is_ascii_hexdigit())) {
            continue;
        }
        let Ok(stat) = rustix::fs::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW) else { continue };
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && now - stat.st_mtime > LEFT_AFTER {
            let _ = rustix::fs::unlinkat(folder, name, AtFlags::empty());
        }
    }
}

/// Whether this is a file with exactly this content.
fn holds(folder: &OwnedFd, name: &str, content: &[u8]) -> bool {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let Ok(file) = rustix::fs::openat(folder, name, flags, Mode::empty()).map(File::from) else { return false };
    let is_as_long = file.metadata().is_ok_and(|meta| meta.is_file() && meta.len() == content.len() as u64);
    let mut there = vec![0; if is_as_long { content.len() } else { 0 }];
    is_as_long && file.read_exact_at(&mut there, 0).is_ok() && there == content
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[derive(Default)]
    struct Tree {
        /// Process and parent; 1 is the supervisor.
        alive: Vec<(i32, i32)>,
        ended: Vec<i32>,
        reaped: Vec<i32>,
        signalled_after_reaping: Vec<i32>,
    }

    struct Fake {
        unreadable: i32,
        tree: RefCell<Tree>,
    }

    fn pid(raw: i32) -> Pid {
        Pid::from_raw(raw).unwrap()
    }

    impl Processes for Fake {
        fn children(&self, of: Option<Pid>) -> io::Result<Vec<Pid>> {
            let of = of.map_or(1, |p| p.as_raw_nonzero().get());
            if of == self.unreadable {
                return Err(ErrorKind::PermissionDenied.into());
            }
            Ok(self.tree.borrow().alive.iter().filter(|(_, parent)| *parent == of).map(|(p, _)| pid(*p)).collect())
        }

        fn signal(&self, target: Pid, signal: Signal) {
            let target = target.as_raw_nonzero().get();
            let mut tree = self.tree.borrow_mut();
            if tree.reaped.contains(&target) {
                tree.signalled_after_reaping.push(target);
            }
            if signal != Signal::KILL {
                return;
            }
            if let Some(at) = tree.alive.iter().position(|(p, _)| *p == target) {
                tree.alive.remove(at);
                tree.ended.push(target);
                for (_, parent) in tree.alive.iter_mut().filter(|(_, parent)| *parent == target) {
                    *parent = 1;
                }
            }
        }

        fn signal_group(&self, leader: Pid, signal: Signal) {
            self.signal(leader, signal);
        }

        fn reap(&self) -> Result<Option<Pid>, Errno> {
            let mut tree = self.tree.borrow_mut();
            let Some(ended) = tree.ended.pop() else {
                return if tree.alive.is_empty() { Err(Errno::CHILD) } else { Ok(None) };
            };
            tree.reaped.push(ended);
            Ok(Some(pid(ended)))
        }
    }

    fn fake(unreadable: i32) -> Fake {
        let alive = vec![(10, 1), (11, 10), (12, 11), (13, 12), (20, 1)];
        Fake { unreadable, tree: RefCell::new(Tree { alive, ..Tree::default() }) }
    }

    #[test]
    fn a_process_that_cannot_be_looked_into_is_stopped_with_its_children() {
        let system = fake(11);
        assert!(kill_all(&system, Some(pid(10))).is_ok());
        assert!(system.tree.borrow().alive.is_empty(), "{:?}", system.tree.borrow().alive);
    }

    #[test]
    fn the_id_of_a_reaped_command_is_not_signalled() {
        let system = fake(1);
        assert!(kill_all(&system, Some(pid(10))).is_err());
        assert!(system.tree.borrow().reaped.contains(&10));
        assert_eq!(system.tree.borrow().signalled_after_reaping.len(), 0);
    }
}
