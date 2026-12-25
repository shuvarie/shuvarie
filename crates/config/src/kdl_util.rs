use kdl::{FormatConfig, KdlDocument, KdlDocumentFormat, KdlNode};

use crate::ConfigError;
use crate::Result;
use crate::error::ConfigParseError;

pub(crate) fn span_to_line_column(
    input: &str,
    offset: usize,
    length: usize,
) -> (usize, usize, usize) {
    // `offset` and `length` are byte counts (miette's spans are byte-based):
    // cut the source at char boundaries, report the line/column in chars, and
    // report the span's width in chars so the caret width lines up on a line
    // carrying multi-byte characters.
    let start = floor_char_boundary(input, offset);
    let end = ceil_char_boundary(input, offset.saturating_add(length));
    let before = &input[..start];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map(|l| l.chars().count())
        .unwrap_or(0)
        + 1;
    (line, column, input[start..end].chars().count())
}

/// The largest char boundary at or below `index` (clamped to the string).
fn floor_char_boundary(input: &str, index: usize) -> usize {
    let mut i = index.min(input.len());
    while !input.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The smallest char boundary at or above `index` (clamped to the string).
fn ceil_char_boundary(input: &str, index: usize) -> usize {
    let mut i = index.min(input.len());
    while i < input.len() && !input.is_char_boundary(i) {
        i += 1;
    }
    i
}

pub(crate) fn parse_document(contents: &str) -> Result<KdlDocument> {
    KdlDocument::parse(contents).map_err(|e| {
        let input: &str = &e.input;
        match e.diagnostics.first() {
            Some(d) => at(
                input,
                d.span.offset(),
                d.span.len(),
                d.message.clone().unwrap_or_else(|| e.to_string()),
                d.help.clone(),
            ),
            None => at(contents, 0, 0, e.to_string(), None),
        }
    })
}

pub(crate) fn at(
    input: &str,
    offset: usize,
    length: usize,
    message: impl Into<String>,
    help: Option<String>,
) -> ConfigError {
    let (line, column, length) = span_to_line_column(input, offset, length);
    ConfigError::Parse(ConfigParseError {
        message: message.into(),
        line,
        column,
        length,
        help,
    })
}

pub(crate) fn node_error(
    input: &str,
    node: &KdlNode,
    message: impl Into<String>,
    help: Option<String>,
) -> ConfigError {
    at(
        input,
        node.span().offset(),
        node.span().len(),
        message,
        help,
    )
}

pub(crate) fn child_nodes(node: &KdlNode) -> &[KdlNode] {
    node.children().map(KdlDocument::nodes).unwrap_or(&[])
}

const INDENT: &str = "  ";

pub(crate) fn autoformat(doc: &mut KdlDocument) {
    let config = FormatConfig::builder().indent(INDENT).build();
    doc.autoformat_config(&config);
    seed_children_decor(doc, 0);
}

fn seed_children_decor(doc: &mut KdlDocument, level: usize) {
    for node in doc.nodes_mut() {
        if let Some(children) = node.children_mut() {
            if children.format().is_none() {
                children.set_format(KdlDocumentFormat {
                    leading: "\n".into(),
                    trailing: INDENT.repeat(level),
                });
            }
            seed_children_decor(children, level + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_columns_count_chars_not_bytes() {
        // "é" is two bytes: an offset after it must not shift the column by
        // the extra byte.
        let (line, column, _) = span_to_line_column("é 1.\n", 3, 2);
        assert_eq!((line, column), (1, 3));
    }

    #[test]
    fn span_length_is_reported_in_chars() {
        let (_, _, length) = span_to_line_column("éabc", 0, 2);
        assert_eq!(length, 1, "a two-byte é is one char wide");
    }

    #[test]
    fn an_out_of_range_span_is_clamped() {
        assert_eq!(span_to_line_column("é", 99, 99), (1, 2, 0));
    }
}
