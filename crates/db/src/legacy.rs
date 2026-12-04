//! The legacy `session-dir.kdl` claims, read-only.
//!
//! Before the store was global, `session-dir.kdl` recorded which workspace
//! directory each main session was created in:
//!
//! ```kdl
//! maps {
//!   dir "/path/to/a/project" {
//!     session "<uuid>"
//!   }
//! }
//! ```
//!
//! Claims are a column now (`channels.workspace_id`), so this module only reads
//! the file once — at the first open after the upgrade — and renames it out of
//! the way. Nothing here writes a claim, and nothing deletes the user's data:
//! [`retire`] renames, and a file that fails to parse is reported rather than
//! guessed at.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kdl::{KdlDocument, KdlNode};

use crate::error::{DbError, Result};

/// The legacy map's file name inside the data dir.
pub const LEGACY_DIR_MAP_FILE: &str = "session-dir.kdl";

/// One workspace directory's claimed channel ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The workspace root, canonicalized the way the legacy writer canonicalized
    /// its keys (an uncanonicalizable path is kept verbatim).
    pub dir: String,
    pub channels: Vec<uuid::Uuid>,
}

/// Reads the legacy map in `data_dir`. A missing file yields no claims; a
/// malformed one is an error, because silently dropping claims would orphan the
/// user's channels on an upgrade.
pub fn read(data_dir: &Path) -> Result<Vec<Claim>> {
    let path = data_dir.join(LEGACY_DIR_MAP_FILE);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(DbError::LegacyDirMap(format!(
                "read {}: {e}",
                path.display()
            )));
        }
    };
    let entries = parse(&contents, &path)?;
    Ok(entries
        .into_iter()
        .map(|(dir, channels)| Claim { dir, channels })
        .collect())
}

/// Moves an adopted map aside, so the upgrade runs once. Returns the file it was
/// renamed to, or `None` when there was nothing to retire.
pub fn retire(data_dir: &Path) -> Result<Option<PathBuf>> {
    let path = data_dir.join(LEGACY_DIR_MAP_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let retired = data_dir.join(format!(
        "{LEGACY_DIR_MAP_FILE}.migrated-{}",
        jiff::Timestamp::now().as_millisecond()
    ));
    std::fs::rename(&path, &retired)
        .map_err(|e| DbError::LegacyDirMap(format!("rename {}: {e}", path.display())))?;
    Ok(Some(retired))
}

type Entries = BTreeMap<String, Vec<uuid::Uuid>>;

/// The workspace dir as a map key: canonicalized so the same directory reached
/// through different paths shares one entry; an uncanonicalizable path (e.g. a
/// deleted dir) is kept verbatim.
pub fn canonical_dir(dir: &Path) -> String {
    match std::fs::canonicalize(dir) {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => dir.to_string_lossy().into_owned(),
    }
}

fn parse(contents: &str, path: &Path) -> Result<Entries> {
    let doc = KdlDocument::parse(contents)
        .map_err(|e| DbError::LegacyDirMap(format!("parse {}: {e}", path.display())))?;
    let mut entries = Entries::new();
    for maps in doc.nodes() {
        if maps.name().value() != "maps" {
            return Err(unexpected_node(path, maps, "maps"));
        }
        if !maps.entries().is_empty() {
            return Err(DbError::LegacyDirMap(format!(
                "parse {}: `maps` takes no arguments",
                path.display()
            )));
        }
        for dir_node in maps.children().map(KdlDocument::nodes).unwrap_or(&[]) {
            if dir_node.name().value() != "dir" {
                return Err(unexpected_node(path, dir_node, "dir"));
            }
            let dir = scalar_string(path, dir_node)?;
            let key = canonical_dir(Path::new(&dir));
            if entries.contains_key(&key) {
                return Err(DbError::LegacyDirMap(format!(
                    "parse {}: duplicate `dir` {dir}",
                    path.display()
                )));
            }
            let mut list = Vec::new();
            for claim_node in dir_node.children().map(KdlDocument::nodes).unwrap_or(&[]) {
                if claim_node.name().value() != "session" {
                    return Err(unexpected_node(path, claim_node, "session"));
                }
                let raw = scalar_string(path, claim_node)?;
                let Ok(id) = uuid::Uuid::parse_str(&raw) else {
                    return Err(DbError::LegacyDirMap(format!(
                        "parse {}: `session` must be a UUID, found {raw}",
                        path.display()
                    )));
                };
                if list.contains(&id) {
                    return Err(DbError::LegacyDirMap(format!(
                        "parse {}: duplicate `session` {raw}",
                        path.display()
                    )));
                }
                list.push(id);
            }
            entries.insert(key, list);
        }
    }
    Ok(entries)
}

fn unexpected_node(path: &Path, node: &KdlNode, expected: &str) -> DbError {
    DbError::LegacyDirMap(format!(
        "parse {}: unexpected node `{}` (expected `{expected}`)",
        path.display(),
        node.name().value()
    ))
}

fn scalar_string(path: &Path, node: &KdlNode) -> Result<String> {
    let mut positionals = node.entries().iter().filter(|entry| entry.name().is_none());
    let Some(entry) = positionals.next() else {
        return Err(DbError::LegacyDirMap(format!(
            "parse {}: `{}` takes a value",
            path.display(),
            node.name().value()
        )));
    };
    if positionals.next().is_some() {
        return Err(DbError::LegacyDirMap(format!(
            "parse {}: `{}` takes a single argument",
            path.display(),
            node.name().value()
        )));
    }
    match entry.value() {
        kdl::KdlValue::String(value) => Ok(value.clone()),
        _ => Err(DbError::LegacyDirMap(format!(
            "parse {}: `{}` must be a string",
            path.display(),
            node.name().value()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid(n: u8) -> uuid::Uuid {
        uuid::Uuid::from_bytes([n; 16])
    }

    #[test]
    fn read_returns_no_claims_for_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()).unwrap(), Vec::new());
        assert_eq!(retire(dir.path()).unwrap(), None);
    }

    #[test]
    fn read_parses_claims_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("proj");
        std::fs::create_dir(&workspace).unwrap();
        let canonical = canonical_dir(&workspace);
        std::fs::write(
            dir.path().join(LEGACY_DIR_MAP_FILE),
            format!(
                "maps {{\n  dir \"{}\" {{\n    session \"{}\"\n    session \"{}\"\n  }}\n}}\n",
                workspace.display(),
                uuid(1),
                uuid(2)
            ),
        )
        .unwrap();

        assert_eq!(
            read(dir.path()).unwrap(),
            vec![Claim {
                dir: canonical,
                channels: vec![uuid(1), uuid(2)],
            }]
        );
    }

    #[test]
    fn retire_renames_the_file_instead_of_deleting_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LEGACY_DIR_MAP_FILE), "maps {\n}\n").unwrap();

        let retired = retire(dir.path()).unwrap().expect("a retired path");
        assert!(retired.exists(), "{} must exist", retired.display());
        assert!(!dir.path().join(LEGACY_DIR_MAP_FILE).exists());
        assert_eq!(read(dir.path()).unwrap(), Vec::new());
    }

    #[test]
    fn a_malformed_map_is_reported_rather_than_dropped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(LEGACY_DIR_MAP_FILE),
            "maps { dir \"/tmp\" { nope \"x\" } }\n",
        )
        .unwrap();
        let error = read(dir.path()).unwrap_err().to_string();
        assert!(error.contains("unexpected node `nope`"), "{error}");
    }
}
