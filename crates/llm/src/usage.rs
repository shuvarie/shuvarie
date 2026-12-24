//! Token accounting, shared with the storage layer.
//!
//! [`TokenUsage`] is rig's `completion::Usage`; this module re-exports it from
//! [`shuvarie_types`] along with the context-footprint arithmetic built on it,
//! so `shuvarie-db` can persist usage without depending on this crate.

pub use shuvarie_types::usage::{TokenUsage, context_footprint, read_tokens};
