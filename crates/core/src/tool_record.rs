use serde::{Deserialize, Serialize};
use shuvarie_db::StoredToolCall;
use shuvarie_llm::FileChange;

/// One item of a subagent's inner chat: the subagent's own text, reasoning,
/// and tool calls, in the order they happened. The drawer renders these, and
/// the `subagent` spawn's tool-call row persists them (JSON in the
/// `transcript` column) so the drawer still shows the conversation after a
/// reload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentItem {
    /// One run of the subagent's reply text.
    Text { text: String },
    /// One run of the subagent's reasoning.
    Reasoning {
        text: String,
        #[serde(default)]
        duration_ms: u64,
    },
    /// One tool call the subagent made: its arguments, result and diff. A call
    /// still running when the transcript is snapshotted stays `killed: true`.
    Tool {
        name: String,
        args_json: String,
        output: String,
        stderr: String,
        ok: bool,
        killed: bool,
        duration_ms: u64,
        #[serde(default)]
        file_change: Option<FileChange>,
    },
}

/// Serialize a subagent transcript for the `tool_calls.transcript` column.
pub fn encode_transcript(items: &[SubagentItem]) -> String {
    if items.is_empty() {
        return String::new();
    }
    serde_json::to_string(items).unwrap_or_default()
}

/// Parse a persisted transcript: an empty, blank or unreadable column yields
/// no items rather than failing the load.
pub fn parse_transcript(raw: &str) -> Vec<SubagentItem> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str(raw).unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct ToolRecord {
    pub name: String,
    pub args_json: String,
    pub output: String,
    pub stderr: String,
    pub ok: bool,
    /// The call never returned: it was cut off when its turn was interrupted.
    /// Persisted so a reload still shows the block (as killed, not failed).
    pub killed: bool,
    pub worker: Option<String>,
    pub message_id: u64,
    pub message_seq: u64,
    pub file_change: Option<FileChange>,
    pub original_content: Option<String>,
    pub new_content: Option<String>,
    pub duration_ms: u64,
    /// A `subagent` spawn's inner chat (empty for every other call).
    pub transcript: Vec<SubagentItem>,
}

impl ToolRecord {
    pub fn from_stored(tc: StoredToolCall) -> Self {
        let file_change = if tc.file_change_json.is_empty() {
            None
        } else {
            serde_json::from_str::<FileChange>(&tc.file_change_json).ok()
        };
        Self {
            name: tc.name,
            args_json: tc.args_json,
            output: tc.output,
            stderr: tc.stderr,
            ok: tc.ok,
            killed: tc.killed,
            worker: tc.worker,
            message_id: tc.message_id,
            message_seq: tc.seq,
            file_change,
            original_content: tc.original_content,
            new_content: tc.new_content,
            duration_ms: tc.duration_ms,
            transcript: parse_transcript(&tc.transcript),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_llm::{DiffLine, DiffLineKind};

    #[test]
    fn transcript_round_trips() {
        let items = vec![
            SubagentItem::Reasoning {
                text: "let me look".into(),
                duration_ms: 1200,
            },
            SubagentItem::Tool {
                name: "read_file".into(),
                args_json: r#"{"path":"a.rs"}"#.into(),
                output: "fn main() {}".into(),
                stderr: String::new(),
                ok: true,
                killed: false,
                duration_ms: 40,
                file_change: Some(FileChange::Edit {
                    path: "a.rs".into(),
                    diff: vec![DiffLine {
                        kind: DiffLineKind::Add,
                        old_line: None,
                        new_line: Some(1),
                        text: "x".into(),
                        edits: Vec::new(),
                    }],
                    original: "o".into(),
                    new: "n".into(),
                }),
            },
            SubagentItem::Text {
                text: "done".into(),
            },
        ];
        let raw = encode_transcript(&items);
        assert_eq!(parse_transcript(&raw), items);
    }

    #[test]
    fn empty_and_garbage_transcripts_parse_to_nothing() {
        assert!(encode_transcript(&[]).is_empty());
        assert!(parse_transcript("").is_empty());
        assert!(parse_transcript("  ").is_empty());
        assert!(parse_transcript("not json").is_empty());
        assert!(parse_transcript("[{\"kind\":\"bogus\"}]").is_empty());
    }
}
