use oc_kit::OcError;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

use crate::error::Error;

/// Cancelled once the process is asked to stop. The signals are caught from here on.
pub fn stop_on_signal() -> Result<CancellationToken, Error> {
    let mut terminate = signal(SignalKind::terminate()).map_err(OcError::internal)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(OcError::internal)?;
    let stopping = CancellationToken::new();
    let stop = stopping.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
        stop.cancel();
    });
    Ok(stopping)
}
