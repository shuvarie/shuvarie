use std::time::Instant;

use ratatui::prelude::*;
use shuvarie_core::tool_record::{SubagentItem, ToolRecord};
use shuvarie_llm::FileChange;

use super::super::segment::{BLOCK_PADDING, BodyChunk, Segment};
use super::super::virtualizer::TurnEst;
use super::{
    Block, ReasoningBlock, ReasoningMessage, TextBlock, TextMessage, ToolBlock, ToolMessage,
};
use crate::tui::session::blocks::ChatEnv;
use crate::tui::{spinner, theme};

/// Where a subagent block stands: queued behind its batch's concurrency limit,
/// running, or finished one way or another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentStatus {
    /// Announced with the batch but no slot was free yet.
    Waiting,
    Running,
    Ok,
    Failed,
    Killed,
}

/// One subagent spawn on the main chat: a single borderless header row (like a
/// reasoning block) naming the spawn's title, with the subagent's own chat —
/// reasoning, text, tool calls — kept inside and shown in the right-hand
/// drawer when expanded (Ctrl+O, Enter on a focused block, or a click).
pub struct SubagentBlock {
    /// The brief the main agent wrote for the subagent, rendered at the top of
    /// the drawer.
    instruction: TextBlock,
    /// The short title the main agent gave the spawn, shown on the header row
    /// and the drawer's border. Falls back to the instruction's first line when
    /// the model left the title out (or the record predates it).
    title: String,
    /// The id of the main agent's call that spawned this subagent: every inner
    /// activity item carries it as its parent.
    call_id: String,
    status: SubagentStatus,
    started_at: Option<Instant>,
    duration_ms: u64,
    /// The subagent's own inner chat: reasoning, text, and tool blocks, in
    /// the order they streamed.
    chat: Vec<Block>,
    /// Bumped whenever the inner chat or the header state changes.
    rev: u64,
}

/// Messages routed into a subagent block's inner chat.
pub enum SubagentMessage {
    /// A queued spawn's turn came: it is running now.
    Run,
    /// A fragment of the subagent's reply text.
    Text(String),
    /// A fragment of the subagent's reasoning.
    Reasoning(String),
    /// One of the subagent's tool calls started.
    ToolStarted {
        name: String,
        args: String,
        call_id: Option<String>,
        waiting: bool,
    },
    /// A queued inner call's turn came.
    ToolRunning {
        name: String,
        call_id: Option<String>,
    },
    /// One of the subagent's tool calls returned.
    ToolFinished {
        name: String,
        ok: bool,
        output: String,
        stderr: String,
        file_change: Option<FileChange>,
        duration_ms: u64,
        call_id: Option<String>,
    },
    /// A live output chunk for one of the subagent's shell calls.
    ToolOutput {
        tool: String,
        call_id: Option<String>,
        stdout: String,
        stderr: String,
    },
    /// A file change one of the subagent's still-running tools made: its diff
    /// shows while the call may still wait on the language server.
    ToolFileChange {
        tool: String,
        call_id: Option<String>,
        file_change: FileChange,
    },
    /// One of the subagent's running tools is blocked waiting on something
    /// external: its block shows what it is waiting for until it finishes.
    ToolWaiting {
        tool: String,
        call_id: Option<String>,
        waiting_for: String,
    },
    /// The spawn answered: `ok` with the report as the main agent's tool
    /// result.
    Finish { ok: bool, duration_ms: u64 },
    /// The turn was cut while the spawn was still in flight.
    Kill,
}

impl SubagentBlock {
    /// A spawn that just opened: running, or queued behind its batch.
    pub fn new(
        instruction: impl Into<String>,
        title: impl Into<String>,
        call_id: String,
        queued: bool,
    ) -> Self {
        let instruction = instruction.into();
        let title = header_title(&title.into(), &instruction);
        Self {
            instruction: TextBlock::new(instruction),
            title,
            call_id,
            status: if queued {
                SubagentStatus::Waiting
            } else {
                SubagentStatus::Running
            },
            started_at: (!queued).then(Instant::now),
            duration_ms: 0,
            chat: Vec::new(),
            rev: 0,
        }
    }

    /// A spawn rebuilt from storage: its status, duration, and inner chat
    /// from the persisted transcript.
    pub fn from_record(record: &ToolRecord) -> Self {
        let args = serde_json::from_str::<serde_json::Value>(&record.args_json).ok();
        let str_arg = |key: &str| {
            args.as_ref()
                .and_then(|args| args.get(key))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let instruction = str_arg("instruction").unwrap_or_else(|| record.args_json.clone());
        let title = header_title(&str_arg("title").unwrap_or_default(), &instruction);
        let status = if record.killed {
            SubagentStatus::Killed
        } else if record.ok {
            SubagentStatus::Ok
        } else {
            SubagentStatus::Failed
        };
        let chat = inner_blocks(&record.transcript);
        Self {
            instruction: TextBlock::new(instruction),
            title,
            call_id: String::new(),
            status,
            started_at: None,
            duration_ms: record.duration_ms,
            chat,
            rev: 0,
        }
    }

    /// The id of the main agent call that spawned this subagent.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// The short label the spawn shows on the main chat and the drawer's
    /// border: its title, or the instruction's first line when it has none.
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn status(&self) -> SubagentStatus {
        self.status
    }

    /// Whether the spawn is still in flight — running or queued.
    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            SubagentStatus::Running | SubagentStatus::Waiting
        )
    }

    /// Whether the spawn is executing now (its header animates).
    pub fn is_running(&self) -> bool {
        self.status == SubagentStatus::Running
    }

    /// How many inner blocks the subagent's chat holds (tests).
    #[cfg(test)]
    pub fn inner_len(&self) -> usize {
        self.chat.len()
    }

    pub fn update(&mut self, msg: SubagentMessage) -> bool {
        match msg {
            SubagentMessage::Run => {
                if self.status != SubagentStatus::Waiting {
                    return false;
                }
                self.status = SubagentStatus::Running;
                self.started_at = Some(Instant::now());
                self.rev += 1;
                true
            }
            SubagentMessage::Text(text) => {
                self.finish_thinking();
                let appends = matches!(self.chat.last(), Some(Block::Text(_)));
                if appends {
                    if let Some(block) = self.chat.last_mut() {
                        block.update(super::BlockMessage::Text(TextMessage::Append(text)));
                    }
                } else {
                    self.chat.push(Block::Text(TextBlock::new(text)));
                }
                self.rev += 1;
                true
            }
            SubagentMessage::Reasoning(text) => {
                if matches!(self.chat.last(), Some(Block::Reasoning(_))) {
                    if let Some(block) = self.chat.last_mut() {
                        block.update(super::BlockMessage::Reasoning(ReasoningMessage::Append(
                            text,
                        )));
                    }
                } else {
                    // The drawer has no per-block controls, so the subagent's
                    // reasoning renders open there: a collapsed "Thought 1.2s"
                    // row would hide what the drawer exists to show.
                    let mut block = ReasoningBlock::new(text);
                    block.set_expanded(true);
                    self.chat.push(Block::Reasoning(block));
                }
                self.rev += 1;
                true
            }
            SubagentMessage::ToolStarted {
                name,
                args,
                call_id,
                waiting,
            } => {
                self.finish_thinking();
                let block = ToolBlock::new(name, args, call_id);
                let block = if waiting { block.queued() } else { block };
                self.chat.push(Block::Tool(Box::new(block)));
                self.rev += 1;
                true
            }
            SubagentMessage::ToolRunning { name, call_id } => {
                let applied = with_inner_tool(&mut self.chat, &name, call_id.as_deref(), |block| {
                    block.update(ToolMessage::Run)
                });
                if applied {
                    self.rev += 1;
                }
                applied
            }
            SubagentMessage::ToolFinished {
                name,
                ok,
                output,
                stderr,
                file_change,
                duration_ms,
                call_id,
            } => {
                let applied = with_inner_tool(&mut self.chat, &name, call_id.as_deref(), |block| {
                    block.update(ToolMessage::Finish {
                        ok,
                        output,
                        stderr,
                        file_change,
                        duration_ms,
                    })
                });
                if applied {
                    self.rev += 1;
                }
                applied
            }
            SubagentMessage::ToolOutput {
                tool,
                call_id,
                stdout,
                stderr,
            } => {
                let applied = with_inner_tool(&mut self.chat, &tool, call_id.as_deref(), |block| {
                    block.update(ToolMessage::Output { stdout, stderr })
                });
                if applied {
                    self.rev += 1;
                }
                applied
            }
            SubagentMessage::ToolFileChange {
                tool,
                call_id,
                file_change,
            } => {
                let applied = with_inner_tool(&mut self.chat, &tool, call_id.as_deref(), |block| {
                    block.update(ToolMessage::FileChange(file_change))
                });
                if applied {
                    self.rev += 1;
                }
                applied
            }
            SubagentMessage::ToolWaiting {
                tool,
                call_id,
                waiting_for,
            } => {
                let applied = with_inner_tool(&mut self.chat, &tool, call_id.as_deref(), |block| {
                    block.update(ToolMessage::Waiting(waiting_for))
                });
                if applied {
                    self.rev += 1;
                }
                applied
            }
            SubagentMessage::Finish { ok, duration_ms } => {
                if !self.is_active() {
                    return false;
                }
                self.status = if ok {
                    SubagentStatus::Ok
                } else {
                    SubagentStatus::Failed
                };
                self.duration_ms = duration_ms;
                self.started_at = None;
                self.finish_thinking();
                self.kill_running_tools();
                self.rev += 1;
                true
            }
            SubagentMessage::Kill => {
                if !self.is_active() {
                    return false;
                }
                self.status = SubagentStatus::Killed;
                self.duration_ms = self
                    .started_at
                    .take()
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(self.duration_ms);
                self.finish_thinking();
                self.kill_running_tools();
                self.rev += 1;
                true
            }
        }
    }

    fn finish_thinking(&mut self) {
        for block in self.chat.iter_mut() {
            if matches!(block, Block::Reasoning(_)) {
                block.update(super::BlockMessage::Reasoning(ReasoningMessage::Finish));
            }
        }
    }

    /// Stop any inner tool spinners: the spawn is over, so nothing of its own
    /// is still running.
    fn kill_running_tools(&mut self) {
        for block in self.chat.iter_mut() {
            if block.tool_is_active() {
                block.update(super::BlockMessage::Tool(ToolMessage::Kill));
            }
        }
    }

    /// One padded header row: the diamond spinner (or its finished glyph), the
    /// `subagent` label, the instruction's first line, and the timing. No
    /// background — it reads like a reasoning block.
    pub(super) fn view(&self, width: u16) -> Vec<Segment> {
        let inner_w = width.saturating_sub(2 * BLOCK_PADDING.0).max(1) as usize;
        let glyph = match self.status {
            SubagentStatus::Waiting => spinner::queued(),
            SubagentStatus::Running => spinner::subagent_spinner(),
            SubagentStatus::Ok => Span::raw("◆").fg(theme::accent()).bold(),
            SubagentStatus::Failed => Span::raw("◆").fg(theme::error()).bold(),
            SubagentStatus::Killed => Span::raw("◆").fg(theme::warning()).bold(),
        };
        let mut spans: Vec<Span<'static>> = vec![glyph, Span::raw(" ")];
        spans.push(
            Span::raw("subagent".to_string())
                .fg(theme::text_muted())
                .italic(),
        );
        // The preview takes what is left after the label and the timing tail.
        let tail = match self.status {
            SubagentStatus::Running | SubagentStatus::Waiting => {
                let ms = self
                    .started_at
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(self.duration_ms);
                format!(" {}", format_duration(ms))
            }
            _ => format!(" {} ▸", format_duration(self.duration_ms)),
        };
        let used = 2 + "subagent".len() + tail.len();
        let avail = inner_w.saturating_sub(used);
        if avail > 0 && !self.title.is_empty() {
            let preview = shuvarie_types::text::truncate_display(&self.title, avail);
            spans.push(Span::raw(format!(" {preview}")).fg(theme::text_muted()));
        }
        spans.push(Span::raw(tail).fg(theme::text_muted()).italic());
        vec![Segment {
            chunks: vec![BodyChunk::fixed(vec![Line::from(spans)])],
            bg: None,
            padding: (0, BLOCK_PADDING.1),
            hit: None,
            media_hits: Vec::new(),
            trim: true,
        }]
    }

    /// The drawer's body: the instruction the main agent wrote, then the
    /// subagent's own chat (reasoning, text, tool calls), as ordinary chat
    /// segments.
    pub fn view_drawer(&self, width: u16, env: &ChatEnv) -> Vec<Segment> {
        let mut segments = self.instruction.view(width);
        for block in &self.chat {
            segments.extend(block.view(width, env));
        }
        segments
    }

    pub(super) fn est(&self) -> TurnEst {
        TurnEst {
            deco_rows: 1 + 2 * u32::from(BLOCK_PADDING.1),
            ..TurnEst::default()
        }
    }
}

/// Rebuild a subagent's inner blocks from its persisted transcript.
fn inner_blocks(items: &[SubagentItem]) -> Vec<Block> {
    let mut chat = Vec::new();
    for item in items {
        match item {
            SubagentItem::Text { text } => {
                if let Some(Block::Text(block)) = chat.last_mut() {
                    block.update(TextMessage::Append(text.clone()));
                } else if !text.is_empty() {
                    chat.push(Block::Text(TextBlock::new(text.clone())));
                }
            }
            SubagentItem::Reasoning { text, duration_ms } => {
                let mut block = ReasoningBlock::finished(text.clone(), *duration_ms);
                block.set_expanded(true);
                chat.push(Block::Reasoning(block));
            }
            SubagentItem::Tool {
                name,
                args_json,
                output,
                stderr,
                ok,
                killed,
                duration_ms,
                file_change,
            } => {
                let mut block = ToolBlock::new(name.clone(), args_json.clone(), None);
                block.update(ToolMessage::Finish {
                    ok: *ok,
                    output: output.clone(),
                    stderr: stderr.clone(),
                    file_change: file_change.clone(),
                    duration_ms: *duration_ms,
                });
                if *killed {
                    block.mark_killed();
                }
                chat.push(Block::Tool(Box::new(block)));
            }
        }
    }
    chat
}

/// Apply a tool update to the active inner block that matches: by call id when
/// the event carried one (never falling back to a sibling), else by name among
/// blocks that have no call id of their own.
fn with_inner_tool(
    chat: &mut [Block],
    name: &str,
    call_id: Option<&str>,
    apply: impl FnOnce(&mut ToolBlock) -> bool,
) -> bool {
    let find = |blocks: &mut [Block]| -> Option<usize> {
        if let Some(id) = call_id.filter(|id| !id.is_empty()) {
            return blocks.iter().rposition(
                |block| matches!(block, Block::Tool(t) if t.is_active() && t.call_id() == Some(id)),
            );
        }
        // Prefer a running call over one still queued for a slot.
        blocks
            .iter()
            .rposition(|block| {
                matches!(block, Block::Tool(t) if t.is_running() && t.call_id().is_none() && t.matches(name, None))
            })
            .or_else(|| {
                blocks
                    .iter()
                    .rposition(|block| {
                        matches!(block, Block::Tool(t) if t.is_active() && t.call_id().is_none() && t.matches(name, None))
                    })
            })
    };
    let Some(index) = find(chat) else {
        return false;
    };
    match chat.get_mut(index) {
        Some(Block::Tool(block)) => apply(block),
        _ => false,
    }
}

/// The title the header row shows: the spawn's own title collapsed to one
/// line, or the instruction's first line when the model left the title out.
fn header_title(title: &str, instruction: &str) -> String {
    let flat = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        first_line(instruction)
    } else {
        flat
    }
}

/// The instruction's first non-empty line, collapsed and trimmed for the
/// header fallback.
fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The duration format the header shows: seconds with one decimal below a
/// minute, `Xm YYs` past it (the same as a thinking block).
fn format_duration(ms: u64) -> String {
    super::format_duration_ms(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::session::media::shared_test_store;

    fn env() -> ChatEnv<'static> {
        ChatEnv {
            lsp_diagnostics: &DIAGS,
            rev: 0,
            media: shared_test_store(),
        }
    }

    static DIAGS: std::collections::BTreeMap<String, Vec<shuvarie_core::DiagnosticInfo>> =
        std::collections::BTreeMap::new();

    /// The painted rows of one segment, right-trimmed.
    fn rows(seg: &Segment, width: u16) -> Vec<String> {
        let h = seg.measure(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, h as u16));
        seg.paint(buf.area, 0, 0, h, width, &mut buf);
        (0..h)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y as u16)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn drawer_text(block: &SubagentBlock, width: u16) -> String {
        let env = env();
        block
            .view_drawer(width, &env)
            .iter()
            .map(|seg| rows(seg, width).join("\n"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The main-chat block is one borderless row: a diamond spinner while it
    /// runs, the spawn's title, and no background — like a thinking block.
    #[test]
    fn header_is_one_borderless_row_with_a_diamond_spinner() {
        let block = SubagentBlock::new(
            "map the parser, then report",
            "Map the parser",
            "call-1".into(),
            false,
        );
        let segments = block.view(80);
        assert_eq!(segments.len(), 1);
        assert!(
            segments[0].bg.is_none(),
            "no background like a reasoning block"
        );
        let rows = rows(&segments[0], 80);
        // Padding row, the one header row, padding row.
        assert_eq!(rows.len(), 3);
        let header = &rows[1];
        assert!(header.contains("subagent"), "header: {header}");
        assert!(
            header.contains("Map the parser"),
            "the title stands in for the instruction: {header}"
        );
        assert!(
            !header.contains("map the parser, then report"),
            "the instruction itself stays in the drawer: {header}"
        );
        assert!(
            ["◇", "◈", "◆"].iter().any(|d| header.starts_with(d)),
            "diamond spinner leads the header: {header:?}"
        );
        assert_eq!(block.est().deco_rows, 1 + 2 * u32::from(BLOCK_PADDING.1));
    }

    /// A spawn without a title (an older record, or a model that left it out)
    /// falls back to the instruction's first line for its row.
    #[test]
    fn header_falls_back_to_the_instructions_first_line() {
        let block = SubagentBlock::new(
            "  find the config loader\n\nand report the flags ",
            "  ",
            "call-1".into(),
            false,
        );
        assert_eq!(block.title(), "find the config loader");
    }

    /// A queued spawn holds the still hollow diamond; its promotion starts the
    /// spinning diamond.
    #[test]
    fn queued_spawn_holds_the_hollow_diamond_until_promoted() {
        let mut block = SubagentBlock::new("look around", "Look around", "call-1".into(), true);
        assert_eq!(block.status(), SubagentStatus::Waiting);
        assert!(!block.is_running());
        let queued_header = {
            let seg = &block.view(80)[0];
            let r = rows(seg, 80);
            r[1].clone()
        };
        assert!(queued_header.starts_with('◇'), "{queued_header}");
        assert!(!queued_header.contains('▸'), "no expand arrow while queued");
        assert!(block.update(SubagentMessage::Run));
        assert!(block.is_running());
        assert!(!block.update(SubagentMessage::Run), "promotion is one-way");
    }

    /// Finishing swaps the spinner for the static diamond, stamps the
    /// duration, and marks the outcome.
    #[test]
    fn finished_header_shows_diamond_duration_and_outcome() {
        let mut ok = SubagentBlock::new("look around", "Look around", "call-1".into(), false);
        ok.update(SubagentMessage::Finish {
            ok: true,
            duration_ms: 12_400,
        });
        assert_eq!(ok.status(), SubagentStatus::Ok);
        let seg = ok.view(80);
        let r = rows(&seg[0], 80);
        assert!(r[1].starts_with('◆'), "{:?}", r[1]);
        assert!(r[1].contains("12.4s"), "{:?}", r[1]);
        assert!(r[1].contains('▸'), "opens the drawer: {:?}", r[1]);

        let mut failed = SubagentBlock::new("look around", "Look around", "call-2".into(), false);
        failed.update(SubagentMessage::Finish {
            ok: false,
            duration_ms: 500,
        });
        assert_eq!(failed.status(), SubagentStatus::Failed);
        assert!(
            !failed.update(SubagentMessage::Kill),
            "a finished spawn stays finished"
        );
        let mut killed = SubagentBlock::new("look around", "Look around", "call-3".into(), false);
        killed.update(SubagentMessage::Kill);
        assert_eq!(killed.status(), SubagentStatus::Killed);
        assert!(!killed.update(SubagentMessage::Finish {
            ok: true,
            duration_ms: 1
        }));
    }

    /// The drawer body holds the brief the main agent wrote, then the
    /// subagent's own text, reasoning and tool calls interleaved in order.
    #[test]
    fn drawer_shows_the_instruction_and_the_inner_chat() {
        let mut block = SubagentBlock::new(
            "FIND the bug in parser.rs",
            "Find the bug",
            "call-1".into(),
            false,
        );
        block.update(SubagentMessage::Reasoning("thinking it over".into()));
        block.update(SubagentMessage::Text("looking now".into()));
        block.update(SubagentMessage::ToolStarted {
            name: "grep".into(),
            args: r#"{"pattern":"bug"}"#.into(),
            call_id: Some("t1".into()),
            waiting: false,
        });
        block.update(SubagentMessage::ToolFinished {
            name: "grep".into(),
            ok: true,
            output: "parser.rs:12: bug".into(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 8,
            call_id: Some("t1".into()),
        });
        block.update(SubagentMessage::Text("found it at line 12".into()));
        block.update(SubagentMessage::Finish {
            ok: true,
            duration_ms: 3_000,
        });
        let text = drawer_text(&block, 70);
        let instruction = text.find("FIND the bug").expect("instruction");
        let thinking = text.find("thinking it over").expect("reasoning");
        let before = text.find("looking now").expect("first text");
        let tool = text.find("grep").expect("tool header");
        let output = text.find("parser.rs:12: bug").expect("tool output");
        let after = text.find("found it at line 12").expect("second text");
        assert!(
            instruction < thinking
                && thinking < before
                && before < tool
                && tool < output
                && output < after,
            "the drawer reads instruction → reasoning → text → tool → text:\n{text}"
        );
    }

    /// Finishing the spawn stops any inner spinner: nothing of its own can
    /// still be running.
    #[test]
    fn finishing_kills_running_inner_tools() {
        let mut block = SubagentBlock::new("run it", "Run it", "call-1".into(), false);
        block.update(SubagentMessage::ToolStarted {
            name: "run_shell".into(),
            args: r#"{"command":"cargo test"}"#.into(),
            call_id: Some("t1".into()),
            waiting: false,
        });
        block.update(SubagentMessage::Finish {
            ok: true,
            duration_ms: 10,
        });
        let inner = &block.chat[0];
        assert!(!inner.tool_is_active(), "the inner tool stopped animating");
        let drawn = drawer_text(&block, 70);
        assert!(drawn.contains("killed"), "killed label visible: {drawn}");
    }

    /// A reloaded block rebuilds status, duration, the instruction, and the
    /// whole inner chat from the persisted record.
    #[test]
    fn from_record_rebuilds_the_block_and_its_chat() {
        let record = ToolRecord {
            name: "subagent".into(),
            args_json: serde_json::json!({
                "title": "Map the repo",
                "instruction": "map the repo",
            })
            .to_string(),
            output: "summary".into(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 3,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 7_000,
            transcript: vec![
                SubagentItem::Reasoning {
                    text: "plan first".into(),
                    duration_ms: 400,
                },
                SubagentItem::Tool {
                    name: "read_file".into(),
                    args_json: r#"{"path":"a.rs"}"#.into(),
                    output: "fn main() {}".into(),
                    stderr: String::new(),
                    ok: true,
                    killed: false,
                    duration_ms: 20,
                    file_change: None,
                },
                SubagentItem::Text {
                    text: "the repo maps to a few crates".into(),
                },
            ],
        };
        let block = SubagentBlock::from_record(&record);
        assert_eq!(block.status(), SubagentStatus::Ok);
        assert_eq!(block.title(), "Map the repo");
        assert_eq!(block.inner_len(), 3, "reasoning + tool + text");
        let text = drawer_text(&block, 70);
        assert!(text.contains("map the repo"), "{text}");
        assert!(text.contains("plan first"), "{text}");
        assert!(text.contains("read_file"), "{text}");
        assert!(text.contains("the repo maps to a few crates"), "{text}");
        let segments = block.view(80);
        let header = rows(&segments[0], 80)[1].clone();
        assert!(header.starts_with('◆'), "{header}");
        assert!(header.contains("7.0s"), "{header}");

        // A cut-off spawn reloads killed.
        let mut killed_record = record.clone();
        killed_record.killed = true;
        let killed = SubagentBlock::from_record(&killed_record);
        assert_eq!(killed.status(), SubagentStatus::Killed);
        assert!(!killed.is_active());
    }

    /// A record written before `title` existed reloads with the instruction's
    /// first line standing in for it.
    #[test]
    fn from_record_without_a_title_falls_back_to_the_instruction() {
        let record = ToolRecord {
            name: "subagent".into(),
            args_json: serde_json::json!({ "instruction": "map the repo\nin detail" }).to_string(),
            output: "summary".into(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 3,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 1_000,
            transcript: Vec::new(),
        };
        let block = SubagentBlock::from_record(&record);
        assert_eq!(block.title(), "map the repo");
    }
}
