//! Where the text a checkpoint replaces is kept.
//!
//! A checkpoint moves the older conversation out of the context window rather
//! than away from it: the prose the model writes is a lossy rewrite, and the only
//! way to answer "what exactly did that error say" afterwards is to have kept the
//! text somewhere the next model can read on demand. The checkpoint's footer
//! names the file, so the model looks a quote up instead of guessing at it.
//!
//! Regions are written once and read rarely, so the cap exists to keep a runaway
//! session from filling a home directory rather than to save space.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The subdirectory of the data directory that holds displaced regions.
const DIR_NAME: &str = "compaction";

/// The most bytes one displaced region may occupy. Its oldest part is dropped
/// when it is larger, because the newest part sits closest to the work in hand.
const MAX_TRANSCRIPT_BYTES: usize = 4 << 20;

/// How many displaced regions a session keeps before the oldest are dropped.
const KEPT_TRANSCRIPTS: usize = 5;

/// Distinguishes two regions written within the same second.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Write `text` as `session`'s newest displaced region, returning the path the
/// checkpoint can point at.
///
/// `None` when there is nowhere to write it — no data directory, or a filesystem
/// that refused — because a checkpoint must not fail for want of a pointer. The
/// caller then writes its footer without a path.
pub fn write(session: uuid::Uuid, text: &str) -> Option<PathBuf> {
    let root = shuvarie_config::data_dir().ok()?;
    write_in(&root, session, text)
}

/// [`write`] under an explicit data directory, which is what a test drives.
fn write_in(root: &Path, session: uuid::Uuid, text: &str) -> Option<PathBuf> {
    let dir = root.join(DIR_NAME).join(component(&session.to_string()));
    fs::create_dir_all(&dir).ok()?;
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{:010}-{:04}.txt", stamp(), sequence % 10_000));
    fs::write(&path, capped(text)).ok()?;
    prune(&dir);
    Some(path)
}

/// The newest [`KEPT_TRANSCRIPTS`] files of `dir`.
///
/// Names open with a zero-padded timestamp, so lexical order is chronological
/// order; the sequence that follows it orders two regions written in one second.
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    if names.len() <= KEPT_TRANSCRIPTS {
        return;
    }
    names.sort();
    for name in &names[..names.len() - KEPT_TRANSCRIPTS] {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// `text` cut to [`MAX_TRANSCRIPT_BYTES`], keeping the end.
fn capped(text: &str) -> String {
    if text.len() <= MAX_TRANSCRIPT_BYTES {
        return text.to_string();
    }
    let start = text.ceil_char_boundary(text.len() - MAX_TRANSCRIPT_BYTES);
    format!(
        "[… {start} earlier bytes left out: this transcript is capped at {MAX_TRANSCRIPT_BYTES} \
         bytes, and its newest part is kept …]\n{}",
        text.get(start..).unwrap_or_default()
    )
}

/// `id` usable as one path component: no separators, no leading dot, and short
/// enough to leave room for a file name beside it.
fn component(id: &str) -> String {
    let mut out: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.starts_with('.') {
        out.replace_range(..1, "_");
    }
    if out.is_empty() {
        return "session".to_string();
    }
    out.truncate(64);
    out
}

/// Seconds since the Unix epoch, 0 when the clock is before it.
fn stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
