//! `server.lock`: the authority on whether a daemon is running.
//!
//! The socket file is not the authority and cannot be: a socket left by a
//! `SIGKILL`ed daemon refuses connections exactly like a socket whose daemon is
//! still starting. The advisory lock distinguishes them. A daemon opens the lock
//! and holds it for its whole life; the kernel drops it when the process dies,
//! including on `SIGKILL`.
//!
//! ```text
//! connect succeeds                      → attach
//! connect refused, lock held            → starting or wedged: retry
//! connect refused, lock free            → crashed daemon: unlink the socket, spawn
//! ```
//!
//! The lock file outlives the daemon (it is never deleted) and keeps its last
//! contents, which is what lets `status` report the `pid` of a daemon that is
//! already gone — and lets `stop --force` find something to signal when the
//! control plane does not answer.

use std::fs::{File, TryLockError};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{IpcError, Result};

/// What a daemon writes into its lock file. Diagnostics only — the lock itself,
/// not this content, is what says "running": a stale file with a dead `pid` is
/// still a free lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    pub pid: u32,
    pub version: String,
    pub protocol: u32,
    pub started_at_ms: i64,
}

/// An acquired lock. Held for as long as this value lives; dropping it releases
/// the lock (and the kernel releases it anyway if the process dies).
#[derive(Debug)]
pub struct ServerLock {
    file: File,
    path: PathBuf,
    info: LockInfo,
}

/// The result of asking for the lock.
#[derive(Debug)]
pub enum Acquired {
    /// Nobody held it: this process is now the daemon.
    Lock(ServerLock),
    /// Another daemon holds it. The info is whatever it last wrote.
    Busy(Option<LockInfo>),
}

impl ServerLock {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    /// Opens `path` and takes the exclusive advisory lock, or reports who holds it.
    ///
    /// The file is created if missing (`0600`), and truncated only once the lock
    /// is ours — truncating first would erase the running daemon's `pid` for
    /// anyone who tried to start a second one.
    pub fn acquire(path: &Path, info: LockInfo) -> Result<Acquired> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = open_private(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Acquired::Busy(read_info_from(&mut file))),
            Err(TryLockError::Error(e)) => return Err(IpcError::Io(e)),
        }
        // Ours: now it is safe to replace the contents.
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&serde_json::to_vec(&info)?)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(Acquired::Lock(Self {
            file,
            path: path.to_path_buf(),
            info,
        }))
    }

    /// Whether a daemon holds the lock right now, reading who without keeping the
    /// lock. `None` = free.
    ///
    /// This takes and immediately releases the lock when it is free, so it can
    /// race a daemon that is just starting: treat a `None` here as "probably not
    /// running" and the subsequent `connect` as the real answer.
    pub fn holder(path: &Path) -> Result<Option<LockInfo>> {
        if !path.exists() {
            return Ok(None);
        }
        let mut file = File::open(path)?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(None)
            }
            Err(TryLockError::WouldBlock) => Ok(read_info_from(&mut file)),
            Err(TryLockError::Error(e)) => Err(IpcError::Io(e)),
        }
    }

    /// The last contents of the lock file, whether or not anyone holds it — the
    /// `pid` to signal when the control plane is unresponsive.
    pub fn last_info(path: &Path) -> Option<LockInfo> {
        if !path.exists() {
            return None;
        }
        let mut file = File::open(path).ok()?;
        read_info_from(&mut file)
    }
}

impl Drop for ServerLock {
    fn drop(&mut self) {
        // Explicit, though dropping the file would do it: a future where the handle
        // is kept alive past shutdown should still release the lock.
        let _ = self.file.unlock();
    }
}

fn open_private(path: &Path) -> Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn read_info_from(file: &mut File) -> Option<LockInfo> {
    let mut contents = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut contents).ok()?;
    serde_json::from_str(contents.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(pid: u32) -> LockInfo {
        LockInfo {
            pid,
            version: "test".into(),
            protocol: 1,
            started_at_ms: 0,
        }
    }

    #[test]
    fn the_first_acquire_wins_and_records_who_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.lock");

        let Acquired::Lock(lock) = ServerLock::acquire(&path, info(11)).unwrap() else {
            panic!("the lock was free");
        };
        assert_eq!(lock.info().pid, 11);
        assert_eq!(ServerLock::holder(&path).unwrap().map(|i| i.pid), Some(11));
    }

    /// The second daemon is told who holds it, and the holder's record is not
    /// clobbered by the attempt.
    #[test]
    fn a_second_acquire_reports_the_holder_and_leaves_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.lock");
        let Acquired::Lock(_lock) = ServerLock::acquire(&path, info(11)).unwrap() else {
            panic!("the lock was free");
        };

        let Acquired::Busy(holder) = ServerLock::acquire(&path, info(22)).unwrap() else {
            panic!("the lock should have been busy");
        };
        assert_eq!(holder.map(|i| i.pid), Some(11));
        assert_eq!(ServerLock::last_info(&path).map(|i| i.pid), Some(11));
    }

    /// A crashed daemon's record outlives it: the lock is free, the `pid` is still
    /// readable, and that is what `stop --force` signals.
    #[test]
    fn a_dropped_lock_leaves_the_record_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.lock");
        let Acquired::Lock(lock) = ServerLock::acquire(&path, info(33)).unwrap() else {
            panic!("the lock was free");
        };
        drop(lock);

        assert!(ServerLock::holder(&path).unwrap().is_none(), "lock is free");
        assert_eq!(ServerLock::last_info(&path).map(|i| i.pid), Some(33));
    }

    #[test]
    fn a_missing_lock_file_has_no_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.lock");
        assert!(ServerLock::holder(&path).unwrap().is_none());
        assert!(ServerLock::last_info(&path).is_none());
    }

    /// A truncated or garbage file reads as "no record" rather than an error: it is
    /// diagnostics, not the authority.
    #[test]
    fn corrupt_contents_are_treated_as_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.lock");
        std::fs::write(&path, "not json").unwrap();
        assert!(ServerLock::last_info(&path).is_none());
        assert!(ServerLock::holder(&path).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.lock");
        let Acquired::Lock(_lock) = ServerLock::acquire(&path, info(1)).unwrap() else {
            panic!("the lock was free");
        };
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode {mode:o}");
    }
}
