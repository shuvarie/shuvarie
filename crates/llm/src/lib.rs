pub mod agent;
pub mod attachment;
pub mod auth;
mod context_policy;
mod error;
pub mod file_change;
pub mod flow;
pub mod message;
pub mod model;
pub mod provider;
pub mod retry;
pub mod stream;
pub mod tool;
pub mod tool_image;
pub mod usage;

pub use agent::{TurnSettings, WorkerAgent};
pub use agent::WorkerRequest;
pub use attachment::{Attachment, AttachmentKind, Blobs, format_size};
pub use auth::{DeviceCodeHandler, DeviceCodePrompt};
pub use context_policy::{CompactionHook, OVERFLOW_REASON, TOOL_OUTPUT_CAP, estimate_text_tokens};

/// rig's request budget, re-exported so callers of this crate need not name rig.
pub use riglite::context::Budget as ContextBudget;

/// rig's run spec: every request setting and run policy one turn applies,
/// re-exported for the same reason.
pub use riglite::agent::run::RunSpec as TurnSpec;
pub use error::{LlmError, Result};
pub use file_change::{
    DiffLine, DiffLineKind, FileChange, PatchFileChange, PatchFileKind, ShellStreams,
};
pub use flow::{
    CANCEL_REASON, FlowControl, FlowPhase, Ledger, LedgerHook, RecordedCall, RequestSnapshot,
};
pub use message::{ChatMsg, ChatToolCall, ChatToolResult, Role, to_rig_message};
pub use model::Model;
pub use provider::{ControlledStream, ProviderClient, ProviderKind};
pub use retry::{ConnectionFailure, classify_connection_error};
pub use stream::{StreamItem, StreamStream};
pub use tool::*;
pub use tool_image::DocumentSourceKind;
pub use tool_image::{ToolResultContentAlias as ToolResultContent, tool_content_with_image};
pub use usage::{TokenUsage, context_footprint, read_tokens};

