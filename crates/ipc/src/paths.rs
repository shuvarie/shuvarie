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
