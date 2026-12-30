//! The messengers of the configuration and the two loops that work for them, as the server has them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::courier::Courier;
use super::inbox::Inbox;
#[cfg(feature = "matrix")]
use super::matrix::{KEY_LIMIT, Matrix, MatrixParts};
use super::signal::{GROUP_LIMIT, START_LIMIT, Signal, SignalParts};
use super::{Channel, ChannelParts};
use crate::service::Service;

pub struct Messengers {
    service: Service,
    inbox: Inbox,
    courier: Courier,
    #[cfg(feature = "matrix")]
    matrix: Option<Arc<Matrix>>,
    signal: Option<Arc<Signal>>,
}

impl Messengers {
    /// To be called after `Service::resume`. What is wrong with a messenger is only said by its state. `data` is the
    /// data directory and `exe` the program of Kuang.
    pub fn start(service: Service, data: &Path, exe: PathBuf) -> Self {
        let mut channels: Vec<Arc<dyn Channel>> = Vec::new();
        #[cfg(feature = "matrix")]
        let matrix =
            Matrix::start(MatrixParts { service: service.clone(), data: data.to_owned(), key_limit: KEY_LIMIT });
        #[cfg(feature = "matrix")]
        channels.extend(matrix.clone().map(|matrix| matrix as Arc<dyn Channel>));
        let signal = Signal::start(SignalParts {
            service: service.clone(),
            data: data.to_owned(),
            exe,
            start_limit: START_LIMIT,
            group_limit: GROUP_LIMIT,
        });
        channels.extend(signal.clone().map(|signal| signal as Arc<dyn Channel>));
        service.attach(channels.clone());
        // Also without any messenger: how long something has waited for one counts from when the courier has found it.
        let parts = ChannelParts { service: service.clone(), channels };
        let (inbox, courier) = (Inbox::start(parts.clone()), Courier::start(parts));
        Self {
            service,
            inbox,
            courier,
            #[cfg(feature = "matrix")]
            matrix,
            signal,
        }
    }

    /// To be called before `Service::shutdown`. What arrives until the end is saved, and answered after the next start.
    pub async fn shutdown(&self) {
        // Before the messengers, or it would not be known of what is being sent whether it has gone.
        tokio::join!(self.inbox.shutdown(), self.courier.shutdown());
        let signal = async {
            if let Some(signal) = &self.signal {
                signal.shutdown().await;
            }
        };
        #[cfg(feature = "matrix")]
        let matrix = async {
            if let Some(matrix) = &self.matrix {
                matrix.shutdown().await;
            }
        };
        #[cfg(not(feature = "matrix"))]
        let matrix = std::future::ready(());
        tokio::join!(signal, matrix);
        self.service.attach(Vec::new());
    }
}
