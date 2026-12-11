//! Shuvarie's transport, and the only place that knows what a socket is.
//!
//! The daemon owns the channels and the database; the TUI owns the terminal. What
//! crosses between them is two kinds of traffic, and this crate is deliberately
//! split along that line:
//!
//! | | [`control`] | the typed channels |
//! | --- | --- | --- |
//! | Shape | length-delimited JSON on the front door | postcard on `ipc-channel` |
//! | Carries | hello, catalogue, attach, status, shutdown | `Command` and `Event` |
//! | Evolves | tolerantly (`#[serde(default)]`) | strictly (same protocol ⇒ same schema) |
//! | Readable | `jq`-able | no |
//!
//! Nothing here renders, and nothing here knows what a turn is. The pieces:
//!
//! - [`paths`] — where `server.sock`, `server.lock` and `server.log` live, with the
//!   `sun_path` fallback for a runtime dir whose path is too long to bind.
//! - [`lock`] — the advisory lock that distinguishes "a daemon is starting" from
//!   "a daemon crashed", which the socket file alone cannot.
//! - [`control`] — the control plane's message type, its protocol range and its
//!   negotiation.
//! - [`front_door`] — the framing, the listener and the connect, including the
//!   `0700`/`0600` tightening that makes the directory the access control.
//!
//! Tests point both directory knobs at temp dirs (`SHUVARIE_DATA_DIR`,
//! `SHUVARIE_RUNTIME_DIR`, or the `*_from` functions here and in
//! `shuvarie_config`), so a test run never touches a developer's real daemon.

pub mod compat;
pub mod control;
pub mod error;
pub mod front_door;
pub mod lock;
pub mod paths;
pub mod wire;

pub use compat::{Skew, client_version, env_fingerprint};
pub use control::{
    ChannelEntry, ClientHello, Control, PROTOCOL_MAX, PROTOCOL_MIN, ServerInfo, ViewRole,
    WorkspaceEntry,
};
pub use error::{IpcError, Result};
pub use lock::{Acquired, LockInfo, ServerLock};
pub use paths::{LOCK_FILE, LOG_FILE, SOCKET_FILE};
pub use wire::{ChannelSnapshot, ChannelWire};
