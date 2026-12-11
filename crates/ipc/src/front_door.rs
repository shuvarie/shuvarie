//! The front door: one local socket, many clients, length-delimited JSON.
//!
//! `interprocess` supplies the socket (a Unix domain socket, a named pipe on
//! Windows) and does no framing of its own, so the framing here is a `u32`
//! little-endian length followed by that many bytes of JSON. One [`Control`] per
//! frame, nothing else on the wire.
//!
//! The socket file is created with the process umask and then tightened to `0600`;
//! the directory it lives in is asserted `0700` by
//! [`shuvarie_config::ensure_private_dir`]. On Unix the peer's effective uid is
//! compared to ours before the first frame is read — the directory is the real
//! boundary, and this is the cheap check that makes a misconfigured directory
//! fail loudly instead of quietly serving another user.

use std::path::Path;

use interprocess::local_socket::tokio::{Listener, Stream};
use interprocess::local_socket::traits::tokio::Stream as _;
use interprocess::local_socket::{ListenerOptions, ToFsName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::control::Control;
use crate::error::{IpcError, Result};
use crate::paths;

/// The largest frame the control plane accepts. The control plane carries
/// catalogue replies, so this is generous; a longer frame is a bug or an attack,
/// and either way it must not be a `Vec::with_capacity`.
pub const MAX_FRAME: u32 = 8 * 1024 * 1024;

/// Writes one control message, length-prefixed.
pub async fn write_control<W>(writer: &mut W, control: &Control) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let body = serde_json::to_vec(control)?;
    let len = u32::try_from(body.len()).map_err(|_| {
        IpcError::Protocol(format!(
            "control frame of {} bytes exceeds u32 framing",
            body.len()
        ))
    })?;
    if len > MAX_FRAME {
        return Err(IpcError::Protocol(format!(
            "control frame of {len} bytes exceeds the {MAX_FRAME}-byte cap"
        )));
    }
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads one control message. `Ok(None)` is a clean end of stream — the client
/// disconnected between frames, which is normal and not an error.
pub async fn read_control<R>(reader: &mut R) -> Result<Option<Control>>
where
    R: AsyncRead + Unpin,
{
    let mut len = [0u8; 4];
    match reader.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(IpcError::Io(e)),
    }
    let len = u32::from_le_bytes(len);
    if len == 0 {
        return Ok(None);
    }
    if len > MAX_FRAME {
        return Err(IpcError::Protocol(format!(
            "control frame of {len} bytes exceeds the {MAX_FRAME}-byte cap"
        )));
    }
    let mut body = vec![0u8; len as usize];
    reader.read_exact(&mut body).await?;
    Ok(Some(serde_json::from_slice(&body)?))
}

/// Binds the front door, replacing a socket file left by a daemon that is gone.
///
/// Only call this while holding the lock: that is what makes "unlink the stale
/// socket" safe. Two clients both unlinking and both spawning is the classic bug
/// the lock exists to prevent.
pub async fn listen() -> Result<Listener> {
    let path = paths::socket_path()?;
    remove_stale(&path)?;
    bind(&path).await
}

/// Binds a specific path. Split out from [`listen`] so tests can use their own.
pub async fn bind(path: &Path) -> Result<Listener> {
    let name = path
        .to_fs_name::<interprocess::local_socket::GenericFilePath>()
        .map_err(|e| IpcError::Protocol(format!("socket name {}: {e}", path.display())))?;
    let listener = ListenerOptions::new()
        .name(name)
        // We remove the file ourselves while holding the lock, so the listener does
        // not need to reclaim the name on drop — and must not, because a second
        // daemon would then delete the first one's socket.
        .reclaim_name(false)
        .create_tokio()?;
    restrict_socket(path)?;
    Ok(listener)
}

/// Connects to the front door. A refused connection is reported as
/// [`IpcError::Starting`] rather than as a raw IO error, because the caller's next
/// question is always "is a daemon starting or is it gone?", and that is what the
/// lock answers.
pub async fn connect() -> Result<Stream> {
    connect_to(&paths::socket_path()?).await
}

/// [`connect`] against a specific path.
pub async fn connect_to(path: &Path) -> Result<Stream> {
    if !path.exists() {
        return Err(IpcError::NoServer);
    }
    let name = path
        .to_fs_name::<interprocess::local_socket::GenericFilePath>()
        .map_err(|e| IpcError::Protocol(format!("socket name {}: {e}", path.display())))?;
    match Stream::connect(name).await {
        Ok(stream) => Ok(stream),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Err(IpcError::Starting),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(IpcError::NoServer),
        Err(e) => Err(IpcError::Io(e)),
    }
}

/// Removes a socket file left behind by a daemon that is no longer running.
///
/// Refuses to touch anything that is not an existing socket: a regular file at
/// `server.sock` means someone else owns that path, and deleting it would be
/// worse than failing.
pub fn remove_stale(path: &Path) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !is_socket(&meta) {
        return Err(IpcError::Protocol(format!(
            "{} exists and is not a socket; refusing to remove it",
            path.display()
        )));
    }
    std::fs::remove_file(path)?;
    Ok(())
}

#[cfg(unix)]
fn is_socket(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    meta.file_type().is_socket()
}

#[cfg(not(unix))]
fn is_socket(_meta: &std::fs::Metadata) -> bool {
    // A named pipe is not a file; `remove_file` is how it is cleaned up, and the
    // name being present at all means a previous bind did not clean up.
    true
}

/// The socket is created with the process umask, which is commonly `0022`; tighten
/// it to `0600` so only this user can connect even inside a shared runtime dir.
#[cfg(unix)]
fn restrict_socket(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_socket(_path: &Path) -> Result<()> {
    Ok(())
}

/// Whether the connecting peer is this user.
///
/// The runtime directory's `0700` mode is the real access control; this is the
/// check that makes a misconfigured directory a loud failure rather than a quiet
/// privilege crossing. A peer the platform cannot describe is accepted, because
/// then the directory has to stand alone and refusing would break platforms that
/// simply do not report credentials.
///
/// # Safety
///
/// None: it reads a socket option.
pub fn peer_is_self(stream: &Stream) -> Result<bool> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::traits::StreamCommon as _;
        let Ok(creds) = stream.peer_creds() else {
            return Ok(true);
        };
        let Ok(peer) = creds.euid().ok_or(()) else {
            return Ok(true);
        };
        let ours = unsafe { libc::geteuid() };
        Ok(peer == ours)
    }
    #[cfg(not(unix))]
    {
        let _ = stream;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_report_clean_eof() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let controls = [
            Control::Status,
            Control::Detach {
                channel: uuid::Uuid::from_u128(5),
            },
            Control::Error {
                message: "ünïcode ✓".into(),
            },
        ];
        for control in &controls {
            write_control(&mut client, control).await.unwrap();
        }
        for expected in &controls {
            let got = read_control(&mut server).await.unwrap().unwrap();
            assert_eq!(&got, expected);
        }
        drop(client);
        assert!(read_control(&mut server).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_partial_frame_is_an_error_not_a_short_read() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        // Claim 100 bytes, send 3: the reader must not accept a truncated frame.
        client.write_all(&100u32.to_le_bytes()).await.unwrap();
        client.write_all(b"{}\n").await.unwrap();
        drop(client);
        assert!(read_control(&mut server).await.is_err());
    }

    /// A frame larger than the cap is refused before allocating, on both sides.
    #[tokio::test]
    async fn an_oversized_frame_is_refused() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        client
            .write_all(&(MAX_FRAME + 1).to_le_bytes())
            .await
            .unwrap();
        let error = read_control(&mut server).await.unwrap_err().to_string();
        assert!(error.contains("exceeds"), "{error}");
    }

    /// End to end over a real socket file: bind, connect, exchange, and check the
    /// file is `0600` and removed cleanly.
    #[tokio::test]
    async fn a_real_socket_carries_a_control_exchange() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let listener = bind(&path).await.unwrap();
        assert!(path.exists(), "bind creates the socket file");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the socket must be private, mode {mode:o}");
        }

        let accept = tokio::spawn(async move {
            use interprocess::local_socket::traits::tokio::Listener as _;
            let mut stream = listener.accept().await.unwrap();
            let request = read_control(&mut stream).await.unwrap().unwrap();
            assert!(matches!(request, Control::Status));
            write_control(&mut stream, &Control::Ok).await.unwrap();
        });

        let mut stream = connect_to(&path).await.unwrap();
        write_control(&mut stream, &Control::Status).await.unwrap();
        assert_eq!(
            read_control(&mut stream).await.unwrap().unwrap(),
            Control::Ok
        );
        accept.await.unwrap();

        remove_stale(&path).unwrap();
        assert!(!path.exists());
        assert!(matches!(connect_to(&path).await, Err(IpcError::NoServer)));
    }

    /// The peer check accepts this user's own connection.
    ///
    /// A refusal cannot be exercised without a second uid, so the test pins the *accepting*
    /// half — which is the half that must not misfire, since a false negative here would
    /// refuse every client on a platform whose credentials look different from ours.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_connection_from_this_user_passes_the_peer_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let listener = bind(&path).await.unwrap();
        let peer = tokio::spawn(async move {
            use interprocess::local_socket::traits::tokio::Listener as _;
            let stream = listener.accept().await.unwrap();
            peer_is_self(&stream)
        });
        let stream = connect_to(&path).await.unwrap();
        assert!(
            peer.await.unwrap().unwrap(),
            "we are this user, so the check must pass"
        );
        drop(stream);
    }

    /// A peer the platform cannot describe is accepted, because then the `0700` directory is
    /// the only boundary and refusing would break platforms that report no credentials.
    ///
    /// Exercised through the documented contract rather than a real nameless peer: `Ok(true)`
    /// is what the `else` arms of [`peer_is_self`] return, and this is the assertion that the
    /// function has no path returning `Err` for an ordinary stream.
    #[tokio::test]
    async fn the_peer_check_never_errors_for_an_ordinary_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let listener = bind(&path).await.unwrap();
        let peer = tokio::spawn(async move {
            use interprocess::local_socket::traits::tokio::Listener as _;
            let stream = listener.accept().await.unwrap();
            peer_is_self(&stream).is_ok()
        });
        let stream = connect_to(&path).await.unwrap();
        assert!(peer.await.unwrap(), "the check reports, never fails");
        drop(stream);
    }

    /// Unlinking is only for sockets: a regular file at that path is somebody
    /// else's and must survive the attempt.
    #[tokio::test]
    async fn removing_a_stale_path_refuses_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        std::fs::write(&path, "not a socket").unwrap();
        #[cfg(unix)]
        {
            let error = remove_stale(&path).unwrap_err().to_string();
            assert!(error.contains("not a socket"), "{error}");
            assert!(path.exists());
        }
    }
}
