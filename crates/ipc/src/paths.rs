//! Where the server's files live, and how they are named.
//!
//! Three paths, all inside the runtime dir except the log:
//!
//! - `server.sock` — the front door every client connects to. One file, many
//!   connections.
//! - `server.lock` — the authority. A `flock` held by the daemon for its whole
//!   life says "a server is running or starting"; a free lock on a socket that
//!   refuses connections says "a crashed daemon, unlink and spawn". Without it
//!   those two cases are indistinguishable and two clients can both spawn.
//! - `server.log` — in the data dir, because a log is worth keeping across a
//!   runtime dir that `tmpfs` clears at logout.
//!
//! Unix-domain socket paths are capped at 100 bytes (`sun_path`), and a runtime
//! dir on a deep path can exceed that, so [`socket_path`] falls back to a short
//! hashed directory under the temp dir rather than failing at bind time.

use std::path::{Path, PathBuf};

use crate::error::Result;

/// The socket file's name inside the runtime dir.
pub const SOCKET_FILE: &str = "server.sock";
/// The lock file's name inside the runtime dir.
pub const LOCK_FILE: &str = "server.lock";
/// The log file's name inside the data dir.
pub const LOG_FILE: &str = "server.log";

/// How large the daemon log may grow before it is rotated to [`ROTATED_LOG_FILE`].
///
/// One generation, not a numbered series: the log's useful life is "what happened around the
/// last failure", and a daemon that has been up for a month writes almost nothing. Rotating
/// at a few megabytes keeps at worst two files on disk and never needs a retention policy.
pub const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The single rotation of [`LOG_FILE`], replaced on the next rotation.
pub const ROTATED_LOG_FILE: &str = "server.log.1";

/// The runtime dir the socket and lock live in, created `0700` if needed.
pub fn runtime_dir() -> Result<PathBuf> {
    Ok(shuvarie_config::ensure_private_dir(
        &shuvarie_config::runtime_dir()?,
    )?)
}

/// The front door.
pub fn socket_path() -> Result<PathBuf> {
    let dir = runtime_dir()?;
    let candidate = dir.join(SOCKET_FILE);
    if fits_sun_path(&candidate) {
        return Ok(candidate);
    }
    Ok(short_runtime_dir(&dir)?.join(SOCKET_FILE))
}

/// The lock file's path. Deliberately **not** redirected by the long-path
/// fallback: the lock is opened by path, not bound as a socket, so it can always
/// live in the real runtime dir next to the log.
pub fn lock_path() -> Result<PathBuf> {
    Ok(runtime_dir()?.join(LOCK_FILE))
}

/// The daemon's log, in the data dir so it survives a `tmpfs` runtime dir.
pub fn log_path() -> Result<PathBuf> {
    Ok(shuvarie_config::data_dir()?.join(LOG_FILE))
}

/// Where the rotated previous log lives, next to the current one.
pub fn rotated_log_path() -> Result<PathBuf> {
    Ok(shuvarie_config::data_dir()?.join(ROTATED_LOG_FILE))
}

/// Opens the log for appending, creating it `0600`.
///
/// The file is inside the (private) data dir, so this is the second layer rather than the only
/// one — but a log carries error text, file paths and fragments of prompts, and a world-readable
/// one is the kind of thing that only gets noticed after it has been read.
pub fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Honoured only when the file is created; an existing log keeps its mode, which the
        // `0700` directory has already made unreachable.
        options.mode(0o600);
    }
    options.open(path)
}

/// Rotates the log at `path` if it has grown past `limit`, and reports whether it did.
///
/// Called at daemon start, before the log is opened for append: that is the only moment the
/// file is not being written, and one rotation per daemon start is the right frequency — a
/// rotation on a size check during writing would need to move a file out from under the
/// process's own open handle.
///
/// The previous generation is replaced rather than numbered, so this cannot accumulate files.
/// A rename that fails (a permission problem, a Windows share holding the file) is reported and
/// the daemon keeps logging to the file it already has: losing a rotation is not worth refusing
/// to start over.
pub fn rotate_log(path: &Path, limit: u64) -> std::io::Result<bool> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(false);
    };
    if meta.len() < limit {
        return Ok(false);
    }
    let rotated = path.with_file_name(ROTATED_LOG_FILE);
    // `remove_file` first: `rename` over an existing file is fine on Unix and refused on
    // Windows, and removing first makes the two platforms behave the same way.
    let _ = std::fs::remove_file(&rotated);
    std::fs::rename(path, &rotated)?;
    Ok(true)
}

/// `sun_path` is 104 bytes on Linux/macOS including the NUL, so anything longer
/// cannot be bound. Non-Unix front doors (named pipes) are not path-limited, but
/// keeping one rule keeps the two platforms' layouts identical.
#[cfg(unix)]
fn fits_sun_path(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    // 100 leaves room for the NUL and a suffix such as `.lock`.
    path.as_os_str().as_bytes().len() < 100
}

#[cfg(not(unix))]
fn fits_sun_path(_path: &Path) -> bool {
    true
}

/// A short, stable directory under the temp dir that stands in for a runtime dir
/// whose path is too long to bind a socket in.
///
/// The name is a hash of the real runtime dir, so the same install always lands on
/// the same short path — two clients must agree on where the socket is, and the
/// daemon must be able to re-derive it after a restart.
fn short_runtime_dir(real: &Path) -> Result<PathBuf> {
    let digest = stable_hash(real);
    let dir = std::env::temp_dir().join(format!("shuvarie-rt-{digest}"));
    Ok(shuvarie_config::ensure_private_dir(&dir)?)
}

/// FNV-1a over the path's bytes: `DefaultHasher` is explicitly unordered across
/// releases, so it cannot be used for a name two processes must agree on.
fn stable_hash(path: &Path) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_os_str().to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Formats a one-line description of a path for logs and `status`, so a daemon
/// started by a shell and a daemon started by a client name their files the same
/// way.
pub fn describe(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_path_is_used_as_is() {
        assert!(fits_sun_path(Path::new(
            "/run/user/1000/shuvarie/server.sock"
        )));
    }

    /// A log past the limit is moved aside once; the next rotation replaces that copy rather
    /// than adding a second file, so a long-lived install cannot fill the data dir.
    #[test]
    fn a_large_log_rotates_and_keeps_one_generation() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(LOG_FILE);
        std::fs::write(&log, b"first run").unwrap();
        assert!(
            !rotate_log(&log, 1024).unwrap(),
            "a small log is left alone"
        );
        assert!(log.exists());

        std::fs::write(&log, vec![b'x'; 2048]).unwrap();
        assert!(rotate_log(&log, 1024).unwrap(), "past the limit: rotated");
        assert!(!log.exists(), "the current log starts empty after rotation");
        let rotated = dir.path().join(ROTATED_LOG_FILE);
        assert_eq!(std::fs::read(&rotated).unwrap().len(), 2048);

        // Second rotation replaces the generation instead of adding one.
        std::fs::write(&log, vec![b'y'; 4096]).unwrap();
        assert!(rotate_log(&log, 1024).unwrap());
        assert_eq!(std::fs::read(&rotated).unwrap().len(), 4096);
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 1, "one generation, not a series: {files:?}");
    }

    #[test]
    fn rotating_a_missing_log_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!rotate_log(&dir.path().join(LOG_FILE), 1).unwrap());
    }

    /// The log is created private, like the socket and the lock.
    #[cfg(unix)]
    #[test]
    fn the_log_file_is_private() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_FILE);
        let mut file = open_log(&path).unwrap();
        writeln!(file, "started").unwrap();
        drop(file);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode {mode:o}");
        // Appending keeps the content and the mode.
        open_log(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "started\n");
    }

    #[test]
    fn a_long_path_does_not_fit() {
        let long = format!("/tmp/{}/server.sock", "x".repeat(120));
        assert!(!fits_sun_path(Path::new(&long)));
    }

    #[test]
    fn the_short_dir_is_stable_for_a_path() {
        let real = Path::new("/a/very/deep/runtime/dir/that/is/long/enough/to/overflow/sun_path");
        assert_eq!(stable_hash(real), stable_hash(real));
        assert_ne!(stable_hash(real), stable_hash(Path::new("/elsewhere")));
    }

    #[test]
    fn the_short_dir_stays_inside_the_temp_dir() {
        let dir = short_runtime_dir(Path::new("/deep/one")).unwrap();
        assert!(dir.starts_with(std::env::temp_dir()), "{dir:?}");
        assert!(
            fits_sun_path(&dir.join(SOCKET_FILE)),
            "the fallback must fit: {dir:?}"
        );
    }
}
