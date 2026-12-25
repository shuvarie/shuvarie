//! Prefix cuts: the one place a text budget is applied.
//!
//! A budget is measured in one of three units — characters, bytes, or display
//! cells — and a cut may or may not spend part of its budget on the `…` that
//! marks it. The three `truncate_*` functions all fit the result (marker
//! included) inside the budget, so a caller never has to re-check its own
//! output; the `*_prefix` functions are for callers that add their own marker
//! and account for it themselves.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The longest prefix of `text` holding at most `max_chars` characters.
pub fn char_prefix(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte, _)) => &text[..byte],
        None => text,
    }
}

/// The longest prefix of `text` holding at most `max_bytes` bytes, never
/// splitting a character.
pub fn byte_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

/// `text` on at most `max_chars` characters, cut with a trailing `…` that
/// spends part of the budget: the marker replaces the last character rather
/// than following it.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out = char_prefix(text, max_chars.saturating_sub(1)).to_string();
    out.push('…');
    out
}

/// `text` on at most `max_bytes` bytes, cut with a trailing `…` that spends
/// part of the budget. The `…` is three bytes; a budget smaller than that
/// still yields the marker alone.
pub fn truncate_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut out = byte_prefix(text, max_bytes.saturating_sub('…'.len_utf8())).to_string();
    out.push('…');
    out
}

/// `text` on at most `max_width` display cells, cut with a trailing `…` that
/// spends part of the budget. A budget of one cell holds the marker alone.
pub fn truncate_display(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width + 1 > max_width {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_prefix_stops_on_a_character_boundary() {
        assert_eq!(char_prefix("éééé", 2), "éé");
        assert_eq!(char_prefix("abc", 10), "abc");
        assert_eq!(char_prefix("abc", 0), "");
    }

    #[test]
    fn byte_prefix_stops_on_a_character_boundary() {
        // `é` is two bytes: five bytes hold two whole characters.
        assert_eq!(byte_prefix("éééé", 5), "éé");
        assert_eq!(byte_prefix("abcdef", 4), "abcd");
        assert_eq!(byte_prefix("abc", 10), "abc");
    }

    #[test]
    fn truncate_chars_spends_the_budget_on_the_marker() {
        assert_eq!(truncate_chars("abcdefghij", 5), "abcd…");
        assert_eq!(truncate_chars("日本語テキスト", 4), "日本語…");
        assert_eq!(truncate_chars("abc", 3), "abc", "a fit is untouched");
        assert_eq!(truncate_chars("abc", 0), "…");
    }

    #[test]
    fn truncate_bytes_fits_inside_the_byte_budget() {
        assert_eq!(truncate_bytes("abcdef", 5), "ab…");
        let cut = truncate_bytes("éééé", 7);
        assert!(cut.len() <= 7, "{cut:?} is {} bytes", cut.len());
        assert!(cut.ends_with('…'), "{cut:?}");
        assert_eq!(truncate_bytes("abc", 10), "abc");
    }

    #[test]
    fn truncate_display_fits_inside_the_cell_budget() {
        assert_eq!(truncate_display("plain ascii text", 10), "plain asc…");
        // A wide character is two cells, so only one fits before the marker.
        assert_eq!(truncate_display("日本語", 5), "日本…");
        assert_eq!(truncate_display("abc", 3), "abc");
        assert_eq!(truncate_display("abc", 1), "…");
        assert_eq!(truncate_display("abc", 0), "…");
    }
}
