//! The chat-message vocabulary shared with storage.

use serde::{Deserialize, Serialize};

/// Who wrote a message. Persisted (`snake_case`) and mirrored by
/// `shuvarie_db::MsgRole` in the DB columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
}
