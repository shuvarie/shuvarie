use ratatui::prelude::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};

use crate::md::{plain, render, render_dim, render_pass};
use crate::{code, diff, syntax, table, theme};

fn styles_of(line: &Line<'static>) -> Vec<Style> {
    line.spans.iter().map(|s| s.style).collect()
}

fn texts(line: &Line<'static>) -> Vec<String> {
    line.spans.iter().map(|s| s.content.to_string()).collect()
}

fn joined(line: &Line<'static>) -> String {
    texts(line).join("")
}

fn is_blank(line: &Line<'static>) -> bool {
    line.spans.iter().all(|s| s.content.is_empty())
}

fn rows(lines: &[Line<'static>]) -> Vec<String> {
    lines.iter().map(joined).collect()
}

#[test]
fn unterminated_heading_and_rule_stay_uncommitted() {
    // pulldown-cmark ends a heading or rule range at the buffer's end when
    // the line break has not been seen: the block still grows with the next
    // delta, so committing its frozen half would split it in two.
    let pass = render_pass("# Ti");
    assert!(pass.boundaries.is_empty());
    let pass = render_pass("---");
    assert!(pass.boundaries.is_empty());
    let pass = render_pass("--- ");
    assert!(pass.boundaries.is_empty());
}

#[test]
fn terminated_heading_and_rule_commit() {
    let pass = render_pass("# Title\n");
    assert_eq!(pass.boundaries.last().copied(), Some((8, 2)));
    let pass = render_pass("a\n\n---\n");
    assert_eq!(pass.boundaries.last().copied(), Some((7, 4)));
}

#[test]
fn plain_preserves_lines() {
    let lines = plain("hello\nworld");
    assert_eq!(lines.len(), 2);
    assert_eq!(texts(&lines[0]), ["hello"]);
    assert_eq!(lines[0].spans[0].style.fg, Some(theme::text()));
}

#[test]
fn paragraph_renders_one_line() {
    let lines = render("hello world");
    assert_eq!(lines.len(), 1);
    assert_eq!(texts(&lines[0]), ["hello world"]);
}

#[test]
fn soft_break_renders_line_break() {
    let lines = render("hello\nworld");
    assert_eq!(lines.len(), 2);
    assert_eq!(texts(&lines[0]), ["hello"]);
    assert_eq!(texts(&lines[1]), ["world"]);
}

#[test]
fn paragraph_break_renders_blank_line() {
    let lines = render("first\n\nsecond");
    assert_eq!(lines.len(), 3);
    assert_eq!(texts(&lines[0]), ["first"]);
    assert!(is_blank(&lines[1]));
    assert_eq!(texts(&lines[2]), ["second"]);
}

#[test]
fn bold_italic_strikethrough_styles() {
    let lines = render("a **b** c *d* e ~~f~~");
    assert_eq!(lines.len(), 1);
    let styles = styles_of(&lines[0]);
    let text_vals = texts(&lines[0]);
    let bold = text_vals.iter().position(|t| t == "b").unwrap();
    let ital = text_vals.iter().position(|t| t == "d").unwrap();
    let strike = text_vals.iter().position(|t| t == "f").unwrap();
    assert!(styles[bold].add_modifier.contains(Modifier::BOLD));
    assert!(styles[ital].add_modifier.contains(Modifier::ITALIC));
    assert!(styles[strike].add_modifier.contains(Modifier::CROSSED_OUT));
}

#[test]
fn inline_code_has_bg() {
    let lines = render("use `foo`");
    assert_eq!(lines.len(), 1);
    let code_idx = texts(&lines[0]).iter().position(|t| t == "foo").unwrap();
    assert_eq!(lines[0].spans[code_idx].style.bg, Some(theme::accent_bg()));
}

#[test]
fn heading_gets_blank_row_above() {
    let lines = render("intro\n\n# Title");
    assert_eq!(rows(&lines), vec!["intro", "", "Title"]);
    // A heading opening the document stays flush at the top.
    let lines = render("# Title");
    assert_eq!(rows(&lines), vec!["Title"]);
    // The preceding block's trailing blank doubles as the heading's top gap.
    let lines = render("# One\n\n# Two");
    assert_eq!(rows(&lines), vec!["One", "", "Two"]);
    // A heading inside a quote keeps the quote's flow.
    let lines = render("> intro\n>\n> ## Inside");
    assert_eq!(rows(&lines), vec!["│ intro", "", "│ Inside"]);
}

#[test]
fn heading_styles() {
    let lines = render("# Big\n\n### Small");
    assert_eq!(texts(&lines[0]), ["Big"]);
    assert_eq!(lines[0].spans[0].style.fg, Some(theme::accent()));
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(texts(&lines[2]), ["Small"]);
    assert_eq!(lines[2].spans[0].style.fg, Some(theme::text()));
    assert!(
        lines[2].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn code_block_fences_and_highlight() {
    let lines = render("```rust\nfn main() {}\n```");
    assert_eq!(rows(&lines)[0], "```rust");
    assert_eq!(rows(&lines).last().unwrap(), "```");
    assert_eq!(lines.len(), 3);
    assert!(joined(&lines[1]).contains("fn main"));
    assert_eq!(lines[1].style.bg, None);
    assert_eq!(lines[0].spans[0].style.fg, Some(theme::text_muted()));
    let has_keyword = styles_of(&lines[1])
        .iter()
        .any(|s| s.fg == Some(theme::accent()));
    assert!(has_keyword, "expected a keyword-colored span");
}

#[test]
fn code_block_plain_fallback() {
    let lines = render("```nosuchlang123\narbitrary text\n```");
    let text = rows(&lines);
    assert_eq!(text, vec!["```nosuchlang123", "arbitrary text", "```"]);
    assert_eq!(lines[1].spans[0].style.fg, Some(theme::text()));
}

#[test]
fn code_block_keeps_indentation() {
    let lines = render("```rust\nfn main() {\n    let x = 1;\n}\n```");
    let text = rows(&lines);
    assert!(text[2].starts_with("\u{a0}\u{a0}\u{a0}\u{a0}"));
    assert!(text[2].contains("let x = 1;"));
}

#[test]
fn code_block_tabs_render_four_wide() {
    let lines = render("```\n\tlet x = 1;\n\t\tlet y = 2;\n```");
    let text = rows(&lines);
    assert!(text[1].starts_with("\u{a0}\u{a0}\u{a0}\u{a0}"));
    assert!(text[2].starts_with("\u{a0}".repeat(8).as_str()));
}

#[test]
fn code_block_diff_still_colored() {
    let lines = render("```diff\n+ added\n- removed\n@@ hunk @@\ncontext\n```");
    let text = rows(&lines);
    assert_eq!(text.len(), 6);
    assert_eq!(lines[1].spans[0].style.fg, Some(theme::success()));
    assert_eq!(lines[2].spans[0].style.fg, Some(theme::error()));
    assert_eq!(lines[3].spans[0].style.fg, Some(theme::accent()));
    assert_eq!(lines[4].spans[0].style.fg, Some(theme::text_dim()));
    assert_eq!(text[0], "```diff");
    assert_eq!(text[5], "```");
}

#[test]
fn unterminated_fence_does_not_panic() {
    let lines = render("```rust\nfn main() {");
    let text = rows(&lines);
    assert_eq!(text[0], "```rust");
    assert!(joined(&lines[1]).contains("fn main()"));
}

#[test]
fn streaming_reparse_stable() {
    let base = "Here is some text\n\n```rust\nlet x = 1;";
    let a = render(base);
    let b = render(&format!("{base}\nx += 1;"));
    assert_eq!(texts(&a[0]), ["Here is some text"]);
    assert_eq!(texts(&b[0]), ["Here is some text"]);
}

#[test]
fn lists_get_markers() {
    let lines = render("- one\n- two");
    assert_eq!(lines.len(), 2);
    assert!(joined(&lines[0]).starts_with("• one"));
    assert!(joined(&lines[1]).starts_with("• two"));
}

#[test]
fn ordered_list_numbers() {
    let lines = render("1. first\n2. second");
    assert_eq!(lines.len(), 2);
    assert!(joined(&lines[0]).starts_with("1. first"));
    assert!(joined(&lines[1]).starts_with("2. second"));
}

#[test]
fn blockquote_gutter() {
    let lines = render("> quoted");
    assert_eq!(lines.len(), 1);
    assert!(joined(&lines[0]).starts_with("│ quoted"));
}

#[test]
fn rule_renders_divider() {
    let lines = render("a\n\n---\n\nb");
    assert_eq!(lines.len(), 5);
    assert!(texts(&lines[2])[0].starts_with('─'));
}

#[test]
fn table_renders_box_drawing() {
    let lines = render("| a | b |\n|---|---|\n| c | d |");
    assert_eq!(
        rows(&lines),
        vec![
            "┌───┬───┐",
            "│ a │ b │",
            "├───┼───┤",
            "│ c │ d │",
            "└───┴───┘",
        ]
    );
    let border = lines[0].spans[0].style.fg;
    assert_eq!(border, Some(theme::text_muted()));
    let header_bold = lines[1]
        .spans
        .iter()
        .any(|s| s.content == "a" && s.style.add_modifier.contains(Modifier::BOLD));
    assert!(header_bold, "header cells are bold");
    let body_plain = lines[3]
        .spans
        .iter()
        .all(|s| !s.style.add_modifier.contains(Modifier::BOLD));
    assert!(body_plain, "body cells are not bold");
}

#[test]
fn table_unifies_column_widths() {
    let lines = render("| one | two |\n|-----|-----|\n| x | a very long cell value |");
    let text = rows(&lines);
    assert_eq!(
        text,
        vec![
            "┌─────┬────────────────────────┐",
            "│ one │ two                    │",
            "├─────┼────────────────────────┤",
            "│ x   │ a very long cell value │",
            "└─────┴────────────────────────┘",
        ]
    );
}

#[test]
fn table_respects_alignment() {
    let lines = render("| left | right | center |\n|:--|--:|:-:|\n| L | R | C |");
    assert_eq!(
        rows(&lines),
        vec![
            "┌──────┬───────┬────────┐",
            "│ left │ right │ center │",
            "├──────┼───────┼────────┤",
            "│ L    │     R │   C    │",
            "└──────┴───────┴────────┘",
        ]
    );
}

#[test]
fn table_pads_missing_cells() {
    let lines = render("| a | b |\n|---|---|\n| x |\n| y | z | w | extra |");
    let text = rows(&lines);
    assert_eq!(
        text,
        vec![
            "┌───┬───┐",
            "│ a │ b │",
            "├───┼───┤",
            "│ x │   │",
            "│ y │ z │",
            "└───┴───┘",
        ]
    );
}

#[test]
fn table_wide_cells_count_columns() {
    let lines = render("| 日本語 | b |\n|------|---|\n| x | y |");
    let text = rows(&lines);
    assert_eq!(
        text,
        vec![
            "┌────────┬───┐",
            "│ 日本語 │ b │",
            "├────────┼───┤",
            "│ x      │ y │",
            "└────────┴───┘",
        ]
    );
}

#[test]
fn wrap_cell_breaks_at_words() {
    let wrapped = table::wrap_cell(&[Span::raw("aa bb cc dd")], 5);
    let texts: Vec<String> = wrapped
        .iter()
        .map(|row| row.iter().map(|s| s.content.to_string()).collect())
        .collect();
    assert_eq!(texts, vec!["aa bb", "cc dd"]);
    assert_eq!(table::wrap_cell(&[], 4), vec![Vec::<Span<'static>>::new()]);
}

#[test]
fn wrap_cell_hard_splits_tokens() {
    let wrapped = table::wrap_cell(&[Span::raw("abcdefgh")], 3);
    let texts: Vec<String> = wrapped
        .iter()
        .map(|row| row.iter().map(|s| s.content.to_string()).collect())
        .collect();
    assert_eq!(texts, vec!["abc", "def", "gh"]);
}

#[test]
fn wrap_cell_keeps_span_styles() {
    let wrapped = table::wrap_cell(
        &[
            Span::raw("ab").style(Style::new().fg(theme::code_string())),
            Span::raw(" cde").fg(theme::code_type()),
        ],
        4,
    );
    assert_eq!(wrapped.len(), 2);
    assert_eq!(wrapped[0][0].content, "ab");
    assert_eq!(wrapped[0][0].style.fg, Some(theme::code_string()));
    assert_eq!(wrapped[1][0].content, "cde");
    assert_eq!(wrapped[1][0].style.fg, Some(theme::code_type()));
}

#[test]
fn wrap_cell_keeps_wide_chars_whole() {
    let wrapped = table::wrap_cell(&[Span::raw("日本語です")], 6);
    let texts: Vec<String> = wrapped
        .iter()
        .map(|row| row.iter().map(|s| s.content.to_string()).collect())
        .collect();
    assert_eq!(texts, vec!["日本語", "です"]);
}

#[test]
fn table_wraps_capped_columns() {
    let rule = "─".repeat(42);
    let lines = render(
        "| head | b |\n|------|---|\n| aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj | y |",
    );
    assert_eq!(
        rows(&lines),
        vec![
            format!("┌{rule}┬───┐"),
            format!("│ head{}│ b │", " ".repeat(37)),
            format!("├{rule}┼───┤"),
            "│ aaaa bbbb cccc dddd eeee ffff gggg hhhh  │ y │".to_string(),
            format!("│ iiii jjjj{}│   │", " ".repeat(32)),
            format!("└{rule}┴───┘"),
        ]
    );
}

#[test]
fn table_hard_splits_unbreakable_cells() {
    let rule = "─".repeat(42);
    let lines = render(&format!("| h |\n|---|\n| {} |", "x".repeat(45)));
    assert_eq!(
        rows(&lines),
        vec![
            format!("┌{rule}┐"),
            format!("│ h{}│", " ".repeat(40)),
            format!("├{rule}┤"),
            format!("│ {} │", "x".repeat(40)),
            format!("│ xxxxx{}│", " ".repeat(36)),
            format!("└{rule}┘"),
        ]
    );
}

#[test]
fn table_alignment_applies_to_wrapped_rows() {
    let rule = "─".repeat(42);
    let cell = format!("{} bbbb", "a".repeat(40));
    let lines = render(&format!("| name |\n|-----:|\n| {cell} |"));
    assert_eq!(
        rows(&lines),
        vec![
            format!("┌{rule}┐"),
            format!("│{}name │", " ".repeat(37)),
            format!("├{rule}┤"),
            format!("│ {} │", "a".repeat(40)),
            format!("│{}bbbb │", " ".repeat(37)),
            format!("└{rule}┘"),
        ]
    );
}

#[test]
fn links_underline() {
    let lines = render("[text](https://example.com)");
    assert_eq!(lines.len(), 1);
    assert_eq!(texts(&lines[0]), ["text"]);
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );
}

#[test]
fn wide_chars_do_not_panic() {
    let lines = render("```rust\n// 日本語コメント\nlet 変数 = 1;\n```");
    assert_eq!(lines.len(), 4);
}

#[test]
fn diff_module_marks_lines() {
    let lines = diff::highlight_diff("+a\n-b\n@@c\n d\n\\e");
    assert_eq!(lines[0].spans[0].style.fg, Some(theme::success()));
    assert_eq!(lines[1].spans[0].style.fg, Some(theme::error()));
    assert_eq!(lines[2].spans[0].style.fg, Some(theme::accent()));
    assert_eq!(
        lines[3].spans.last().unwrap().style.fg,
        Some(theme::text_dim())
    );
    assert_eq!(lines[4].spans[0].style.fg, Some(theme::text_muted()));
    assert_eq!(
        lines[3].spans[0].content.to_string(),
        "\u{a0}",
        "the context line's leading space stays a visible-width no-break space"
    );
}

#[test]
fn expand_tabs_on_tab_stops() {
    assert_eq!(code::expand_tabs("\ta"), "    a");
    assert_eq!(code::expand_tabs("a\tb"), "a   b");
    assert_eq!(code::expand_tabs("ab\t"), "ab  ");
    assert_eq!(code::expand_tabs("no tabs"), "no tabs");
}

/// The mapped expansion carries byte ranges along with the padding, so a diff
/// row's emphasized run still covers the same characters once its tabs are
/// spaces.
#[test]
fn expand_tabs_maps_byte_offsets() {
    let (text, map) = code::expand_tabs_mapped("a\tb");
    assert_eq!(text, "a   b");
    assert_eq!(map, vec![0, 1, 4, 5], "'a', the tab, 'b', and the end");

    // A multi-byte character's bytes all map to where it starts.
    let (text, map) = code::expand_tabs_mapped("é\tx");
    assert_eq!(text, "é   x");
    assert_eq!(map, vec![0, 0, 2, 5, 6]);
}

#[test]
fn keep_indent_converts_leading_whitespace() {
    let line = Line::from(Span::raw("  code".to_string()));
    let kept = code::keep_indent(line);
    assert_eq!(kept_text(&kept), "\u{a0}\u{a0}code");
    let untouched = code::keep_indent(Line::from(Span::raw("code".to_string())));
    assert_eq!(kept_text(&untouched), "code");
}

fn kept_text(line: &Line<'static>) -> String {
    line.spans.iter().map(|s| s.content.to_string()).collect()
}

#[test]
fn a_line_comment_does_not_swallow_the_rest_of_a_fence() {
    // The syntax set is built with `lines_include_newline`, so grammars may
    // anchor a rule's end on the line feed. When the highlighter fed them
    // newline-stripped lines, JavaScript's `//` comment never closed and every
    // following row in the fence inherited its scope — one flat color for the
    // whole block.
    let lines = render("```js\n// a comment\nif (x) { return \"yes\"; }\n```");
    let text = rows(&lines);
    assert!(text[2].contains("if"), "{text:?}");

    let keyword = theme::code_keyword();
    let comment_row: Vec<_> = lines[2].spans.iter().map(|s| s.style.fg).collect();
    assert!(
        comment_row.contains(&Some(keyword)),
        "`if` on the row after a comment must still be a keyword: {comment_row:?}"
    );
    let string = theme::code_string();
    assert!(
        lines[2].spans.iter().any(|s| s.style.fg == Some(string)),
        "and the string literal must still be a string: {:?}",
        lines[2].spans
    );
}

#[test]
fn syntax_lang_detection() {
    assert!(syntax::is_supported("rust"));
    assert!(syntax::is_supported("rs"));
    assert!(syntax::is_supported("json"));
    assert!(syntax::is_supported("python"));
    assert!(!syntax::is_supported("definitely-not-a-lang"));
    assert!(syntax::is_diff_lang("diff"));
    assert!(syntax::is_diff_lang(""));
    assert!(!syntax::is_diff_lang("rust"));
}

#[test]
fn highlight_code_rust_tokens() {
    let lines = syntax::highlight_code("rust", "let x = \"hi\";\n");
    assert_eq!(lines.len(), 1);
    assert!(joined(&lines[0]).contains("let"));
    assert!(joined(&lines[0]).contains("\"hi\""));
    let has_string = lines[0]
        .spans
        .iter()
        .any(|s| s.style.fg == Some(theme::code_string()));
    assert!(has_string, "expected a string-colored span");
}

#[test]
fn highlight_code_wide_chars() {
    let lines = syntax::highlight_code("rust", "// 日本語\nfn main() {}\n");
    assert_eq!(lines.len(), 2);
}

#[test]
fn dim_prose_keeps_reasoning_style() {
    let lines = render_dim("plain *em* **strong** ~~gone~~");
    assert_eq!(lines.len(), 1);
    let styles = styles_of(&lines[0]);
    let t = texts(&lines[0]);
    let idx = t.iter().position(|x| x.starts_with("plain")).unwrap();
    assert_eq!(styles[idx].fg, Some(theme::text_dim()));
    assert!(styles[idx].add_modifier.contains(Modifier::ITALIC));
    assert_eq!(styles[idx].bg, None);
    let strong = t.iter().position(|x| x == "strong").unwrap();
    assert_eq!(styles[strong].fg, Some(theme::text_dim()));
    assert!(styles[strong].add_modifier.contains(Modifier::BOLD));
    let gone = t.iter().position(|x| x == "gone").unwrap();
    assert!(styles[gone].add_modifier.contains(Modifier::CROSSED_OUT));
}

#[test]
fn dim_headings_and_links_stay_dim() {
    let lines = render_dim("# Big\n\nread [docs](https://example.com)");
    assert_eq!(texts(&lines[0]), ["Big"]);
    assert_eq!(lines[0].spans[0].style.fg, Some(theme::text_dim()));
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    let link_idx = texts(&lines[2]).iter().position(|t| t == "docs").unwrap();
    let link = &lines[2].spans[link_idx];
    assert_eq!(link.style.fg, Some(theme::text_dim()));
    assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
}

#[test]
fn dim_inline_code_stays_quiet() {
    let lines = render_dim("use `foo`");
    let idx = texts(&lines[0]).iter().position(|t| t == "foo").unwrap();
    let span = &lines[0].spans[idx];
    assert_eq!(span.style.fg, Some(theme::text_dim()));
    assert_eq!(span.style.bg, None);
}

#[test]
fn dim_list_and_task_markers_stay_quiet() {
    let lines = render_dim("- a\n\n1. b\n\n- [x] done");
    let bullet = &lines[0].spans[0];
    assert_eq!(bullet.content.to_string(), "• ");
    assert_eq!(bullet.style.fg, Some(theme::text_dim()));
    assert!(!bullet.style.add_modifier.contains(Modifier::BOLD));
    let numbered = &lines[1].spans[0];
    assert_eq!(numbered.content.to_string(), "1. ");
    assert_eq!(numbered.style.fg, Some(theme::text_dim()));
    let task = &lines[2].spans[0];
    assert_eq!(task.content.to_string(), "[x] ");
    assert_eq!(task.style.fg, Some(theme::text_dim()));
}

#[test]
fn dim_table_cells_stay_dim() {
    let lines = render_dim("| a | b |\n|---|---|\n| c | d |");
    let header = lines[1].spans.iter().find(|s| s.content == "a").unwrap();
    assert_eq!(header.style.fg, Some(theme::text_dim()));
    assert!(header.style.add_modifier.contains(Modifier::BOLD));
    let body = lines[3].spans.iter().find(|s| s.content == "c").unwrap();
    assert_eq!(body.style.fg, Some(theme::text_dim()));
    assert!(!body.style.add_modifier.contains(Modifier::BOLD));
}

#[test]
fn dim_code_blocks_keep_normal_colors() {
    let lines = render_dim("```rust\nlet x = 1;\n```\n\ntail");
    assert_eq!(rows(&lines)[0], "```rust");
    assert_eq!(
        lines[0].spans[0].style.fg,
        Some(theme::text_muted()),
        "the fence keeps its normal color"
    );
    let has_keyword = styles_of(&lines[1])
        .iter()
        .any(|s| s.fg == Some(theme::accent()));
    assert!(has_keyword, "code text keeps its syntax colors");
    let prose_idx = texts(&lines[4]).iter().position(|t| t == "tail").unwrap();
    assert_eq!(lines[4].spans[prose_idx].style.fg, Some(theme::text_dim()));
}

#[test]
fn dim_streaming_reparse_stable() {
    let base = "thinking\n\n```rust\nlet x = 1;";
    let a = render_dim(base);
    let b = render_dim(&format!("{base}\nx += 1;"));
    assert_eq!(texts(&a[0]), ["thinking"]);
    assert_eq!(texts(&b[0]), ["thinking"]);
}

#[test]
fn image_with_alt_renders_a_chip() {
    let lines = render("see ![dashboard view](https://example.com/x.png) below");
    assert_eq!(lines.len(), 1);
    assert_eq!(texts(&lines[0]), ["see ", "🖼 ", "dashboard view", " below"]);
    // The URL is not rendered when the alt text carries the description.
    assert!(!joined(&lines[0]).contains("example.com"));
}

#[test]
fn image_without_alt_shows_the_url() {
    let lines = render("![](https://example.com/pic.png)");
    assert_eq!(rows(&lines), ["🖼 https://example.com/pic.png"]);
    assert_eq!(lines[0].spans[0].style.fg, Some(theme::text_muted()));
}

#[test]
fn image_alt_keeps_the_active_inline_style() {
    // A linked image renders with the link underline: the image tag nests
    // inside the link tag, so the link counter is still open at image end.
    let lines = render("[![dashboard view](img.png)](https://example.com)");
    assert_eq!(lines.len(), 1);
    assert_eq!(texts(&lines[0]), ["🖼 ", "dashboard view"]);
    assert!(
        lines[0].spans[1]
            .style
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );
}

#[test]
fn image_rendering_in_dim_thinking() {
    let lines = render_dim("looking at ![the failing chart](x.png) next");
    assert_eq!(joined(&lines[0]), "looking at 🖼 the failing chart next");
}

#[test]
fn image_chip_in_table_cell_flow() {
    let lines = render("| a | b |\n|---|---|\n| ![x](u.png) | y |");
    assert!(rows(&lines).len() > 2, "table renders");
    assert!(rows(&lines).join("\n").contains("🖼 x"));
}
