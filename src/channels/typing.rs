//! Shows in the chats that an answer is on its way.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::future::join_all;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::timeout;

use super::{COURTESY, ChannelParts};
use crate::error::Error;
use crate::store::Chat;
use crate::tools::path::{Envelope, Event};

/// The messengers take it away by themselves after some 15 seconds or more.
const REFRESH: Duration = Duration::from_secs(8);

/// Those in which a run works, and whether it is shown there.
type Shown = HashMap<i64, (Chat, bool)>;

pub(super) async fn show_typing(parts: ChannelParts) {
    let mut events = parts.service.parts().engine.subscribe();
    let (mut shown, mut refresh) = (Shown::new(), false);
    loop {
        match update(&parts, std::mem::take(&mut shown), refresh).await {
            Ok(now) => shown = now,
            Err(error) => tracing::debug!(%error, "it is not known in which chats an answer is on its way"),
        }
        refresh = tokio::select! {
            going_on = changed(&mut events) => {
                if !going_on {
                    return;
                }
                false
            }
            () = tokio::time::sleep(REFRESH), if !shown.is_empty() => true,
        };
    }
}

/// Waits until a run may have begun, ended or stopped to wait. False when nothing will happen any more.
async fn changed(events: &mut Receiver<Envelope>) -> bool {
    loop {
        match events.recv().await {
            Ok(Envelope { event: Event::Delta(_), .. }) => {}
            Ok(_) | Err(RecvError::Lagged(_)) => return true,
            Err(RecvError::Closed) => return false,
        }
    }
}

async fn update(parts: &ChannelParts, mut before: Shown, refresh: bool) -> Result<Shown, Error> {
    let working = parts.store().chats_at_work().await?;
    let begun = working.into_iter().map(|chat| {
        let known = before.remove(&chat.id).filter(|_| !refresh);
        async move {
            let is_shown = match known {
                Some((_, is_shown)) => is_shown,
                None => timeout(COURTESY, begin(parts, &chat)).await.unwrap_or(false),
            };
            (chat.id, (chat, is_shown))
        }
    });
    let begun: Vec<_> = begun.collect();
    let ended = before.into_values().filter(|(_, is_shown)| *is_shown).map(|(chat, _)| async move {
        if let Some(channel) = parts.channel(chat.channel) {
            _ = timeout(COURTESY, channel.typing(&chat, false)).await;
        }
    });
    let (begun, _) = tokio::join!(join_all(begun), join_all(ended));
    Ok(begun.into_iter().collect())
}

async fn begin(parts: &ChannelParts, chat: &Chat) -> bool {
    let Some(channel) = parts.channel(chat.channel) else { return false };
    let is_allowed = parts.is_listed(chat).await.unwrap_or(false)
        && channel.readers(chat).await.is_ok_and(|readers| chat.kind.allows(readers));
    if is_allowed {
        channel.typing(chat, true).await;
    }
    is_allowed
}
