//! Smoke harness for files produced by REAL office tools (pandoc, LibreOffice).
//!
//! The unit tests all build their inputs synthetically, so a parser change
//! that breaks against what a real tool writes would not show up there. This
//! example converts every file in a directory and prints the head of each
//! result — eyeball it, or grep the output.
//!
//! Usage:
//!
//! ```sh
//! mkdir -p /tmp/docsmoke && libreoffice --headless --convert-to docx --outdir /tmp/docsmoke report.odt
//! cargo run -p shuvarie-doc --example real_tool_smoke [DIR]     # default /tmp/docsmoke
//! ```
//!
//! It exits non-zero on the first file a supported format fails to convert, so
//! it can also be used as a regression check.

use std::process::ExitCode;

use shuvarie_doc::{detect, to_markdown};

fn main() -> ExitCode {
    let dir = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/docsmoke"));
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("{}: {error}", dir.display());
            return ExitCode::FAILURE;
        }
    };

    let mut converted = 0usize;
    let mut skipped = 0usize;
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if path.extension().is_none() {
            continue;
        }
        let bytes = std::fs::read(&path).expect("readable file");
        let extension = path.extension().and_then(std::ffi::OsStr::to_str);
        let Some(format) = detect(&bytes, extension) else {
            println!(
                "=== {} skipped (no signature and unsupported extension) ===",
                path.display()
            );
            skipped += 1;
            continue;
        };
        match to_markdown(format, &bytes) {
            Ok(markdown) => {
                assert!(
                    !markdown.trim().is_empty(),
                    "{}: empty result",
                    path.display()
                );
                let mut head = markdown.lines().take(14).collect::<Vec<_>>().join("\n");
                head.truncate(600);
                println!("=== {} ({format:?}) ===\n{head}", path.display());
                converted += 1;
            }
            Err(error) => {
                eprintln!("{}: {error}", path.display());
                return ExitCode::FAILURE;
            }
        }
    }
    println!("{converted} converted, {skipped} skipped");
    ExitCode::SUCCESS
}
