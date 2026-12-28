use serde_json::{Value, json};
use shuvarie_llm::{ShellStreams, Tool, ToolContext, ToolExecutionError, ToolOutput};

use std::path::Path;

use super::{DEFAULT_TIMEOUT_SECS, arg_value};
use crate::passphrase::{MAX_PASSPHRASE_ATTEMPTS, PassphraseGate};
use crate::permissions::{Access, OutputInterrupt};
use crate::shell::Shell;

const MAX_COMMAND_OUTPUT: usize = 16 * 1024;
const SHELL_CAPTURE_BYTES: usize = 64 * 1024;
const SHELL_RAW_CAPTURE_BYTES: usize = 1024 * 1024;
const SHELL_STREAM_TAIL_CHARS: usize = 2048;
const SHELL_STREAM_INTERVAL_MS: u64 = 100;

#[derive(Debug, Clone)]
pub struct ShellChunk {
    /// The subagent spawn the command ran under (`None` for the main agent):
    /// the spawn's `ShellOutputTx` tag, so a chunk resolves to its own spawn.
    pub parent: Option<String>,
    /// The provider call id of the `run_shell` call that produced this chunk:
    /// with several concurrent `run_shell` calls of one agent, this is what
    /// keeps each chunk on its own call's block. `None` for a call outside
    /// rig's dispatch (a codemode script's nested shell, or a direct call) —
    /// such a call has no block of its own and its chunk belongs to none.
    pub call_id: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// Bounded channel sender carrying live `run_shell` output to the core task.
/// Each clone is tagged with the owning subagent spawn so the TUI can attach
/// the streamed output to the right tool activity entry. Tail mode (the tool
/// path) streams and returns trimmed display caps; raw mode (bash mode's
/// display popup) keeps the full untrimmed capture.
#[derive(Clone)]
pub struct ShellOutputTx {
    tx: tokio::sync::mpsc::Sender<ShellChunk>,
    parent: Option<String>,
    call_id: Option<String>,
    raw: bool,
}

impl ShellOutputTx {
    pub fn new(tx: tokio::sync::mpsc::Sender<ShellChunk>) -> Self {
        Self {
            tx,
            parent: None,
            call_id: None,
            raw: false,
        }
    }

    pub fn full(tx: tokio::sync::mpsc::Sender<ShellChunk>) -> Self {
        Self {
            tx,
            parent: None,
            call_id: None,
            raw: true,
        }
    }

    /// The same sender tagged with the subagent spawn the command runs under.
    pub fn tagged(&self, parent: &str) -> Self {
        Self {
            tx: self.tx.clone(),
            parent: Some(parent.to_string()),
            call_id: self.call_id.clone(),
            raw: self.raw,
        }
    }

    /// The same sender bound to the call `ctx` serves: every chunk carries the
    /// call's provider id so concurrent shells of one agent each stream into
    /// their own block. A call outside rig's dispatch carries no id and its
    /// chunks stay unidentified rather than guessing a sibling block.
    pub fn for_call(&self, ctx: &ToolContext) -> Self {
        Self {
            tx: self.tx.clone(),
            parent: self.parent.clone(),
            call_id: ctx
                .get::<shuvarie_llm::CallId>()
                .ok()
                .flatten()
                .map(|id| id.to_string()),
            raw: self.raw,
        }
    }

    fn capture_bytes(&self) -> usize {
        if self.raw {
            SHELL_RAW_CAPTURE_BYTES
        } else {
            SHELL_CAPTURE_BYTES
        }
    }

    async fn send_streams(&self, stdout: &[u8], stderr: &[u8]) {
        let _ = self
            .tx
            .send(ShellChunk {
                parent: self.parent.clone(),
                call_id: self.call_id.clone(),
                stdout: self.stream_text(stdout),
                stderr: self.stream_text(stderr),
            })
            .await;
    }

    fn stream_text(&self, bytes: &[u8]) -> String {
        if self.raw {
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            stream_tail(bytes)
        }
    }

    fn display(&self, bytes: &[u8]) -> String {
        if self.raw {
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            display_stream(bytes)
        }
    }
}

fn stream_tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .rev()
        .take(SHELL_STREAM_TAIL_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn display_stream(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim()
        .chars()
        .take(MAX_COMMAND_OUTPUT)
        .collect()
}

/// One finished shell run: the exit status, whether the run hit its timeout,
/// and the captured streams. In tail mode `out`/`err` are trimmed and
/// display-capped; in raw mode they carry the full capture verbatim.
/// `captured` is the trimmed capture used for tool error messages.
pub(crate) struct ShellRun {
    pub status: std::process::ExitStatus,
    pub timed_out: bool,
    /// Set when a `deny` permission rule matched the captured output and the
    /// command was killed.
    pub interrupted: Option<String>,
    pub out: String,
    pub err: String,
    pub captured: String,
}

/// Spawns `command` through `shell` in `cwd`, streaming live output through
/// `shell_tx` as it arrives (the stream tail in tail mode, the full capture in
/// raw mode). `timeout_secs: None` runs unbounded; a timeout kills the process
/// group and reports the partial capture. When `passphrase` is present and
/// gpg rejects the supplied passphrase, the command is re-run with a fresh
/// prompt, up to [`MAX_PASSPHRASE_ATTEMPTS`] attempts.
pub(crate) async fn run_shell_command(
    shell: &Shell,
    command: &str,
    cwd: &Path,
    timeout_secs: Option<u64>,
    shell_tx: &ShellOutputTx,
    interrupt: Option<&OutputInterrupt>,
    passphrase: Option<&PassphraseGate>,
) -> Result<ShellRun, String> {
    let mut attempt = 1;
    loop {
        // Loopback pinentry never re-prompts after a wrong passphrase: gpg
        // exits instead. Tag the prompts with the attempt number and re-run
        // the command while the passphrase keeps getting rejected.
        let gate = passphrase.map(|gate| gate.for_attempt(attempt, MAX_PASSPHRASE_ATTEMPTS));
        let run = run_shell_command_once(
            shell,
            command,
            cwd,
            timeout_secs,
            shell_tx,
            interrupt,
            gate.as_ref(),
        )
        .await?;
        let answered = gate.as_ref().is_some_and(|gate| gate.answers() > 0);
        if attempt >= MAX_PASSPHRASE_ATTEMPTS || !answered || !passphrase_rejected(&run) {
            return Ok(run);
        }
        attempt += 1;
    }
}

/// Whether a finished run failed because gpg rejected the passphrase it was
/// given. Under loopback pinentry a wrong passphrase makes gpg exit with a
/// `Bad passphrase` (secret keys) or `Bad session key` (symmetric) message
/// rather than prompting again, so the runner re-runs the command.
fn passphrase_rejected(run: &ShellRun) -> bool {
    if run.status.success() || run.timed_out || run.interrupted.is_some() {
        return false;
    }
    let captured = run.captured.to_lowercase();
    captured.contains("bad passphrase") || captured.contains("bad session key")
}

/// One attempt of [`run_shell_command`]: spawns the child, streams its output,
/// and enforces the timeout and output interrupt.
async fn run_shell_command_once(
    shell: &Shell,
    command: &str,
    cwd: &Path,
    timeout_secs: Option<u64>,
    shell_tx: &ShellOutputTx,
    interrupt: Option<&OutputInterrupt>,
    passphrase: Option<&PassphraseGate>,
) -> Result<ShellRun, String> {
    let mut builder = tokio::process::Command::new(&shell.path);
    shell.apply(&mut builder, command);
    builder
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null());
    let (mut child, loopback_task) =
        spawn_child(&mut builder, passphrase, command).map_err(|e| format!("spawn shell: {e}"))?;
    let _loopback_guard = loopback_task.map(TaskGuard);
    let pgid = child.id();
    let mut guard = KillGuard(pgid);

    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<(bool, Vec<u8>)>(64);
    let mut readers = Vec::new();
    if let Some(pipe) = child.stdout.take() {
        readers.push(spawn_pipe_reader(pipe, chunk_tx.clone(), false));
    }
    if let Some(pipe) = child.stderr.take() {
        readers.push(spawn_pipe_reader(pipe, chunk_tx.clone(), true));
    }
    drop(chunk_tx);

    let mut captured: Vec<u8> = Vec::new();
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let capture_bytes = shell_tx.capture_bytes();
    let mut last_emit =
        std::time::Instant::now() - std::time::Duration::from_millis(SHELL_STREAM_INTERVAL_MS);
    let interval = std::time::Duration::from_millis(SHELL_STREAM_INTERVAL_MS);
    let deadline =
        timeout_secs.map(|secs| tokio::time::Instant::now() + std::time::Duration::from_secs(secs));
    let status = loop {
        tokio::select! {
            maybe_chunk = chunk_rx.recv() => {
                match maybe_chunk {
                    Some((is_stderr, chunk)) => {
                        captured.extend_from_slice(&chunk);
                        cap_buffer(&mut captured, SHELL_CAPTURE_BYTES);
                        if is_stderr {
                            err.extend_from_slice(&chunk);
                            cap_buffer(&mut err, capture_bytes);
                        } else {
                            out.extend_from_slice(&chunk);
                            cap_buffer(&mut out, capture_bytes);
                        }
                        if let Some(reason) = interrupt
                            .and_then(|watch| watch.check(&String::from_utf8_lossy(&captured)))
                        {
                            if let Some(pgid) = pgid {
                                kill_process_group(pgid);
                            }
                            let _ = child.kill().await;
                            let status =
                                child.wait().await.map_err(|e| format!("wait shell: {e}"))?;
                            shell_tx.send_streams(&out, &err).await;
                            guard.disarm();
                            return Ok(ShellRun {
                                status,
                                timed_out: false,
                                interrupted: Some(reason),
                                out: shell_tx.display(&out),
                                err: shell_tx.display(&err),
                                captured: String::from_utf8_lossy(&captured).trim().to_string(),
                            });
                        }
                        if last_emit.elapsed() >= interval {
                            last_emit = std::time::Instant::now();
                            shell_tx.send_streams(&out, &err).await;
                        }
                    }
                    None => {
                        let status = child
                            .wait()
                            .await
                            .map_err(|e| format!("wait shell: {e}"))?;
                        break status;
                    }
                }
            }
            status = child.wait() => {
                // Drain remaining output so it is not lost with the pipes.
                while let Some((is_stderr, chunk)) = chunk_rx.recv().await {
                    captured.extend_from_slice(&chunk);
                    cap_buffer(&mut captured, SHELL_CAPTURE_BYTES);
                    if is_stderr {
                        err.extend_from_slice(&chunk);
                        cap_buffer(&mut err, capture_bytes);
                    } else {
                        out.extend_from_slice(&chunk);
                        cap_buffer(&mut out, capture_bytes);
                    }
                }
                let status = status.map_err(|e| format!("wait shell: {e}"))?;
                break status;
            }
            // An absolute deadline, so recreating the sleep each loop keeps
            // the same fire time; `pending` never resolves when unbounded.
            _ = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(pgid) = pgid {
                    kill_process_group(pgid);
                }
                let _ = child.kill().await;
                let status = child.wait().await.map_err(|e| format!("wait shell: {e}"))?;
                shell_tx.send_streams(&out, &err).await;
                guard.disarm();
                return Ok(ShellRun {
                    status,
                    timed_out: true,
                    interrupted: None,
                    out: shell_tx.display(&out),
                    err: shell_tx.display(&err),
                    captured: String::from_utf8_lossy(&captured).trim().to_string(),
                });
            }
        }
    };

    // The interval gate above may never have fired after the process's last
    // output (a short command can finish between ticks): always surface the
    // final capture, so a raw-mode consumer sees the whole buffer and a
    // tail-mode one is not left showing a stale prefix.
    shell_tx.send_streams(&out, &err).await;
    for reader in readers {
        let _ = reader.await;
    }
    guard.disarm();

    Ok(ShellRun {
        status,
        timed_out: false,
        interrupted: None,
        out: shell_tx.display(&out),
        err: shell_tx.display(&err),
        captured: String::from_utf8_lossy(&captured).trim().to_string(),
    })
}

/// Aborts a side task when the shell run ends (or is cancelled), so the
/// controlling-terminal driver cannot outlive its command.
struct TaskGuard(tokio::task::JoinHandle<()>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Spawns the shell process. When a passphrase gate is present, the child gets
/// its own pseudo-terminal as controlling terminal (`/dev/tty`) and the driver
/// task watches it for a GPG loopback passphrase prompt. Without a gate (or on
/// platforms without a Unix pseudo-terminal) the child is spawned as before.
fn spawn_child(
    builder: &mut tokio::process::Command,
    passphrase: Option<&PassphraseGate>,
    command: &str,
) -> std::io::Result<(tokio::process::Child, Option<tokio::task::JoinHandle<()>>)> {
    #[cfg(unix)]
    if let Some(gate) = passphrase
        && let Some(spawned) = spawn_with_loopback_tty(builder, gate.clone(), command)?
    {
        return Ok(spawned);
    }
    #[cfg(not(unix))]
    let _ = (passphrase, command);
    #[cfg(unix)]
    builder.process_group(0);
    Ok((builder.spawn()?, None))
}

/// Allocates a pseudo-terminal and makes its slave the child's controlling
/// terminal, so a GPG loopback prompt lands in `run_loopback_tty` instead of
/// the TUI's own terminal. `Ok(None)` when the pseudo-terminal could not be
/// allocated; the caller then falls back to a plain spawn.
#[cfg(unix)]
fn spawn_with_loopback_tty(
    builder: &mut tokio::process::Command,
    gate: PassphraseGate,
    command: &str,
) -> std::io::Result<Option<(tokio::process::Child, Option<tokio::task::JoinHandle<()>>)>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut master_fd = 0;
    let mut slave_fd = 0;
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Ok(None);
    }
    // Own the descriptors so every error path closes them.
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    // The master must not leak into the child. The slave stays open in the
    // child (as an extra descriptor) so the tty does not hang up when the
    // shell is between programs; the parent's copy is dropped after spawn.
    unsafe {
        libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    // Never echo what is typed into the terminal: the passphrase travels over
    // the pty and must not come back on the master side.
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut termios) } == 0 {
        termios.c_lflag &= !(libc::ECHO | libc::ECHOE | libc::ECHOK | libc::ECHONL);
        unsafe {
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios);
        }
    }
    let slave_raw = slave.as_raw_fd();
    unsafe {
        builder.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // `ioctl`'s request argument is `c_ulong` on the BSDs, `c_int` on
            // musl/Android and `Ioctl` (`c_ulong`) on glibc, while
            // `TIOCSCTTY`'s own type does not always match (`c_uint` on Apple).
            // Cast to whatever this platform's `ioctl` expects instead of
            // naming a concrete type.
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = builder.spawn()?;
    drop(slave);
    let tty = tokio::fs::File::from_std(std::fs::File::from(master));
    let task = tokio::spawn(run_loopback_tty(tty, gate, command.to_string()));
    Ok(Some((child, Some(task))))
}

/// Reads the child's controlling terminal and answers GPG's loopback
/// passphrase prompt through the gate. Everything else written to the
/// terminal is discarded: the command's own output travels on the piped
/// stdout/stderr.
#[cfg(unix)]
async fn run_loopback_tty(mut tty: tokio::fs::File, gate: PassphraseGate, command: String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = match tty.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&buf[..n]);
        if pending.len() > 4096 {
            let drop_to = pending.len() - 4096;
            pending.drain(..drop_to);
        }
        let Some(prompt) = take_passphrase_prompt(&mut pending) else {
            continue;
        };
        match gate.ask(prompt, command.clone()).await {
            Ok(Some(passphrase)) => {
                let mut bytes = passphrase.into_bytes();
                bytes.push(b'\n');
                let _ = tty.write_all(&bytes).await;
                let _ = tty.flush().await;
                bytes.fill(0);
                pending.clear();
            }
            Ok(None) => {
                // Ctrl-C through the line discipline signals the foreground
                // process group, so gpg aborts the prompt.
                let _ = tty.write_all(&[0x03]).await;
                let _ = tty.flush().await;
                pending.clear();
            }
            // The gate closed (turn torn down): interrupt and stop watching.
            Err(_) => {
                let _ = tty.write_all(&[0x03]).await;
                let _ = tty.flush().await;
                break;
            }
        }
    }
}

/// Extracts a complete GPG passphrase prompt from the tail of the terminal
/// output and consumes it. GPG prints e.g. `Enter passphrase: ` without a
/// trailing newline and then waits for a line on the terminal.
#[cfg(unix)]
fn take_passphrase_prompt(pending: &mut Vec<u8>) -> Option<String> {
    let prompt = {
        let text = String::from_utf8_lossy(pending);
        let line = text
            .split(['\n', '\r'])
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())?;
        if !line.ends_with(':') || !line.to_lowercase().contains("passphrase") {
            return None;
        }
        line.to_string()
    };
    pending.clear();
    Some(prompt)
}

#[cfg(unix)]
pub(crate) fn kill_process_group(pid: u32) {
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_process_group(_pid: u32) {}

/// Kills the process's group if the tool future is cancelled mid-run (turn
/// abort / stream cancel), so the child cannot outlive the request. Shared by
/// `run_shell` and the configured stdio tools.
pub(crate) struct KillGuard(Option<u32>);

impl KillGuard {
    pub(crate) fn new(pid: Option<u32>) -> Self {
        Self(pid)
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_process_group(pid);
        }
    }
}

pub(crate) struct RunShell {
    shell_tx: ShellOutputTx,
    shell: Shell,
    access: Access,
    passphrase: Option<PassphraseGate>,
}

impl RunShell {
    pub(crate) fn new(
        shell_tx: ShellOutputTx,
        shell: Shell,
        access: Access,
        passphrase: Option<PassphraseGate>,
    ) -> Self {
        Self {
            shell_tx,
            shell,
            access,
            passphrase,
        }
    }
}

impl Tool for RunShell {
    const NAME: &'static str = "run_shell";

    type Args = Value;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        format!(
            "Run a shell command line in the workspace, executed through the resolved shell (`{}`). Pipes, redirects, and shell operators work naturally. Output streams live to the user while the command runs. Captured stdout and stderr (combined) are returned, capped at 16 KB. The command and its children are killed when it exceeds the timeout; if the command is expected to take longer and is not waiting for interactive input, retry with a larger timeout_secs value. The working directory can be set with `cwd`. Commands are permission-gated: a denied command interrupts the turn, whether denied upfront by the command text or killed mid-run because its output tripped a deny rule.",
            self.shell.invocation()
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command line to run" },
                "cwd": { "type": "string", "description": "Working directory, relative to the workspace root. Defaults to the workspace root. Use this instead of 'cd' commands" },
                "timeout_secs": { "type": "integer", "minimum": 1, "description": "Timeout in seconds (default 30). The command and its children are killed when it expires" }
            },
            "required": ["command"]
        })
    }

    async fn call(
        &self,
        ctx: &mut ToolContext,
        args: Value,
    ) -> Result<ToolOutput, ToolExecutionError> {
        // Bind the stream sender to this call before spawning the command:
        // concurrent shells of one agent share one channel, so the call id is
        // what keeps each chunk from leaking into a sibling's block.
        let shell_tx = self.shell_tx.for_call(ctx);
        let result: Result<ToolOutput, String> = async move {
            let access = self.access.clone();
            let command = arg_value(&args, "command")?;
            let cwd = args.get("cwd").and_then(Value::as_str);
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TIMEOUT_SECS);
            let cwd_abs = match cwd {
                Some(c) => {
                    let resolved = access
                        .workspace_root()
                        .join(c)
                        .canonicalize()
                        .map_err(|e| format!("cwd '{c}': {e}"))?;
                    if !resolved.is_dir() {
                        return Err(format!("cwd '{c}' is not a directory"));
                    }
                    resolved
                }
                None => access.workspace_root().to_path_buf(),
            };
            access.authorize_shell(&command).await?;
            let interrupt = access.output_interrupt();
            let run = run_shell_command(
                &self.shell,
                &command,
                &cwd_abs,
                Some(timeout_secs),
                &shell_tx,
                interrupt.as_ref(),
                self.passphrase.as_ref(),
            )
            .await?;

            if let Some(reason) = &run.interrupted {
                access.trigger_cut();
                let _ = ctx.insert_result(ShellStreams {
                    stdout: format!("interrupted: {reason}\n{}", run.out),
                    stderr: run.err,
                });
                return Err(format!(
                    "shell command was killed: {reason}\n{}",
                    run.captured
                ));
            }

            if run.timed_out {
                let mut message = format!(
                    "shell command timed out after {timeout_secs}s (killed)"
                );
                if !run.captured.is_empty() {
                    message.push_str(&format!("\n{}", run.captured));
                }
                message.push_str(&format!(
                    "\n\n<shell_metadata>\nshell tool terminated the command after exceeding the {timeout_secs}s timeout. If this command is expected to take longer and is not waiting for interactive input, retry with a larger timeout_secs value.\n</shell_metadata>"
                ));
                let _ = ctx.insert_result(ShellStreams {
                    stdout: format!("timeout {timeout_secs}s:\n{}", run.out),
                    stderr: run.err,
                });
                return Err(message);
            }

            let status = run.status;
            let status_line = match status.code() {
                Some(code) => format!("exit {code}:"),
                None => format!("exit {status}:"),
            };
            let _ = ctx.insert_result(ShellStreams {
                stdout: format!("{status_line}\n{}", run.out),
                stderr: run.err,
            });
            if !status.success() {
                return Err(format!(
                    "shell exited with {status}:\n{}",
                    run.captured.chars().take(MAX_COMMAND_OUTPUT).collect::<String>()
                ));
            }
            if run.captured.is_empty() {
                Ok(ToolOutput::text(format!(
                    "shell exited with {status} (no output)"
                )))
            } else {
                Ok(ToolOutput::text(format!(
                    "{status_line}\n{}",
                    run.captured.chars().take(MAX_COMMAND_OUTPUT).collect::<String>()
                )))
            }
        }
        .await;
        result.map_err(ToolExecutionError::other)
    }
}

fn spawn_pipe_reader<R>(
    mut pipe: R,
    tx: tokio::sync::mpsc::Sender<(bool, Vec<u8>)>,
    is_stderr: bool,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send((is_stderr, buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

fn cap_buffer(buf: &mut Vec<u8>, cap: usize) {
    if buf.len() > cap {
        let drop = buf.len() - cap;
        buf.drain(..drop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{new_ctx, tempdir};
    use tempfile::TempDir;

    fn run_shell_tool() -> RunShell {
        RunShell::new(
            ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            crate::shell::resolve(None).shell,
            crate::test_util::access(),
            None,
        )
    }

    #[test]
    fn description_names_resolved_shell() {
        let description = run_shell_tool().description();
        assert!(
            description.contains(&crate::shell::resolve(None).shell.invocation()),
            "{description}"
        );
    }

    #[tokio::test]
    async fn run_shell_success_and_timeout() {
        let (dir, _guard) = tempdir();
        let out = run_shell_tool()
            .call(&mut new_ctx(), json!({ "command": "echo hello" }))
            .await
            .unwrap();
        assert!(out.as_text().unwrap().contains("hello"));
        let err = run_shell_tool()
            .call(
                &mut new_ctx(),
                json!({ "command": "sleep 5", "timeout_secs": 1 }),
            )
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("timed out"), "{}", message);
        assert!(
            message.contains("retry with a larger timeout_secs"),
            "{}",
            message
        );
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_timeout_returns_partial_output() {
        let (dir, _guard) = tempdir();
        let err = run_shell_tool()
            .call(
                &mut new_ctx(),
                json!({ "command": "echo partial-first; sleep 5", "timeout_secs": 1 }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("partial-first"), "{}", err);
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_timeout_kills_children() {
        use std::process::Command as StdCommand;
        let (dir, _guard) = tempdir();
        let _ = run_shell_tool()
            .call(
                &mut new_ctx(),
                json!({ "command": "sleep 30 & sleep 30", "timeout_secs": 1 }),
            )
            .await;
        // Children may take a beat to die after the group kill; poll instead
        // of asserting after a fixed delay.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let out = StdCommand::new("pgrep")
                .arg("-f")
                .arg("[s]leep 30")
                .output()
                .expect("pgrep");
            let alive = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|pids| !pids.is_empty())
                .count();
            if alive == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sleep children survived the group kill: {alive}"
            );
        }
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_streams_output() {
        let (dir, _guard) = tempdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let tool = RunShell::new(
            ShellOutputTx::new(tx),
            crate::shell::resolve(None).shell,
            crate::test_util::access(),
            None,
        );
        let out = tool
            .call(
                &mut new_ctx(),
                json!({ "command": "echo streamed-line; sleep 0.4" }),
            )
            .await
            .unwrap();
        assert!(out.as_text().unwrap().contains("streamed-line"));
        let mut saw_stream = false;
        while let Ok(chunk) = rx.try_recv() {
            assert_eq!(chunk.parent, None);
            if chunk.stdout.contains("streamed-line") {
                saw_stream = true;
            }
        }
        assert!(saw_stream, "no streaming chunk carried the echoed line");
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_subagent_chunks_are_tagged() {
        let (dir, _guard) = tempdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let tool = RunShell::new(
            ShellOutputTx::new(tx).tagged("spawn-7"),
            crate::shell::resolve(None).shell,
            crate::test_util::access(),
            None,
        );
        tool.call(&mut new_ctx(), json!({ "command": "echo tagged" }))
            .await
            .unwrap();
        let mut tagged = false;
        while let Ok(chunk) = rx.try_recv() {
            if chunk.parent.as_deref() == Some("spawn-7") && chunk.stdout.contains("tagged") {
                tagged = true;
            }
        }
        assert!(tagged);
        drop(dir);
    }

    #[tokio::test]
    async fn concurrent_shells_with_the_same_command_keep_their_own_call_id() {
        // One agent runs the identical command twice at once: each call's
        // chunks carry that call's own provider id, so output cannot leak
        // between the two blocks.
        let (dir, _guard) = tempdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let tool = RunShell::new(
            ShellOutputTx::new(tx),
            crate::shell::resolve(None).shell,
            crate::test_util::access(),
            None,
        );
        let mut first = new_ctx();
        first
            .insert(shuvarie_llm::CallId::from_wire("call-1"))
            .unwrap();
        let mut second = new_ctx();
        second
            .insert(shuvarie_llm::CallId::from_wire("call-2"))
            .unwrap();
        let (a, b) = tokio::join!(
            tool.call(&mut first, json!({ "command": "echo same-line" })),
            tool.call(&mut second, json!({ "command": "echo same-line" })),
        );
        a.unwrap();
        b.unwrap();
        let mut ids = std::collections::BTreeSet::new();
        while let Ok(chunk) = rx.try_recv() {
            if chunk.stdout.contains("same-line") {
                ids.extend(chunk.call_id);
            }
        }
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec!["call-1".to_string(), "call-2".to_string()],
            "each call's output carries only its own id"
        );
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_command_runs_unbounded_without_timeout() {
        let (dir, _guard) = tempdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let shell = crate::shell::resolve(None).shell;
        let run = run_shell_command(
            &shell,
            "echo unbounded; sleep 1.5",
            dir.path(),
            None,
            &ShellOutputTx::new(tx),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!run.timed_out);
        assert!(run.status.success());
        assert_eq!(run.status.code(), Some(0));
        assert!(run.out.contains("unbounded"), "{}", run.out);
        let mut saw_stream = false;
        while let Ok(chunk) = rx.try_recv() {
            if chunk.stdout.contains("unbounded") {
                saw_stream = true;
            }
        }
        assert!(saw_stream, "unbounded runs still stream live tails");
        drop(dir);
    }

    #[tokio::test]
    async fn raw_capture_returns_the_full_untrimmed_output() {
        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let run = run_shell_command(
            &shell,
            "printf '  keep  \\n\\nlines  '",
            dir.path(),
            None,
            &ShellOutputTx::full(tokio::sync::mpsc::channel(64).0),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(run.out, "  keep  \n\nlines  ");
        drop(dir);
    }

    #[tokio::test]
    async fn tail_capture_trims_and_caps_display() {
        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let run = run_shell_command(
            &shell,
            "printf '  keep  \\n\\nlines  '",
            dir.path(),
            None,
            &ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(run.out, "keep  \n\nlines");
        drop(dir);
    }

    #[tokio::test]
    async fn raw_streams_carry_the_full_buffer() {
        let (dir, _guard) = tempdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let shell = crate::shell::resolve(None).shell;
        let _ = run_shell_command(
            &shell,
            "echo leading-marker; echo trailing-marker",
            dir.path(),
            None,
            &ShellOutputTx::full(tx),
            None,
            None,
        )
        .await;
        let mut full_chunk = false;
        while let Ok(chunk) = rx.try_recv() {
            if chunk.stdout.contains("leading-marker") && chunk.stdout.contains("trailing-marker") {
                full_chunk = true;
            }
        }
        assert!(full_chunk, "raw chunks carry the whole capture, not a tail");
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_command_reports_failure_status() {
        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let run = run_shell_command(
            &shell,
            "exit 7",
            dir.path(),
            None,
            &ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!run.status.success());
        assert_eq!(run.status.code(), Some(7));
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_validates_cwd() {
        let (dir, _guard) = tempdir();
        std::fs::write("not-a-dir", "").unwrap();
        let err = run_shell_tool()
            .call(
                &mut new_ctx(),
                json!({ "command": "true", "cwd": "not-a-dir" }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{}", err);
        let err = run_shell_tool()
            .call(
                &mut new_ctx(),
                json!({ "command": "true", "cwd": "missing-dir" }),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing-dir"), "{}", err);
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_allows_outside_workspace_cwd() {
        let (dir, _guard) = tempdir();
        let outside = TempDir::new().unwrap();
        let tool = run_shell_tool();
        let cwd = outside.path().to_string_lossy().into_owned();
        let out = tool
            .call(&mut new_ctx(), json!({ "command": "pwd", "cwd": cwd }))
            .await
            .unwrap();
        let text = out.as_text().unwrap();
        let tail = outside
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(text.contains(&tail), "{text}");
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_failure_returns_error() {
        let (dir, _guard) = tempdir();
        let err = run_shell_tool()
            .call(&mut new_ctx(), json!({ "command": "exit 3" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("3"));
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_supports_pipes() {
        let (dir, _guard) = tempdir();
        let out = run_shell_tool()
            .call(
                &mut new_ctx(),
                json!({ "command": "echo hello world | grep world" }),
            )
            .await
            .unwrap();
        assert!(
            out.as_text().unwrap().contains("world"),
            "{}",
            out.as_text().unwrap()
        );
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_denies_deny_rule() {
        let (dir, _guard) = tempdir();
        let access = crate::test_util::access_for_config(&shuvarie_config::PermissionsConfig {
            default: Some(shuvarie_config::Verb::Deny),
            shell: shuvarie_config::RuleSet::default(),
            ..shuvarie_config::PermissionsConfig::builtin()
        });
        let tool = RunShell::new(
            ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            crate::shell::resolve(None).shell,
            access,
            None,
        );
        let err = tool
            .call(&mut new_ctx(), json!({ "command": "echo hi" }))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("permission denied"), "{message}");
        assert!(
            message.contains("permissions default: deny-all"),
            "{message}"
        );
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_ask_allowed_and_denied_by_user() {
        let (dir, _guard) = tempdir();
        let (access, mut rx) =
            crate::test_util::access_with_answering_gate(&shuvarie_config::PermissionsConfig {
                default: Some(shuvarie_config::Verb::Ask),
                shell: shuvarie_config::RuleSet::default(),
                ..shuvarie_config::PermissionsConfig::builtin()
            });
        let tool = RunShell::new(
            ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            crate::shell::resolve(None).shell,
            access,
            None,
        );
        let ask = tokio::spawn(async move {
            tool.call(&mut new_ctx(), json!({ "command": "echo asked" }))
                .await
        });
        let request = rx.recv().await.unwrap();
        assert!(request.description.contains("Allow running this command?"));
        assert!(request.description.contains("echo asked"));
        request
            .respond
            .send(crate::permissions::PermissionAnswer::Allow)
            .unwrap();
        let out = ask.await.unwrap().unwrap();
        assert!(out.as_text().unwrap().contains("asked"));
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_ask_denied_by_user() {
        let (dir, _guard) = tempdir();
        let (access, mut rx) =
            crate::test_util::access_with_answering_gate(&shuvarie_config::PermissionsConfig {
                default: Some(shuvarie_config::Verb::Ask),
                shell: shuvarie_config::RuleSet::default(),
                ..shuvarie_config::PermissionsConfig::builtin()
            });
        let cut = access.turn_cut().clone();
        let tool = RunShell::new(
            ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            crate::shell::resolve(None).shell,
            access,
            None,
        );
        let ask = tokio::spawn(async move {
            tool.call(&mut new_ctx(), json!({ "command": "echo asked" }))
                .await
        });
        let request = rx.recv().await.unwrap();
        request
            .respond
            .send(crate::permissions::PermissionAnswer::Deny)
            .unwrap();
        let err = ask.await.unwrap().unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("permission denied by the user"),
            "{message}"
        );
        assert!(cut.is_set(), "a user rejection must flag the turn cut");
        drop(dir);
    }

    #[tokio::test]
    async fn run_shell_interrupts_on_output_match() {
        let (dir, _guard) = tempdir();
        let access = crate::test_util::access_for_config(&shuvarie_config::PermissionsConfig {
            default: Some(shuvarie_config::Verb::Allow),
            shell: shuvarie_config::RuleSet {
                default: Some(shuvarie_config::Verb::Allow),
                rules: vec![shuvarie_config::ShellRule {
                    verb: shuvarie_config::Verb::Deny,
                    pattern: "secret-output".to_string(),
                    kind: shuvarie_config::ShellPatternKind::Raw,
                }],
            },
            ..shuvarie_config::PermissionsConfig::builtin()
        });
        let cut = access.turn_cut().clone();
        let tool = RunShell::new(
            ShellOutputTx::new(tokio::sync::mpsc::channel(64).0),
            crate::shell::resolve(None).shell,
            access,
            None,
        );
        let started = std::time::Instant::now();
        let err = tool
            .call(
                &mut new_ctx(),
                json!({ "command": "printf 'secret-%s\\n' output; sleep 30", "timeout_secs": 30 }),
            )
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("killed") && message.contains("secret"),
            "{message}"
        );
        assert!(cut.is_set(), "output-match deny must flag the turn cut");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "interrupt must kill promptly"
        );
        drop(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_answers_a_loopback_passphrase_prompt() {
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        let command = "printf 'Enter passphrase: ' > /dev/tty; IFS= read -r p < /dev/tty; printf 'got:%s\\n' \"$p\"";
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let dir = dir.path().to_path_buf();
            async move {
                run_shell_command(
                    &shell,
                    command,
                    &dir,
                    Some(5),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the prompt should arrive")
            .expect("gate channel open");
        assert_eq!(request.prompt, "Enter passphrase:");
        assert_eq!(request.command, command);
        request.respond.send(Some("s3cret".into())).unwrap();
        let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("command should finish")
            .unwrap()
            .unwrap();
        assert!(run.status.success(), "{:?}", run.status);
        assert!(run.out.contains("got:s3cret"), "{}", run.out);
        drop(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_cancelling_a_passphrase_prompt_interrupts_the_command() {
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        let command = "printf 'Enter passphrase: ' > /dev/tty; IFS= read -r p < /dev/tty; printf 'got:%s\\n' \"$p\"";
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let dir = dir.path().to_path_buf();
            async move {
                run_shell_command(
                    &shell,
                    command,
                    &dir,
                    Some(5),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the prompt should arrive")
            .expect("gate channel open");
        request.respond.send(None).unwrap();
        let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("cancelling the prompt should end the command")
            .unwrap()
            .unwrap();
        assert!(!run.status.success(), "cancelled prompt interrupts gpg");
        assert!(!run.out.contains("got:"), "{}", run.out);
        drop(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_retries_a_rejected_passphrase() {
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        // Mirrors gpg's loopback behaviour: a wrong passphrase makes the
        // command exit with a `Bad passphrase` error instead of prompting
        // again.
        let command = "printf 'Enter passphrase: ' > /dev/tty; IFS= read -r p < /dev/tty; if [ \"$p\" = right ]; then printf 'signed\\n'; else printf 'gpg: signing failed: Bad passphrase\\n' >&2; exit 2; fi";
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let dir = dir.path().to_path_buf();
            async move {
                run_shell_command(
                    &shell,
                    command,
                    &dir,
                    Some(5),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        drop(gate);
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("first prompt")
            .expect("gate channel open");
        assert_eq!(
            (first.attempt, first.max_attempts),
            (1, MAX_PASSPHRASE_ATTEMPTS)
        );
        first.respond.send(Some("wrong".into())).unwrap();

        let second = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("retry prompt")
            .expect("gate channel open");
        assert_eq!(
            (second.attempt, second.max_attempts),
            (2, MAX_PASSPHRASE_ATTEMPTS)
        );
        assert_eq!(second.command, command);
        second.respond.send(Some("right".into())).unwrap();

        let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("command should finish")
            .unwrap()
            .unwrap();
        assert!(run.status.success(), "out={} err={}", run.out, run.err);
        assert!(run.out.contains("signed"), "{}", run.out);
        assert!(
            rx.recv().await.is_none(),
            "no prompt after the passphrase was accepted"
        );
        drop(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_stops_after_three_rejected_passphrases() {
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        let command = "printf 'Enter passphrase: ' > /dev/tty; IFS= read -r p < /dev/tty; printf 'gpg: signing failed: Bad passphrase\\n' >&2; exit 2";
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let dir = dir.path().to_path_buf();
            async move {
                run_shell_command(
                    &shell,
                    command,
                    &dir,
                    Some(5),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        drop(gate);
        for attempt in 1..=MAX_PASSPHRASE_ATTEMPTS {
            let request = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .unwrap_or_else(|_| panic!("prompt for attempt {attempt}"))
                .expect("gate channel open");
            assert_eq!(
                (request.attempt, request.max_attempts),
                (attempt, MAX_PASSPHRASE_ATTEMPTS)
            );
            request.respond.send(Some("wrong".into())).unwrap();
        }
        let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("command should give up")
            .unwrap()
            .unwrap();
        assert!(!run.status.success());
        assert!(run.captured.contains("Bad passphrase"), "{}", run.captured);
        assert!(rx.recv().await.is_none(), "no fourth attempt");
        drop(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_does_not_retry_an_unrelated_failure() {
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        let command = "printf 'Enter passphrase: ' > /dev/tty; IFS= read -r p < /dev/tty; printf 'gpg: decryption failed: No secret key\\n' >&2; exit 2";
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let dir = dir.path().to_path_buf();
            async move {
                run_shell_command(
                    &shell,
                    command,
                    &dir,
                    Some(5),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        drop(gate);
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the prompt should arrive")
            .expect("gate channel open");
        request.respond.send(Some("whatever".into())).unwrap();
        let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("command should finish")
            .unwrap()
            .unwrap();
        assert!(!run.status.success());
        assert!(rx.recv().await.is_none(), "the command is not re-run");
        drop(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_shell_cancelling_a_retry_stops_the_command() {
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        let command = "printf 'Enter passphrase: ' > /dev/tty; IFS= read -r p < /dev/tty; printf 'gpg: signing failed: Bad passphrase\\n' >&2; exit 2";
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let dir = dir.path().to_path_buf();
            async move {
                run_shell_command(
                    &shell,
                    command,
                    &dir,
                    Some(5),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        drop(gate);
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("first prompt")
            .expect("gate channel open");
        first.respond.send(Some("wrong".into())).unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("retry prompt")
            .expect("gate channel open");
        assert_eq!(second.attempt, 2);
        second.respond.send(None).unwrap();
        let run = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("cancelling the retry should end the command")
            .unwrap()
            .unwrap();
        assert!(!run.status.success());
        assert!(
            rx.recv().await.is_none(),
            "cancelling stops further retries"
        );
        drop(dir);
    }

    #[cfg(unix)]
    #[test]
    fn extracts_a_loopback_passphrase_prompt_and_ignores_other_tty_text() {
        let mut pending = b"Enter pass".to_vec();
        assert_eq!(take_passphrase_prompt(&mut pending), None);
        pending.extend_from_slice(b"phrase: ");
        assert_eq!(
            take_passphrase_prompt(&mut pending).as_deref(),
            Some("Enter passphrase:")
        );
        assert!(pending.is_empty());

        let mut other = b"gpg: no passphrase needed\n".to_vec();
        assert_eq!(take_passphrase_prompt(&mut other), None);

        let mut redrawn = b"gpg: info\r\nEnter passphrase: \r".to_vec();
        assert_eq!(
            take_passphrase_prompt(&mut redrawn).as_deref(),
            Some("Enter passphrase:")
        );
    }

    /// Manual smoke test of the GPG loopback passphrase path end to end: it
    /// needs a real `gpg` with an agent, generates a key, and signs a commit.
    /// Behind the `smoke` feature so a normal test run neither builds nor
    /// ignores it:
    ///
    /// ```sh
    /// cargo test -p shuvarie-core --features smoke -- manual_gpg_loopback
    /// ```
    #[cfg(all(unix, feature = "smoke"))]
    #[tokio::test]
    async fn manual_gpg_loopback_signed_commit_end_to_end() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command as StdCommand;
        use tokio::sync::mpsc;

        let (dir, _guard) = tempdir();
        let home = dir.path().join("gnupg");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(home.join("gpg.conf"), "pinentry-mode loopback\n").unwrap();
        std::fs::write(home.join("gpg-agent.conf"), "allow-loopback-pinentry\n").unwrap();
        let status = StdCommand::new("gpg")
            .args([
                "--homedir",
                home.to_str().unwrap(),
                "--batch",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                "testpass",
                "--quick-generate-key",
                "Shuvarie Test <test@example.com>",
                "ed25519",
                "sign",
                "never",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = StdCommand::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.signingkey", "test@example.com"]);
        git(&["config", "commit.gpgsign", "true"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git(&["add", "a.txt"]);

        let shell = crate::shell::resolve(None).shell;
        let (tx, mut rx) = mpsc::channel::<crate::passphrase::PassphraseRequest>(4);
        let gate = PassphraseGate::new(tx);
        let command = format!("GNUPGHOME={} git commit -m signed", home.display());
        let run = tokio::spawn({
            let shell = shell.clone();
            let gate = gate.clone();
            let repo = repo.clone();
            async move {
                run_shell_command(
                    &shell,
                    &command,
                    &repo,
                    Some(15),
                    &ShellOutputTx::new(mpsc::channel(64).0),
                    None,
                    Some(&gate),
                )
                .await
            }
        });
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("gpg prompt")
            .expect("gate open");
        assert!(
            first.prompt.to_lowercase().contains("passphrase"),
            "{}",
            first.prompt
        );
        assert_eq!(
            (first.attempt, first.max_attempts),
            (1, MAX_PASSPHRASE_ATTEMPTS)
        );
        first.respond.send(Some("wrongpass".into())).unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("gpg retry prompt")
            .expect("gate open");
        assert_eq!(
            (second.attempt, second.max_attempts),
            (2, MAX_PASSPHRASE_ATTEMPTS)
        );
        second.respond.send(Some("testpass".into())).unwrap();
        let run = tokio::time::timeout(std::time::Duration::from_secs(15), run)
            .await
            .expect("commit finish")
            .unwrap()
            .unwrap();
        let _ = StdCommand::new("gpgconf")
            .args(["--homedir", home.to_str().unwrap(), "--kill", "gpg-agent"])
            .status();
        assert!(run.status.success(), "out={} err={}", run.out, run.err);
        let log = StdCommand::new("git")
            .args(["log", "--show-signature", "-1"])
            .current_dir(&repo)
            .env("GNUPGHOME", &home)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&log.stdout);
        assert!(text.contains("Good signature"), "{text}");
        drop(dir);
    }
}
