//! The process of `signal-cli`, and JSON-RPC over its pipes.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group, set_parent_process_death_signal};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::wire::Refusal;

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The code of a program that is not there, and of one that cannot be run, as of a shell.
const NOT_FOUND: u8 = 127;
const NOT_RUNNABLE: u8 = 126;
/// What is longer is no line of `signal-cli`, which gives files by their names.
const LONGEST_LINE: usize = 16 << 20;
/// Of what the program says on standard error, for each start. The native build ends with a long report.
const LOGGED_LINES: usize = 200;
const LOGGED_CHARS: usize = 500;

/// `kuang signal-run <process of the server> <command> <arguments>`: becomes the program, which then ends with the server however that ends.
/// The kernel sees to it from inside the process only, and without `unsafe` nothing else can be done between a fork and
/// the start of a program. It counts the end of the thread that has started the process, so that must be one that
/// lasts, as those of the runtime do.
pub fn become_program(parent: u32, command: &[OsString]) -> ExitCode {
    let Some((program, args)) = command.split_first() else { return ExitCode::FAILURE };
    if let Err(error) = set_parent_process_death_signal(Some(Signal::KILL)) {
        eprintln!("signal-cli would outlive the server: {error}");
        return ExitCode::FAILURE;
    }
    // If it has ended before, the kernel does nothing any more.
    if std::os::unix::process::parent_id() != parent {
        eprintln!("the server has ended, so signal-cli is not started");
        return ExitCode::FAILURE;
    }
    let error = std::process::Command::new(program).args(args).exec();
    eprintln!("{} could not be started: {error}", program.display());
    ExitCode::from(if error.kind() == ErrorKind::NotFound { NOT_FOUND } else { NOT_RUNNABLE })
}

/// Leaves only what the program needs in its environment, because that of Kuang can have secrets.
pub(in crate::channels) fn clean(command: &mut Command, home: &Path) {
    let inherited = |name| std::env::var_os(name);
    command.env_clear();
    command.env("PATH", inherited("PATH").unwrap_or_else(|| PATH.into()));
    command.env("HOME", inherited("HOME").unwrap_or_else(|| home.into()));
    // Java reads and writes in the encoding of the locale.
    command.env("LANG", "C.UTF-8");
    for name in ["JAVA_HOME", "TMPDIR"] {
        if let Some(value) = inherited(name) {
            command.env(name, value);
        }
    }
}

/// What the program has complained of, as far as something helps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Complaint {
    NotRegistered,
    Java,
    InUse,
}

const COMPLAINTS: [(&str, Complaint); 6] = [
    ("is not registered", Complaint::NotRegistered),
    ("UnsupportedClassVersionError", Complaint::Java),
    ("JAVA_HOME is", Complaint::Java),
    ("'java' command", Complaint::Java),
    ("env: 'java'", Complaint::Java),
    ("in use by another instance", Complaint::InUse),
];

pub(super) struct Process {
    child: Child,
    pub rpc: Rpc,
    lines: Lines,
    pub complaints: Arc<Mutex<Option<Complaint>>>,
    errors: JoinHandle<()>,
}

/// How the program has ended.
pub(super) enum End {
    NotFound,
    NotRunnable,
    /// None when a signal has ended it.
    Code(Option<i32>),
}

impl Process {
    /// `exe` is Kuang itself.
    pub fn start(exe: &Path, program: &Path, args: &[OsString], home: &Path) -> io::Result<Self> {
        let mut command = Command::new(exe);
        command.arg("signal-run").arg(std::process::id().to_string()).arg("--").arg(program).args(args);
        clean(&mut command, home);
        // In a group of its own, so that a Ctrl+C for the server does not end it before its last lines are saved.
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        let mut child = command.kill_on_drop(true).spawn()?;
        let missing = || io::Error::other("a pipe is missing");
        let stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let complaints = Arc::default();
        let errors = tokio::spawn(listen(stderr, Arc::clone(&complaints)));
        let lines = Lines { from: BufReader::new(stdout), line: Vec::new() };
        Ok(Self { child, rpc: Rpc::new(stdin), lines, complaints, errors })
    }

    pub fn complaint(&self) -> Option<Complaint> {
        *self.complaints.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lines, and the program itself, whose end can be waited for at the same time.
    pub fn parts(&mut self) -> (&mut Lines, &mut Child) {
        (&mut self.lines, &mut self.child)
    }

    /// What it has complained of so far has not kept it from working.
    pub fn forgive(complaint: &Mutex<Option<Complaint>>) {
        *complaint.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Closes the input, which ends the program, and kills it with all that it has started if it has not ended in time.
    pub async fn end(&mut self, patience: Duration) -> End {
        self.rpc.close();
        // Not awaited before, because once it is, the number can belong to another process.
        let group = self.child.id().and_then(|id| Pid::from_raw(i32::try_from(id).ok()?));
        let status = match timeout(patience, self.child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                if let Some(group) = group {
                    _ = kill_process_group(group, Signal::KILL);
                }
                self.child.wait().await
            }
        };
        // Its last words say why. Something that it has left running may hold the pipe open.
        if timeout(Duration::from_secs(1), &mut self.errors).await.is_err() {
            self.errors.abort();
        }
        let code = status.ok().as_ref().and_then(ExitStatus::code);
        match code {
            Some(code) if code == i32::from(NOT_FOUND) => End::NotFound,
            Some(code) if code == i32::from(NOT_RUNNABLE) => End::NotRunnable,
            code => End::Code(code),
        }
    }
}

async fn listen(stderr: ChildStderr, complaint: Arc<Mutex<Option<Complaint>>>) {
    let mut lines = Lines { from: BufReader::new(stderr), line: Vec::new() };
    let mut count = 0;
    while let Ok(Some(line)) = lines.next().await {
        let line = String::from_utf8_lossy(&line);
        if let Some((_, found)) = COMPLAINTS.iter().find(|(part, _)| line.contains(part)) {
            complaint.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(*found);
        }
        // All is read, or the program would wait for it.
        if count < LOGGED_LINES {
            let line: String = line.chars().take(LOGGED_CHARS).collect();
            tracing::debug!(line, "signal-cli says");
        }
        count += 1;
    }
}

pub(super) struct Lines<R = ChildStdout> {
    from: BufReader<R>,
    /// What there is of the next line. It stays when [`Lines::next`] is dropped.
    line: Vec<u8>,
}

impl<R: tokio::io::AsyncRead + Unpin> Lines<R> {
    /// Nothing at the end. A last line without its end is left out, because the rest of it is missing.
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        let room = (LONGEST_LINE - self.line.len()) as u64;
        (&mut self.from).take(room).read_until(b'\n', &mut self.line).await?;
        if self.line.last() == Some(&b'\n') {
            return Ok(Some(std::mem::take(&mut self.line)));
        }
        if self.line.len() >= LONGEST_LINE {
            return Err(io::Error::other("a line of signal-cli has no end"));
        }
        if !self.line.is_empty() {
            tracing::debug!(bytes = self.line.len(), "signal-cli has ended in the middle of a line");
        }
        Ok(None)
    }
}

/// Why there is no result.
#[derive(Debug)]
pub(super) enum NoResult {
    /// The program has ended. It may have done what it was asked for.
    Gone,
    Refused(Refusal),
}

type Answer = Result<Value, NoResult>;

/// Asks the program for something. What was asked can be given up at any moment.
#[derive(Clone)]
pub(super) struct Rpc(Arc<Inner>);

struct Inner {
    next: AtomicU64,
    open: Mutex<Option<Open>>,
}

struct Open {
    /// Lines for a task of its own, because a request that is dropped while it is written would leave half a line.
    requests: mpsc::UnboundedSender<String>,
    waiting: HashMap<u64, oneshot::Sender<Answer>>,
}

/// Forgets a request that nobody waits for any more.
struct Waiting<'a>(&'a Inner, u64);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.take(self.1);
    }
}

impl Inner {
    fn take(&self, id: u64) -> Option<oneshot::Sender<Answer>> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.as_mut().and_then(|open| open.waiting.remove(&id))
    }
}

#[derive(Deserialize)]
struct Reply {
    id: Option<Value>,
    result: Option<Value>,
    error: Option<Refusal>,
}

/// A line of the program.
pub(super) enum Said {
    Received(Value),
    /// An answer, which whoever waited for it has got.
    Answer,
    Unknown,
}

impl Rpc {
    fn new(mut stdin: ChildStdin) -> Self {
        let (requests, mut lines) = mpsc::unbounded_channel::<String>();
        // It ends when the requests are closed, and closes the input with that.
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    return;
                }
            }
        });
        let open = Open { requests, waiting: HashMap::new() };
        Self(Arc::new(Inner { next: AtomicU64::new(1), open: Mutex::new(Some(open)) }))
    }

    pub async fn call(&self, method: &str, params: Value) -> Answer {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let line = format!("{}\n", json!({"jsonrpc": "2.0", "method": method, "params": params, "id": id}));
        let answer = {
            let mut open = self.0.open.lock().unwrap_or_else(PoisonError::into_inner);
            let open = open.as_mut().ok_or(NoResult::Gone)?;
            let (sender, answer) = oneshot::channel();
            open.waiting.insert(id, sender);
            open.requests.send(line).map_err(|_| NoResult::Gone)?;
            answer
        };
        let _waiting = Waiting(&self.0, id);
        answer.await.unwrap_or(Err(NoResult::Gone))
    }

    /// Nothing more can be asked, and whoever waits is told.
    pub fn close(&self) {
        *self.0.open.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub fn hear(&self, line: &[u8]) -> Said {
        let Ok(mut line) = serde_json::from_slice::<Value>(line) else { return Said::Unknown };
        if line["method"] == "receive" {
            return Said::Received(line["params"].take());
        }
        if line.get("method").is_some() {
            return Said::Unknown;
        }
        let Ok(reply) = serde_json::from_value::<Reply>(line) else { return Said::Unknown };
        let Some(id) = reply.id.and_then(|id| id.as_u64()) else { return Said::Unknown };
        // Nothing if it was given up.
        if let Some(waiting) = self.0.take(id) {
            let answer = reply.error.map_or(Ok(reply.result.unwrap_or_default()), |e| Err(NoResult::Refused(e)));
            _ = waiting.send(answer);
        }
        Said::Answer
    }
}
