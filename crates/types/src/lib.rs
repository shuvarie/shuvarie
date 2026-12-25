//! The shared value types of the Shuvarie modules.
//!
//! A leaf crate: nothing here depends on another `shuvarie-*` crate, so both
//! the provider stack (`shuvarie-llm`, which re-exports these so callers keep
//! one import path) and the storage layer (`shuvarie-db`) can name the same
//! types without depending on each other. What lives here is what more than
//! one layer has to agree on:
//!
//! - [`attachment`]: the metadata of a message attachment, its kind and the
//!   content-blob lookup table;
//! - [`message`]: [`Role`], the author of a chat message;
//! - [`usage`]: [`TokenUsage`] — rig's `completion::Usage`, re-exported rather
//!   than mirrored so its summing and cost semantics cannot drift — and the
//!   context-footprint arithmetic built on it;
//! - [`hash`]: the sha256 content address the blob table keys on;
//! - [`text`]: the prefix cuts the tool-output caps, previews and headers share.

pub mod attachment;
pub mod hash;
pub mod message;
pub mod text;
pub mod usage;

pub use attachment::{Attachment, AttachmentKind, Blobs, format_size};
pub use hash::sha256_hex;
pub use message::Role;
pub use usage::{TokenUsage, context_footprint, read_tokens};
