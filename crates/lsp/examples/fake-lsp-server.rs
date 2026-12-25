//! A tiny LSP stdio server used by the tests to exercise the real
//! child-process transport end to end: answers `initialize`, and on every
//! `didOpen`/`didChange` publishes one error for each line containing
//! `BROKEN` (an empty set otherwise).
//!
//! Test knobs: `--delay-ms N` sleeps N milliseconds before each publish, and
//! `--wait-for PATH` blocks the publish until `PATH` exists (lets a test hold
//! a server's diagnostics open while it exercises the edit tool around it).
//!
//! Run standalone: `cargo run -p shuvarie-lsp --features test-util --bin fake-lsp-server`.

use std::io::{self, BufRead, BufReader, Write};

use serde_json::{Value, json};

fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            content_length = value.trim().parse().ok();
        }
    }
    let Some(length) = content_length else {
        return Ok(None);
    };
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(
        serde_json::from_slice(&body).map_err(io::Error::other)?,
    ))
}

fn write_message(out: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message).map_err(io::Error::other)?;
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(&body)?;
    out.flush()
}

/// One error for each line of `text` that contains `BROKEN`.
fn diagnostics(text: &str) -> Vec<Value> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| line.contains("BROKEN"))
        .map(|(index, _)| {
            json!({
                "range": {
                    "start": { "line": index, "character": 0 },
                    "end": { "line": index, "character": 1 }
                },
                "severity": 1,
                "source": "fake-lsp",
                "message": "found BROKEN"
            })
        })
        .collect()
}

/// The document URI and full text of a `didOpen` or `didChange` notification.
fn document(params: &Value) -> Option<(String, &str)> {
    let document = params.get("textDocument")?;
    let uri = document.get("uri")?.as_str()?.to_string();
    let text = document.get("text").and_then(Value::as_str).or_else(|| {
        params
            .get("contentChanges")
            .and_then(Value::as_array)
            .and_then(|changes| changes.last())
            .and_then(|change| change.get("text"))
            .and_then(Value::as_str)
    })?;
    Some((uri, text))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut delay_ms = 0u64;
    let mut wait_for: Option<std::path::PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--delay-ms" => {
                delay_ms = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
            }
            "--wait-for" => wait_for = args.next().map(std::path::PathBuf::from),
            _ => {}
        }
    }
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    while let Ok(Some(message)) = read_message(&mut reader) {
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let id = message.get("id").cloned();
        match method {
            "initialize" => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "capabilities": { "textDocumentSync": 1 } }
                });
                if write_message(&mut out, &response).is_err() {
                    break;
                }
            }
            "textDocument/didOpen" | "textDocument/didChange" => {
                if let Some(params) = message.get("params")
                    && let Some((uri, text)) = document(params)
                {
                    if let Some(path) = &wait_for {
                        while !path.exists() {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                    if delay_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    }
                    let publish = json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": { "uri": uri, "diagnostics": diagnostics(text) }
                    });
                    let _ = write_message(&mut out, &publish);
                }
            }
            "shutdown" => {
                let response = json!({ "jsonrpc": "2.0", "id": id, "result": null });
                let _ = write_message(&mut out, &response);
            }
            "exit" => break,
            _ => {}
        }
    }
}
