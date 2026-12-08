//! Shuvarie's channel host: one daemon, every workspace, one database.
//!
//! The daemon owns what outlives a terminal — the agents, the store, the LSP and
//! MCP children — and a client owns only what dies with it (the screen, the
//! keyboard, the view state). This crate is the daemon half.

pub mod catalogue;
pub mod connection;
pub mod lifecycle;
pub mod pump;
pub mod registry;

pub use catalogue::Catalogue;
pub use connection::{Connection, Ctx};
pub use lifecycle::{Client, Dirs, RunOptions, ServerStatus, run_foreground, status, stop};
pub use registry::{Host, HostSpawner, Registry, Sink};
