//! Board change signals for the web SSE stream.
//!
//! The board has one source of truth (`/api/board` and the approval queue), so
//! the stream carries a signal, not the snapshot: every writer announces and
//! the client reloads.

use std::sync::LazyLock;

use tokio::sync::broadcast;

/// Capacity of the signal channel. A slow reader may miss signals, and a
/// missed signal still means "reload", so dropping the oldest is harmless.
const CAPACITY: usize = 64;

static SENDER: LazyLock<broadcast::Sender<()>> = LazyLock::new(|| broadcast::channel(CAPACITY).0);

/// Announces that something the board serves has changed.
pub fn board_changed() {
    let _ = SENDER.send(());
}

/// Subscribes to the board changes; a receiver created after a change misses it.
pub fn subscribe() -> broadcast::Receiver<()> {
    SENDER.subscribe()
}
