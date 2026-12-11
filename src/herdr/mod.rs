//! Client for the herdr socket API.
//!
//! herdr speaks newline-delimited JSON over a Unix domain socket: one request
//! per connection (`{"id","method","params"}`) answered by exactly one reply
//! (`{"id","result"}` or `{"id","error"}`), except `events.subscribe`, which
//! keeps the connection open and streams `{"event","data"}` frames after its
//! ack. The contract is documented in `HERDR_API.md` in the collie-herdr
//! project; this module is the transport half only, with no knowledge of AoE
//! sessions.

#[cfg(unix)]
mod client;
#[cfg(unix)]
mod protocol;

#[cfg(unix)]
pub use client::{HerdrClient, HerdrEventStream, DEFAULT_SOCKET_SUBPATH, DEFAULT_TIMEOUT};
#[cfg(unix)]
pub use protocol::{
    AgentStatus, HerdrEvent, RpcError, SnapshotPane, Subscription, SubscriptionKind,
};
