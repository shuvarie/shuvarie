//! Attachment metadata, shared with the storage layer.
//!
//! The types live in [`shuvarie_types`] because `shuvarie-db` persists them and
//! must not depend on the provider stack; this module is the re-export every
//! caller in this crate already imports.

pub use shuvarie_types::attachment::{Attachment, AttachmentKind, Blobs, format_size};
