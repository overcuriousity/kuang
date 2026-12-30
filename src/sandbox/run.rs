use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::policy::{Policy, Unavailable, kernel_abi, unavailable, unconfinable};
use super::{Failure, LEFT_RUNNING, Op, Report, Request};
use crate::error::Error;

/// How much of the start and of the end of a long output is kept.
pub const KEEP: usize = 64 * 1024;
/// How long to wait for the supervisor to clean up once told to stop.
const GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Sandbox {
    exe: PathBuf,
    policy: Policy,
    workspace: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    /// None when a signal, the timeout or a cancellation ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The middle of the output, or the end of a file that was read, is missing.
    pub cut: bool,
    pub timed_out: bool,
}

impl Sandbox {
    pub fn new(exe: PathBuf, policy: Policy, workspace: PathBuf) -> Self {
        Self { exe, policy, workspace }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn shell_available(&self) -> Result<(), Unavailable> {
        let euid = rustix::process::geteuid().as_raw();
        unavailable(euid, kernel_abi() as i32, self.policy.allow_weaker).map_or(Ok(()), Err)
    }

    pub fn files_available(&self) -> Result<(), Unavailable> {
        unconfinable(kernel_abi() as i32, self.policy.allow_weaker).map_or(Ok(()), Err)
    }

    /// `stdin` is the content for `Op::Write` and `Op::Add`, and the input of `Op::Filter`; other operations ignore it.
    /// Dropping the future stops the operation too.
    pub async fn run(
        &self,
        op: Op,
        stdin: &[u8],
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Finished, Error> {
        if matches!(op, Op::Shell { .. } | Op::Filter { .. }) {
            self.shell_available().map_err(|e| Failure::from(e.to_string()))?;
        }
        tokio::fs::create_dir_all(&self.workspace)
            .await
            .map_err(|e| Failure::from(format!("The workspace cannot be created: {e}.")))?;
        let mut out = match op {
            Op::Read { max_bytes, .. } | Op::Filter { max_bytes, .. } => {
                Kept::new(usize::try_from(max_bytes).unwrap_or(usize::MAX), 0)
            }
            _ => Kept::new(KEEP, KEEP),
        };
        let mut err = Kept::new(KEEP, KEEP);
        let message = self.message(op, stdin)?;

        let not_started = |e: std::io::Error| Failure::from(format!("The sandbox could not be started: {e}."));
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(not_started)?;
        ours.set_nonblocking(true).map_err(not_started)?;
        let mut child = Command::new(&self.exe)
            .arg("sandbox-run")
            .env_clear()
            // Ctrl-C in the server's terminal must not kill the supervisor before it has cleaned up.
            .process_group(0)
            .stdin(OwnedFd::from(theirs))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(not_started)?;
        let (mut answers, mut control) = UnixStream::from_std(ours).map_err(not_started)?.into_split();
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

        let mut report = Vec::new();
        let mut work = Box::pin(async {
            let _ = tokio::join!(answers.read_to_end(&mut report), out.fill(stdout), err.fill(stderr), child.wait());
        });
        let finish = async {
            // A failed write means the supervisor is gone, and then there is no report either.
            let _ = control.write_all(&message).await;
            work.as_mut().await;
        };
        let (stopped, timed_out) = tokio::select! {
            () = finish => (false, false),
            () = tokio::time::sleep(timeout) => (true, true),
            () = cancel.cancelled() => (true, false),
        };
        if stopped {
            // This closes the control pipe, which makes the supervisor kill everything.
            drop(control);
            if tokio::time::timeout(GRACE, work.as_mut()).await.is_err() {
                return Err(Failure::started(LEFT_RUNNING).into());
            }
        }
        drop(work);

        let report = serde_json::from_slice::<Report>(&report).ok();
        let code = match report {
            Some(Report { failure: Some(failure), .. }) => return Err(failure.into()),
            Some(Report { code, .. }) => code.filter(|_| !stopped),
            // Without its supervisor, nothing has stopped the command.
            None => return Err(Failure::started(LEFT_RUNNING).into()),
        };
        let cut = out.cut || err.cut;
        Ok(Finished { code, stdout: out.into_bytes(), stderr: err.into_bytes(), cut, timed_out })
    }

    /// The length comes first, so that the supervisor can tell the end of the message from a closed pipe.
    fn message(&self, op: Op, content: &[u8]) -> Result<Vec<u8>, Error> {
        let policy = if matches!(op, Op::Filter { .. }) { self.policy.of_a_filter() } else { self.policy.clone() };
        let request = Request { policy, workspace: self.workspace.clone(), op };
        let line = serde_json::to_vec(&request)
            .map_err(|e| Failure::from(format!("The operation cannot be passed to the sandbox: {e}.")))?;
        let length = (line.len() + 1 + content.len()) as u64;
        Ok([&length.to_le_bytes()[..], &line, b"\n", content].concat())
    }
}

/// The start and the end of a stream of any length.
struct Kept {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_max: usize,
    tail_max: usize,
    cut: bool,
}

impl Kept {
    fn new(head_max: usize, tail_max: usize) -> Self {
        Self { head: Vec::new(), tail: VecDeque::new(), head_max, tail_max, cut: false }
    }

    async fn fill(&mut self, stream: Option<impl AsyncRead + Unpin>) {
        let Some(mut stream) = stream else { return };
        let mut buffer = vec![0; 16 * 1024];
        while let Ok(n @ 1..) = stream.read(&mut buffer).await {
            self.push(&buffer[..n]);
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let room = self.head_max.saturating_sub(self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..room]);
        self.tail.extend(&bytes[room..]);
        let excess = self.tail.len().saturating_sub(self.tail_max);
        if excess > 0 {
            self.tail.drain(..excess);
            self.cut = true;
        }
    }

    fn into_bytes(mut self) -> Vec<u8> {
        self.head.extend(self.tail);
        self.head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_stream_keeps_its_start_and_its_end() {
        let mut kept = Kept::new(4, 3);
        for part in ["ab", "cdefg", "h", "ij"] {
            kept.push(part.as_bytes());
        }
        assert!(kept.cut);
        assert_eq!(kept.into_bytes(), b"abcdhij");
    }

    #[test]
    fn a_stream_that_just_fits_is_not_cut() {
        let mut kept = Kept::new(4, 3);
        kept.push(b"abcdefg");
        assert!(!kept.cut);
        assert_eq!(kept.into_bytes(), b"abcdefg");
    }
}
