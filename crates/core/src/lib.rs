pub mod agents;
pub mod apply_patch;
pub mod attachments;
pub mod catalog;
pub mod clipboard;
pub mod command;
pub mod compaction;
pub mod context;
pub mod core_task;
pub mod custom_commands;
pub mod decisions;
pub mod embeddings;
pub mod event;
pub mod lsp_manager;
pub mod mcp_manager;
pub(crate) mod office_convert;
pub mod peaks;
pub mod permissions;
pub mod provider_env;
pub mod question;
pub mod scenes;
pub mod shell;
pub mod skills;
#[cfg(test)]
pub(crate) mod test_util;
pub mod title;
pub mod tool_record;
pub mod tools;
pub mod transcript;
pub mod truncate;
pub(crate) mod walk;

pub use command::Command;
pub use core_task::{StartupChannel, run};
pub use custom_commands::{CustomCommand, CustomCommandWarning, CustomCommands};
pub use decisions::Decisions;
pub use event::Event;
pub use permissions::{
    Access, AskScope, Decision, PathKind, PermissionAnswer, PermissionGate, PermissionRequest,
    Permissions,
};
pub use provider_env::DetectedProvider;
pub use question::{QuestionPrompt, QuestionRequest};
pub use shuvarie_config::*;
pub use shuvarie_db::{ChannelSummary, MsgRole, SearchHit, SearchSource, StoredScroll};
pub use shuvarie_llm::{ChatMsg, ChatToolCall, ChatToolResult, Model, Role, TokenUsage};
pub use shuvarie_lsp::{DiagnosticInfo, DiagnosticSeverity, LspStatus, ServerStatus};
pub use shuvarie_mcp::{McpStatus, McpStatusState};
pub use skills::{Skill, SkillWarning, Skills};
pub use tools::todos::TodoState;
pub use transcript::{MessageMeta, ModelUsage, Transcript};
