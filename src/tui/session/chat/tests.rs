use super::*;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use shuvarie_core::tool_record::ToolRecord;

use crate::tui::session::blocks::ReasoningMessage;
use crate::tui::session::segment::{BLOCK_PADDING, TEXT_PADDING};
use crate::tui::session::virtualizer::render_turn_cache;

fn header_text(block: &Block) -> String {
    let Block::Reasoning(reasoning) = block else {
        panic!("not a reasoning block");
    };
    reasoning
        .view(80)
        .first()
        .and_then(|segment| segment.flattened().into_iter().next())
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.clone())
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn block_tags(blocks: &[Block]) -> Vec<&'static str> {
    blocks
        .iter()
        .map(|block| match block {
            Block::Reasoning(_) => "R",
            Block::Tool(_) => "T",
            Block::Text(_) => "X",
            Block::User(_) => "U",
            _ => "?",
        })
        .collect()
}

fn tool_record(seq: u64) -> ToolRecord {
    ToolRecord {
        name: "read_file".to_string(),
        args_json: "{}".to_string(),
        output: String::new(),
        stderr: String::new(),
        ok: true,
        killed: false,
        worker: None,
        message_id: 1,
        message_seq: seq,
        file_change: None,
        original_content: None,
        new_content: None,
        duration_ms: 0,
        transcript: Vec::new(),
    }
}

pub(in crate::tui::session) fn draw(
    chat: &Chat,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    draw_at(chat, Rect::new(0, 0, width, height))
}

fn draw_at(chat: &Chat, area: Rect) -> ratatui::buffer::Buffer {
    draw_focused_at(chat, area, None)
}

fn draw_focused_at(chat: &Chat, area: Rect, focused: Option<BlockAddr>) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(
        area.x.saturating_add(area.width),
        area.y.saturating_add(area.height),
    );
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| chat.view(frame, area, focused))
        .unwrap();
    terminal.backend().buffer().clone()
}

pub(in crate::tui::session) fn render_turn_lines(
    chat: &Chat,
    turn_idx: Option<usize>,
    width: u16,
) -> Option<String> {
    let diags = BTreeMap::new();
    let env = ChatEnv {
        lsp_diagnostics: &diags,
        rev: 0,
        media: &chat.media,
    };
    let cache = match turn_idx {
        Some(idx) => {
            let turns = chat.turns.borrow();
            let slot = turns.get(idx)?;
            render_turn_cache(
                slot,
                idx,
                TurnFlags {
                    in_flight: false,
                    interrupted_marker: false,
                },
                width,
                &env,
                0,
            )?
        }
        None => {
            let turn = chat.in_flight.borrow();
            let turn = turn.as_ref()?;
            render_turn_cache(
                turn,
                chat.turns.borrow().len(),
                TurnFlags {
                    in_flight: true,
                    interrupted_marker: false,
                },
                width,
                &env,
                0,
            )?
        }
    };
    Some(
        cache
            .segs
            .iter()
            .flat_map(|seg| {
                seg.segment
                    .flattened()
                    .iter()
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.clone())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[test]
fn tool_only_note_renders_only_after_turn_ends() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::ReasoningReceived {
        content: "hmm".into(),
    });
    let thinking = render_turn_lines(&chat, None, 80).unwrap();
    assert!(thinking.contains("Thinking..."));
    assert!(
        !thinking.contains("(Working...)"),
        "no working placeholder while thinking"
    );

    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    let tool_only = render_turn_lines(&chat, None, 80).unwrap();
    assert!(
        !tool_only.contains("(Working...)"),
        "no working placeholder during the turn"
    );
    assert!(
        !tool_only.contains("tool output only"),
        "the tool-only note waits for the turn to end"
    );

    chat.update(ChatMessage::StreamDone);
    let done = render_turn_lines(&chat, Some(0), 80).unwrap();
    assert!(done.contains("(tool output only — no text reply)"));
}

#[test]
fn thinking_header_shows_spinner_then_thought() {
    let block = ReasoningBlock::new("hmm");
    let thinking = header_text(&Block::Reasoning(block));
    assert!(thinking.contains("Thinking..."), "header: {thinking}");
    assert!(!thinking.contains("Thought"));

    let mut block = ReasoningBlock::new("hmm");
    assert!(block.update(ReasoningMessage::Finish));
    let done = header_text(&Block::Reasoning(block));
    assert!(done.contains("Thought"), "header: {done}");

    let done = header_text(&Block::Reasoning(ReasoningBlock::finished("hmm", 0)));
    assert!(done.contains("Thought"), "reloaded header: {done}");

    let done = header_text(&Block::Reasoning(ReasoningBlock::finished("hmm", 10_300)));
    assert!(done.contains("Thought 10.3s"), "reloaded header: {done}");
}

#[test]
fn text_and_tools_finish_thinking() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::ReasoningReceived {
        content: "first".into(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "answer".into(),
    });
    let inspect = |chat: &Chat| {
        let in_flight = chat.in_flight.borrow();
        let blocks = in_flight.as_ref().unwrap().blocks.as_deref().unwrap();
        let headers: Vec<String> = blocks
            .iter()
            .filter(|block| matches!(block, Block::Reasoning(_)))
            .map(header_text)
            .collect();
        (block_tags(blocks), headers)
    };
    let (tags, headers) = inspect(&chat);
    assert_eq!(tags, vec!["R", "X"]);
    assert!(headers[0].contains("Thought"));

    chat.update(ChatMessage::ReasoningReceived {
        content: "more".into(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ReasoningReceived {
        content: "again".into(),
    });
    let (tags, headers) = inspect(&chat);
    assert_eq!(tags, vec!["R", "X", "R", "T", "R"]);
    assert!(headers[0].contains("Thought"));
    assert!(headers[1].contains("Thought"));
    assert!(headers[2].contains("Thinking..."));
}

fn media_png(width: u32, height: u32) -> Vec<u8> {
    use image::ImageEncoder;
    let img = image::ImageBuffer::from_fn(width, height, |x, y| {
        image::Rgb([(x * 4) as u8, (y * 4) as u8, 80])
    });
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(std::io::Cursor::new(&mut out))
        .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

fn image_attachment(sha: &str) -> shuvarie_llm::Attachment {
    shuvarie_llm::Attachment {
        kind: shuvarie_llm::AttachmentKind::Image,
        name: "shot.png".into(),
        media_type: "image/png".into(),
        size: 4096,
        sha256: sha.into(),
    }
}

#[test]
fn turn_with_attachments_requests_then_paints_media() {
    let mut chat = Chat::new();
    let attachment = image_attachment("sha_media");
    let mut turn = TurnData::new(Role::User);
    let mut blocks = vec![Block::User(UserPrompt::new("see this"))];
    if let Some(media_block) = MediaBlock::new(vec![attachment.clone()]) {
        blocks.push(Block::Media(Box::new(media_block)));
    }
    turn.set_blocks(blocks, false);
    chat.turns.borrow_mut().push(turn);
    chat.request_media(std::iter::once("sha_media"));

    assert_eq!(
        chat.take_media_requests(),
        vec!["sha_media".to_string()],
        "the unloaded image is requested"
    );
    assert_eq!(
        chat.take_media_requests(),
        Vec::<String>::new(),
        "draining empties the queue"
    );

    let unloaded = render_turn_lines(&chat, Some(0), 60).unwrap();
    assert!(
        unloaded.contains("shot.png") && unloaded.contains("not loaded"),
        "the unloaded chip shows: {unloaded:?}"
    );
    let unloaded_rows = unloaded.lines().count();

    chat.update(ChatMessage::MediaArrived {
        items: vec![(
            "sha_media".into(),
            Some(MediaBytes(media_png(48, 24).into())),
        )],
    });
    // The between-frames executor pass fills the entry paint reads; the
    // helper renders at width 60 without view(), so the key is set here.
    chat.width.set(60);
    chat.ensure_media_renders();
    let loaded = render_turn_lines(&chat, Some(0), 60).unwrap();
    assert!(
        loaded.lines().count() > unloaded_rows,
        "the real image adds rows over the chip"
    );
    assert!(
        !loaded.contains("not loaded"),
        "the chip is gone: {loaded:?}"
    );
}

#[test]
fn begin_user_turn_carries_attachments_into_blocks() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "describe".into(),
        attachments: vec![
            image_attachment("sha_img"),
            shuvarie_llm::Attachment {
                kind: shuvarie_llm::AttachmentKind::Document,
                name: "plan.csv".into(),
                media_type: "text/csv".into(),
                size: 99,
                sha256: "sha_doc".into(),
            },
        ],
    });
    let requests = chat.take_media_requests();
    assert_eq!(
        requests,
        vec!["sha_img".to_string()],
        "only images request media"
    );
    let lines = render_turn_lines(&chat, Some(0), 60).unwrap();
    assert!(
        lines.contains("plan.csv"),
        "document chip renders: {lines:?}"
    );
    assert!(
        lines.contains("shot.png"),
        "the image slot renders (unloaded chip): {lines:?}"
    );
}

#[test]
fn lazy_user_est_folds_attachment_rows() {
    let mut session = shuvarie_core::Session::new();
    session.push_user_with(
        "describe",
        vec![image_attachment("a"), image_attachment("b")],
    );
    let ests = build_turn_ests(&session, false);
    assert_eq!(ests.len(), 1);
    let plain = TurnEst::default();
    assert!(
        ests[0].height(80) >= plain.height(80) + 4,
        "two images est as two chip rows + strip padding"
    );
}

#[test]
fn commit_done_keeps_running_subagent_and_its_inner_tool() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::SubagentStarted {
        instruction: "find it".into(),
        call_id: Some("w1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({"path": "x"}),
        parent: Some("w1".into()),
        call_id: Some("t1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::StreamDone);
    assert!(chat.in_flight.borrow().is_none());
    let turns = chat.turns.borrow();
    let blocks = turns.last().unwrap().blocks.as_deref().unwrap();
    assert_eq!(blocks.len(), 1, "the subagent is the one main-chat block");
    let Block::Subagent(subagent) = &blocks[0] else {
        panic!("expected a subagent block");
    };
    assert!(subagent.is_running(), "the spawn is still running");
    assert_eq!(subagent.inner_len(), 1, "its inner tool is in its own chat");
}

#[test]
fn late_tool_started_reopens_in_flight_turn() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::StreamDone);
    assert!(chat.in_flight.borrow().is_none());
    chat.update(ChatMessage::ToolStarted {
        name: "grep".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    assert!(
        chat.in_flight.borrow().is_some(),
        "a late ToolStarted re-created an in-flight turn after commit"
    );
}

#[test]
fn late_tool_finished_finishes_committed_block() {
    // A straggler drained after `StreamDone`: the running block lives in
    // the committed turn and must still be finished there.
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::SubagentStarted {
        instruction: "find it".into(),
        call_id: Some("w1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({"path": "x"}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::StreamDone);
    assert!(chat.has_running_tool_blocks());

    let turns = chat.turns.borrow();
    let rev_before = turns.last().unwrap().rev;
    drop(turns);

    chat.update(ChatMessage::ToolFinished {
        name: "read_file".into(),
        ok: true,
        output: "contents".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 120,
        call_id: None,
    });
    assert!(
        chat.has_running_tool_blocks(),
        "the subagent call itself is still running"
    );
    let turns = chat.turns.borrow();
    let turn = turns.last().unwrap();
    assert!(
        turn.rev > rev_before,
        "committed turn cache must rebuild after a late finish"
    );
    let blocks = turn.blocks.as_deref().unwrap();
    let Block::Tool(tool) = blocks.last().unwrap() else {
        panic!("expected tool block")
    };
    assert!(!tool.is_running());
    assert!(matches!(&blocks[0], Block::Subagent(s) if s.is_running()));
}

#[test]
fn running_committed_block_keeps_wake_armed() {
    // The render loop's spinner wake comes from `has_running_tool_blocks`
    // when `busy` is false, so a committed straggler keeps animating.
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "grep".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    assert!(chat.has_running_tool_blocks());
    chat.update(ChatMessage::StreamDone);
    assert!(chat.has_running_tool_blocks(), "straggler stays armed");
    chat.update(ChatMessage::ToolFinished {
        name: "grep".into(),
        ok: true,
        output: "out".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 5,
        call_id: None,
    });
    assert!(!chat.has_running_tool_blocks());
    chat.update(ChatMessage::ToolFinished {
        name: "grep".into(),
        ok: true,
        output: "out".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 5,
        call_id: None,
    });
    assert!(!chat.has_running_tool_blocks(), "stale finish is a no-op");
}

/// rig announces a whole batch's calls at once but only starts as many as the
/// scene's concurrency allows: the rest open waiting (a still `◇` in place of
/// the spinner) and take the spinner up when a slot frees.
#[test]
fn a_queued_call_leaves_waiting_when_its_turn_comes() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    for (call_id, waiting) in [("c1", false), ("c2", true)] {
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({ "path": call_id }),
            parent: None,
            call_id: Some(call_id.into()),
            waiting,
        });
    }

    let lines = render_turn_lines(&chat, None, 80).unwrap();
    assert_eq!(
        lines.matches('◇').count(),
        1,
        "only the queued call waits: {lines}"
    );
    assert!(
        chat.has_running_tool_blocks(),
        "the call that runs still animates"
    );

    // The batch's first call settles and the queued one takes its slot.
    chat.update(ChatMessage::ToolFinished {
        name: "read_file".into(),
        ok: true,
        output: "one".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 40,
        call_id: Some("c1".into()),
    });
    chat.update(ChatMessage::ToolRunning {
        name: "read_file".into(),
        parent: None,
        call_id: Some("c2".into()),
    });
    let lines = render_turn_lines(&chat, None, 80).unwrap();
    assert!(!lines.contains('◇'), "the promoted call spins: {lines}");
}

/// A queued call animates nothing, so it arms no render-loop wake — but the
/// promotion that starts it (a straggler can land after the turn commits) must
/// take the spinner up and rebuild the committed turn's cache.
#[test]
fn a_late_promotion_rebuilds_the_committed_turn() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::SubagentStarted {
        instruction: "map it".into(),
        call_id: Some("w1".into()),
        waiting: true,
    });
    chat.update(ChatMessage::StreamDone);
    assert!(
        !chat.has_running_tool_blocks(),
        "a queued block does not animate"
    );
    let rev_before = chat.turns.borrow().last().unwrap().rev;

    chat.update(ChatMessage::ToolRunning {
        name: shuvarie_llm::SUBAGENT_TOOL_NAME.into(),
        parent: None,
        call_id: Some("w1".into()),
    });
    assert!(
        chat.has_running_tool_blocks(),
        "the promoted call animates now"
    );
    let turns = chat.turns.borrow();
    let turn = turns.last().unwrap();
    assert!(
        turn.rev > rev_before,
        "committed turn cache must rebuild for the new spinner slot"
    );
    let blocks = turn.blocks.as_deref().unwrap();
    let Block::Subagent(subagent) = blocks.last().unwrap() else {
        panic!("expected subagent block")
    };
    assert!(subagent.is_running());
}

#[test]
fn batched_same_tool_finishes_land_on_their_own_blocks() {
    // A model can batch several calls of one tool in a single response:
    // rig streams every call's start before any result, so the blocks open
    // together (all running when the batch allows that concurrency). Each
    // finish must land on the block of its own call id — matching by name
    // alone reverses the outputs onto the sibling blocks (the first block
    // would show the newest list).
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "todo".into(),
        args: serde_json::json!({ "op": "add", "text": "first" }),
        parent: None,
        call_id: Some("call-1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolStarted {
        name: "todo".into(),
        args: serde_json::json!({ "op": "add", "text": "second" }),
        parent: None,
        call_id: Some("call-2".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "todo".into(),
        ok: true,
        output: "Todos (0/1 done)\n  #1 [ ] first".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 1,
        call_id: Some("call-1".into()),
    });
    chat.update(ChatMessage::ToolFinished {
        name: "todo".into(),
        ok: true,
        output: "Todos (0/2 done)\n  #1 [ ] first\n  #2 [ ] second".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 1,
        call_id: Some("call-2".into()),
    });
    let text = render_turn_lines(&chat, None, 80).unwrap();
    let first_header = text.find("todo + \"first\"").expect("first header");
    let second_header = text.find("todo + \"second\"").expect("second header");
    assert!(
        first_header < second_header,
        "blocks stay in call order: {text}"
    );
    let one_done = text.find("0/1 done").expect("first list count");
    let two_done = text.find("0/2 done").expect("second list count");
    assert!(
        one_done < two_done,
        "each block shows its own call's snapshot: {text}"
    );
    assert!(
        one_done < second_header,
        "the first block's body precedes the second block: {text}"
    );
}

#[test]
fn concurrent_shell_chunks_stream_into_their_own_blocks() {
    // One agent runs two `run_shell` calls in one batch: streamed output
    // chunks carry the call id the core resolved, so each lands on its
    // own block — the name match alone would route every chunk to the
    // last-created block.
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({ "command": "cargo test" }),
        parent: None,
        call_id: Some("s1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({ "command": "cargo clippy" }),
        parent: None,
        call_id: Some("s2".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolOutput {
        tool: "run_shell".into(),
        parent: None,
        call_id: Some("s2".into()),
        stdout: "clippy tail".into(),
        stderr: String::new(),
    });
    chat.update(ChatMessage::ToolOutput {
        tool: "run_shell".into(),
        parent: None,
        call_id: Some("s1".into()),
        stdout: "test tail".into(),
        stderr: String::new(),
    });
    let text = render_turn_lines(&chat, None, 80).unwrap();
    let test_block = text
        .find("test tail")
        .expect("the first block got its chunk");
    let clippy_block = text
        .find("clippy tail")
        .expect("the second block got its chunk");
    let test_header = text.find("cargo test").expect("first shell header");
    let clippy_header = text.find("cargo clippy").expect("second shell header");
    assert!(
        test_header < test_block,
        "the first block streams its own output: {text}"
    );
    assert!(
        clippy_header < clippy_block && test_block < clippy_header,
        "the second block streams its own output below the first: {text}"
    );
}

#[test]
fn finish_without_call_id_falls_back_to_name_and_worker() {
    // Shell-output paths (and legacy flows) have no call id; they match
    // by name + worker as before.
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({"command": "ls"}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "run_shell".into(),
        ok: true,
        output: "exit 0\nout".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 3,
        call_id: None,
    });
    let text = render_turn_lines(&chat, None, 80).unwrap();
    assert!(text.contains("out"), "finish landed on the block: {text}");
    assert!(
        text.contains("Took"),
        "finished blocks show the took meta row: {text}"
    );
}

#[test]
fn commit_finishes_thinking() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::ReasoningReceived {
        content: "only thoughts".into(),
    });
    chat.update(ChatMessage::StreamDone);
    let turns = chat.turns.borrow();
    let blocks = turns.last().unwrap().blocks.as_deref().unwrap();
    assert_eq!(block_tags(blocks), vec!["R"]);
    assert!(header_text(&blocks[0]).contains("Thought"));
}

#[test]
fn reload_interleaves_reasoning_between_tool_records() {
    let mut session = shuvarie_core::Session::new();
    session.push_user("do it");
    session.push_assistant("done");
    session.reasoning.insert(
        1,
        vec![
            ReasoningSegment {
                after_tool: 0,
                text: "start".to_string(),
                duration_ms: 0,
            },
            ReasoningSegment {
                after_tool: 2,
                text: "after two tools".to_string(),
                duration_ms: 0,
            },
            ReasoningSegment {
                after_tool: 9,
                text: "beyond records".to_string(),
                duration_ms: 0,
            },
        ],
    );
    session.tool_records = vec![tool_record(1), tool_record(1)];

    let blocks = materialize_blocks(&session, 1);
    assert_eq!(block_tags(&blocks), vec!["R", "T", "T", "R", "R", "X"]);
    assert!(header_text(&blocks[0]).contains("Thought"));
}

#[test]
fn reload_interleaves_text_between_tool_records() {
    let mut session = shuvarie_core::Session::new();
    session.push_user("do it");
    session.push_assistant("start\n\nmid");
    session.text_segments.insert(
        1,
        vec![
            TextSegment {
                after_tool: 0,
                text: "start".to_string(),
            },
            TextSegment {
                after_tool: 2,
                text: "\n\nmid".to_string(),
            },
        ],
    );
    session.tool_records = vec![tool_record(1), tool_record(1)];

    let blocks = materialize_blocks(&session, 1);
    assert_eq!(
        block_tags(&blocks),
        vec!["X", "T", "T", "X"],
        "text runs sit at their tool gaps; no trailing duplicate"
    );
    assert!(matches!(blocks.last().unwrap(), Block::Text(_)));
}

#[test]
fn reload_keeps_trailing_text_without_segments() {
    let mut session = shuvarie_core::Session::new();
    session.push_user("do it");
    session.push_assistant("all at the end");
    session.tool_records = vec![tool_record(1)];

    let blocks = materialize_blocks(&session, 1);
    assert_eq!(block_tags(&blocks), vec!["T", "X"]);
}

#[test]
fn est_walk_interleaves_text_between_tools() {
    let tools = [tool_record(1), tool_record(1)];
    let runs = [
        TextSegment {
            after_tool: 0,
            text: "before".to_string(),
        },
        TextSegment {
            after_tool: 2,
            text: "between".to_string(),
        },
        TextSegment {
            after_tool: 2,
            text: "after".to_string(),
        },
    ];
    let est = TurnEst::from_session_parts(
        Role::Assistant,
        "before\n\nbetween\n\nafter",
        &tools.iter().collect::<Vec<_>>(),
        0,
        &runs,
        false,
        false,
        None,
    );
    assert_eq!(est.tool_count, 2);
    assert_eq!(est.text_lines, 3, "one line per run");
    assert_eq!(
        est.padding_rows,
        2 * 3 * u32::from(TEXT_PADDING.1) + 2 * 2 * u32::from(BLOCK_PADDING.1),
        "padding per text run plus per tool"
    );
}

#[test]
fn est_walk_without_runs_counts_one_text_block() {
    let tools = [tool_record(1)];
    let est = TurnEst::from_session_parts(
        Role::Assistant,
        "reply",
        &tools.iter().collect::<Vec<_>>(),
        0,
        &[],
        false,
        false,
        None,
    );
    assert_eq!(est.text_lines, 1);
    assert_eq!(
        est.padding_rows,
        2 * u32::from(TEXT_PADDING.1) + 2 * u32::from(BLOCK_PADDING.1)
    );
}

#[test]
fn diagnostics_only_invalidate_tool_turns() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "check".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "edit_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "edit_file".into(),
        ok: true,
        output: String::new(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 0,
        call_id: None,
    });
    chat.update(ChatMessage::StreamDone);
    chat.update(ChatMessage::BeginUserTurn {
        content: "plain".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "reply".into(),
    });
    chat.update(ChatMessage::StreamDone);
    draw(&chat, 80, 20);

    chat.update(ChatMessage::LspDiagnostics {
        path: "src/lib.rs".into(),
        diagnostics: vec![],
    });

    let turns = chat.turns.borrow();
    let tool_turn = &turns[1];
    let text_turn = &turns[3];
    assert!(tool_turn.env_relevant);
    assert!(!text_turn.env_relevant);
    assert!(
        !tool_turn.cache.as_ref().unwrap().matches(
            79,
            tool_turn.rev,
            tool_turn.env_relevant,
            chat.env_rev
        ),
        "tool turn cache invalidated by env bump"
    );
    assert!(
        text_turn.cache.as_ref().unwrap().matches(
            79,
            text_turn.rev,
            text_turn.env_relevant,
            chat.env_rev
        ),
        "text turn cache survives env bump"
    );
}

#[test]
fn in_flight_rerender_is_stable() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "make it so".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "hello".into(),
    });
    let first = render_turn_lines(&chat, None, 80).unwrap();

    chat.update(ChatMessage::TokenReceived {
        content: " world".into(),
    });
    let second = render_turn_lines(&chat, None, 80).unwrap();
    assert_ne!(first, second);

    let again = render_turn_lines(&chat, None, 80).unwrap();
    assert_eq!(second, again, "same state renders identically");
}

/// A session whose turns render much taller than their O(1) estimates:
/// single-line tool outputs that wrap over many rows and long reasoning
/// paragraphs. This is the shape that made estimate↔exact height flapping
/// visible as scroll jitter.
fn est_hostile_session(turns: usize) -> shuvarie_core::Session {
    let mut session = shuvarie_core::Session::new();
    for i in 0..turns {
        session.push_user(format!("do task {i}"));
        session.push_assistant(format!("done task {i}"));
        let idx = session.messages.len() as u64 - 1;
        session.reasoning.insert(
            idx,
            vec![ReasoningSegment {
                after_tool: 0,
                text: format!("thinking about task {i} ") + "y".repeat(600).as_str(),
                duration_ms: 0,
            }],
        );
        session.tool_records.push(ToolRecord {
            name: "run_shell".to_string(),
            args_json: format!("{{\"command\":\"{}\"}}", "c".repeat(290)),
            output: "x".repeat(1200),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: i as u64,
            message_seq: idx,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        });
    }
    session
}

/// [`est_hostile_session`] with a bottom-pinned scroll position: a loaded
/// session restores its persisted `StoredScroll`, and the fixture's
/// default is unpinned — the viewport would open at the very top instead
/// of following the last turn.
fn bottom_pinned_session(turns: usize) -> shuvarie_core::Session {
    let mut session = est_hostile_session(turns);
    session.scroll.sticky = true;
    session
}

#[test]
fn turn_height_stays_measured_when_cache_invalidated() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(6),
    });
    draw(&chat, 80, 20);
    let measured = chat.turns.borrow()[1].height(79, chat.env_rev);
    let est = chat.turns.borrow()[1].est.height(79);
    assert_ne!(
        measured, est,
        "session must be estimate-hostile for this test"
    );

    chat.update(ChatMessage::LspDiagnostics {
        path: "src/main.rs".into(),
        diagnostics: vec![],
    });
    assert_eq!(
        chat.turns.borrow()[1].height(79, chat.env_rev),
        measured,
        "env bump must not flip the layout height back to the estimate"
    );

    chat.turns.borrow_mut()[1].rev += 1;
    assert_eq!(
        chat.turns.borrow()[1].height(79, chat.env_rev),
        measured,
        "rev bump must not flip the layout height back to the estimate"
    );
}

#[test]
fn wheel_scrolls_only_within_the_history_pane() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::TokenReceived {
        content: "hello".into(),
    });
    draw(&chat, 80, 20);
    let rect = chat.history_rect.get();
    assert!(rect.height > 0, "the history pane is laid out");

    chat.update(ChatMessage::Wheel {
        up: false,
        column: rect.x + 1,
        row: rect.y + 1,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        WHEEL_ROWS,
        "wheel-down scrolls one row per event"
    );
    chat.update(ChatMessage::Wheel {
        up: false,
        column: rect.x + 1,
        row: rect.y + 1,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        2 * WHEEL_ROWS,
        "each wheel event adds its step, so a stream of events tracks the finger"
    );
    for _ in 0..2 {
        chat.update(ChatMessage::Wheel {
            up: true,
            column: rect.x + 1,
            row: rect.y + 1,
        });
    }
    assert_eq!(chat.scroll.borrow().offset, 0);

    chat.update(ChatMessage::Wheel {
        up: true,
        column: rect.x + 1,
        row: rect.y + 1,
    });
    assert_eq!(chat.scroll.borrow().offset, 0);
    assert!(
        !chat.scroll.borrow().sticky_bottom,
        "wheel-up disengages sticky like ScrollUp"
    );

    chat.update(ChatMessage::Wheel {
        up: false,
        column: rect.x + rect.width,
        row: rect.y,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        0,
        "a wheel outside the history pane does not scroll"
    );
}

#[test]
fn scroll_up_sticks_and_anchor_holds_while_streaming() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(30),
    });
    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    for _ in 0..10 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 20);
    assert!(
        !chat.scroll.borrow().sticky_bottom,
        "scroll-up disengages sticky"
    );
    let held = chat.scroll.borrow().offset;

    for i in 0..30 {
        chat.update(ChatMessage::TokenReceived {
            content: format!("word{i} "),
        });
        chat.update(ChatMessage::SpinnerUpdate);
        if i % 3 == 0 {
            chat.update(ChatMessage::LspDiagnostics {
                path: "src/main.rs".into(),
                diagnostics: vec![],
            });
        }
        draw(&chat, 80, 20);
        let scroll = chat.scroll.borrow();
        assert_eq!(
            scroll.offset, held,
            "frame {i}: anchor must hold the viewport while streaming"
        );
        assert!(
            !scroll.sticky_bottom,
            "frame {i}: streaming must not re-engage sticky"
        );
    }

    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    assert!(
        chat.scroll.borrow().sticky_bottom,
        "scrolling back to the bottom re-engages sticky"
    );
}

#[test]
fn half_page_scrolling_steps_half_the_painted_viewport() {
    let mut chat = Chat::new();
    // Before the first frame the painted height is unknown, so the step
    // falls back to a single row rather than stalling on a zero-length
    // page.
    assert_eq!(chat.half_page(), 1);
    chat.update(ChatMessage::ScrollHalfPageUp);
    assert_eq!(chat.scroll.borrow().offset, 0, "no content, no movement");

    chat.update(ChatMessage::Load {
        session: bottom_pinned_session(30),
    });
    // Two frames: the first paint only measures the turns in the window,
    // so the settled bottom (what a scrolling user actually sees) is the
    // one the second paint holds.
    draw(&chat, 80, 21);
    draw(&chat, 80, 21);
    assert_eq!(chat.half_page(), 10, "half of the 21-row pane");
    let bottom = chat.scroll.borrow().offset;
    assert!(bottom > 20, "the session must overflow the viewport");

    chat.update(ChatMessage::ScrollHalfPageUp);
    draw(&chat, 80, 21);
    assert_eq!(
        chat.scroll.borrow().offset,
        bottom - 10,
        "half of the 21-row viewport, floored"
    );
    assert!(
        !chat.scroll.borrow().sticky_bottom,
        "a half-page up releases the follow pin"
    );

    chat.update(ChatMessage::ScrollHalfPageDown);
    draw(&chat, 80, 21);
    assert_eq!(chat.scroll.borrow().offset, bottom, "half a page back down");
    assert!(
        chat.scroll.borrow().sticky_bottom,
        "landing on the bottom re-engages the pin"
    );
}

#[test]
fn half_page_step_follows_the_painted_height() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: bottom_pinned_session(30),
    });
    for height in [20u16, 40] {
        // Settle pinned at the bottom, then step up by half the pane.
        draw(&chat, 80, height);
        draw(&chat, 80, height);
        assert!(chat.scroll.borrow().sticky_bottom);
        let bottom = chat.scroll.borrow().offset;
        chat.update(ChatMessage::ScrollHalfPageUp);
        draw(&chat, 80, height);
        assert_eq!(
            chat.scroll.borrow().offset,
            bottom - u32::from(height) / 2,
            "a {height}-row pane steps {} rows",
            height / 2
        );
        chat.update(ChatMessage::ScrollHalfPageDown);
        draw(&chat, 80, height);
        assert_eq!(
            chat.scroll.borrow().offset,
            bottom,
            "the step back down returns to the bottom"
        );
    }
}

#[test]
fn scroll_save_round_trips_through_the_persisted_anchor() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(30),
    });
    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    for _ in 0..10 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 20);
    let saved = chat.scroll_save();
    assert!(!saved.sticky, "a released viewport saves non-sticky");
    let (turn, row) = saved.anchor.expect("a released viewport saves an anchor");
    let restored_anchor = Some((turn as usize, row as u32));

    let mut reloaded = Chat::new();
    let mut session = est_hostile_session(30);
    session.scroll = StoredScroll {
        sticky: saved.sticky,
        anchor: Some((turn, row)),
    };
    reloaded.update(ChatMessage::Load { session });
    assert!(!reloaded.scroll.borrow().sticky_bottom);
    assert!(
        reloaded.scroll.borrow().anchor.is_none(),
        "loading drops the previous session's anchor"
    );
    draw(&reloaded, 80, 20);
    assert_eq!(
        reloaded.scroll.borrow().anchor,
        restored_anchor,
        "restore lands the viewport top on the saved anchor"
    );
    draw(&reloaded, 80, 20);
    assert_eq!(
        reloaded.scroll.borrow().anchor,
        restored_anchor,
        "the restored anchor holds across frames"
    );
}

#[test]
fn scroll_save_round_trips_sticky_bottom() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(30),
    });
    for _ in 0..10 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 20);
    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    let saved = chat.scroll_save();
    assert!(saved.sticky, "the bottom-pinned viewport saves sticky");
    assert!(saved.anchor.is_none());

    let mut reloaded = Chat::new();
    let mut session = est_hostile_session(30);
    session.scroll = saved;
    reloaded.update(ChatMessage::Load { session });
    draw(&reloaded, 80, 20);
    assert!(
        reloaded.scroll.borrow().sticky_bottom,
        "restore re-pins the viewport to the bottom"
    );
}

#[test]
fn fork_keeps_the_scrolled_viewport() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(60),
    });
    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    for _ in 0..400 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 20);
    assert!(!chat.scroll.borrow().sticky_bottom);
    let held_anchor = chat.scroll.borrow().anchor;

    chat.update(ChatMessage::Forked {
        session: est_hostile_session(59),
    });
    draw(&chat, 80, 20);
    assert_eq!(
        chat.scroll.borrow().anchor,
        held_anchor,
        "undo keeps the viewport on the same content"
    );
    draw(&chat, 80, 20);
    assert_eq!(
        chat.scroll.borrow().anchor,
        held_anchor,
        "the kept anchor holds across frames"
    );
    assert!(!chat.scroll.borrow().sticky_bottom);
}

#[test]
fn fork_of_the_anchored_turn_clamps_to_the_bottom() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(30),
    });
    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    chat.update(ChatMessage::ScrollUp);
    draw(&chat, 80, 20);
    assert!(!chat.scroll.borrow().sticky_bottom);
    let (turn, _) = chat
        .scroll
        .borrow()
        .anchor
        .expect("a released viewport holds an anchor");
    assert!(
        turn >= 57,
        "one scroll-up must reach the final turns for this test"
    );

    chat.update(ChatMessage::Forked {
        session: est_hostile_session(turn / 2),
    });
    draw(&chat, 80, 20);
    assert!(
        chat.scroll.borrow().sticky_bottom,
        "an anchor in the forked-away tail lands at the bottom"
    );
}

#[test]
fn fork_keeps_sticky_bottom() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: est_hostile_session(30),
    });
    for _ in 0..3000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    assert!(chat.scroll.borrow().sticky_bottom);

    chat.update(ChatMessage::Forked {
        session: est_hostile_session(29),
    });
    draw(&chat, 80, 20);
    assert!(
        chat.scroll.borrow().sticky_bottom,
        "undo at the bottom stays pinned to the shortened history"
    );
    assert!(chat.scroll.borrow().anchor.is_none());
}

fn session_with_user_turns(count: usize) -> shuvarie_core::Session {
    let mut session = shuvarie_core::Session::new();
    for i in 0..count {
        session.push_user(format!("prompt number {i}"));
        session.push_assistant(format!("reply number {i}"));
    }
    session
}

fn session_with_tool_turns(count: usize) -> shuvarie_core::Session {
    let mut session = shuvarie_core::Session::new();
    for i in 0..count {
        session.push_user(format!("do {i}"));
        session.push_assistant(format!("done {i}"));
        session.tool_records.push(ToolRecord {
            name: "read_file".to_string(),
            args_json: format!("{{\"path\":\"f{i}.rs\"}}"),
            output: (0..3)
                .map(|l| format!("out {i}-{l}"))
                .collect::<Vec<_>>()
                .join("\n"),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: i as u64,
            message_seq: (2 * i + 1) as u64,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        });
    }
    session
}

#[test]
fn lazy_load_materializes_window_only() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(60),
    });
    draw(&chat, 80, 20);
    {
        let turns = chat.turns.borrow();
        let materialized = turns.iter().filter(|t| t.blocks.is_some()).count();
        assert!(
            materialized > 0 && materialized < 60,
            "materialized {materialized}"
        );
        assert!(turns.last().unwrap().blocks.is_none());
        assert!(turns.first().unwrap().blocks.is_some());
    }

    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    let turns = chat.turns.borrow();
    assert!(
        turns.first().unwrap().blocks.is_none(),
        "top turns evicted after scrolling away"
    );
    assert!(turns.last().unwrap().blocks.is_some());
}

#[test]
fn sticky_bottom_follows_tokens_until_scroll_up() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "hi".into(),
        attachments: Vec::new(),
    });
    for i in 0..40 {
        chat.update(ChatMessage::TokenReceived {
            content: format!("line {i}\n"),
        });
    }
    draw(&chat, 80, 10);
    assert!(chat.scroll.borrow().sticky_bottom);
    let bottom = chat.scroll.borrow().offset;
    assert!(bottom > 0, "streaming content exceeds the viewport");

    chat.update(ChatMessage::ScrollUp);
    assert!(!chat.scroll.borrow().sticky_bottom);
    chat.update(ChatMessage::TokenReceived {
        content: "more text\n".into(),
    });
    draw(&chat, 80, 10);
    assert_eq!(chat.scroll.borrow().offset, bottom - 1);
}

#[test]
fn scrollbar_thumb_reaches_track_bottom_when_scrolled_to_bottom() {
    // The palette is process-wide: hold the lock so no other test's swap
    // lands between the paint and the color assertions.
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "hi".into(),
        attachments: Vec::new(),
    });
    for i in 0..40 {
        chat.update(ChatMessage::TokenReceived {
            content: format!("line {i}\n"),
        });
    }
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert!(
        chat.scroll.borrow().sticky_bottom,
        "streaming keeps the view pinned to the bottom"
    );
    assert_eq!(
        buf[(bar_x, 9)].symbol(),
        BAR_THUMB,
        "thumb covers the last track row"
    );
    assert_eq!(buf[(bar_x, 0)].symbol(), BAR_TRACK, "track above the thumb");
    assert_eq!(
        buf[(bar_x, 0)].fg,
        theme::text_muted(),
        "the track is dimmed"
    );
    assert_eq!(
        buf[(bar_x, 9)].fg,
        theme::accent(),
        "the thumb carries the accent"
    );
}

#[test]
fn scrollbar_has_no_arrow_endcaps_and_hugs_track_top_when_fully_up() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollUp);
    }
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert_eq!(
        buf[(bar_x, 0)].symbol(),
        BAR_THUMB,
        "thumb hugs the top when fully scrolled up"
    );
    let bar_symbols: Vec<String> = (0..buf.area().height)
        .map(|row| buf[(bar_x, row)].symbol().to_string())
        .collect();
    assert!(
        !bar_symbols.iter().any(|s| s == "▲" || s == "▼"),
        "bar rows must not show arrow endcaps: {bar_symbols:?}"
    );
}

#[test]
fn paint_shows_first_prompt_at_top_after_load() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(10),
    });
    let buf = draw(&chat, 80, 12);
    assert!(
        buf[(0, 0)].symbol() != BAR_THUMB,
        "no scrollbar at the top row of the track"
    );
    let row_text: String = (0..60).map(|x| buf[(x, 1)].symbol().to_string()).collect();
    assert!(
        row_text.contains("prompt number 0"),
        "top row shows the first prompt, got: {row_text:?}"
    );
}

#[test]
fn scrollbar_fades_after_idle_and_returns_on_scroll() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    chat.scroll.borrow_mut().bar_touched = Some(Instant::now());
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert_eq!(buf[(bar_x, 0)].symbol(), BAR_THUMB, "bar up while live");

    // Idle past the fade window: the gutter goes bare, the reserved column
    // stays so the history does not re-wrap.
    chat.scroll.borrow_mut().bar_touched =
        Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
    let buf = draw(&chat, 80, 10);
    for row in 0..10 {
        assert_eq!(
            buf[(bar_x, row)].symbol(),
            " ",
            "row {row} bare after the idle fade"
        );
    }
    assert!(chat.scrollbar_wake().is_none(), "nothing left to wake for");

    // Any scroll brings it back, and arms the fade's wake again.
    chat.update(ChatMessage::ScrollUp);
    let buf = draw(&chat, 80, 10);
    assert!(
        (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
        "scrolling wakes the bar"
    );
    assert!(
        chat.scrollbar_wake().is_some(),
        "the fade still needs its wake"
    );
}

#[test]
fn scrollbar_shows_while_the_pointer_hovers_the_gutter() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    chat.scroll.borrow_mut().bar_touched =
        Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert!(!(0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB));
    assert!(chat.scrollbar_wake().is_none(), "idle bar stays hidden");

    // Moving onto the gutter reveals the bar without any scrolling, and
    // holds it there for as long as the pointer sits on it.
    chat.update(ChatMessage::Pointer {
        column: bar_x,
        row: 4,
    });
    let buf = draw(&chat, 80, 10);
    assert!(
        (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
        "hovering the gutter reveals the bar"
    );
    assert!(
        (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_TRACK),
        "the track shows alongside the thumb"
    );
    assert!(
        chat.scrollbar_wake().is_none(),
        "a hovered bar does not need a fade wake"
    );

    // Leaving the gutter hides it again: hover is the only thing keeping
    // it up, since the idle window has long passed.
    chat.update(ChatMessage::Pointer { column: 10, row: 4 });
    let buf = draw(&chat, 80, 10);
    assert!(
        !(0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
        "leaving the gutter fades the bar"
    );
}

#[test]
fn hover_reveals_a_bar_that_answers_a_press() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollUp);
    }
    chat.scroll.borrow_mut().bar_touched =
        Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert_eq!(chat.scroll.borrow().offset, 0, "scrolled to the top");

    // The hover reveals the bar, so a press on the track below the thumb
    // pages instead of only waking it.
    chat.update(ChatMessage::Pointer {
        column: bar_x,
        row: 9,
    });
    draw(&chat, 80, 10);
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 9,
    });
    assert!(
        chat.scroll.borrow().offset > 0,
        "a hover-revealed bar answers the press"
    );
    assert!(
        chat.scroll.borrow().bar_hold.is_some(),
        "and the press arms its repeat"
    );
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Up,
        column: bar_x,
        row: 9,
    });
    assert!(chat.scroll.borrow().bar_hold.is_none());
}

#[test]
fn hover_reveals_no_bar_when_the_content_fits() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(1),
    });
    let buf = draw(&chat, 80, 20);
    let bar_x = buf.area().width - 1;
    chat.update(ChatMessage::Pointer {
        column: bar_x,
        row: 4,
    });
    let buf = draw(&chat, 80, 20);
    for row in 0..20 {
        assert_eq!(
            buf[(bar_x, row)].symbol(),
            " ",
            "row {row}: nothing to scroll, nothing to reveal"
        );
    }
}

#[test]
fn scrollbar_thumb_drag_scrolls_the_view() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollUp);
    }
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert_eq!(chat.scroll.borrow().offset, 0, "scrolled to the top");
    assert_eq!(buf[(bar_x, 0)].symbol(), BAR_THUMB, "thumb at the top");

    // Press the thumb, drag it to the bottom row, release.
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 0,
    });
    assert!(
        chat.scroll.borrow().bar_grab.is_some(),
        "a press on the thumb grabs it"
    );
    assert!(
        chat.selection.borrow().is_none(),
        "the gutter never starts a text selection"
    );
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Drag,
        column: bar_x,
        row: 9,
    });
    assert!(
        chat.scroll.borrow().offset > 0,
        "dragging the thumb down scrolls the view"
    );
    let buf = draw(&chat, 80, 10);
    assert_eq!(
        buf[(bar_x, 9)].symbol(),
        BAR_THUMB,
        "the thumb ends under the pointer at the track bottom"
    );
    assert!(
        chat.scroll.borrow().sticky_bottom,
        "dragging to the last row re-engages the bottom follow"
    );

    // A grab owns the pointer past the column's edge too.
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Drag,
        column: 10,
        row: 0,
    });
    assert_eq!(chat.scroll.borrow().offset, 0, "dragged back to the top");
    assert!(
        !chat.scroll.borrow().sticky_bottom,
        "dragging off the bottom releases the follow"
    );
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Up,
        column: bar_x,
        row: 0,
    });
    assert!(
        chat.scroll.borrow().bar_grab.is_none(),
        "release ends the drag"
    );
}

#[test]
fn scrollbar_track_click_pages_toward_the_click() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    let viewport = 10u32;
    let total = chat.total_height.get();
    let max_scroll = total - viewport;
    let page = viewport - 1;

    // Park the thumb mid-track with the track showing on both sides.
    {
        let mut scroll = chat.scroll.borrow_mut();
        scroll.sticky_bottom = false;
        scroll.offset = max_scroll / 2;
    }
    let buf = draw(&chat, 80, 10);
    let (start, len) = thumb_span(viewport, viewport, total, max_scroll / 2);
    assert!(
        start > 0 && start + len < viewport,
        "thumb parked mid-track, got {start}+{len}"
    );
    assert_eq!(buf[(bar_x, start as u16)].symbol(), BAR_THUMB);

    // A click below the thumb pages down.
    let before = chat.scroll.borrow().offset;
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 9,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        (before + page).min(max_scroll),
        "a click below the thumb pages down"
    );

    // A click above it pages back up and releases the bottom follow.
    let buf = draw(&chat, 80, 10);
    let thumb_row = (0..10)
        .find(|row| buf[(bar_x, *row)].symbol() == BAR_THUMB)
        .expect("thumb painted");
    assert!(thumb_row > 0, "the track shows above the thumb");
    let before = chat.scroll.borrow().offset;
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 0,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        before.saturating_sub(page),
        "a click above the thumb pages up"
    );
    assert!(
        !chat.scroll.borrow().sticky_bottom,
        "paging up releases the follow"
    );
}

/// Force the held track press's repeat deadline into the past, then deliver
/// the render loop's scrollbar wake.
fn force_repeat(chat: &mut Chat) {
    let mut scroll = chat.scroll.borrow_mut();
    let hold = scroll.bar_hold.as_mut().expect("a held track press");
    hold.next = Instant::now() - Duration::from_millis(1);
    drop(scroll);
    chat.update(ChatMessage::ScrollbarTick);
}

#[test]
fn scrollbar_track_hold_repeats_the_click_until_release() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    let viewport = 10u32;
    let total = chat.total_height.get();
    let max_scroll = total - viewport;
    let page = viewport - 1;
    {
        let mut scroll = chat.scroll.borrow_mut();
        scroll.sticky_bottom = false;
        scroll.offset = max_scroll / 2;
    }
    draw(&chat, 80, 10);

    // Press below the thumb: pages once and arms the repeat.
    let before = chat.scroll.borrow().offset;
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 9,
    });
    let after_press = chat.scroll.borrow().offset;
    assert_eq!(
        after_press,
        (before + page).min(max_scroll),
        "the press itself pages once"
    );
    assert_eq!(
        chat.scroll.borrow().bar_hold.expect("hold armed").dir,
        BarPage::Down
    );
    let wake = chat.scrollbar_wake().expect("repeat wake armed");
    assert!(
        wake <= BAR_REPEAT_DELAY,
        "the first repeat waits the press delay, got {wake:?}"
    );

    // A tick before the deadline leaves the view where it is.
    chat.update(ChatMessage::ScrollbarTick);
    assert_eq!(
        chat.scroll.borrow().offset,
        after_press,
        "a tick before the delay does not page"
    );
    // A drag event while holding is consumed by the bar and does not
    // disturb the repeat.
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Drag,
        column: bar_x,
        row: 5,
    });
    assert_eq!(chat.scroll.borrow().offset, after_press);
    assert!(chat.scroll.borrow().bar_hold.is_some());

    // Once the deadline passes, the wake repeats the page.
    force_repeat(&mut chat);
    assert_eq!(
        chat.scroll.borrow().offset,
        (after_press + page).min(max_scroll),
        "holding repeats the click action"
    );
    assert!(
        chat.scroll.borrow().bar_hold.is_some(),
        "the hold keeps repeating"
    );

    // Releasing stops the repeat and clears the hold.
    let held = chat.scroll.borrow().offset;
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Up,
        column: bar_x,
        row: 9,
    });
    assert!(
        chat.scroll.borrow().bar_hold.is_none(),
        "release ends the hold"
    );
    chat.update(ChatMessage::ScrollbarTick);
    assert_eq!(
        chat.scroll.borrow().offset,
        held,
        "a released press no longer repeats"
    );
}

#[test]
fn scrollbar_track_hold_pages_up_and_stops_at_the_end() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    let viewport = 10u32;
    let total = chat.total_height.get();
    let max_scroll = total - viewport;
    let page = viewport - 1;
    {
        let mut scroll = chat.scroll.borrow_mut();
        scroll.sticky_bottom = false;
        scroll.offset = max_scroll / 2;
    }
    let buf = draw(&chat, 80, 10);
    let (start, _) = thumb_span(viewport, viewport, total, max_scroll / 2);
    assert!(start > 0, "track shows above the thumb");
    assert_eq!(buf[(bar_x, 0)].symbol(), BAR_TRACK);

    // Press above the thumb: pages up and holds up.
    let before = chat.scroll.borrow().offset;
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 0,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        before.saturating_sub(page),
        "pressing above the thumb pages up"
    );
    assert_eq!(
        chat.scroll.borrow().bar_hold.expect("hold armed").dir,
        BarPage::Up
    );
    assert!(
        !chat.scroll.borrow().sticky_bottom,
        "holding up keeps the follow released"
    );

    // Repeating walks all the way to the top and then stops on its own.
    for _ in 0..1000 {
        if chat.scroll.borrow().bar_hold.is_none() {
            break;
        }
        force_repeat(&mut chat);
    }
    assert_eq!(chat.scroll.borrow().offset, 0, "repeats to the top");
    assert!(
        chat.scroll.borrow().bar_hold.is_none(),
        "the repeat stops once the view cannot move further"
    );
    let after = chat.scroll.borrow().offset;
    chat.update(ChatMessage::ScrollbarTick);
    assert_eq!(chat.scroll.borrow().offset, after);
}

#[test]
fn scrollbar_cancel_ends_a_held_track_press() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    let total = chat.total_height.get();
    let max_scroll = total - 10;
    {
        let mut scroll = chat.scroll.borrow_mut();
        scroll.sticky_bottom = false;
        scroll.offset = max_scroll / 2;
    }
    draw(&chat, 80, 10);
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 9,
    });
    assert!(chat.scroll.borrow().bar_hold.is_some());
    let held = chat.scroll.borrow().offset;
    chat.update(ChatMessage::ScrollbarCancel);
    assert!(
        chat.scroll.borrow().bar_hold.is_none(),
        "cancel ends the held press"
    );
    chat.update(ChatMessage::ScrollbarTick);
    assert_eq!(
        chat.scroll.borrow().offset,
        held,
        "a cancelled press never repeats"
    );
}

#[test]
fn press_on_a_faded_bar_only_wakes_it() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 10);
    chat.scroll.borrow_mut().bar_touched =
        Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
    let buf = draw(&chat, 80, 10);
    let bar_x = buf.area().width - 1;
    assert_eq!(buf[(bar_x, 9)].symbol(), " ", "the bar has faded");

    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: bar_x,
        row: 9,
    });
    assert_eq!(
        chat.scroll.borrow().offset,
        0,
        "a faded bar does not scroll the view under a click"
    );
    assert!(
        chat.selection.borrow().is_none(),
        "and the gutter never starts a selection either"
    );
    let buf = draw(&chat, 80, 10);
    assert!(
        (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
        "the press wakes the bar"
    );
}

#[test]
fn thumb_span_matches_the_painted_scrollbar() {
    // The drag hit test and the widget must agree row for row, or a drag
    // lands where the thumb is not.
    for (total, viewport) in [(12u32, 2u16), (47, 5), (200, 10), (1000, 24)] {
        let viewport = u32::from(viewport);
        let max_scroll = total - viewport;
        for step in 0..=8 {
            let offset = max_scroll * step / 8;
            let area = Rect::new(0, 0, 1, viewport as u16);
            let mut buf = Buffer::empty(area);
            let mut state = bar_state(viewport, total, offset);
            chat_scrollbar().render(area, &mut buf, &mut state);
            let painted: Vec<u32> = (0..viewport)
                .filter(|row| buf[(0, *row as u16)].symbol() == BAR_THUMB)
                .collect();
            let (start, len) = thumb_span(viewport, viewport, total, offset);
            assert_eq!(
                painted,
                (start..start + len).collect::<Vec<_>>(),
                "total={total} viewport={viewport} offset={offset}"
            );
        }
    }
}

#[test]
fn thumb_geometry_is_exact_at_both_ends() {
    for (total, viewport) in [(12u32, 2u32), (47, 5), (200, 10), (1000, 24)] {
        let max_scroll = total - viewport;
        let track = viewport;
        let len = thumb_span(track, viewport, total, 0).1;
        let travel = track - len;
        assert_eq!(offset_for_thumb_start(0, track, viewport, total), 0);
        assert_eq!(
            offset_for_thumb_start(travel, track, viewport, total),
            max_scroll,
            "the thumb's last row is the last scroll offset"
        );
        let mut previous = 0;
        for start in 0..=travel {
            let offset = offset_for_thumb_start(start, track, viewport, total);
            assert!(offset >= previous, "offsets rise with the thumb");
            previous = offset;
            let (painted, painted_len) = thumb_span(track, viewport, total, offset);
            assert!(
                painted + painted_len <= track,
                "total={total}: thumb overruns the track"
            );
        }
    }
}

#[test]
fn width_change_re_renders_window_at_new_width() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(60),
    });
    draw(&chat, 80, 20);
    assert!(chat.turns.borrow()[0].cache.as_ref().unwrap().width == 79);
    draw(&chat, 40, 20);
    let turns = chat.turns.borrow();
    assert!(
        turns[0]
            .cache
            .as_ref()
            .is_some_and(|cache| cache.width == 39),
        "window re-rendered at the new width"
    );
    assert!(
        turns.last().unwrap().cache.is_none(),
        "far turns stay unrendered after a width change"
    );
}

#[test]
fn big_expanded_tool_body_paints_visible_tail_when_scrolled() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::ToolStarted {
        name: "grep".into(),
        args: serde_json::json!({ "pattern": "x" }),
        parent: None,
        call_id: None,
        waiting: false,
    });
    let output: String = (0..500)
        .map(|i| format!("out {i}: payload {i} with filler"))
        .collect::<Vec<_>>()
        .join("\n");
    chat.update(ChatMessage::ToolFinished {
        name: "grep".into(),
        ok: true,
        output,
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 0,
        call_id: None,
    });
    chat.update(ChatMessage::ToggleLastTool);
    let buf = draw(&chat, 80, 24);
    let row_text = |y: u16| {
        (0..buf.area().width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect::<String>()
    };
    assert!(
        (0..buf.area().height).any(|y| row_text(y).contains("out 499:")),
        "tail rows of the sliced body must paint at sticky bottom"
    );
}

#[test]
fn toggle_expansion_survives_eviction() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_tool_turns(30),
    });
    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    chat.update(ChatMessage::ToggleLastTool);
    let tool_idx = (0..chat.turns.borrow().len())
        .rev()
        .find(|i| {
            chat.turns.borrow()[*i]
                .blocks
                .as_ref()
                .is_some_and(|blocks| blocks.iter().any(Block::is_tool))
        })
        .unwrap();
    let expanded = {
        let turns = chat.turns.borrow();
        let blocks = turns[tool_idx].blocks.as_ref().unwrap();
        let pos = blocks.iter().rposition(Block::is_tool).unwrap();
        blocks[pos].is_expanded()
    };
    assert!(expanded, "toggled tool block is expanded");

    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 20);
    assert!(
        chat.turns.borrow()[tool_idx].blocks.is_none(),
        "turn evicted while scrolled away"
    );

    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    let turns = chat.turns.borrow();
    let blocks = turns[tool_idx].blocks.as_ref().unwrap();
    let pos = blocks.iter().rposition(Block::is_tool).unwrap();
    assert!(
        blocks[pos].is_expanded(),
        "expansion preserved across eviction"
    );
}

/// A session of `count` turns, each a `run_shell` call whose command
/// overflows the title's collapse cap.
fn session_with_long_shell_titles(count: usize) -> shuvarie_core::Session {
    let mut session = shuvarie_core::Session::new();
    for i in 0..count {
        session.push_user(format!("run {i}"));
        session.push_assistant(format!("ran {i}"));
        session.tool_records.push(ToolRecord {
            name: "run_shell".to_string(),
            args_json: serde_json::json!({
                "command": (1..=14)
                    .map(|l| format!("echo {i}-{l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .to_string(),
            output: "exit 0:\n".to_string(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: i as u64,
            message_seq: (2 * i + 1) as u64,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        });
    }
    session
}

/// The last turn whose materialized tool block holds an expanded title.
fn title_expanded_turn(chat: &Chat) -> Option<usize> {
    let turns = chat.turns.borrow();
    (0..turns.len()).rev().find(|i| {
        turns[*i].blocks.as_ref().is_some_and(|blocks| {
            blocks
                .iter()
                .rposition(Block::is_tool)
                .is_some_and(|pos| blocks[pos].is_title_expanded())
        })
    })
}

#[test]
fn title_expansion_survives_eviction() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_long_shell_titles(30),
    });
    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollDown);
    }
    let buf = draw(&chat, 80, 20);
    let rect = chat.history_rect.get();
    let (col, row) = row_with(&buf, "more lines").expect("a long title is on screen");
    click(&mut chat, rect.x + col, row);
    let Some(tool_idx) = title_expanded_turn(&chat) else {
        panic!("the clicked title is expanded");
    };

    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollUp);
    }
    draw(&chat, 80, 20);
    assert!(
        chat.turns.borrow()[tool_idx].blocks.is_none(),
        "turn evicted while scrolled away"
    );

    for _ in 0..6000 {
        chat.update(ChatMessage::ScrollDown);
    }
    draw(&chat, 80, 20);
    assert_eq!(
        title_expanded_turn(&chat),
        Some(tool_idx),
        "title expansion preserved across eviction"
    );
}

#[test]
fn click_toggles_tool_block() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "check".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "read_file".into(),
        ok: true,
        output: String::new(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 0,
        call_id: None,
    });

    let buf = draw(&chat, 80, 20);
    let rect = chat.history_rect.get();
    let click_row = (1..buf.area().height).find(|row| buf[(0, *row)].bg == theme::success_bg());
    let Some(row) = click_row else {
        panic!("tool block background not found");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: rect.x + 5,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Up,
        column: rect.x + 5,
        row,
    });
    let expanded = chat
        .in_flight
        .borrow()
        .as_ref()
        .unwrap()
        .blocks
        .as_ref()
        .unwrap()
        .last()
        .map(Block::is_expanded);
    assert_eq!(expanded, Some(true));
}

#[test]
fn focus_navigation_walks_blocks_across_turns() {
    let mut chat = Chat::new();
    assert_eq!(chat.focus_last_block(), None);
    chat.update(ChatMessage::BeginUserTurn {
        content: "first".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::BeginUserTurn {
        content: "second".into(),
        attachments: Vec::new(),
    });
    let first = BlockAddr { turn: 0, block: 0 };
    let second = BlockAddr { turn: 1, block: 0 };
    assert_eq!(chat.focus_last_block(), Some(second));
    assert_eq!(chat.focus_prev_block(second), Some(first));
    assert_eq!(chat.focus_prev_block(first), None);
    assert_eq!(chat.focus_next_block(first), Some(second));
    assert_eq!(chat.focus_next_block(second), None);
    assert!(chat.has_block(first));
    assert!(!chat.has_block(BlockAddr { turn: 2, block: 0 }));
}

#[test]
fn toggle_focused_flips_the_focused_blocks_body() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "check".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "read_file".into(),
        ok: true,
        output: String::new(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 0,
        call_id: None,
    });
    let addr = BlockAddr { turn: 1, block: 0 };
    assert_eq!(in_flight_tool_state(&chat), (false, false));
    chat.toggle_focused(addr);
    assert_eq!(in_flight_tool_state(&chat), (true, false));
    chat.toggle_focused(addr);
    assert_eq!(in_flight_tool_state(&chat), (false, false));
}

#[test]
fn scroll_to_block_brings_off_screen_blocks_into_view() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_user_turns(30),
    });
    let _ = draw(&chat, 80, 10);
    chat.scroll.borrow_mut().sticky_bottom = true;
    let _ = draw(&chat, 80, 10);
    let max_scroll = chat.total_height.get().saturating_sub(10);
    assert_eq!(chat.scroll.borrow().offset, max_scroll);
    let first = BlockAddr { turn: 0, block: 0 };
    chat.scroll_to_block(first);
    let _ = draw(&chat, 80, 10);
    assert_eq!(
        chat.scroll.borrow().offset,
        0,
        "focusing the top block scrolls it into view"
    );
    // A block already fully in view leaves the viewport alone.
    let second = BlockAddr { turn: 1, block: 0 };
    let before = chat.scroll.borrow().offset;
    chat.scroll_to_block(second);
    assert_eq!(chat.scroll.borrow().offset, before);
    // Focusing a block below the viewport scrolls down to it.
    let last = BlockAddr { turn: 59, block: 0 };
    chat.scroll_to_block(last);
    let _ = draw(&chat, 80, 10);
    let offset = chat.scroll.borrow().offset;
    assert!(offset > 0);
    let total = chat.total_height.get();
    let width = chat.width.get();
    let turns = chat.turns.borrow();
    let last_turn = &turns[59];
    let cache = last_turn.cache().expect("last turn rendered");
    let turn_y = total - last_turn.height(width, chat.env_rev);
    let span = cache.block_spans[0];
    assert!(offset <= turn_y + span.start);
    assert!(offset + 10 >= turn_y + span.end);
}

#[test]
fn focused_block_paints_the_accent_bar_in_the_left_margin() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "hello".into(),
        attachments: Vec::new(),
    });
    let area = Rect::new(1, 0, 79, 12);
    let addr = BlockAddr { turn: 0, block: 0 };
    let buf = draw_focused_at(&chat, area, Some(addr));
    let painted: Vec<u16> = (0..12)
        .filter(|y| buf[(0, *y)].symbol() == "│" && buf[(0, *y)].fg == theme::accent())
        .collect();
    assert!(!painted.is_empty(), "focused block paints the accent bar");
    let unfocused = draw_focused_at(&chat, area, None);
    assert!((0..12).all(|y| unfocused[(0, y)].symbol() != "│"));
}

/// Press and release inside the history pane: the click path the mouse
/// events take.
fn click(chat: &mut Chat, column: u16, row: u16) {
    for kind in [super::MouseKind::Down, super::MouseKind::Up] {
        chat.update(ChatMessage::Mouse { kind, column, row });
    }
}

/// The live turn's last block as `(body expanded, title expanded)`.
fn in_flight_tool_state(chat: &Chat) -> (bool, bool) {
    let in_flight = chat.in_flight.borrow();
    let block = in_flight
        .as_ref()
        .unwrap()
        .blocks
        .as_ref()
        .unwrap()
        .last()
        .unwrap();
    (block.is_expanded(), block.is_title_expanded())
}

/// An in-flight `run_shell` call whose command overflows the title's
/// collapse cap: fourteen lines against a ten-line cap.
fn long_shell_chat() -> Chat {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "run".into(),
        attachments: Vec::new(),
    });
    let command = (1..=14)
        .map(|i| format!("echo step{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({ "command": command }),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "run_shell".into(),
        ok: true,
        output: String::new(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 40,
        call_id: None,
    });
    chat
}

#[test]
fn click_on_a_long_title_toggles_the_title_not_the_body() {
    let mut chat = long_shell_chat();
    let buf = draw(&chat, 80, 30);
    let rect = chat.history_rect.get();
    assert_eq!(in_flight_tool_state(&chat), (false, false));

    let (col, row) = row_with(&buf, "more lines").expect("collapse hint painted");
    click(&mut chat, rect.x + col, row);
    assert_eq!(
        in_flight_tool_state(&chat),
        (false, true),
        "the title expands on its own control"
    );

    // The whole header is the title's target: any of its rows — here the
    // title's last line, only reachable once expanded — collapses it again.
    let buf = draw(&chat, 80, 30);
    let (col, row) = row_with(&buf, "echo step14").expect("expanded title tail painted");
    click(&mut chat, rect.x + col, row);
    assert_eq!(in_flight_tool_state(&chat), (false, false));

    // Rows below the header still toggle the body.
    let buf = draw(&chat, 80, 30);
    let (col, row) = row_with(&buf, "Took ").expect("elapsed row painted");
    click(&mut chat, rect.x + col, row);
    assert_eq!(
        in_flight_tool_state(&chat),
        (true, false),
        "the body's own target is untouched"
    );
}

/// The buffer row holding `needle`, searched left to right.
fn row_with(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in 0..buf.area().height {
        for x in 0..buf.area().width {
            let line: String = (x..buf.area().width)
                .map(|cx| buf[(cx, y)].symbol().to_string())
                .collect::<String>();
            if let Some(col) = line.find(needle) {
                return Some((x + col as u16, y));
            }
        }
    }
    None
}

#[test]
fn drag_selects_and_copies_plain_text() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "hello brave world".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let (col, row) = row_with(&buf, "hello").expect("prompt text on screen");
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 1,
        row,
    });
    let (end_col, _) = row_with(&buf, "world").expect("tail on screen");
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: end_col + "world".len() as u16,
        row,
    });
    assert_eq!(chat.selected_text().as_deref(), Some("hello brave world"));
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Up,
        column: end_col + "world".len() as u16,
        row,
    });
    assert_eq!(chat.selected_text().as_deref(), Some("hello brave world"));
    assert!(chat.take_pending_copy().is_some(), "drag finalized");
    assert!(chat.take_pending_copy().is_none(), "consumed once");
}

#[test]
fn small_drag_is_a_click_without_selection() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "check".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "read_file".into(),
        ok: true,
        output: String::new(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 0,
        call_id: None,
    });
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = (1..buf.area().height)
        .find_map(|row| (buf[(0, row)].bg == theme::success_bg()).then_some((5, row)))
    else {
        panic!("tool block background not found");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 1,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Up,
        column: col + 1,
        row,
    });
    assert!(chat.selected_text().is_none(), "slop drag stays a click");
    let expanded = chat
        .in_flight
        .borrow()
        .as_ref()
        .unwrap()
        .blocks
        .as_ref()
        .unwrap()
        .last()
        .map(Block::is_expanded);
    assert_eq!(expanded, Some(true));
}

#[test]
fn selection_cleared_on_session_load() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "hello brave world".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let (col, row) = row_with(&buf, "hello").expect("prompt text");
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 10,
        row,
    });
    assert!(chat.selected_text().is_some());
    chat.update(ChatMessage::Load {
        session: shuvarie_core::Session::default(),
    });
    assert!(chat.selected_text().is_none());
}

#[test]
fn drag_across_wrapped_rows_copies_logical_text() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "first words here and some more words that wrap the row width\nsecond line".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 50, 20);
    let Some((col, row)) = row_with(&buf, "first words") else {
        panic!("first line on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    let Some((end_col, end_row)) = row_with(&buf, "second line") else {
        panic!("second line on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: end_col + "second line".len() as u16,
        row: end_row,
    });
    assert_eq!(
        chat.selected_text().as_deref(),
        Some("first words here and some more words that wrap the row width\nsecond line")
    );
}

#[test]
fn boundary_drag_copies_visual_fragment() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 4,
        row,
    });
    assert_eq!(chat.selected_text().as_deref(), Some("beta"));
}

#[test]
fn double_click_selects_word() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    for _ in 0..2 {
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
    }
    assert_eq!(chat.selected_text().as_deref(), Some("beta"));
}

#[test]
fn triple_click_selects_logical_row() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma\nsecond row".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    for _ in 0..3 {
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
    }
    assert_eq!(chat.selected_text().as_deref(), Some("alpha beta gamma"));
}

#[test]
fn fourth_click_starts_a_fresh_point_selection() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    for _ in 0..4 {
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
    }
    assert_eq!(chat.selected_text(), None, "count wrapped to point start");
}

#[test]
fn overlay_tints_boundary_row_at_screen_offset() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma".into(),
        attachments: Vec::new(),
    });
    let clip = Rect::new(10, 2, 80, 20);
    let buf = draw_at(&chat, clip);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    assert!(col >= clip.x, "text right of the clip origin");
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 4,
        row,
    });
    let buf = draw_at(&chat, clip);
    let tinted: Vec<u16> = (0..buf.area().width)
        .filter(|&x| buf[(x, row)].bg == theme::selection())
        .collect();
    assert_eq!(
        tinted,
        (col..col + 4).collect::<Vec<_>>(),
        "boundary row tints exactly the selected columns on screen"
    );
}

#[test]
fn overlay_tints_interior_rows_full_width_at_screen_offset() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma\nsecond row here".into(),
        attachments: Vec::new(),
    });
    let clip = Rect::new(10, 2, 80, 20);
    let buf = draw_at(&chat, clip);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    let Some((tail_col, tail_row)) = row_with(&buf, "second") else {
        panic!("second row on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: tail_col + 3,
        row: tail_row,
    });
    let buf = draw_at(&chat, clip);
    let content = clip.x..clip.x + chat_width_of(clip.width);
    for row in (row + 1)..tail_row {
        for x in 0..buf.area().width {
            assert_eq!(
                buf[(x, row)].bg == theme::selection(),
                content.contains(&x),
                "interior row {row} tints exactly the content width"
            );
        }
    }
}

fn chat_width_of(pane_width: u16) -> u16 {
    pane_width.saturating_sub(1)
}

#[test]
fn overlay_tints_only_the_selected_turn() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "first turn".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::StreamDone);
    chat.update(ChatMessage::BeginUserTurn {
        content: "second turn".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::StreamDone);
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = row_with(&buf, "second") else {
        panic!("second turn on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 4,
        row,
    });
    let buf = draw(&chat, 80, 20);
    let Some((_, other_row)) = row_with(&buf, "first") else {
        panic!("first turn on screen");
    };
    for x in 0..buf.area().width {
        assert_ne!(
            buf[(x, other_row)].bg,
            theme::selection(),
            "a turn outside the selection never tints"
        );
    }
}

#[test]
fn overlay_tints_selection_cells() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "alpha beta gamma".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&chat, 80, 20);
    let Some((col, row)) = row_with(&buf, "beta") else {
        panic!("text on screen");
    };
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Down,
        column: col,
        row,
    });
    chat.update(ChatMessage::Mouse {
        kind: super::MouseKind::Drag,
        column: col + 4,
        row,
    });
    let buf = draw(&chat, 80, 20);
    let mut tinted = 0usize;
    for x in 0..buf.area().width {
        if buf[(x, row)].bg == theme::selection() {
            tinted += 1;
        }
    }
    assert_eq!(tinted, 4, "boundary row tints exactly the head cols");
}

#[test]
fn bench_spinner_frame_rebuild_cost() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::TokenReceived {
        content: "Exploring the workspace now.".into(),
    });
    let big = {
        let mut s = String::new();
        for i in 0..400 {
            s.push_str(&format!(
                "line {i}: src/module_{i}.rs:12: fn example_{i}(x: &str) -> usize {{ x.len() }}\n"
            ));
        }
        s
    };
    for i in 0..30 {
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({ "path": format!("src/module_{i}.rs") }),
            parent: None,
            call_id: Some(format!("call_{i}")),
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: big.clone(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 12,
            call_id: Some(format!("call_{i}")),
        });
    }
    chat.update(ChatMessage::TokenReceived {
        content: "Here is what I found.".into(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({ "command": "cargo test" }),
        parent: None,
        call_id: Some("call_running".into()),
        waiting: false,
    });
    let diags = BTreeMap::new();
    let env_rev = 0u64;
    let turns_len = chat.turns.borrow().len();
    {
        let mut turn = chat.in_flight.borrow_mut();
        let turn = turn.as_mut().expect("in-flight turn");
        turn.ensure_cache(
            turns_len,
            100,
            &ChatEnv {
                lsp_diagnostics: &diags,
                rev: env_rev,
                media: crate::tui::session::media::shared_test_store(),
            },
            env_rev,
            TurnFlags {
                in_flight: true,
                interrupted_marker: false,
            },
        );
    }
    let rev_before = chat.in_flight.borrow().as_ref().expect("turn").rev;
    let started = std::time::Instant::now();
    let frames = 20;
    for _ in 0..frames {
        chat.update(ChatMessage::SpinnerUpdate);
        let mut turn = chat.in_flight.borrow_mut();
        let turn = turn.as_mut().expect("in-flight turn");
        turn.ensure_cache(
            turns_len,
            100,
            &ChatEnv {
                lsp_diagnostics: &diags,
                rev: env_rev,
                media: crate::tui::session::media::shared_test_store(),
            },
            env_rev,
            TurnFlags {
                in_flight: true,
                interrupted_marker: false,
            },
        );
        assert!(turn.height(100, env_rev) > 0);
    }
    assert_eq!(
        chat.in_flight.borrow().as_ref().expect("turn").rev,
        rev_before,
        "spinner frames must not invalidate the turn cache"
    );
    let per_frame = started.elapsed() / frames;
    println!("spinner-frame repaint: {per_frame:?} per frame (30 blocks x 16KB output)");
    assert!(
        per_frame < std::time::Duration::from_millis(5),
        "repaint too slow: {per_frame:?}"
    );
}

#[test]
fn bench_streaming_delta_cost() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "start".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "Intro paragraph before the long reply.".into(),
    });
    let diags = BTreeMap::new();
    let env_rev = 0u64;
    let turns_len = 0usize;
    let delta = "some streamed prose line that wraps a couple of times at this width\n";
    let deltas = 400;
    // Realistic streaming: paragraph breaks let the markdown cache commit
    // everything before the open paragraph, so a delta re-renders only
    // that open paragraph.
    let started = std::time::Instant::now();
    for i in 0..deltas {
        let mut content = format!("line {i}: {delta}");
        if i % 4 == 3 {
            content.push('\n');
        }
        chat.update(ChatMessage::TokenReceived { content });
        let mut turn = chat.in_flight.borrow_mut();
        let turn = turn.as_mut().expect("in-flight turn");
        turn.ensure_cache(
            turns_len,
            100,
            &ChatEnv {
                lsp_diagnostics: &diags,
                rev: env_rev,
                media: crate::tui::session::media::shared_test_store(),
            },
            env_rev,
            TurnFlags {
                in_flight: true,
                interrupted_marker: false,
            },
        );
        assert!(turn.height(100, env_rev) > 0);
    }
    let per_delta = started.elapsed() / deltas;
    println!("streaming delta: {per_delta:?} per delta (appended + ensured cache)");
    assert!(
        per_delta < std::time::Duration::from_millis(2),
        "delta too slow: {per_delta:?}"
    );
}

#[test]
fn spinner_tick_repaints_without_invalidation() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::TokenReceived {
        content: "Working on it.".into(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({ "command": "ls" }),
        parent: None,
        call_id: Some("call_1".into()),
        waiting: false,
    });
    let diags = BTreeMap::new();
    let env = ChatEnv {
        lsp_diagnostics: &diags,
        rev: 0,
        media: crate::tui::session::media::shared_test_store(),
    };
    {
        let mut turn = chat.in_flight.borrow_mut();
        let turn = turn.as_mut().expect("in-flight turn");
        turn.ensure_cache(
            0,
            80,
            &env,
            0,
            TurnFlags {
                in_flight: true,
                interrupted_marker: false,
            },
        );
    }
    let rev_before;
    let other_lines;
    let tool_line_before;
    {
        let turn = chat.in_flight.borrow();
        let turn = turn.as_ref().expect("in-flight turn");
        let cache = turn.cache().expect("cache");
        assert!(!cache.spinners.is_empty(), "running tool must hold a slot");
        rev_before = turn.rev;
        let slot = cache.spinners[0].seg;
        tool_line_before = cache.segs[slot].segment.flattened()[0]
            .spans
            .iter()
            .map(|span| span.content.clone())
            .collect::<String>();
        other_lines = (0..cache.segs.len())
            .filter(|i| *i != slot)
            .map(|i| cache.segs[i].segment.flattened().len())
            .collect::<Vec<_>>();
    }
    chat.update(ChatMessage::SpinnerUpdate);
    let turn = chat.in_flight.borrow();
    let turn = turn.as_ref().expect("in-flight turn");
    assert_eq!(turn.rev, rev_before, "spinner tick must not bump rev");
    let cache = turn.cache().expect("cache");
    let slot = cache.spinners[0].seg;
    let tool_line = cache.segs[slot].segment.flattened()[0]
        .spans
        .iter()
        .map(|span| span.content.clone())
        .collect::<String>();
    assert_eq!(
        tool_line, tool_line_before,
        "same wall-clock frame: same glyph"
    );
    let other_lines_after: Vec<usize> = (0..cache.segs.len())
        .filter(|i| *i != slot)
        .map(|i| cache.segs[i].segment.flattened().len())
        .collect();
    assert_eq!(other_lines, other_lines_after, "non-spinner segs untouched");
    let glyph = crate::tui::spinner::spinner();
    assert!(
        tool_line.starts_with(glyph.content.as_ref()),
        "tool segment must still render the current spinner glyph: {tool_line:?}"
    );
}

#[test]
fn theme_change_bumps_env_rev_and_drops_all_turn_caches() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::TokenReceived {
        content: "Working on it.".into(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({ "command": "ls" }),
        parent: None,
        call_id: Some("call_1".into()),
        waiting: false,
    });
    let diags = BTreeMap::new();
    let env = ChatEnv {
        lsp_diagnostics: &diags,
        rev: 0,
        media: crate::tui::session::media::shared_test_store(),
    };
    {
        let mut turn = chat.in_flight.borrow_mut();
        let turn = turn.as_mut().expect("in-flight turn");
        turn.ensure_cache(
            0,
            80,
            &env,
            0,
            TurnFlags {
                in_flight: true,
                interrupted_marker: false,
            },
        );
    }
    assert!(
        chat.in_flight
            .borrow()
            .as_ref()
            .expect("in-flight")
            .cache()
            .is_some(),
        "test setup renders the turn"
    );

    chat.update(ChatMessage::ThemeChanged);
    assert_eq!(chat.env_rev, 1, "the rev re-keys block-level caches");
    assert!(
        chat.in_flight
            .borrow()
            .as_ref()
            .expect("in-flight")
            .cache()
            .is_none(),
        "the in-flight turn's cache is dropped"
    );
    assert!(
        chat.turns
            .borrow()
            .iter()
            .all(|turn| turn.cache().is_none()),
        "committed turns' caches are dropped"
    );
    assert!(
        chat.steered
            .borrow()
            .iter()
            .all(|turn| turn.cache().is_none()),
        "steered turns' caches are dropped"
    );
}

#[test]
fn theme_changed_repaints_cached_markdown_lines() {
    // Serializes the process-wide palette swaps (same guard the app-level
    // picker tests use) and snapshots the stock palette to restore after.
    let guard = crate::tui::theme::lock_for_tests();
    let previous = crate::tui::theme::current();

    let mut chat = Chat::new();
    chat.update(ChatMessage::TokenReceived {
        content: "# Heading\n\nsee `inline` code".into(),
    });
    chat.update(ChatMessage::StreamDone);
    let turns = chat.turns.borrow().len();
    assert!(turns > 0, "stream done commits the turn");

    // Finds the heading and inline-code colors across the committed
    // turn's rendered cache.
    let renders = |chat: &Chat| -> (Option<Option<Color>>, Option<Option<Color>>) {
        let mut turns = chat.turns.borrow_mut();
        let idx = turns.len() - 1;
        let env_rev = 0;
        let env = ChatEnv {
            lsp_diagnostics: &BTreeMap::new(),
            rev: env_rev,
            media: crate::tui::session::media::shared_test_store(),
        };
        turns[idx].ensure_cache(
            idx,
            80,
            &env,
            env_rev,
            TurnFlags {
                in_flight: false,
                interrupted_marker: false,
            },
        );
        let cache = turns[idx].cache().expect("rendered cache");
        let mut heading: Option<Option<Color>> = None;
        let mut inline: Option<Option<Color>> = None;
        for line in cache.segs.iter().flat_map(|seg| seg.segment.flattened()) {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            if heading.is_none() && text.contains("Heading") {
                heading = line
                    .spans
                    .iter()
                    .find(|s| s.content.contains("Heading"))
                    .map(|s| s.style.fg);
            }
            if inline.is_none()
                && let Some(span) = line.spans.iter().find(|s| s.content.contains("inline"))
            {
                inline = Some(span.style.bg);
            }
        }
        (heading, inline)
    };

    // With the stock Faerun palette: the H1 heading is bold accent gold
    // and inline code sits on the accent background.
    let (heading, inline) = renders(&chat);
    assert_eq!(heading, Some(Some(Color::Rgb(212, 175, 95))));
    assert_eq!(inline, Some(Some(Color::Rgb(52, 48, 42))));

    // A palette swap plus the cache-drop repaints both: the heading now
    // renders in Tokyo Night storm's blue accent and inline code on
    // storm's accent background.
    crate::tui::theme::set(shuvarie_core::ThemeColors::tokyo_night_storm());
    chat.update(ChatMessage::ThemeChanged);
    assert_eq!(chat.env_rev, 1, "the swap re-keys block-level caches");
    let (heading, inline) = renders(&chat);
    assert_eq!(heading, Some(Some(Color::Rgb(122, 162, 247))));
    assert_eq!(inline, Some(Some(Color::Rgb(50, 60, 89))));

    crate::tui::theme::set(previous);
    drop(guard);
}

fn steered_contents(chat: &Chat) -> Vec<String> {
    chat.steered
        .borrow()
        .iter()
        .map(|turn| {
            let blocks = turn.blocks.as_deref().unwrap();
            let Block::Steered(block) = &blocks[0] else {
                panic!("not a steered block");
            };
            block
                .view(80)
                .into_iter()
                .flat_map(|segment| segment.flattened())
                .skip(1)
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.clone())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

#[test]
fn steered_queue_lifecycle() {
    let mut chat = Chat::new();
    assert!(!chat.has_steered());

    chat.update(ChatMessage::SteeredQueued {
        content: "first".into(),
    });
    chat.update(ChatMessage::SteeredQueued {
        content: "second".into(),
    });
    assert_eq!(
        steered_contents(&chat),
        vec!["first".to_string(), "second".into()]
    );

    chat.update(ChatMessage::SteeredDispatched);
    assert_eq!(steered_contents(&chat), vec!["second".to_string()]);

    chat.update(ChatMessage::SteeredRecalled);
    assert!(!chat.has_steered());

    chat.update(ChatMessage::SteeredQueued {
        content: "x".into(),
    });
    chat.update(ChatMessage::SteeredCleared);
    assert!(!chat.has_steered());
}

#[test]
fn steered_entries_render_below_in_flight_turn() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "first prompt".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "streaming answer".into(),
    });
    chat.update(ChatMessage::SteeredQueued {
        content: "queued prompt".into(),
    });
    let buf = draw(&chat, 100, 24);
    let row_text = |y: u16| {
        (0..buf.area().width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect::<String>()
    };
    let find = |needle: &str| {
        (0..buf.area().height)
            .map(|y| (y, row_text(y)))
            .find(|(_, text)| text.contains(needle))
            .map(|(y, _)| y)
    };
    let (header, body, stream) = (
        find("steered").expect("steered header should render"),
        find("queued prompt").expect("steered body should render"),
        find("streaming answer").expect("in-flight turn should render"),
    );
    assert!(row_text(header).contains("sends after the current action"));
    assert!(
        body > stream,
        "steered entry renders below the in-flight turn"
    );
}

#[test]
fn interrupted_turn_kills_running_tool_blocks() {
    // The interrupt lands mid-tool: the block must reach a terminal state
    // (killed, keeping its streamed output) instead of vanishing, and the
    // committed turn must stop animating.
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({"command": "sleep 30"}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolOutput {
        tool: "run_shell".into(),
        parent: None,
        call_id: None,
        stdout: "partial output".into(),
        stderr: String::new(),
    });
    chat.update(ChatMessage::StreamCancelled);

    assert!(chat.in_flight.borrow().is_none());
    assert!(chat.interrupted, "turn committed as interrupted");
    assert!(!chat.has_running_tool_blocks(), "no block animates anymore");
    let turns = chat.turns.borrow();
    let turn = turns.last().unwrap();
    let blocks = turn.blocks.as_deref().unwrap();
    let Block::Tool(tool) = &blocks[0] else {
        panic!("expected the killed tool block");
    };
    assert!(!tool.is_running());
    drop(turns);

    let text = render_turn_lines(&chat, Some(1), 80).unwrap();
    assert!(text.contains("⏹"), "killed marker in the header: {text}");
    assert!(text.contains("killed"), "killed label: {text}");
    assert!(text.contains("partial"), "streamed output kept: {text}");
    assert!(
        text.contains("Took"),
        "killed block shows its duration: {text}"
    );
    assert!(!text.contains("Elapsed "), "the run is over: {text}");
}

#[test]
fn interrupted_text_turn_keeps_thinking_and_text() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ReasoningReceived {
        content: "thinking".into(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "partial reply".into(),
    });
    chat.update(ChatMessage::StreamError {
        error: "boom".into(),
    });
    let text = render_turn_lines(&chat, Some(1), 80).unwrap();
    assert!(text.contains("Thought"), "thinking finalized: {text}");
    assert!(text.contains("partial reply"));
    assert!(!text.contains("Thinking..."), "no frozen thinking header");
    assert!(chat.interrupted);
}

#[test]
fn retry_cut_drops_running_tools_and_keeps_the_resumed_reply() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "partial reply".into(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: Some("c1".into()),
        waiting: false,
    });
    // A retryable failure cuts the attempt: the running call belonged to
    // it and the retry re-issues whatever it still needs.
    chat.update(ChatMessage::AttemptCut);
    chat.update(ChatMessage::TokenReceived {
        content: "\n\nresumed".into(),
    });
    chat.update(ChatMessage::StreamDone);

    assert!(
        !chat.interrupted,
        "the retry commits a normal turn, not an interrupted one"
    );
    assert!(
        !chat.has_running_tool_blocks(),
        "the cut attempt's call is not left spinning"
    );
    let turns = chat.turns.borrow();
    let blocks = turns.last().unwrap().blocks.as_deref().unwrap();
    assert!(
        blocks.iter().all(|block| !matches!(block, Block::Tool(_))),
        "the cut call's block is gone from the reply"
    );
    drop(turns);
    let text = render_turn_lines(&chat, Some(1), 80).unwrap();
    assert!(text.contains("partial reply"), "{text}");
    assert!(text.contains("resumed"), "{text}");
    assert!(!text.contains("read_file"), "no dead tool block: {text}");
}

#[test]
fn timeout_killed_shell_finishes_as_killed() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({"command": "cargo build", "timeout_secs": 30}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "run_shell".into(),
        ok: false,
        output: "timeout 30s:\nsome partial output".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 30_100,
        call_id: None,
    });
    let text = render_turn_lines(&chat, None, 80).unwrap();
    assert!(
        text.contains("⏹"),
        "timeout kill shows the stop marker: {text}"
    );
    assert!(
        !text.contains("✗"),
        "a timeout kill is not a failure: {text}"
    );
    assert!(
        text.contains("timeout 30s"),
        "the timeout label stays: {text}"
    );
}

#[test]
fn shell_exit_failure_stays_failed() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "run_shell".into(),
        args: serde_json::json!({"command": "false"}),
        parent: None,
        call_id: None,
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "run_shell".into(),
        ok: false,
        output: "exit 1:\nboom".into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 12,
        call_id: None,
    });
    let text = render_turn_lines(&chat, None, 80).unwrap();
    assert!(
        text.contains("✗"),
        "real failure keeps the error marker: {text}"
    );
    assert!(!text.contains("⏹"), "no stop marker on a failure: {text}");
}

/// Cells painted with the search-match background, as `(x, y)` screen
/// positions.
fn search_tinted(buf: &ratatui::buffer::Buffer) -> Vec<(u16, u16)> {
    let bg = theme::search_match();
    let mut hits = Vec::new();
    for y in 0..buf.area().height {
        for x in 0..buf.area().width {
            if buf[(x, y)].bg == bg {
                hits.push((x, y));
            }
        }
    }
    hits
}

#[test]
fn search_tints_needle_cells_in_painted_rows() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut session = shuvarie_core::Session::new();
    session.push_user("alpha needle gamma");
    session.push_assistant("delta epsilon");
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load { session });

    chat.set_search(Some("needle".into()));
    let buf = draw(&chat, 80, 24);
    let hits = search_tinted(&buf);
    assert_eq!(
        hits.len(),
        "needle".chars().count(),
        "exactly the needle's cells are tinted: {hits:?}"
    );
    let row = hits.first().map_or(String::new(), |&(_, y)| {
        (0..buf.area().width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    });
    assert!(row.contains("needle"), "tinted row shows the needle");
    assert_eq!(
        chat.search_matches.get(),
        1,
        "the tooltip gets the on-screen match count"
    );

    chat.set_search(Some("delta".into()));
    let buf = draw(&chat, 80, 24);
    assert!(
        !search_tinted(&buf).is_empty(),
        "a new needle re-tints its own rows"
    );

    chat.set_search(None);
    let buf = draw(&chat, 80, 24);
    assert!(search_tinted(&buf).is_empty(), "closing clears the tint");
}

#[test]
fn search_tint_counts_only_visible_rows() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut session = shuvarie_core::Session::new();
    for i in 0..40 {
        session.push_user(format!("needle turn {i}"));
        session.push_assistant("filler");
    }
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load { session });
    chat.set_search(Some("needle".into()));
    draw(&chat, 80, 12);
    let visible = chat.search_matches.get();
    assert!(
        visible < 40,
        "only the viewport's matches are counted: {visible}"
    );
    assert!(visible > 0, "the sticky-bottom viewport shows matches");
}

/// The dimmed footer the core reports for a finished turn.
const FOOTER: &str = "Took 12.4s · anthropic/claude-sonnet-4-5 (plan)";

fn footer_meta(ms: u64) -> shuvarie_core::MessageMeta {
    shuvarie_core::MessageMeta {
        model_code: Some("anthropic/claude-sonnet-4-5".into()),
        scene: Some("plan".into()),
        duration_ms: Some(ms),
    }
}

/// A session whose single reply carries a footer.
fn session_with_footer() -> shuvarie_core::Session {
    let mut session = shuvarie_core::Session::new();
    session.push_user("go");
    session.push_assistant("done");
    session.message_meta.insert(1, footer_meta(12_400));
    session
}

#[test]
fn live_reply_renders_its_footer() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "done".into(),
    });
    // The core reports the turn's metadata just before its terminal event.
    chat.update(ChatMessage::TurnMeta {
        meta: footer_meta(12_400),
    });
    chat.update(ChatMessage::StreamDone);
    let reply = render_turn_lines(&chat, Some(1), 80).unwrap();
    assert!(reply.contains(FOOTER), "{reply}");
    assert!(
        reply.trim_end().ends_with(FOOTER),
        "the footer closes the turn: {reply}"
    );
    let prompt = render_turn_lines(&chat, Some(0), 80).unwrap();
    assert!(
        !prompt.contains("Took"),
        "user turns carry no footer: {prompt}"
    );
}

#[test]
fn footer_renders_only_under_the_turn_that_reported_it() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "first".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "one".into(),
    });
    chat.update(ChatMessage::StreamDone);
    chat.update(ChatMessage::BeginUserTurn {
        content: "second".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "two".into(),
    });
    chat.update(ChatMessage::TurnMeta {
        meta: footer_meta(12_400),
    });
    chat.update(ChatMessage::StreamDone);

    assert!(
        !render_turn_lines(&chat, Some(1), 80)
            .unwrap()
            .contains("Took"),
        "the first reply reports nothing"
    );
    assert!(
        render_turn_lines(&chat, Some(3), 80)
            .unwrap()
            .contains(FOOTER),
        "the second reply wears the footer"
    );
}

#[test]
fn reloaded_session_renders_the_stored_footer() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_footer(),
    });
    // The lazy slot's metadata must survive materialization.
    draw(&chat, 80, 20);
    let reply = render_turn_lines(&chat, Some(1), 79).unwrap();
    assert!(reply.contains(FOOTER), "{reply}");
    assert!(
        !render_turn_lines(&chat, Some(0), 79)
            .unwrap()
            .contains("Took"),
        "the prompt's stored row has no footer"
    );
}

#[test]
fn interrupted_turn_keeps_its_footer() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::TokenReceived {
        content: "half".into(),
    });
    chat.update(ChatMessage::TurnMeta {
        meta: footer_meta(12_400),
    });
    chat.update(ChatMessage::StreamCancelled);
    assert!(chat.interrupted, "the cut marks the turn");
    let reply = render_turn_lines(&chat, Some(1), 80).unwrap();
    assert!(reply.contains(FOOTER), "{reply}");

    // `render_turn_lines` never draws the marker; render the turn's cache
    // with it to pin the footer below it.
    let diags = BTreeMap::new();
    let env = ChatEnv {
        lsp_diagnostics: &diags,
        rev: 0,
        media: &chat.media,
    };
    let turns = chat.turns.borrow();
    let cache = render_turn_cache(
        &turns[1],
        1,
        TurnFlags {
            in_flight: false,
            interrupted_marker: true,
        },
        80,
        &env,
        chat.env_rev,
    )
    .unwrap();
    let rows: Vec<String> = cache
        .segs
        .iter()
        .flat_map(|seg| seg.segment.flattened())
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
        .collect();
    let marker = rows
        .iter()
        .position(|row| row.contains("(interrupted)"))
        .expect("the marker renders");
    let footer = rows
        .iter()
        .position(|row| row.contains("Took"))
        .expect("the footer renders");
    assert!(marker < footer, "marker over timing: {rows:?}");
}

#[test]
fn footerless_turn_reports_nothing() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::TokenReceived {
        content: "done".into(),
    });
    // An all-unknown report (a model outside the catalog, a turn whose
    // clock never started) renders nothing rather than a blank line.
    chat.update(ChatMessage::TurnMeta {
        meta: shuvarie_core::MessageMeta::default(),
    });
    chat.update(ChatMessage::StreamDone);
    let reply = render_turn_lines(&chat, Some(0), 80).unwrap();
    assert!(!reply.contains("Took"), "{reply}");
    assert!(
        chat.turns.borrow()[0].meta.is_some(),
        "reported, just empty"
    );
    assert_eq!(chat.turns.borrow()[0].est.meta_rows, 0);
}

#[test]
fn footer_estimate_matches_the_measured_height() {
    for width in [80u16, 60, 40] {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_footer(),
        });
        draw(&chat, width, 40);
        let measured = chat.turns.borrow()[1].height(width - 1, chat.env_rev);
        let est = chat.turns.borrow()[1].est.height(width - 1);
        assert_eq!(
            est, measured,
            "width {width}: the footer's rows must be in the estimate too"
        );
    }
}

#[test]
fn footer_wrap_stays_inside_the_turn() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session_with_footer(),
    });
    // 24 content columns cannot hold `anthropic/claude-sonnet-4-5` (27
    // columns) on one row, so the footer wraps over several.
    draw(&chat, 25, 40);
    let measured = chat.turns.borrow()[1].height(24, chat.env_rev);
    let est = chat.turns.borrow()[1].est.height(24);
    // The estimate wraps greedily, so a word wider than the viewport can
    // cost the rendered line one row more; it never costs fewer.
    assert!(
        measured == est || measured == est + 1,
        "measured {measured} vs estimate {est} at width 24"
    );
    assert!(measured > chat.turns.borrow()[0].height(24, chat.env_rev));
}
/// A subagent spawn is one block in the main chat: its inner tool calls,
/// text and reasoning land inside the block (for the drawer), never as
/// main-chat blocks.
#[test]
fn subagent_inner_activity_stays_inside_its_block() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::SubagentStarted {
        instruction: "look around".into(),
        call_id: Some("call-1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::SubagentReasoning {
        parent: "call-1".into(),
        text: "thinking".into(),
    });
    chat.update(ChatMessage::SubagentText {
        parent: "call-1".into(),
        text: "looking".into(),
    });
    chat.update(ChatMessage::ToolStarted {
        name: "grep".into(),
        args: serde_json::json!({ "pattern": "x" }),
        parent: Some("call-1".into()),
        call_id: Some("t1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::ToolFinished {
        name: "grep".into(),
        ok: true,
        output: "hit".into(),
        parent: Some("call-1".into()),
        file_change: None,
        streams: None,
        duration_ms: 3,
        call_id: Some("t1".into()),
    });
    chat.update(ChatMessage::SubagentFinished {
        ok: true,
        duration_ms: 40,
        call_id: Some("call-1".into()),
    });
    let text = render_turn_lines(&chat, None, 80).unwrap();
    assert_eq!(
        text.matches("subagent").count(),
        1,
        "exactly one subagent row in the main chat: {text}"
    );
    assert!(
        !text.contains("grep"),
        "the inner tool call is not a main-chat block: {text}"
    );
    let in_flight = chat.in_flight.borrow();
    let blocks = in_flight.as_ref().unwrap().blocks.as_deref().unwrap();
    assert_eq!(blocks.len(), 1, "one block for the whole spawn");
    let Block::Subagent(subagent) = &blocks[0] else {
        panic!("expected a subagent block");
    };
    assert_eq!(subagent.status(), SubagentStatus::Ok);
    assert_eq!(
        subagent.inner_len(),
        3,
        "reasoning + text + the inner tool call"
    );
}

/// Expanding a subagent block (Enter on a focused block, a click, or
/// Ctrl+O) opens the drawer; the same toggle closes it, and Esc closes it.
#[test]
fn expanding_a_subagent_opens_the_drawer_and_esc_closes_it() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::SubagentStarted {
        instruction: "look around".into(),
        call_id: Some("call-1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::SubagentText {
        parent: "call-1".into(),
        text: "found it".into(),
    });
    assert!(!chat.is_drawer_open());
    let addr = BlockAddr { turn: 1, block: 0 };
    // Focus-Enter goes through toggle_focused.
    chat.toggle_focused(addr);
    assert!(
        chat.is_drawer_open(),
        "Enter on a focused subagent opens it"
    );
    chat.update(ChatMessage::Drawer(DrawerMove::Close));
    assert!(!chat.is_drawer_open(), "Esc closes the drawer");

    // The same toggle closes it again.
    chat.toggle_focused(addr);
    assert!(chat.is_drawer_open());
    chat.toggle_focused(addr);
    assert!(!chat.is_drawer_open(), "a second toggle closes it");

    // Ctrl+O on a non-subagent block opens the newest subagent's drawer.
    chat.update(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({ "path": "x" }),
        parent: None,
        call_id: Some("r1".into()),
        waiting: false,
    });
    let tool_addr = BlockAddr { turn: 1, block: 1 };
    chat.update(ChatMessage::OpenSubagent { addr: tool_addr });
    assert!(
        chat.is_drawer_open(),
        "Ctrl+O falls back to the newest subagent"
    );
}

/// A reloaded session rebuilds the subagent as one block with its inner
/// chat available to the drawer, and no inline inner tools.
#[test]
fn reloaded_subagent_record_is_one_block_with_its_transcript() {
    let mut session = shuvarie_core::Session::new();
    session.push_user("go");
    session.push_assistant("done");
    session.tool_records.push(ToolRecord {
        name: shuvarie_llm::SUBAGENT_TOOL_NAME.into(),
        args_json: serde_json::json!({ "instruction": "look around" }).to_string(),
        output: "summary".into(),
        stderr: String::new(),
        ok: true,
        killed: false,
        worker: None,
        message_id: 2,
        message_seq: 1,
        file_change: None,
        original_content: None,
        new_content: None,
        duration_ms: 1_500,
        transcript: vec![
            shuvarie_core::tool_record::SubagentItem::Text {
                text: "looking".into(),
            },
            shuvarie_core::tool_record::SubagentItem::Tool {
                name: "grep".into(),
                args_json: r#"{"pattern":"x"}"#.into(),
                output: "hit".into(),
                stderr: String::new(),
                ok: true,
                killed: false,
                duration_ms: 4,
                file_change: None,
            },
        ],
    });
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load { session });
    // Render the chat once so the lazy turn materializes its blocks.
    draw(&chat, 80, 20);
    let text = render_turn_lines(&chat, Some(1), 80).unwrap();
    assert!(text.contains("subagent"), "{text}");
    let turns = chat.turns.borrow();
    let blocks = turns[1].blocks.as_deref().unwrap();
    assert!(
        blocks.iter().all(|block| !matches!(block, Block::Tool(_))),
        "no inline tool blocks on reload"
    );
    let subagent = blocks
        .iter()
        .find_map(Block::as_subagent)
        .expect("a subagent block");
    assert_eq!(subagent.status(), SubagentStatus::Ok);
    assert_eq!(subagent.inner_len(), 2);
}

/// Clicking a subagent block's header row opens the drawer holding the
/// subagent's own chat — the same target Enter on a focused block and
/// Ctrl+O hit — and leaves the block focused.
#[test]
fn click_on_a_subagent_block_opens_the_drawer() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "go".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::SubagentStarted {
        instruction: "look around".into(),
        call_id: Some("call-1".into()),
        waiting: false,
    });
    chat.update(ChatMessage::SubagentText {
        parent: "call-1".into(),
        text: "found it".into(),
    });
    let addr = BlockAddr { turn: 1, block: 0 };
    assert!(!chat.is_drawer_open());

    let buf = draw(&chat, 80, 20);
    let rect = chat.history_rect.get();
    let (col, row) = row_with(&buf, "subagent").expect("subagent header painted");
    click(&mut chat, rect.x + col, row);
    assert!(chat.is_drawer_open(), "the click opens the drawer");
    assert_eq!(
        chat.take_pending_focus(),
        Some(addr),
        "the block takes focus"
    );
}
