use super::*;
use ratatui::{Terminal, backend::TestBackend};
use shuvarie_core::tool_record::ToolRecord;
use termina::event::Modifiers;

use crate::tui::utils::hint_label;
use crate::tui::workspace::WorkspaceInfo;

fn todo_record(args_json: &str) -> ToolRecord {
    ToolRecord {
        name: "todo".into(),
        args_json: args_json.into(),
        output: String::new(),
        stderr: String::new(),
        ok: true,
        killed: false,
        worker: None,
        message_id: 1,
        message_seq: 0,
        file_change: None,
        original_content: None,
        new_content: None,
        duration_ms: 0,
        transcript: Vec::new(),
    }
}

fn todo_finish(output: &str) -> SessionMessage {
    SessionMessage::Chat(ChatMessage::ToolFinished {
        name: "todo".into(),
        ok: true,
        output: output.into(),
        parent: None,
        file_change: None,
        streams: None,
        duration_ms: 0,
        call_id: None,
    })
}

pub(in crate::tui::session) fn draw(
    screen: &mut SessionScreen,
    w: u16,
    h: u16,
) -> ratatui::buffer::Buffer {
    screen.layout(Rect::new(0, 0, w, h));
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| screen.view(frame, frame.area()))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn key(screen: &SessionScreen, code: KeyCode) -> Option<SessionMessage> {
    screen.map_event(&termina::event::KeyEvent::new(
        code,
        termina::event::Modifiers::NONE,
    ))
}

fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
    (0..buf.area().width)
        .map(|x| buf[(x, y)].symbol().to_string())
        .collect()
}

fn text(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.clone())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Row text of the content pane only (sidebar is 30 cols + 1 gutter).
pub(in crate::tui::session) fn content_row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
    (31..buf.area().width)
        .map(|x| buf[(x, y)].symbol().to_string())
        .collect()
}

#[test]
fn todo_tool_finish_fills_working_strip() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish(
        "Chapter 1 (0/2 done)\n  #1 [ ] plan it\n  #2 [~] write tests",
    ));
    assert_eq!(screen.working_todos.len(), 1);
    assert_eq!(screen.working_todos[0].id, 2);
    assert_eq!(screen.working_todos[0].text, "write tests");
}

#[test]
fn todo_tool_finish_retains_the_full_list_for_the_popup() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish(
        "Chapter 1 \"Setup\" (1/3 done)\n  #1 [x] plan it\n  #2 [~] write tests\n  #3 [ ] ship it",
    ));
    let chapter = screen.todo_chapter();
    assert_eq!(chapter.id, 1);
    assert_eq!(chapter.title, "Setup");
    let todos = &chapter.items;
    assert_eq!(todos.len(), 3, "every item, not just the working ones");
    assert_eq!(
        todos[0].status,
        shuvarie_core::tools::todos::TodoStatus::Done
    );
    assert_eq!(todos[2].text, "ship it");
    assert_eq!(
        screen.working_todos.len(),
        1,
        "the strip stays in-progress only"
    );

    screen.update(todo_finish("Chapter 1 \"Setup\" (none)"));
    assert!(
        screen.todo_chapter().items.is_empty(),
        "an emptied list clears the snapshot"
    );
}

#[test]
fn todo_tool_finish_with_empty_list_clears_state() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish("Chapter 1 (0/1 done)\n  #1 [~] write tests"));
    screen.update(todo_finish("Removed #1\n\nChapter 1 (none)"));
    assert!(screen.working_todos.is_empty());
    assert_eq!(
        (screen.sidebar.todos_done, screen.sidebar.todos_total),
        (0, 0)
    );
}

#[test]
fn switching_chapters_moves_the_strip_and_the_counts() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish(
        "Chapter 1 (1/2 done)\n  #1 [x] plan it\n  #2 [~] write tests",
    ));
    // A new chapter (empty), then items added to it.
    screen.update(todo_finish(
        "Started chapter 2 \"Auth refactor\"\n\nChapter 2 \"Auth refactor\" (none)",
    ));
    assert_eq!(screen.todo_chapter().id, 2);
    assert!(screen.working_todos.is_empty(), "the new chapter is empty");

    screen.update(todo_finish(
        "Added #3 \"migrate\"\n\nChapter 2 \"Auth refactor\" (0/1 done)\n  #3 [ ] migrate",
    ));
    assert_eq!(screen.todo_chapter().items.len(), 1);
    assert_eq!(
        (screen.sidebar.todos_done, screen.sidebar.todos_total),
        (0, 1)
    );

    // Back to chapter 1: its own items and counts come back.
    screen.update(todo_finish(
        "Switched to chapter 1\n\nChapter 1 (1/2 done)\n  #1 [x] plan it\n  #2 [~] write tests",
    ));
    assert_eq!(screen.todo_chapter().id, 1);
    assert_eq!(screen.working_todos[0].text, "write tests");
    assert_eq!(
        (screen.sidebar.todos_done, screen.sidebar.todos_total),
        (1, 2)
    );
}

#[test]
fn chapters_overview_leaves_the_snapshot_alone() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish("Chapter 1 (0/1 done)\n  #1 [~] write tests"));
    screen.update(todo_finish(
        "Chapters (2, current #1)\n  #1 [current] (0/1 done)\n  #2 \"Docs\" (none)",
    ));
    assert_eq!(screen.todo_chapter().id, 1);
    assert_eq!(screen.working_todos.len(), 1);
}

#[test]
fn loaded_session_restores_context_metrics_in_sidebar() {
    let mut screen = SessionScreen::new();
    screen.sidebar.update(SidebarMessage::UpdateConfig {
        context_length: Some(200_000),
        peaks: None,
    });
    let mut session = shuvarie_core::Session::new();
    session.push_user("go");
    session.push_assistant("ok");
    session.last_usage = Some(
        TokenUsage::new()
            .input_tokens(Some(500))
            .output_tokens(Some(200))
            .total_tokens(Some(20_200))
            .cached_input_tokens(Some(19_400)),
    );
    screen.update(SessionMessage::Loaded {
        id: uuid::Uuid::now_v7(),
        title: "t".into(),
        session,
    });

    let rendered = text(screen.sidebar.rendered_lines());
    assert!(
        rendered.contains("20.2k/200k (10%)"),
        "restored request seeds the anchor: {rendered}"
    );
    assert!(rendered.contains("R20k"), "body: {rendered}");
    assert!(rendered.contains("CH97%"), "body: {rendered}");

    screen.update(SessionMessage::Reset);
    let rendered = text(screen.sidebar.rendered_lines());
    assert!(
        !rendered.contains("R20k") && !rendered.contains("CH97%"),
        "reset drops the restored metrics: {rendered}"
    );
}

/// A refused or failed `/compact` exits through `ShowError` with no
/// compacted reload; the conversation did not change, so the sidebar's
/// latest-request metrics (occupancy, read tokens, cache hit) must
/// survive the attempt instead of staying blanked until the next turn.
#[test]
fn failed_compaction_keeps_sidebar_request_metrics() {
    let mut screen = SessionScreen::new();
    screen.sidebar.update(SidebarMessage::UpdateConfig {
        context_length: Some(200_000),
        peaks: None,
    });
    screen.update(SessionMessage::UsageUpdate {
        usage: TokenUsage::new().total_tokens(Some(84_000)),
        cost: 0.0,
        context_tokens: Some(84_000),
    });

    screen.update(SessionMessage::CompactionStarted);
    screen.update(SessionMessage::ShowError {
        error: "nothing to compact — everything before the kept recent messages is already \
                summarized"
            .into(),
    });

    let rendered = text(screen.sidebar.rendered_lines());
    assert!(
        rendered.contains("84k/200k (42%)"),
        "a failed compact keeps the occupancy anchor: {rendered}"
    );
    assert!(rendered.contains("R84k"), "body: {rendered}");
}

/// A successful `/compact` reloads the session; the kept tail's last
/// request is the newest measured one, so the reseed restores the
/// request metrics (which can still overstate until the next turn).
#[test]
fn compacted_reload_reseeds_sidebar_request_metrics() {
    let mut screen = SessionScreen::new();
    screen.sidebar.update(SidebarMessage::UpdateConfig {
        context_length: Some(200_000),
        peaks: None,
    });
    screen.update(SessionMessage::UsageUpdate {
        usage: TokenUsage::new().total_tokens(Some(84_000)),
        cost: 0.0,
        context_tokens: Some(84_000),
    });

    screen.update(SessionMessage::CompactionStarted);
    let mut session = shuvarie_core::Session::new();
    session.last_usage = Some(
        TokenUsage::new()
            .input_tokens(Some(500))
            .output_tokens(Some(200))
            .total_tokens(Some(20_200))
            .cached_input_tokens(Some(19_400)),
    );
    screen.update(SessionMessage::SessionCompacted { session });

    let rendered = text(screen.sidebar.rendered_lines());
    assert!(
        rendered.contains("20.2k/200k (10%)"),
        "compacted reload reseeds the anchor: {rendered}"
    );
    assert!(rendered.contains("R20k"), "body: {rendered}");
    assert!(rendered.contains("CH97%"), "body: {rendered}");
}

#[test]
fn loaded_session_replays_working_todos() {
    let mut screen = SessionScreen::new();
    let mut session = shuvarie_core::Session::new();
    session.push_user("go");
    session.push_assistant("ok");
    session.tool_records = vec![todo_record(
        r#"{"op":"add","text":"write tests","status":"in_progress"}"#,
    )];
    screen.update(SessionMessage::Loaded {
        id: uuid::Uuid::now_v7(),
        title: "t".into(),
        session,
    });
    assert_eq!(screen.working_todos.len(), 1);
    assert_eq!(screen.working_todos[0].text, "write tests");
}

#[test]
fn reset_clears_working_todos() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish("Chapter 1 (0/1 done)\n  #1 [~] write tests"));
    screen.update(SessionMessage::Reset);
    assert!(screen.working_todos.is_empty());
}

fn goal(id: u64, objective: &str, status: shuvarie_core::GoalStatus) -> shuvarie_core::Goal {
    shuvarie_core::Goal {
        id,
        objective: objective.into(),
        status,
        summary: None,
        continuations: 0,
        started_ms: 0,
    }
}

#[test]
fn active_goal_shows_an_indicator_above_the_composer() {
    use shuvarie_core::GoalStatus;

    let mut screen = SessionScreen::new();
    // No goal: the indicator row is absent and the composer keeps its place.
    let buf = draw(&mut screen, 80, 24);
    let without_goal: String = (0..24).map(|y| row_text(&buf, y)).collect();
    assert!(
        !without_goal.contains("Active Goal"),
        "no indicator row without a goal: {without_goal:?}"
    );

    screen.update(SessionMessage::SetGoals {
        goals: vec![goal(1, "Make the build green", GoalStatus::Active)],
    });
    assert_eq!(
        screen.active_goal().map(|goal| goal.id),
        Some(1),
        "the active goal is tracked"
    );
    let buf = draw(&mut screen, 80, 24);
    let rows: String = (0..24).map(|y| row_text(&buf, y)).collect();
    assert!(
        rows.contains("Active Goal #1"),
        "the indicator names the active goal above the composer: {rows:?}"
    );
    assert!(
        rows.contains("Make the build green"),
        "and shows its objective: {rows:?}"
    );
}

#[test]
fn closed_goal_drops_the_indicator_and_reset_clears_goals() {
    use shuvarie_core::GoalStatus;

    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::SetGoals {
        goals: vec![
            goal(1, "Old goal", GoalStatus::Cancelled),
            goal(2, "Current goal", GoalStatus::Active),
        ],
    });
    // Only an active goal drives the indicator: once the tool completes it,
    // the row leaves the composer alone.
    screen.update(SessionMessage::SetGoals {
        goals: vec![
            goal(1, "Old goal", GoalStatus::Cancelled),
            goal(2, "Current goal", GoalStatus::Completed),
        ],
    });
    assert!(screen.active_goal().is_none());
    let buf = draw(&mut screen, 80, 24);
    let rows: String = (0..24).map(|y| row_text(&buf, y)).collect();
    assert!(!rows.contains("Active Goal"), "{rows:?}");

    // A session reset drops the board (and the sidebar's Goals section).
    screen.update(SessionMessage::SetGoals {
        goals: vec![goal(3, "In flight", GoalStatus::Active)],
    });
    screen.update(SessionMessage::Reset);
    assert!(screen.goals.is_empty());
    assert!(screen.active_goal().is_none());
    assert!(screen.sidebar.goals.is_empty());
}

#[test]
fn gen_title_availability_tracks_session_and_first_prompt() {
    fn available(screen: &SessionScreen, action: CommandAction) -> bool {
        screen.slash.available(action)
    }

    let mut screen = SessionScreen::new();
    // A fresh screen has neither a session nor a user prompt.
    assert!(screen.session_id.is_none());
    screen.update(SessionMessage::SpinnerUpdate);
    assert!(!available(&screen, CommandAction::GenTitle));

    // A loaded session with a user prompt enables the command.
    let mut session = shuvarie_core::Session::new();
    session.push_user("go");
    session.push_assistant("ok");
    screen.update(SessionMessage::Loaded {
        id: uuid::Uuid::now_v7(),
        title: "t".into(),
        session,
    });
    // Availability resyncs on the next update.
    screen.update(SessionMessage::SpinnerUpdate);
    assert!(available(&screen, CommandAction::GenTitle));

    // Resetting back to a fresh screen hides it again.
    screen.update(SessionMessage::Reset);
    screen.update(SessionMessage::SpinnerUpdate);
    assert!(!available(&screen, CommandAction::GenTitle));
}

/// A peak/off-peak schedule fixture, resolved the way the catalog's own
/// entries are: a provider-wide window list.
fn peak_schedule_fixture() -> shuvarie_core::peaks::PeakSchedule {
    let provider: selune::Provider = serde_json::from_value(serde_json::json!({
        "name": "Test",
        "id": "test",
        "peaks": { "periods": [{ "start": "09:00", "end": "12:00" }] },
        "models": [{
            "id": "m",
            "modelCode": "m",
            "name": "M",
            "reasoning": false,
            "attachment": false,
            "limit": {},
            "cost": {}
        }]
    }))
    .expect("fixture provider");
    shuvarie_core::peaks::PeakSchedule::resolve(&provider, "m").expect("fixture schedule")
}

#[test]
fn peak_table_availability_follows_the_active_schedule() {
    fn available(screen: &SessionScreen, action: CommandAction) -> bool {
        screen.slash.available(action)
    }

    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::SpinnerUpdate);
    assert!(
        !available(&screen, CommandAction::PeakTable),
        "no schedule, no table"
    );

    screen.update(SessionMessage::UpdateConfig {
        provider: Some("DeepSeek".into()),
        model: Some("deepseek-v4-pro".into()),
        model_display: None,
        variant: None,
        context_length: None,
        peaks: Some(peak_schedule_fixture()),
    });
    // Availability resyncs on the next update (the sidebar carries the
    // schedule; `sync_slash` runs before the message is applied).
    screen.update(SessionMessage::SpinnerUpdate);
    assert!(available(&screen, CommandAction::PeakTable));

    // Switching to a model the catalog bills flat hides it again.
    screen.update(SessionMessage::UpdateConfig {
        provider: Some("Anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        model_display: None,
        variant: None,
        context_length: None,
        peaks: None,
    });
    screen.update(SessionMessage::SpinnerUpdate);
    assert!(!available(&screen, CommandAction::PeakTable));

    // The alias still parses to the builtin action: whether the model has a
    // schedule is the app's call (it reports the refusal).
    screen.input.buffer.set("/peak-table");
    assert!(matches!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .as_slice(),
        [SessionEffect::RunCommand {
            action: CommandRef::Builtin(CommandAction::PeakTable),
            args: None
        }]
    ));
}

#[test]
fn working_strip_renders_below_title_and_takes_layout_space() {
    let mut screen = SessionScreen::new();
    screen.session_title = Some("T".into());
    screen.chat.update(ChatMessage::BeginUserTurn {
        content: "first prompt".into(),
        attachments: Vec::new(),
    });
    screen.update(todo_finish(
        "Chapter 1 (0/1 done)\n  #1 [~] refactor the parser",
    ));
    let buf = draw(&mut screen, 80, 24);
    assert_eq!(row_text(&buf, 0).trim(), "T", "title row");
    let strip = row_text(&buf, 1);
    assert!(strip.contains("~ #1"), "strip row 1: {strip:?}");
    assert!(
        strip.contains("refactor the parser"),
        "strip row 1: {strip:?}"
    );
    let chat_row = row_text(&buf, 3);
    assert!(
        chat_row.contains("first prompt"),
        "history starts below the strip: {chat_row:?}"
    );
}

#[test]
fn provider_model_renders_right_aligned_on_status_row() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::UpdateConfig {
        provider: Some("Anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        model_display: None,
        variant: None,
        context_length: Some(200_000),
        peaks: None,
    });
    assert_eq!(screen.provider.as_deref(), Some("Anthropic"));
    assert_eq!(screen.model.as_deref(), Some("claude-sonnet-4-5"));

    let buf = draw(&mut screen, 80, 24);
    let status_row = content_row_text(&buf, 22);
    assert!(
        status_row.ends_with("Anthropic:claude-sonnet-4-5"),
        "status row: {status_row:?}"
    );
    let sidebar_row = row_text(&buf, 2);
    assert!(
        !sidebar_row.contains("Anthropic"),
        "sidebar must not show the provider: {sidebar_row:?}"
    );
}

#[test]
fn model_display_name_renders_instead_of_the_model_id() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::UpdateConfig {
        provider: Some("Anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        model_display: Some("Claude Sonnet 4.5".into()),
        variant: None,
        context_length: Some(200_000),
        peaks: None,
    });

    let buf = draw(&mut screen, 80, 24);
    let status_row = content_row_text(&buf, 22);
    assert!(
        status_row.ends_with("Anthropic:Claude Sonnet 4.5"),
        "status row: {status_row:?}"
    );
    assert!(
        !status_row.contains("claude-sonnet-4-5"),
        "the model id must not show when a display name is known: {status_row:?}"
    );
}

#[test]
fn variant_renders_after_the_model_on_status_row() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::UpdateConfig {
        provider: Some("Anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        model_display: None,
        variant: Some("high".into()),
        context_length: Some(200_000),
        peaks: None,
    });

    let buf = draw(&mut screen, 80, 24);
    let status_row = content_row_text(&buf, 22);
    assert!(
        status_row.ends_with("Anthropic:claude-sonnet-4-5:high"),
        "status row: {status_row:?}"
    );

    screen.update(SessionMessage::UpdateConfig {
        provider: Some("Anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        model_display: None,
        variant: None,
        context_length: Some(200_000),
        peaks: None,
    });
    let buf = draw(&mut screen, 80, 24);
    let status_row = content_row_text(&buf, 22);
    assert!(
        status_row.ends_with("Anthropic:claude-sonnet-4-5"),
        "variant dropped from the display when unset: {status_row:?}"
    );
}

#[test]
fn variant_renders_after_the_model_display_name() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::UpdateConfig {
        provider: Some("Anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        model_display: Some("Claude Sonnet 4.5".into()),
        variant: Some("high".into()),
        context_length: Some(200_000),
        peaks: None,
    });

    let buf = draw(&mut screen, 80, 24);
    let status_row = content_row_text(&buf, 22);
    assert!(
        status_row.ends_with("Anthropic:Claude Sonnet 4.5:high"),
        "status row: {status_row:?}"
    );
}

#[test]
fn working_strip_hidden_when_nothing_in_progress() {
    let mut screen = SessionScreen::new();
    screen.chat.update(ChatMessage::BeginUserTurn {
        content: "first prompt".into(),
        attachments: Vec::new(),
    });
    let buf = draw(&mut screen, 80, 24);
    assert!(
        content_row_text(&buf, 1).trim().is_empty(),
        "no strip row when no todos: {:?}",
        content_row_text(&buf, 1)
    );
    let chat_row = content_row_text(&buf, 2);
    assert!(
        chat_row.contains("first prompt"),
        "history starts right below the title: {chat_row:?}"
    );
}

#[test]
fn working_strip_caps_rows_with_overflow_hint() {
    let mut screen = SessionScreen::new();
    let rows = (1..=4)
        .map(|i| format!("  #{i} [~] task number {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    screen.update(todo_finish(&format!("Chapter 1 (0/4 done)\n{rows}")));
    assert_eq!(screen.working_todos.len(), 4);
    let buf = draw(&mut screen, 80, 24);
    let strip = (1..5)
        .map(|y| row_text(&buf, y as u16))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        strip.contains("task number 3"),
        "capped at 3 items: {strip:?}"
    );
    assert!(
        !strip.contains("task number 4"),
        "capped at 3 items: {strip:?}"
    );
    assert!(strip.contains("+1 more in progress"), "overflow: {strip:?}");
}

#[test]
fn working_strip_truncates_long_text() {
    let mut screen = SessionScreen::new();
    screen.update(todo_finish(
        "Chapter 1 (0/1 done)\n  #1 [~] a very long todo text that should be cut off before the end",
    ));
    let buf = draw(&mut screen, 60, 24);
    let strip = content_row_text(&buf, 1);
    assert!(strip.contains('…'), "elided: {strip:?}");
    assert!(
        !strip.contains("before the end"),
        "truncated to strip width: {strip:?}"
    );
}

fn retry_screen(seconds: u64, attempt: usize) -> SessionScreen {
    retry_screen_with("connection reset by peer (os error 104)", seconds, attempt)
}

fn retry_screen_with(message: &str, seconds: u64, attempt: usize) -> SessionScreen {
    let mut screen = SessionScreen::new();
    screen.retry = Some(RetryWait::new(
        "Connection reset".into(),
        message,
        attempt,
        10,
        std::time::Instant::now() + std::time::Duration::from_secs(seconds),
    ));
    screen
}

fn find_row(buf: &ratatui::buffer::Buffer, needle: &str) -> (u16, String) {
    (0..buf.area().height)
        .map(|y| (y, row_text(buf, y)))
        .find(|(_, text)| text.contains(needle))
        .unwrap_or_else(|| panic!("row containing {needle:?} should render"))
}

#[test]
fn retry_countdown_renders_in_status_row() {
    let buf = draw(&mut retry_screen(3, 1), 100, 24);
    let (y, text) = find_row(&buf, "Retry in");
    assert!(
        text.contains("connection reset by peer (os error 104). Retry in 3s [1/10]"),
        "row {y}: {text:?}"
    );
}

#[test]
fn retry_countdown_ceils_remaining_seconds() {
    let buf = draw(&mut retry_screen(4, 2), 100, 24);
    let (_, text) = find_row(&buf, "Retry in");
    assert!(text.contains("Retry in 4s [2/10]"), "ceil: {text:?}");
}

#[test]
fn retry_countdown_is_red() {
    let _guard = crate::tui::theme::lock_for_tests();
    let buf = draw(&mut retry_screen(3, 1), 100, 24);
    let (y, text) = find_row(&buf, "Retry in");
    let col = text.find("connection reset").unwrap() as u16;
    assert_eq!(
        buf[(col, y)].fg,
        theme::error(),
        "countdown text renders in ERROR color"
    );
}

#[test]
fn retry_scheduled_sets_busy_and_state() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::RetryScheduled {
        reason: "Connection timed out".into(),
        message: "error sending request: operation timed out".into(),
        attempt: 3,
        max_attempts: 10,
        delay_ms: 10_000,
    });
    let retry = screen.retry.as_ref().expect("retry state");
    assert_eq!(retry.message, "error sending request: operation timed out");
    assert_eq!(retry.attempt, 3);
    assert_eq!(retry.max_attempts, 10);
    assert!(screen.is_busy());
    assert_eq!(screen.busy_kind, BusyKind::Waiting);
}

/// The retry row leads with the turn's own error text, not the core's
/// generic `Turn error` label: a 429 body and a dropped socket need to read
/// differently to be worth anything.
#[test]
fn retry_row_shows_the_turn_error_not_the_kind_label() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::RetryScheduled {
        reason: "Turn error".into(),
        message: "429 rate limit exceeded".into(),
        attempt: 1,
        max_attempts: 3,
        delay_ms: 2_000,
    });
    let buf = draw(&mut screen, 100, 24);
    let (_, text) = find_row(&buf, "Retry in");
    assert!(
        text.contains("429 rate limit exceeded. Retry in 2s [1/3]"),
        "the row carries the failure: {text:?}"
    );
    assert!(
        !text.contains("Turn error"),
        "the fixed label never stands in for a real message: {text:?}"
    );
}

/// A provider that reports nothing leaves the short kind label in the row,
/// with no dangling separator in front of the countdown.
#[test]
fn a_blank_failure_message_falls_back_to_the_kind_label() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::RetryScheduled {
        reason: "Connection reset".into(),
        message: "  \n\t ".into(),
        attempt: 2,
        max_attempts: 10,
        delay_ms: 4_000,
    });
    let buf = draw(&mut screen, 100, 24);
    let (_, text) = find_row(&buf, "Retry in");
    assert!(
        text.contains("Connection reset. Retry in 4s [2/10]"),
        "fallback: {text:?}"
    );
}

/// A multi-line provider body collapses onto the single status row, and a
/// body longer than the row is elided without eating the countdown.
#[test]
fn a_long_failure_message_elides_before_the_countdown() {
    let message = format!(
        "500 Internal Server Error\n{{\"error\":{{\"message\":\"{}\"}}}}",
        "upstream failed ".repeat(20)
    );
    let buf = draw(&mut retry_screen_with(&message, 3, 1), 100, 24);
    let (_, text) = find_row(&buf, "Retry in");
    assert!(
        text.contains("500 Internal Server Error {"),
        "one line: {text:?}"
    );
    assert!(text.contains('…'), "elided: {text:?}");
    assert!(
        text.trim_end().ends_with("Retry in 3s [1/10]"),
        "the countdown stays whole: {text:?}"
    );
}

#[test]
fn compaction_events_drive_busy_state() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Chat(ChatMessage::StreamError {
        error: "context budget exceeded — compacting session history and continuing".into(),
    }));
    assert!(!screen.is_busy());

    screen.update(SessionMessage::CompactionStarted);
    assert!(screen.is_busy());
    assert_eq!(screen.busy_kind, BusyKind::Waiting);
    assert_eq!(screen.status.as_deref(), Some("Compacting context..."));

    screen.update(SessionMessage::CompactionFinished);
    assert!(screen.is_busy());
    assert_eq!(screen.busy_kind, BusyKind::Generating);
    assert_eq!(
        screen.status.as_deref(),
        Some("Resuming after compaction...")
    );
}

#[test]
fn compaction_busy_stays_armed_across_turn_reverted() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::CompactionStarted);
    screen.update(SessionMessage::CompactionFinished);

    screen.update(SessionMessage::Forked {
        session: shuvarie_core::Session::new(),
        prompt: None,
    });
    assert!(screen.is_busy());
    assert_eq!(
        screen.status.as_deref(),
        Some("Resuming after compaction...")
    );
}

#[test]
fn stream_activity_after_compaction_refreshes_status() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::CompactionStarted);
    screen.update(SessionMessage::CompactionFinished);

    screen.update(SessionMessage::Chat(ChatMessage::ToolStarted {
        name: "read_file".into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: None,
        waiting: false,
    }));
    assert!(screen.is_busy());
    assert_eq!(screen.busy_kind, BusyKind::Tool);
    assert_eq!(screen.status.as_deref(), Some("Calling tool: read_file"));
}

#[test]
fn stream_error_after_compaction_clears_busy() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::CompactionStarted);
    screen.update(SessionMessage::CompactionFinished);
    assert!(screen.is_busy());

    screen.update(SessionMessage::Chat(ChatMessage::StreamError {
        error: "provider unreachable".into(),
    }));
    assert!(!screen.is_busy());
    assert_eq!(
        screen.status.as_deref(),
        Some("error: provider unreachable")
    );
}

#[test]
fn stream_error_clears_retry() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::RetryScheduled {
        reason: "Connection reset".into(),
        message: "connection reset by peer".into(),
        attempt: 1,
        max_attempts: 10,
        delay_ms: 3_000,
    });
    screen.update(SessionMessage::Chat(ChatMessage::StreamError {
        error: "Connection reset".into(),
    }));
    assert!(screen.retry.is_none());
    assert!(!screen.is_busy());
    assert_eq!(screen.status.as_deref(), Some("error: Connection reset"));
}

#[test]
fn reset_and_turn_reverted_clear_retry() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::RetryScheduled {
        reason: "Connection reset".into(),
        message: "connection reset by peer".into(),
        attempt: 1,
        max_attempts: 10,
        delay_ms: 3_000,
    });
    screen.update(SessionMessage::Reset);
    assert!(screen.retry.is_none());

    screen.update(SessionMessage::RetryScheduled {
        reason: "Connection reset".into(),
        message: "connection reset by peer".into(),
        attempt: 2,
        max_attempts: 10,
        delay_ms: 5_000,
    });
    screen.update(SessionMessage::Forked {
        session: shuvarie_core::Session::new(),
        prompt: None,
    });
    assert!(screen.retry.is_none());
}

fn queued(content: &str) -> SessionMessage {
    SessionMessage::Chat(ChatMessage::SteeredQueued {
        content: content.into(),
    })
}

#[test]
fn alt_up_maps_recall_and_alt_shift_up_stacks() {
    let screen = SessionScreen::new();
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Up, Modifiers::ALT)),
        Some(SessionMessage::RecallSteered { stacked: false })
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(
            KeyCode::Up,
            Modifiers::ALT | Modifiers::SHIFT
        )),
        Some(SessionMessage::RecallSteered { stacked: true })
    ));
}

#[test]
fn configured_keys_rebind_session_chords_and_footer_hints() {
    let mut keys = shuvarie_core::KeysConfig::default();
    for (action, chord) in [
        (KeyAction::AttachClipboard, "F5"),
        (KeyAction::ToggleDrawer, "F6"),
        (KeyAction::SidebarToggle, "F7"),
        (KeyAction::RecallSteered, "F8"),
        (KeyAction::CommandMenu, "Ctrl+K"),
    ] {
        keys.set(action, vec![shuvarie_core::KeyChord::parse(chord).unwrap()]);
    }
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::SetKeyMap {
        keys: KeyMap::new(keys),
    });

    // The old Ctrl+Shift+V no longer attaches the clipboard (it stays the
    // composer's half-page scroll); F5 does.
    let old_attach = KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL | Modifiers::SHIFT);
    assert!(!matches!(
        screen.map_event(&old_attach),
        Some(SessionMessage::AttachClipboard)
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Function(5), Modifiers::NONE)),
        Some(SessionMessage::AttachClipboard)
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Function(6), Modifiers::NONE)),
        Some(SessionMessage::Chat(ChatMessage::ToggleLastTool))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Function(7), Modifiers::NONE)),
        Some(SessionMessage::Sidebar(SidebarMessage::Toggle))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Function(8), Modifiers::NONE)),
        Some(SessionMessage::RecallSteered { stacked: false })
    ));
    assert!(!matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('w'), Modifiers::CONTROL)),
        Some(SessionMessage::Sidebar(SidebarMessage::Toggle))
    ));

    // The footer hints follow the configured bindings.
    screen.update(queued("steered"));
    let buf = draw(&mut screen, 100, 24);
    let (_, footer) = find_row(&buf, hint_label("Ctrl+K").as_ref());
    assert!(footer.contains("commands"), "footer: {footer:?}");
    assert!(
        footer.contains(hint_label("F8").as_ref()),
        "footer: {footer:?}"
    );
    assert!(footer.contains("recall steered"), "footer: {footer:?}");
    assert!(
        !footer.contains(hint_label("Ctrl+M").as_ref()),
        "old chord is gone: {footer:?}"
    );
}

#[test]
fn recall_steered_requests_recall_effect() {
    let mut screen = SessionScreen::new();
    assert!(matches!(
        screen
            .update(SessionMessage::RecallSteered { stacked: false })
            .as_slice(),
        [SessionEffect::RecallSteered { stacked: false }]
    ));
}

#[test]
fn steered_recall_overwrites_input() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("draft text");
    screen.update(queued("steered one"));
    screen.update(SessionMessage::SteeredRecalled {
        stacked: false,
        content: Some("steered one".into()),
    });
    assert_eq!(screen.input.buffer.value, "steered one");
    assert!(!screen.chat.has_steered());
}

#[test]
fn steered_stacked_recall_prepends_with_blank_lines() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("draft text");
    screen.update(queued("first"));
    screen.update(queued("second"));
    screen.update(SessionMessage::SteeredRecalled {
        stacked: true,
        content: Some("first".into()),
    });
    assert_eq!(screen.input.buffer.value, "first\n\ndraft text");
    assert!(screen.chat.has_steered());

    screen.update(SessionMessage::SteeredRecalled {
        stacked: true,
        content: Some("second".into()),
    });
    assert_eq!(screen.input.buffer.value, "second\n\nfirst\n\ndraft text");
    assert!(!screen.chat.has_steered());
}

#[test]
fn steered_stacked_recall_into_empty_input_has_no_leading_blank_lines() {
    let mut screen = SessionScreen::new();
    screen.update(queued("solo"));
    screen.update(SessionMessage::SteeredRecalled {
        stacked: true,
        content: Some("solo".into()),
    });
    assert_eq!(screen.input.buffer.value, "solo");
}

#[test]
fn steered_recall_with_empty_queue_is_a_noop() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("draft text");
    screen.update(SessionMessage::SteeredRecalled {
        stacked: false,
        content: None,
    });
    assert_eq!(screen.input.buffer.value, "draft text");
}

#[test]
fn steered_recall_stashes_displaced_draft() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    screen.input.buffer.set("draft text");
    screen.update(queued("steered one"));
    screen.update(SessionMessage::SteeredRecalled {
        stacked: false,
        content: Some("steered one".into()),
    });
    assert_eq!(screen.input.buffer.value, "steered one");
    screen.input.update(TextAreaMessage::CursorUp);
    assert_eq!(screen.input.buffer.value, "draft text");
}

#[test]
fn turn_reverted_recalls_undone_prompt_into_input() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    screen.input.buffer.set("in-progress draft");
    screen.update(SessionMessage::Forked {
        session: shuvarie_core::Session::new(),
        prompt: Some("undone prompt".into()),
    });
    assert_eq!(screen.input.buffer.value, "undone prompt");
    screen.input.update(TextAreaMessage::CursorUp);
    assert_eq!(screen.input.buffer.value, "in-progress draft");

    screen.input.buffer.set("other draft");
    screen.update(SessionMessage::Forked {
        session: shuvarie_core::Session::new(),
        prompt: None,
    });
    assert_eq!(screen.input.buffer.value, "other draft");
}

#[test]
fn plain_submit_records_prompt_history() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    screen.input.buffer.set("first");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    screen.input.buffer.set("second");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    screen.input.buffer.set("draft");
    screen.input.update(TextAreaMessage::CursorUp);
    assert_eq!(screen.input.buffer.value, "second");
    screen.input.update(TextAreaMessage::CursorUp);
    assert_eq!(screen.input.buffer.value, "first");
    screen.input.update(TextAreaMessage::CursorDown);
    assert_eq!(screen.input.buffer.value, "second");
    screen.input.update(TextAreaMessage::CursorDown);
    assert_eq!(screen.input.buffer.value, "draft");
}

#[test]
fn bash_and_slash_submits_skip_prompt_history() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    screen.input.buffer.set("!ls");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    screen.input.buffer.set("/quit");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(
        !screen.input.wants_recall_up(),
        "bash and slash submits skip prompt history"
    );
}

#[test]
fn ctrl_p_n_recall_only_when_stacks_hold_entries() {
    let mut screen = SessionScreen::new();
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('p'), Modifiers::CONTROL)),
        Some(SessionMessage::Chat(ChatMessage::ScrollUp))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL)),
        Some(SessionMessage::Chat(ChatMessage::ScrollDown))
    ));

    screen.input.width.set(40);
    screen.input.remember_sent("sent");
    screen.input.buffer.set("draft");
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('p'), Modifiers::CONTROL)),
        Some(SessionMessage::Text(TextAreaMessage::CursorUp))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL)),
        Some(SessionMessage::Chat(ChatMessage::ScrollDown))
    ));
    screen.input.update(TextAreaMessage::CursorUp);
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL)),
        Some(SessionMessage::Text(TextAreaMessage::CursorDown))
    ));
}

#[test]
fn ctrl_v_and_alt_v_half_page_the_chat() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    screen.input.buffer.set("draft");
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL)),
        Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('v'), Modifiers::ALT)),
        Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp))
    ));
    assert_eq!(
        screen.input.buffer.value, "draft",
        "no leak into the prompt"
    );

    // The search tooltip keeps the half-page chords reachable, the way it
    // does for Ctrl+N/Ctrl+P.
    screen.open_search(Some("needle"));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL)),
        Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
    ));
    assert_eq!(screen.search.needle().as_deref(), Some("needle"));
}

#[test]
fn plain_up_down_route_to_input_when_stacks_hold_entries() {
    let mut screen = SessionScreen::new();
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Up, Modifiers::empty())),
        Some(SessionMessage::Chat(ChatMessage::ScrollUp))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Down, Modifiers::empty())),
        Some(SessionMessage::Chat(ChatMessage::ScrollDown))
    ));

    screen.input.remember_sent("sent");
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Up, Modifiers::empty())),
        Some(SessionMessage::Text(TextAreaMessage::CursorUp))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Down, Modifiers::empty())),
        Some(SessionMessage::Chat(ChatMessage::ScrollDown))
    ));
    screen.input.update(TextAreaMessage::CursorUp);
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Down, Modifiers::empty())),
        Some(SessionMessage::Text(TextAreaMessage::CursorDown))
    ));
}

#[test]
fn turn_started_renders_user_turn_and_busy() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::TurnStarted {
        content: "hello".into(),
        attachments: Vec::new(),
        steered: false,
    });
    assert!(screen.is_busy());
    assert_eq!(screen.busy_kind, BusyKind::Initializing);
    assert_eq!(screen.status.as_deref(), Some("Initializing..."));
    assert!(screen.chat.has_messages());
}

#[test]
fn turn_started_status_row_leads_with_the_initializing_spinner() {
    let _guard = crate::tui::theme::lock_for_tests();
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::TurnStarted {
        content: "hello".into(),
        attachments: Vec::new(),
        steered: false,
    });
    let buf = draw(&mut screen, 80, 24);
    let (y, _) = find_row(&buf, "Initializing...");
    let status = content_row_text(&buf, y);
    assert!(!status.contains("Thinking..."), "status row: {status:?}");
    let spinner = super::super::spinner::initializing_spinner();
    assert!(
        status.starts_with(spinner.content.as_ref()),
        "status row must lead with the initializing spinner: {status:?}"
    );
    assert_eq!(
        buf[(31, y)].fg,
        theme::accent(),
        "the spinner renders in the accent color"
    );
}

#[test]
fn turn_started_with_attachments_requests_media_and_renders_the_strip() {
    let attachment = shuvarie_llm::Attachment {
        kind: shuvarie_llm::AttachmentKind::Image,
        name: "shot.png".into(),
        media_type: "image/png".into(),
        size: 4096,
        sha256: "sha_turn".into(),
    };
    let mut screen = SessionScreen::new();
    let effect = screen.update(SessionMessage::TurnStarted {
        content: "what is this".into(),
        attachments: vec![attachment],
        steered: false,
    });
    assert_eq!(
        effect,
        vec![SessionEffect::LoadMedia {
            hashes: vec!["sha_turn".into()]
        }],
        "the turn's image is requested from core"
    );
    let render = |screen: &SessionScreen| {
        super::chat::tests::render_turn_lines(&screen.chat, Some(0), 60).unwrap()
    };
    let lines = render(&screen);
    assert!(lines.contains("shot.png"), "the strip renders: {lines:?}");
}

#[test]
fn turn_started_steered_drops_first_queued_entry() {
    let mut screen = SessionScreen::new();
    screen.update(queued("one"));
    screen.update(queued("two"));
    screen.update(SessionMessage::TurnStarted {
        content: "one".into(),
        attachments: Vec::new(),
        steered: true,
    });
    assert!(screen.chat.has_steered(), "one entry should remain");
    assert!(screen.is_busy());
}

#[test]
fn steered_cleared_event_empties_display() {
    let mut screen = SessionScreen::new();
    screen.update(queued("one"));
    screen.update(queued("two"));
    screen.update(SessionMessage::Chat(ChatMessage::SteeredCleared));
    assert!(!screen.chat.has_steered());
}

#[test]
fn steered_prompts_render_in_chat_pane() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Chat(ChatMessage::BeginUserTurn {
        content: "running task".into(),
        attachments: Vec::new(),
    }));
    screen.update(SessionMessage::Chat(ChatMessage::SteeredQueued {
        content: "queued prompt".into(),
    }));
    let buf = draw(&mut screen, 100, 24);
    let (_, header) = find_row(&buf, "steered");
    assert!(
        header.contains("sends after the current action"),
        "header: {header:?}"
    );
    let (_, body) = find_row(&buf, "queued prompt");
    assert!(!body.is_empty());
}

#[test]
fn footer_hints_recall_when_steered_present() {
    let mut screen = SessionScreen::new();
    let buf = draw(&mut screen, 100, 24);
    assert!(!row_text(&buf, buf.area().height - 1).contains("recall"));

    screen.update(queued("one"));
    let buf = draw(&mut screen, 100, 24);
    let (_, footer) = find_row(&buf, "recall steered");
    assert!(
        footer.contains(hint_label("Alt+↑").as_ref()),
        "footer: {footer:?}"
    );
}

#[test]
fn bash_mode_submit_strips_prefix_and_runs_local() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("!cargo build --release");
    assert!(screen.is_bash_mode());
    assert!(
        matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::RunBash { command }] if command == "cargo build --release")
    );
    assert!(screen.input.buffer.value.is_empty());
    assert!(!screen.chat.has_messages(), "bash runs never create turns");
}

#[test]
fn bash_mode_submit_trims_after_bang() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("!  ls -la\n");
    assert!(
        matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::RunBash { command }] if command == "ls -la")
    );
}

#[test]
fn bash_mode_bare_exclamation_is_ignored() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("!");
    assert!(screen.is_bash_mode());
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty()
    );
}

#[test]
fn plain_submit_still_sends_message() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("hello agent");
    assert!(!screen.is_bash_mode());
    assert!(
        matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == "hello agent")
    );
}

/// A temp git worktree with one committed file, installed as the screen's
/// workspace (the directory the unstaged-files guard asks `git` about).
fn repo_screen() -> (tempfile::TempDir, SessionScreen) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "shuvarie"]);
    git(&["config", "user.email", "shuvarie@example.invalid"]);
    // A global `commit.gpgsign #true` must not make these throwaway commits
    // ask gpg for a passphrase.
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(path.join("tracked.txt"), "one\n").expect("write");
    git(&["add", "--all"]);
    git(&["commit", "-qm", "init"]);

    let mut screen = SessionScreen::new();
    screen.sidebar.update(SidebarMessage::SetWorkspace {
        workspace: WorkspaceInfo {
            path: path.to_path_buf(),
            home: None,
            branch: Some("main".into()),
        },
    });
    (dir, screen)
}

#[test]
fn unstaged_files_hold_a_new_prompt_and_escape_hands_it_back() {
    let (dir, mut screen) = repo_screen();
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
    screen.pending.push(PendingAttachment {
        path: "notes.txt".into(),
        origin: PendingOrigin::Dropped,
        probe: None,
    });

    screen.input.buffer.set("hello agent");
    let effects = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, SessionEffect::SendMessage { .. })),
        "the submit is held, not sent: {effects:?}"
    );
    assert!(screen.unstaged.active());
    assert_eq!(
        screen.input.buffer.value, "",
        "the submit consumed the buffer"
    );
    assert_eq!(screen.pending.len(), 1, "the chips stay in the strip");

    assert!(
        screen
            .update(SessionMessage::Unstaged(UnstagedMessage::Abort))
            .is_empty()
    );
    assert!(!screen.unstaged.active());
    assert_eq!(
        screen.input.buffer.value, "hello agent",
        "aborting hands the text back to the composer"
    );
    assert_eq!(screen.pending.len(), 1, "and keeps the attachments");
}

#[test]
fn a_clean_worktree_sends_straight_through() {
    let (_dir, mut screen) = repo_screen();
    screen.input.buffer.set("hello agent");
    assert!(
        matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == "hello agent")
    );
    assert!(!screen.unstaged.active());
}

#[test]
fn a_busy_agent_steers_instead_of_asking_about_the_worktree() {
    let (dir, mut screen) = repo_screen();
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
    screen.update(SessionMessage::RetryScheduled {
        reason: "overloaded".into(),
        message: "503 Service Unavailable: overloaded".into(),
        attempt: 1,
        max_attempts: 3,
        delay_ms: 1_000,
    });
    assert!(screen.is_busy());

    screen.input.buffer.set("hello agent");
    assert!(
        matches!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .as_slice(),
            [SessionEffect::SendMessage { .. }]
        ),
        "a steered submit leaves the worktree alone"
    );
    assert!(!screen.unstaged.active());
}

#[test]
fn continue_anyway_sends_and_leaves_the_worktree_dirty() {
    let (dir, mut screen) = repo_screen();
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
    screen.input.buffer.set("hello agent");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));

    assert!(
        matches!(screen.update(SessionMessage::Unstaged(UnstagedMessage::Continue)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == "hello agent")
    );
    assert_eq!(git_status::unstaged(dir.path()).len(), 1);
}

#[test]
fn slash_guard_send_anyway_still_warns_about_unstaged_files() {
    let (dir, mut screen) = repo_screen();
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");

    // A colon-prefixed submit that matches no command: the slash guardrail
    // takes it first.
    screen.input.buffer.set(":nonexistent-command");
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty()
    );
    assert!(screen.slash_guard.active());
    assert!(!screen.unstaged.active());

    // "Send anyway" satisfies the slash guardrail, not the worktree one: the
    // prompt comes up, and only its own answer sends the held text.
    assert!(
        screen
            .update(SessionMessage::SlashGuard(SlashGuardMessage::Send))
            .is_empty()
    );
    assert!(!screen.slash_guard.active());
    assert!(
        screen.unstaged.active(),
        "the worktree warning still comes up"
    );

    assert!(
        matches!(screen.update(SessionMessage::Unstaged(UnstagedMessage::Continue)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == ":nonexistent-command")
    );
}

#[test]
fn a_menu_launched_custom_command_answers_the_unstaged_prompt() {
    let (dir, mut screen) = repo_screen();
    let (_command_dir, command) = custom_command_fixture(
        "commit",
        "---\nmodel: openai/gpt-test\n---\n\nCommit with {{arguments}} please\n",
    );
    screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");

    // The Ctrl+M menu launches a model turn without a composer submit, so
    // it has to answer the prompt on its own.
    assert!(
        screen
            .update(SessionMessage::RunCustomCommand {
                name: "commit".into(),
            })
            .is_empty()
    );
    assert!(screen.unstaged.active());

    // The turn is held resolved: the template expanded once, and the
    // command's model override is still riding it.
    let effects = screen.update(SessionMessage::Unstaged(UnstagedMessage::Stage));
    match effects.as_slice() {
        [SessionEffect::SendMessage { content, model, .. }] => {
            assert_eq!(content, "Commit with  please");
            assert_eq!(model.as_deref(), Some("openai/gpt-test"));
        }
        other => panic!("expected the held custom command to send, got {other:?}"),
    }
    assert!(git_status::unstaged(dir.path()).is_empty());
}

#[test]
fn a_typed_custom_command_keeps_its_model_override_across_the_prompt() {
    let (dir, mut screen) = repo_screen();
    let (_command_dir, command) = custom_command_fixture(
        "commit",
        "---\nmodel: openai/gpt-test\n---\n\nCommit with {{arguments}} please\n",
    );
    screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");

    screen.input.buffer.set("/commit tidy the tests");
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty()
    );
    assert!(screen.unstaged.active());

    let effects = screen.update(SessionMessage::Unstaged(UnstagedMessage::Continue));
    match effects.as_slice() {
        [SessionEffect::SendMessage { content, model, .. }] => {
            assert_eq!(content, "Commit with tidy the tests please");
            assert_eq!(model.as_deref(), Some("openai/gpt-test"));
        }
        other => panic!("expected the held custom command to send, got {other:?}"),
    }
}

#[test]
fn staging_clears_the_worktree_and_sends() {
    let (dir, mut screen) = repo_screen();
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
    std::fs::write(dir.path().join("untracked.txt"), "new\n").expect("write");
    screen.input.buffer.set("hello agent");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));

    assert!(
        matches!(screen.update(SessionMessage::Unstaged(UnstagedMessage::Stage)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == "hello agent")
    );
    assert!(
        git_status::unstaged(dir.path()).is_empty(),
        "everything is staged before the turn starts"
    );
}

#[test]
fn the_prompt_paints_the_warning_files_and_bindings() {
    let (dir, mut screen) = repo_screen();
    std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
    screen.input.buffer.set("hello agent");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));

    let buf = draw(&mut screen, 80, 24);
    assert!(
        find_row(&buf, "Unstaged changes")
            .1
            .contains("Unstaged changes"),
        "dialog title paints"
    );
    assert!(
        find_row(&buf, "1 file is not staged")
            .1
            .contains("1 file is not staged"),
        "the warning names the count"
    );
    assert!(find_row(&buf, "tracked.txt").1.contains("tracked.txt"));
    let (_, footer) = find_row(&buf, "stage & send");
    assert!(footer.contains("send anyway"), "bindings: {footer:?}");
    assert!(!footer.contains("stash"), "bindings: {footer:?}");
}

fn custom_command_fixture(
    name: &str,
    contents: &str,
) -> (tempfile::TempDir, shuvarie_core::CustomCommand) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(name);
    std::fs::create_dir_all(&path).expect("mkdir");
    std::fs::write(path.join("command.md"), contents).expect("write");
    let command = shuvarie_core::CustomCommand {
        name: name.to_string(),
        title: name.to_string(),
        model: Some("openai/gpt-test".to_string()),
        path: path.clone(),
    };
    (dir, command)
}

#[test]
fn custom_command_submit_expands_template_and_model() {
    let (_dir, command) = custom_command_fixture(
        "commit",
        "---\ntitle: Commit\nmodel: anthropic/claude-x\n---\n\nCommit with {{arguments}} please\n",
    );
    let mut screen = SessionScreen::new();
    let effect = screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    assert!(effect.is_empty());
    screen.input.buffer.set("/commit tidy the tests");
    let effects = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    match effects.as_slice() {
        [SessionEffect::SendMessage { content, model, .. }] => {
            assert_eq!(content, "Commit with tidy the tests please");
            assert_eq!(model.as_deref(), Some("openai/gpt-test"));
        }
        other => panic!("expected a custom command send, got {other:?}"),
    }
}

#[test]
fn custom_command_submit_without_args_clears_placeholder() {
    let (_dir, command) = custom_command_fixture(
        "commit",
        "---\nmodel: openai/gpt-test\n---\n\nCommit with {{arguments}} please\n",
    );
    let mut screen = SessionScreen::new();
    let effect = screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    assert!(effect.is_empty());
    screen.input.buffer.set("/commit");
    let effects = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    match effects.as_slice() {
        [SessionEffect::SendMessage { content, model, .. }] => {
            assert_eq!(content, "Commit with  please");
            assert_eq!(model.as_deref(), Some("openai/gpt-test"));
        }
        other => panic!("expected a custom command send, got {other:?}"),
    }
}

#[test]
fn custom_command_submit_appends_args_without_placeholder() {
    let (_dir, command) = custom_command_fixture("review", "Review it\n");
    let mut screen = SessionScreen::new();
    let effect = screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    assert!(effect.is_empty());
    screen.input.buffer.set("/review focus on the TUI");
    let effects = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    match effects.as_slice() {
        [SessionEffect::SendMessage { content, .. }] => {
            assert_eq!(content, "Review it\n\nfocus on the TUI");
        }
        other => panic!("expected a custom command send, got {other:?}"),
    }
}

#[test]
fn unknown_colon_command_is_held_by_the_guardrail() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set(":nonexistent-command");
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty(),
        "an unmatched colon command is held instead of sent"
    );
    assert!(screen.slash_guard.active());
    assert!(screen.input.buffer.value.is_empty());
    assert!(
        matches!(screen.update(SessionMessage::SlashGuard(SlashGuardMessage::Send)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == ":nonexistent-command")
    );
    assert!(!screen.slash_guard.active());
}

#[test]
fn unknown_slash_command_is_held_by_the_guardrail() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("/nonexistent-command");
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty(),
        "an unmatched slash command is held instead of sent"
    );
    assert!(screen.slash_guard.active());
    assert!(screen.input.buffer.value.is_empty());
    assert!(
        matches!(screen.update(SessionMessage::SlashGuard(SlashGuardMessage::Send)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == "/nonexistent-command")
    );
    assert!(!screen.slash_guard.active());
}

#[test]
fn an_absolute_path_prompt_sends_without_confirmation() {
    // Only the beginning is checked, and a path-shaped leading word never
    // holds: a prompt that opens with an absolute path is prose.
    for content in [
        "/tmp/shots is stale",
        "/tmp/shots",
        "/home/me/notes.md",
        "/notes.md",
    ] {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set(content);
        assert!(
            matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::SendMessage { content: sent, .. }] if sent == content),
            "{content} sends straight through"
        );
        assert!(!screen.slash_guard.active(), "{content} was not held");
    }
}

#[test]
fn escaped_prefix_still_sends_literally() {
    let mut screen = SessionScreen::new();
    // `//` escapes the trigger: explicit prose, not a command attempt.
    screen.input.buffer.set("//not-a-command");
    assert!(
        matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::SendMessage { content, .. }] if content == "/not-a-command")
    );
    assert!(!screen.slash_guard.active());
}

#[test]
fn guardrail_holds_colon_command_and_escape_puts_it_back() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set(":maybe a command");
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty()
    );
    assert!(screen.slash_guard.active());
    assert!(
        screen
            .update(SessionMessage::SlashGuard(SlashGuardMessage::Edit))
            .is_empty()
    );
    assert!(!screen.slash_guard.active());
    assert_eq!(screen.input.buffer.value, ":maybe a command");
    // The restored text is held again on the next submit (nothing latches).
    assert!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .is_empty()
    );
    assert!(screen.slash_guard.active());
}

#[test]
fn guardrail_prompt_owns_enter_and_escape() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set(":nope");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Enter, Modifiers::empty())),
        Some(SessionMessage::SlashGuard(SlashGuardMessage::Send))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::new(KeyCode::Escape, Modifiers::empty())),
        Some(SessionMessage::SlashGuard(SlashGuardMessage::Edit))
    ));
    assert!(
        screen
            .map_event(&KeyEvent::new(KeyCode::Char('x'), Modifiers::empty()))
            .is_none(),
        "the prompt is modal: other keys are swallowed"
    );
}

#[test]
fn guardrail_edit_keeps_a_dropped_attachment() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Attach {
        path: "notes.md".into(),
    });
    assert_eq!(screen.pending.len(), 1);
    screen.input.buffer.set(":maybe");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(screen.slash_guard.active());
    screen.update(SessionMessage::SlashGuard(SlashGuardMessage::Edit));
    assert_eq!(screen.input.buffer.value, ":maybe");
    assert_eq!(
        screen
            .pending
            .iter()
            .map(|a| a.path.as_str())
            .collect::<Vec<_>>(),
        vec!["notes.md"],
        "an aborted send keeps its attachment"
    );
}

#[test]
fn guardrail_prompt_renders_in_the_input_area() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set(":nope");
    screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    let buf = draw(&mut screen, 100, 24);
    let (_, title) = find_row(&buf, "invalid command");
    assert!(title.contains("This might be an invalid command"));
    let (_, preview) = find_row(&buf, ":nope");
    assert!(preview.contains(":nope"), "held text: {preview:?}");
    let (_, footer) = find_row(&buf, "send anyway");
    assert!(footer.contains("Enter send anyway"), "footer: {footer:?}");
}

#[test]
fn custom_command_with_builtin_name_needs_custom_prefix() {
    let (_dir, command) = custom_command_fixture("model", "Override the model\n");
    let mut screen = SessionScreen::new();
    let effect = screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    assert!(effect.is_empty());
    // `/model` stays the builtin (the model picker); the custom command
    // answers to `/custom:model`.
    screen.input.buffer.set("/model");
    assert!(matches!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .as_slice(),
        [SessionEffect::RunCommand { .. }]
    ));
    screen.input.buffer.set("/custom:model");
    let effects = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    match effects.as_slice() {
        [SessionEffect::SendMessage { content, .. }] => {
            assert_eq!(content, "Override the model");
        }
        other => panic!("expected a custom command send, got {other:?}"),
    }
}
#[test]
fn slash_menu_runs_custom_command() {
    let (_dir, command) = custom_command_fixture("commit", "Commit {{arguments}}\n");
    let mut screen = SessionScreen::new();
    let effect = screen.update(SessionMessage::SetCustomCommands {
        commands: vec![command],
    });
    assert!(effect.is_empty());
    let effect = screen.update(SessionMessage::RunCustomCommand {
        name: "commit".into(),
    });
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::SendMessage { .. }]
    ));
}

#[test]
fn footer_shows_run_hint_in_bash_mode() {
    let mut screen = SessionScreen::new();
    for c in "!echo hi".chars() {
        screen.update(SessionMessage::Text(TextAreaMessage::Input(c)));
    }
    let buf = draw(&mut screen, 100, 24);
    let input = screen.input_area.get();
    assert_eq!(
        buf[(input.x + 3, input.y + 1)].fg,
        theme::accent(),
        "the prompt text takes the accent in bash mode"
    );
    let (_, footer) = find_row(&buf, "Enter");
    assert!(footer.contains("run"), "footer: {footer:?}");
    assert!(!footer.contains("send"), "footer: {footer:?}");
}

#[test]
fn bash_events_open_the_popup_and_escape_dismisses_it() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Bash(BashMessage::Started {
        id: 7,
        command: "cargo build".into(),
    }));
    assert!(screen.bash.open());
    assert!(screen.bash.running());

    screen.update(SessionMessage::Bash(BashMessage::Output {
        id: 7,
        stdout: "Compiling…".into(),
        stderr: String::new(),
    }));
    let buf = draw(&mut screen, 100, 24);
    let (_, header) = find_row(&buf, "$ cargo build");
    let (_, body) = find_row(&buf, "Compiling");
    assert!(body < header, "output rows render below the command header");

    screen.update(SessionMessage::Bash(BashMessage::Finished {
        id: 7,
        ok: true,
        exit: Some(0),
        stdout: "done".into(),
        stderr: String::new(),
        duration_ms: 120,
    }));
    assert!(screen.bash.open(), "finished run stays visible");

    screen.update(SessionMessage::Bash(BashMessage::Dismiss));
    assert!(!screen.bash.open());
}

#[test]
fn wheel_routes_to_the_popup_over_it_and_leaves_it_elsewhere() {
    let mut screen = SessionScreen::new();
    let body: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    screen.update(SessionMessage::Bash(BashMessage::Started {
        id: 7,
        command: "seq 40".into(),
    }));
    screen.update(SessionMessage::Bash(BashMessage::Output {
        id: 7,
        stdout: body,
        stderr: String::new(),
    }));
    draw(&mut screen, 100, 30);
    let input_area = screen.input_area.get();
    let history_area = screen.history_area.get();
    let popup = screen
        .bash
        .rect_for(history_area, input_area)
        .expect("popup is on screen");
    assert!(screen.bash.follow.get(), "the tail is followed by default");

    let inside =
        ratatui::layout::Position::new(popup.x + popup.width / 2, popup.y + popup.height / 2);
    for _ in 0..30 {
        screen.update(SessionMessage::Wheel {
            up: true,
            column: inside.x,
            row: inside.y,
        });
    }
    assert!(
        !screen.bash.follow.get(),
        "wheeling up over the popup scrolls it"
    );
    assert_eq!(screen.bash.scroll.get(), 0);

    let buf = draw(&mut screen, 100, 30);
    let popup_area = screen
        .bash
        .rect_for(history_area, input_area)
        .expect("popup is on screen");
    let (help, _) = find_row(&buf, "dismiss");
    assert!(
        help >= popup_area.y && help < popup_area.y + popup_area.height,
        "the help line renders inside the popup (row {help})"
    );

    let outside = ratatui::layout::Position::new(input_area.x + 1, input_area.y);
    assert!(
        !popup.contains(outside),
        "the probe point sits below the popup"
    );
    for _ in 0..3 {
        screen.update(SessionMessage::Wheel {
            up: true,
            column: outside.x,
            row: outside.y,
        });
    }
    assert_eq!(
        screen.bash.scroll.get(),
        0,
        "a wheel elsewhere never moves the popup"
    );
    assert!(!screen.bash.follow.get());
}

#[test]
fn escape_reaches_the_bash_popup_before_the_input() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Bash(BashMessage::Started {
        id: 0,
        command: "ls".into(),
    }));
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::Bash(BashMessage::Dismiss))
    ));
}

fn streaming_screen() -> SessionScreen {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::TurnStarted {
        content: "hi".into(),
        attachments: Vec::new(),
        steered: false,
    });
    screen.update(SessionMessage::Chat(ChatMessage::TokenReceived {
        content: "answer".into(),
    }));
    screen
}

#[test]
fn double_escape_while_streaming_requests_cancel() {
    let mut screen = streaming_screen();
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::EscapePressed)
    ));
    screen.update(SessionMessage::EscapePressed);
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::CancelRequested)
    ));
    assert!(matches!(
        screen.update(SessionMessage::CancelRequested).as_slice(),
        [SessionEffect::CancelStream]
    ));
    assert!(screen.last_escape.is_none(), "window closes after a cancel");
}

#[test]
fn single_escape_while_streaming_does_not_cancel() {
    let screen = streaming_screen();
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::EscapePressed)
    ));
}

#[test]
fn focus_shifts_between_the_composer_and_chat_blocks() {
    let mut screen = streaming_screen();
    assert_eq!(screen.focus, Focus::Input);
    let msg = screen
        .map_event(&KeyCode::Tab.into())
        .expect("Tab maps to focus shift");
    assert!(matches!(msg, SessionMessage::Focus(FocusMessage::Chat)));
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
    // Up walks the chat blocks; Down past the newest block returns to the
    // composer.
    let msg = screen.map_event(&KeyCode::Up.into()).unwrap();
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
    let msg = screen.map_event(&KeyCode::Down.into()).unwrap();
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
    let msg = screen.map_event(&KeyCode::Down.into()).unwrap();
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Input);
    // Enter on a focused block requests its expand/collapse; Escape hands
    // focus back to the composer.
    screen.update(SessionMessage::Focus(FocusMessage::Chat));
    assert!(matches!(
        screen.map_event(&KeyCode::Enter.into()),
        Some(SessionMessage::Focus(FocusMessage::ToggleFocused))
    ));
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::Focus(FocusMessage::Input))
    ));
}

#[test]
fn vim_keys_navigate_the_chat_blocks() {
    let mut screen = streaming_screen();
    screen.update(SessionMessage::Focus(FocusMessage::Chat));
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
    // `k` steps back a block, `j` forward.
    let msg = screen.map_event(&KeyCode::Char('k').into()).unwrap();
    assert!(matches!(
        msg,
        SessionMessage::Focus(FocusMessage::PrevBlock)
    ));
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
    let msg = screen.map_event(&KeyCode::Char('j').into()).unwrap();
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
    // `g` jumps to the first block, `G` back to the last.
    let msg = screen.map_event(&KeyCode::Char('g').into()).unwrap();
    assert!(matches!(
        msg,
        SessionMessage::Focus(FocusMessage::FirstBlock)
    ));
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
    let msg = screen.map_event(&KeyCode::Char('G').into()).unwrap();
    assert!(matches!(
        msg,
        SessionMessage::Focus(FocusMessage::LastBlock)
    ));
    screen.update(msg);
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
}

#[test]
fn vim_page_scroll_keys_scroll_the_chat_while_focused() {
    let mut screen = streaming_screen();
    screen.update(SessionMessage::Focus(FocusMessage::Chat));
    let ctrl = |code| termina::event::KeyEvent::new(code, termina::event::Modifiers::CONTROL);
    assert!(matches!(
        screen.map_event(&ctrl(KeyCode::Char('d'))),
        Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
    ));
    assert!(matches!(
        screen.map_event(&ctrl(KeyCode::Char('u'))),
        Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp))
    ));
    assert!(matches!(
        screen.map_event(&ctrl(KeyCode::Char('f'))),
        Some(SessionMessage::Chat(ChatMessage::ScrollPageDown))
    ));
    assert!(matches!(
        screen.map_event(&ctrl(KeyCode::Char('b'))),
        Some(SessionMessage::Chat(ChatMessage::ScrollPageUp))
    ));
    assert!(matches!(
        screen.map_event(&KeyCode::PageDown.into()),
        Some(SessionMessage::Chat(ChatMessage::ScrollPageDown))
    ));
    assert!(matches!(
        screen.map_event(&KeyCode::PageUp.into()),
        Some(SessionMessage::Chat(ChatMessage::ScrollPageUp))
    ));
}

#[test]
fn mouse_clicks_shift_focus_between_chat_blocks_and_input() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Chat(ChatMessage::BeginUserTurn {
        content: "focus me".into(),
        attachments: Vec::new(),
    }));
    let buf = draw(&mut screen, 80, 24);
    let history = screen.history_area.get();
    let row = (history.y..history.bottom())
        .find(|y| {
            (history.x..history.right())
                .map(|x| buf[(x, *y)].symbol().to_string())
                .collect::<String>()
                .contains("focus me")
        })
        .expect("the prompt row is painted");
    let column = history.x + 3;
    for kind in [MouseKind::Down, MouseKind::Up] {
        screen.update(SessionMessage::Mouse { kind, column, row });
    }
    assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
    let input = screen.input_area.get();
    screen.update(SessionMessage::Mouse {
        kind: MouseKind::Down,
        column: input.x + 3,
        row: input.y,
    });
    assert_eq!(screen.focus, Focus::Input);
}

#[test]
fn focused_items_paint_a_left_bar() {
    let mut screen = SessionScreen::new();
    let buf = draw(&mut screen, 80, 24);
    let input = screen.input_area.get();
    assert_eq!(buf[(input.x, input.y)].symbol(), "│");
    assert_eq!(buf[(input.x, input.y)].fg, theme::accent());
    // The bar's column is reserved outside the text input: the composer
    // box starts one column in.
    assert_eq!(buf[(input.x + 1, input.y)].bg, theme::surface());
    assert_ne!(buf[(input.x, input.y)].bg, theme::surface());

    // Focusing the chat moves the bar from the composer to the block.
    screen.update(SessionMessage::Chat(ChatMessage::BeginUserTurn {
        content: "hello".into(),
        attachments: Vec::new(),
    }));
    screen.input.buffer.set("draft");
    screen.update(SessionMessage::Focus(FocusMessage::Chat));
    let buf = draw(&mut screen, 80, 24);
    let input = screen.input_area.get();
    assert_eq!(
        buf[(input.x, input.y)].symbol(),
        " ",
        "bar hidden when unfocused"
    );
    assert_eq!(
        buf[(input.x + 1, input.y)].bg,
        theme::mix(theme::surface(), theme::bg(), 0.5),
        "the unfocused composer box dims"
    );
    assert_eq!(
        buf[(input.x + 3, input.y + 1)].fg,
        theme::text_dim(),
        "unfocused content text dims"
    );
    let history = screen.history_area.get();
    let bar_col = history.x + 1;
    assert!(
        (history.y..history.bottom())
            .any(|y| buf[(bar_col, y)].symbol() == "│" && buf[(bar_col, y)].fg == theme::accent()),
        "the focused chat block paints the accent bar"
    );
}

fn screen_with_question(streaming: bool) -> SessionScreen {
    let mut screen = if streaming {
        streaming_screen()
    } else {
        SessionScreen::new()
    };
    screen.update(SessionMessage::QuestionAsked {
        id: 7,
        questions: vec![shuvarie_core::QuestionPrompt {
            question: "Which one?".into(),
            header: "Pick".into(),
            options: vec![shuvarie_core::question::QuestionOption {
                label: "a".into(),
                description: String::new(),
            }],
            multiple: false,
            custom: false,
        }],
    });
    screen
}

#[test]
fn escape_on_the_question_popup_interrupts_the_stream() {
    let mut screen = screen_with_question(true);
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::Question(QuestionMessage::Escape))
    ));
    // One Escape both dismisses the blocking question and cuts the turn:
    // the core's cancel path settles the pending ask on its own.
    assert!(matches!(
        screen
            .update(SessionMessage::Question(QuestionMessage::Escape))
            .as_slice(),
        [SessionEffect::CancelStream]
    ));
    assert!(!screen.question.open, "the popup closes with the interrupt");
    assert!(screen.last_escape.is_none());
}

#[test]
fn escape_on_the_question_popup_dismisses_when_idle() {
    let mut screen = screen_with_question(false);
    assert!(matches!(
        screen
            .update(SessionMessage::Question(QuestionMessage::Escape))
            .as_slice(),
        [SessionEffect::AnswerQuestion {
            id: 7,
            answers: None
        }]
    ));
    assert!(!screen.question.open);
}

#[test]
fn passphrase_prompt_typed_answer_is_routed_back_to_the_core() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::PassphraseRequested {
        id: 9,
        prompt: "Enter passphrase:".into(),
        command: "git commit -m test".into(),
        attempt: 1,
        max_attempts: 3,
    });
    assert!(screen.passphrase.open);
    assert_eq!(screen.busy_kind, BusyKind::Idle, "bash mode stays idle");
    for c in "secret".chars() {
        assert!(matches!(
            screen.map_event(&KeyCode::Char(c).into()),
            Some(SessionMessage::Passphrase(PassphraseMessage::Input(got))) if got == c
        ));
        screen.update(SessionMessage::Passphrase(PassphraseMessage::Input(c)));
    }
    let effect = screen.update(SessionMessage::Passphrase(PassphraseMessage::Submit));
    assert!(
        matches!(effect.as_slice(), [SessionEffect::PassphraseAnswer { id: 9, passphrase: Some(p) }] if p == "secret")
    );
    assert!(!screen.passphrase.open);
    assert_eq!(screen.busy_kind, BusyKind::Idle);
}

#[test]
fn passphrase_prompt_parks_a_streaming_turn_on_waiting() {
    let mut screen = streaming_screen();
    screen.update(SessionMessage::PassphraseRequested {
        id: 11,
        prompt: "Enter passphrase:".into(),
        command: "git commit -m test".into(),
        attempt: 1,
        max_attempts: 3,
    });
    assert_eq!(screen.busy_kind, BusyKind::Waiting);
    assert_eq!(
        screen.status.as_deref(),
        Some("Waiting for GPG passphrase...")
    );
    let effect = screen.update(SessionMessage::Passphrase(PassphraseMessage::Submit));
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::PassphraseAnswer { .. }]
    ));
    assert_eq!(screen.busy_kind, BusyKind::Tool);
    assert_eq!(screen.status.as_deref(), Some("Calling tool"));
}

#[test]
fn escaping_the_passphrase_prompt_cancels_it() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::PassphraseRequested {
        id: 10,
        prompt: "Enter passphrase:".into(),
        command: "gpg --detach-sign".into(),
        attempt: 1,
        max_attempts: 3,
    });
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::Passphrase(PassphraseMessage::Cancel))
    ));
    let effect = screen.update(SessionMessage::Passphrase(PassphraseMessage::Cancel));
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::PassphraseAnswer {
            id: 10,
            passphrase: None
        }]
    ));
    assert!(!screen.passphrase.open);
}

#[test]
fn escape_window_closes_when_the_turn_ends() {
    let mut screen = streaming_screen();
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::EscapePressed)
    ));
    screen.update(SessionMessage::EscapePressed);
    screen.update(SessionMessage::Chat(ChatMessage::StreamDone));
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::EscapePressed)
    ));
}

#[test]
fn escape_window_resets_when_a_new_turn_starts() {
    let mut screen = streaming_screen();
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::EscapePressed)
    ));
    screen.update(SessionMessage::EscapePressed);
    screen.update(SessionMessage::Chat(ChatMessage::StreamDone));
    screen.update(SessionMessage::TurnStarted {
        content: "next".into(),
        attachments: Vec::new(),
        steered: false,
    });
    screen.update(SessionMessage::Chat(ChatMessage::TokenReceived {
        content: "a".into(),
    }));
    assert!(matches!(
        screen.map_event(&KeyCode::Escape.into()),
        Some(SessionMessage::EscapePressed)
    ));
}

#[test]
fn streaming_footer_hints_double_escape_interrupt() {
    let mut screen = streaming_screen();
    let buf = draw(&mut screen, 100, 24);
    let (_, footer) = find_row(&buf, "Esc×2");
    assert!(footer.contains("interrupt"), "footer: {footer:?}");
    assert!(
        footer.contains(&format!("{} quit", hint_label("Ctrl+C"))),
        "footer: {footer:?}"
    );
}

#[test]
fn idle_footer_hints_ctrl_c_clear_with_draft() {
    let mut screen = SessionScreen::new();
    screen.input.buffer.set("draft");
    let buf = draw(&mut screen, 100, 24);
    let (_, footer) = find_row(&buf, hint_label("Ctrl+C").as_ref());
    assert!(footer.contains("clear"), "footer: {footer:?}");
    assert!(!footer.contains("quit"), "footer: {footer:?}");
}

#[test]
fn streaming_footer_hints_ctrl_c_clear_with_draft() {
    let mut screen = streaming_screen();
    screen.input.buffer.set("draft");
    let buf = draw(&mut screen, 100, 24);
    let (_, footer) = find_row(&buf, hint_label("Ctrl+C").as_ref());
    assert!(footer.contains("clear"), "footer: {footer:?}");
    assert!(!footer.contains("quit"), "footer: {footer:?}");
}

fn info_screen() -> SessionScreen {
    let mut screen = SessionScreen::new();
    screen.sidebar.update(SidebarMessage::UpdateConfig {
        context_length: Some(200_000),
        peaks: None,
    });
    screen.sidebar.update(SidebarMessage::UpdateUsage {
        usage: TokenUsage::new()
            .input_tokens(Some(10_100))
            .output_tokens(Some(12_300)),
        cost: 0.125,
        context_tokens: Some(84_000),
    });
    screen.sidebar.update(SidebarMessage::UpdateLsp {
        servers: vec![shuvarie_core::LspStatus {
            name: "rust-analyzer".into(),
            language: "rust".into(),
            status: shuvarie_core::ServerStatus::Running,
            diagnostics: shuvarie_core::DiagnosticCounts {
                errors: 1,
                warnings: 2,
                infos: 0,
                hints: 0,
            },
            error: None,
        }],
    });
    screen
}

#[test]
fn narrow_screen_collapses_sidebar_and_shows_info_line() {
    let mut screen = info_screen();
    let buf = draw(&mut screen, 79, 24);
    let full: String = (0..24).map(|y| row_text(&buf, y)).collect();
    assert!(!full.contains("Skills"), "sidebar hidden: {full:?}");
    let (y, info) = find_row(&buf, "rust-analyzer");
    assert!(info.contains("↑10.1k ↓12.3k"), "row {y}: {info:?}");
    assert!(info.contains("84k/200k (42%)"), "row {y}: {info:?}");
    assert!(info.contains("$0.12"), "row {y}: {info:?}");
    assert!(info.contains("✗1 ⚠2"), "row {y}: {info:?}");
    let (footer_y, _) = find_row(&buf, hint_label("Ctrl+M").as_ref());
    assert_eq!(footer_y + 1, buf.area().height, "footer is the last row");
    assert_eq!(y, footer_y - 1, "info line sits between status and footer");
}

#[test]
fn wide_screen_keeps_sidebar_and_skips_info_line() {
    let mut screen = info_screen();
    let buf = draw(&mut screen, 80, 24);
    let (y, _) = find_row(&buf, "rust-analyzer");
    assert!(y < 20, "LSP renders in the sidebar column: row {y}");
    let (info_y, _) = find_row(&buf, "84k/200k");
    assert_ne!(info_y, y, "window fraction lives in the sidebar panel");
    assert!(
        !row_text(&buf, buf.area().height - 2).contains("rust-analyzer"),
        "no standalone info line above the footer"
    );
    assert!(
        find_row(&buf, "Context").1.contains("Context"),
        "sidebar Context panel renders"
    );
}

#[test]
fn collapsed_footer_shows_workspace_path_and_branch_on_the_right() {
    let mut screen = info_screen();
    screen.sidebar.update(SidebarMessage::SetWorkspace {
        workspace: WorkspaceInfo {
            path: "/home/user/repos/shuvarie".into(),
            home: Some("/home/user".into()),
            branch: Some("main".into()),
        },
    });
    let buf = draw(&mut screen, 79, 24);
    let (footer_y, footer) = find_row(&buf, hint_label("Ctrl+M").as_ref());
    assert_eq!(footer_y, buf.area().height - 1, "footer is the last row");
    assert!(
        footer.contains(&format!("{} quit", hint_label("Ctrl+C"))),
        "hints render: {footer:?}"
    );
    assert!(
        footer.contains("~/repos/shuvarie ⎇ main"),
        "path and branch render right-aligned: {footer:?}"
    );
    assert!(
        footer.trim_end().ends_with("⎇ main"),
        "path sits at the right edge: {footer:?}"
    );
}

#[test]
fn wide_footer_leaves_workspace_to_the_sidebar() {
    let mut screen = info_screen();
    screen.sidebar.update(SidebarMessage::SetWorkspace {
        workspace: WorkspaceInfo {
            path: "/home/user/repos/shuvarie".into(),
            home: Some("/home/user".into()),
            branch: Some("main".into()),
        },
    });
    let buf = draw(&mut screen, 80, 24);
    let (footer_y, footer) = find_row(&buf, hint_label("Ctrl+M").as_ref());
    assert_eq!(footer_y, buf.area().height - 1, "footer is the last row");
    assert!(!footer.contains("⎇"), "footer stays hint-only: {footer:?}");
    let (path_y, path) = find_row(&buf, "~/repos/shuvarie");
    assert!(path_y < footer_y, "sidebar shows the path: {path:?}");
}

#[test]
fn sidebar_toggle_message_flips_collapse() {
    let mut screen = SessionScreen::new();
    screen
        .sidebar
        .update(SidebarMessage::SetWidth { cols: 200 });
    assert!(!screen.sidebar.collapsed_at(200));
    screen.update(SessionMessage::Sidebar(SidebarMessage::Toggle));
    assert!(screen.sidebar.collapsed_at(200));
    screen.update(SessionMessage::Sidebar(SidebarMessage::Toggle));
    assert!(!screen.sidebar.collapsed_at(200));
}

#[test]
fn ctrl_w_maps_to_sidebar_toggle() {
    let screen = SessionScreen::new();
    let key = termina::event::KeyEvent::new(KeyCode::Char('w'), termina::event::Modifiers::CONTROL);
    assert!(matches!(
        screen.map_event(&key),
        Some(SessionMessage::Sidebar(SidebarMessage::Toggle))
    ));
}

#[test]
fn search_submit_parses_with_args() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    screen.input.buffer.set("/search foo bar");
    assert!(
        matches!(screen.update(SessionMessage::Text(TextAreaMessage::Submit)).as_slice(), [SessionEffect::RunCommand {
            action: CommandRef::Builtin(CommandAction::Search),
            args: Some(args)
        }] if args == "foo bar")
    );
    screen.input.buffer.set("/search");
    assert!(matches!(
        screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .as_slice(),
        [SessionEffect::RunCommand {
            action: CommandRef::Builtin(CommandAction::Search),
            args: None
        }]
    ));
}

#[test]
fn escape_exits_search_and_clears_the_highlight() {
    let mut screen = SessionScreen::new();
    screen.open_search(Some("hi"));
    assert!(screen.search.is_open());
    assert_eq!(screen.chat.search_needle().as_deref(), Some("hi"));

    let msg = screen.map_event(&KeyEvent::from(KeyCode::Escape));
    assert!(matches!(
        msg,
        Some(SessionMessage::Search(SearchMessage::Exit))
    ));
    screen.update(msg.expect("mapped escape"));
    assert!(!screen.search.is_open());
    assert!(screen.chat.search_needle().is_none());
}

#[test]
fn session_change_resets_search_text() {
    let mut screen = SessionScreen::new();
    screen.open_search(Some("stale"));
    screen.update(SessionMessage::Reset);
    assert!(!screen.search.is_open());
    assert!(screen.chat.search_needle().is_none());

    screen.open_search(Some("stale"));
    screen.update(SessionMessage::Forked {
        session: shuvarie_core::Session::new(),
        prompt: None,
    });
    assert!(!screen.search.is_open());
    assert!(screen.chat.search_needle().is_none());
}

#[test]
fn search_edits_flow_into_the_chat_needle() {
    let mut screen = SessionScreen::new();
    screen.open_search(Some("ab"));
    screen.update(SessionMessage::Search(SearchMessage::Insert('c')));
    assert_eq!(screen.chat.search_needle().as_deref(), Some("abc"));
    screen.update(SessionMessage::Search(SearchMessage::Backspace));
    assert_eq!(screen.chat.search_needle().as_deref(), Some("ab"));
}

#[test]
fn search_mode_routes_keys_away_from_the_input() {
    let mut screen = SessionScreen::new();
    screen.open_search(Some("a"));

    assert!(matches!(
        screen.map_event(&KeyEvent::from(KeyCode::Char('x'))),
        Some(SessionMessage::Search(SearchMessage::Insert('x')))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::from(KeyCode::Tab)),
        Some(SessionMessage::Search(SearchMessage::Swallow))
    ));
    assert!(matches!(
        screen.map_event(&KeyEvent::from(KeyCode::Left)),
        Some(SessionMessage::Search(SearchMessage::CursorLeft))
    ));
    assert!(
        matches!(
            screen.map_event(&KeyEvent::from(KeyCode::Up)),
            Some(SessionMessage::Chat(ChatMessage::ScrollUp))
        ),
        "scroll keys still reach the chat"
    );
    assert!(matches!(
        screen.map_event(&KeyEvent::from(KeyCode::Down)),
        Some(SessionMessage::Chat(ChatMessage::ScrollDown))
    ));
    assert_eq!(screen.input.buffer.value, "", "no leak into the prompt");
}

#[test]
fn search_mode_captures_paste() {
    let mut screen = SessionScreen::new();
    screen.open_search(Some("a"));
    assert!(matches!(
        screen.map_paste("xyz"),
        Some(SessionMessage::Search(SearchMessage::Paste(p))) if p == "xyz"
    ));
}

#[test]
fn slash_while_chat_focused_opens_chat_search() {
    let mut screen = streaming_screen();
    screen.update(SessionMessage::Focus(FocusMessage::Chat));
    let msg = screen
        .map_event(&KeyCode::Char('/').into())
        .expect("`/` maps while the chat is focused");
    assert!(matches!(msg, SessionMessage::OpenSearch));
    screen.update(msg);
    assert!(screen.search.is_open());
    assert_eq!(
        screen.input.buffer.value, "",
        "`/` must not leak into the composer"
    );
}

#[test]
fn slash_while_composer_focused_is_typed_into_the_prompt() {
    let mut screen = SessionScreen::new();
    let msg = screen
        .map_event(&KeyCode::Char('/').into())
        .expect("`/` maps while the composer is focused");
    assert!(matches!(msg, SessionMessage::Text(_)));
    screen.update(msg);
    assert_eq!(screen.input.buffer.value, "/");
    assert!(!screen.search.is_open());
}

#[test]
fn search_tooltip_paints_over_the_history_top_right() {
    let mut screen = SessionScreen::new();
    screen.open_search(Some("zz"));
    let buf = draw(&mut screen, 100, 30);
    // The tooltip floats over the history pane's top-right corner: the
    // needle row and the exit hint, with the "search" title above it.
    let title = content_row_text(&buf, 1);
    assert!(title.contains("search"), "title row: {title:?}");
    let text_row = content_row_text(&buf, 3);
    assert!(text_row.contains("zz"), "needle row: {text_row:?}");
    assert!(
        text_row.contains("no matches"),
        "match label on an empty chat: {text_row:?}"
    );
    assert!(
        title.trim_end().ends_with("search"),
        "pinned to the right edge: {title:?}"
    );
}

/// The drawer: Enter on a focused subagent opens it, Esc closes it, the
/// keys scroll it (and are swallowed so the hidden composer takes nothing),
/// and while open it covers the right of the content column with the chat
/// behind it dimmed.
#[test]
fn subagent_drawer_opens_swallows_keys_and_closes_on_escape() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Chat(ChatMessage::SubagentStarted {
        title: "Map the parser".into(),
        instruction: "map the parser".into(),
        call_id: Some("call-1".into()),
        waiting: false,
    }));
    screen.update(SessionMessage::Chat(ChatMessage::SubagentText {
        parent: "call-1".into(),
        text: "found the parser".into(),
    }));
    screen.update(SessionMessage::Chat(ChatMessage::SubagentFinished {
        ok: true,
        duration_ms: 900,
        call_id: Some("call-1".into()),
    }));
    assert!(!screen.chat.is_drawer_open());

    // Focus into the chat (the subagent is the only block) and press Enter.
    screen.update(SessionMessage::Focus(FocusMessage::Chat));
    assert_eq!(
        screen.focus,
        Focus::Chat(BlockAddr { turn: 0, block: 0 }),
        "focus lands on the subagent block"
    );
    let msg = screen
        .map_event(&KeyCode::Enter.into())
        .expect("Enter maps");
    screen.update(msg);
    assert!(screen.chat.is_drawer_open(), "Enter opens the drawer");

    let buf = draw(&mut screen, 100, 30);
    let (drawer_row, drawer_text) = find_row(&buf, "subagent · done");
    assert!(
        drawer_text.contains("subagent · done"),
        "drawer title visible: {drawer_text:?}"
    );
    assert!(
        drawer_text.contains("Map the parser"),
        "the drawer's border names the spawn by its title: {drawer_text:?}"
    );
    let (inner_row, inner_text) = find_row(&buf, "found the parser");
    assert!(
        inner_text.contains("found the parser"),
        "the inner chat renders in the drawer: {inner_text:?}"
    );
    assert!(inner_row > drawer_row, "body below the title");

    // The chat behind the drawer (left strip) is dimmed.
    let dimmed = (0..buf.area().width).any(|x| {
        (0..buf.area().height).any(|y| buf[(x, y)].modifier.contains(ratatui::style::Modifier::DIM))
    });
    assert!(dimmed, "the main chat behind the drawer is dimmed");

    // Keys are swallowed: typing goes nowhere and does not reach the input.
    let typed = screen
        .map_event(&KeyCode::Char('x').into())
        .expect("swallowed");
    assert!(matches!(
        typed,
        SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Swallow))
    ));
    screen.update(typed);
    assert!(
        screen.input.buffer.value.is_empty(),
        "the composer is hidden"
    );

    // Scrolling keys drive the drawer, not the chat.
    let msg = screen.map_event(&KeyCode::Down.into()).expect("maps");
    assert!(matches!(
        msg,
        SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Down))
    ));

    // Esc closes it.
    let msg = screen.map_event(&KeyCode::Escape.into()).expect("maps");
    assert!(matches!(
        msg,
        SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Close))
    ));
    screen.update(msg);
    assert!(!screen.chat.is_drawer_open(), "Esc closes the drawer");
    let buf = draw(&mut screen, 100, 30);
    let still_drawn =
        (0..buf.area().height).any(|y| row_text(&buf, y).contains("found the parser"));
    assert!(!still_drawn, "the inner chat is gone with the drawer");
}

/// A press on the dimmed strip of the chat beside the open drawer closes it;
/// a press inside the drawer itself leaves it open.
#[test]
fn clicking_the_dimmed_strip_closes_the_subagent_drawer() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Chat(ChatMessage::SubagentStarted {
        title: "Map the parser".into(),
        instruction: "map the parser".into(),
        call_id: Some("call-1".into()),
        waiting: false,
    }));
    screen.update(SessionMessage::Chat(ChatMessage::SubagentText {
        parent: "call-1".into(),
        text: "found the parser".into(),
    }));
    screen.update(SessionMessage::Chat(ChatMessage::SubagentFinished {
        ok: true,
        duration_ms: 900,
        call_id: Some("call-1".into()),
    }));
    let ctrl_o = termina::event::KeyEvent::new(KeyCode::Char('o'), Modifiers::CONTROL);
    let msg = screen.map_event(&ctrl_o).expect("Ctrl+O maps");
    screen.update(msg);
    assert!(screen.chat.is_drawer_open(), "Ctrl+O opens the drawer");

    let buf = draw(&mut screen, 100, 30);
    let behind = screen.drawer_behind.get();
    assert!(behind.width > 0, "the dimmed strip has width: {behind:?}");
    // Every cell of the strip really is dimmed, and the drawer beside it is not.
    let row = behind.y + 2;
    for x in behind.left()..behind.right() {
        assert!(
            buf[(x, row)]
                .modifier
                .contains(ratatui::style::Modifier::DIM),
            "strip cell ({x}, {row}) is dimmed"
        );
    }
    assert!(
        !buf[(behind.right() + 2, row)]
            .modifier
            .contains(ratatui::style::Modifier::DIM),
        "the drawer is not dimmed"
    );

    // A press inside the drawer leaves it open.
    screen.update(SessionMessage::Mouse {
        kind: MouseKind::Down,
        column: behind.right() + 4,
        row,
    });
    assert!(
        screen.chat.is_drawer_open(),
        "a press inside the drawer keeps it open"
    );

    // A press on the dimmed strip closes it, and the composer takes input again.
    screen.update(SessionMessage::Mouse {
        kind: MouseKind::Down,
        column: behind.x + 1,
        row,
    });
    assert!(!screen.chat.is_drawer_open(), "the strip closes the drawer");
    let msg = screen
        .map_event(&KeyCode::Char('x').into())
        .expect("typing maps again");
    screen.update(msg);
    assert_eq!(screen.input.buffer.value, "x", "the composer is back");
}

/// Ctrl+O targets a focused subagent's drawer; with no focus it opens the
/// newest subagent's drawer instead of flipping a tool block.
#[test]
fn ctrl_o_opens_the_subagent_drawer() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Chat(ChatMessage::SubagentStarted {
        title: "Map the parser".into(),
        instruction: "map the parser".into(),
        call_id: Some("call-1".into()),
        waiting: false,
    }));
    let ctrl_o =
        termina::event::KeyEvent::new(KeyCode::Char('o'), termina::event::Modifiers::CONTROL);
    let msg = screen.map_event(&ctrl_o).expect("Ctrl+O maps");
    assert!(matches!(
        msg,
        SessionMessage::Chat(ChatMessage::ToggleLastTool)
    ));
    screen.update(msg);
    assert!(
        screen.chat.is_drawer_open(),
        "Ctrl+O opens the newest subagent's drawer"
    );
    // Ctrl+O again closes it (the drawer owns the chord while open).
    let msg = screen.map_event(&ctrl_o).expect("Ctrl+O maps");
    assert!(matches!(
        msg,
        SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Close))
    ));
    screen.update(msg);
    assert!(!screen.chat.is_drawer_open());
}

#[test]
fn btw_submit_dispatches_the_side_question_and_keeps_pending_chips() {
    let mut screen = SessionScreen::new();
    screen.attach_picked("docs/plan.pdf".into());
    screen.input.buffer.set("/btw why is this slow?");
    let effect = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(
        matches!(effect.as_slice(), [SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::Btw),
                args: Some(question),
            }] if question == "why is this slow?"),
        "{effect:?}"
    );
    assert_eq!(
        screen.pending_paths(),
        vec!["docs/plan.pdf".to_string()],
        "a side question leaves the composer's attachments for the main send"
    );
}

/// A `/btw` side question's own tab renders the fork's answer and status,
/// and Escape on the finished answer asks the app to close that tab.
#[test]
fn side_question_tab_renders_the_fork_answer_and_closes_on_escape() {
    let mut screen = SessionScreen::new_side_question("side question?".into(), "btw: side".into());
    assert!(screen.is_side_question_tab());
    assert!(screen.side.is_open());
    assert!(screen.side.is_running());
    screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Token {
        content: "side answer".into(),
    }));

    let buf = draw(&mut screen, 100, 24);
    let (_, header) = find_row(&buf, "Side question");
    assert!(header.contains("running"), "header: {header:?}");
    assert!(header.contains("not saved"), "header: {header:?}");
    find_row(&buf, "side question?");
    let (_, answer) = find_row(&buf, "side answer");
    assert!(answer.contains("side answer"), "body: {answer:?}");

    screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Done));
    assert!(!screen.side.is_running());
    assert!(screen.side.is_open(), "the finished answer stays up");
    let buf = draw(&mut screen, 100, 24);
    let (_, header) = find_row(&buf, "Side question");
    assert!(header.contains("done"), "header: {header:?}");
    find_row(&buf, "Esc close");

    let msg = key(&screen, KeyCode::Escape).expect("Escape maps");
    assert!(matches!(msg, SessionMessage::Side(_)));
    let effect = screen.update(msg);
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::CloseSideQuestionTab]
    ));
    assert!(!screen.side.is_open());
}

#[test]
fn side_question_tab_escape_also_closes_a_running_fork() {
    let mut screen = SessionScreen::new_side_question("side?".into(), "btw: side".into());
    let msg = key(&screen, KeyCode::Escape).expect("Escape maps");
    assert!(matches!(msg, SessionMessage::Side(_)));
    let effect = screen.update(msg);
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::CloseSideQuestionTab]
    ));
    assert!(!screen.side.is_open());
}

#[test]
fn side_question_tab_swallows_keys_and_paste() {
    let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
    assert!(matches!(
        key(&screen, KeyCode::Char('x')),
        Some(SessionMessage::Side(
            side_question::SideQuestionMessage::Swallow
        ))
    ));
    assert!(
        screen.map_paste("typed").is_none(),
        "paste cannot leak into the hidden composer"
    );
    assert_eq!(
        screen
            .side
            .update_key(side_question::SideQuestionMessage::Dismiss),
        Some(side_question::SideQuestionEffect::Cancel)
    );
}

#[test]
fn a_closed_side_question_screen_ignores_late_events() {
    let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
    let msg = key(&screen, KeyCode::Escape).expect("Escape maps");
    screen.update(msg);
    assert!(!screen.side.is_open());
    // A straggler from the cancelled fork cannot repopulate the closed tab.
    screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Token {
        content: "late".into(),
    }));
    assert!(!screen.side.is_open());
    let buf = draw(&mut screen, 100, 24);
    assert!(
        !(0..buf.area().height).any(|y| row_text(&buf, y).contains("late")),
        "the closed tab paints no straggler text"
    );
}

#[test]
fn side_question_tab_renders_its_error() {
    let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
    screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Error {
        error: "no active provider".into(),
    }));
    assert!(!screen.side.is_running());
    let buf = draw(&mut screen, 100, 24);
    let (_, header) = find_row(&buf, "Side question");
    assert!(header.contains("error"), "header: {header:?}");
    let (_, error) = find_row(&buf, "no active provider");
    assert!(error.contains("no active provider"), "footer: {error:?}");
}

/// A permission ask in a side-question tab opens that tab's prompt first
/// (keys go to it, not the panel) and does not arm the main busy row.
#[test]
fn side_question_tab_routes_permission_keys_first_and_stays_idle() {
    let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
    screen.update(SessionMessage::PermissionRequested {
        id: 1,
        description: "Read `secret.txt`".into(),
        allow_session: true,
        allow_dir: true,
    });
    assert_eq!(screen.busy_kind, BusyKind::Idle);
    assert!(screen.status.is_none());
    assert!(screen.permission.open);
    let buf = draw(&mut screen, 100, 24);
    find_row(&buf, "Permission required");
    let msg = key(&screen, KeyCode::Char('y')).expect("allow key maps");
    assert!(matches!(
        msg,
        SessionMessage::Permission(PermissionMessage::Allow)
    ));
    let effect = screen.update(msg);
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::PermissionDecide { id: 1, .. }]
    ));
    assert!(!screen.permission.open);
}

/// Two tool calls of one batch can both pause on an `ask` verdict: the
/// second ask must queue behind the first instead of replacing it, or the
/// first call's id would never be answered and the call would wedge.
#[test]
fn concurrent_permission_asks_are_answered_one_at_a_time() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::PermissionRequested {
        id: 1,
        description: "Run tool `codemode`? first".into(),
        allow_session: true,
        allow_dir: false,
    });
    screen.update(SessionMessage::PermissionRequested {
        id: 2,
        description: "Run tool `codemode`? second".into(),
        allow_session: true,
        allow_dir: false,
    });
    assert!(screen.permission.open);
    assert_eq!(screen.permission.id, 1, "the first ask is shown");
    assert!(
        screen.permission.description.contains("first"),
        "{}",
        screen.permission.description
    );

    let effect = screen.update(SessionMessage::Permission(PermissionMessage::Allow));
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::PermissionDecide {
            id: 1,
            decision: shuvarie_core::PermissionAnswer::Allow,
        }]
    ));
    assert!(screen.permission.open, "the queued ask takes the prompt");
    assert_eq!(screen.permission.id, 2);
    assert!(
        screen.permission.description.contains("second"),
        "{}",
        screen.permission.description
    );

    let effect = screen.update(SessionMessage::Permission(PermissionMessage::Deny));
    assert!(matches!(
        effect.as_slice(),
        [SessionEffect::PermissionDecide {
            id: 2,
            decision: shuvarie_core::PermissionAnswer::Deny,
        }]
    ));
    assert!(!screen.permission.open, "no ask is left");
}
