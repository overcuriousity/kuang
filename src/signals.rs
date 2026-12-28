use oc_kit::OcError;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

use crate::error::Error;

/// What the end of the terminal does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hangup {
    /// It ends the process at once, as is usual.
    Ends,
    /// It asks the process to stop, unless whoever started it wants it to go on, as `nohup` does.
    Stops,
}

/// Cancelled once the process is asked to stop. The signals are caught from here on.
pub fn stop_on_signal(hangup: Hangup) -> Result<CancellationToken, Error> {
    let mut terminate = signal(SignalKind::terminate()).map_err(OcError::internal)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(OcError::internal)?;
    // Catching it would undo what `nohup` has set.
    let is_caught = hangup == Hangup::Stops && !ignores_hangup();
    let mut hung_up = is_caught.then(|| signal(SignalKind::hangup())).transpose().map_err(OcError::internal)?;
    let stopping = CancellationToken::new();
    let stop = stopping.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
            () = async {
                match &mut hung_up {
                    Some(hung_up) => { hung_up.recv().await; },
                    None => std::future::pending().await,
                }
            } => {},
        }
        stop.cancel();
    });
    Ok(stopping)
}

/// `SigIgn` is a mask in hexadecimal, and its lowest bit is SIGHUP.
fn ignores_hangup() -> bool {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mask = status.lines().find_map(|line| line.strip_prefix("SigIgn:"));
    mask.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok()).is_some_and(|mask| mask & 1 == 1)
}
