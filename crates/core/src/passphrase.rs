//! Gate for GPG passphrase prompts raised by a child's controlling terminal.
//!
//! With GnuPG's loopback pinentry enabled (`pinentry-mode loopback` and
//! `allow-loopback-pinentry`), gpg asks for a passphrase itself instead of
//! launching a pinentry program: it prints a prompt (e.g. `Enter passphrase: `)
//! on `/dev/tty` and reads the answer from there. The shell tool gives each
//! child its own pseudo-terminal so that prompt stays out of the TUI's terminal;
//! the pseudo-terminal driver recognises it and pauses on this gate, which the
//! core task forwards to the TUI as [`crate::Event::PassphraseRequested`].
//! The user's answer comes back through [`crate::Command::PassphraseAnswer`].

use tokio::sync::{mpsc, oneshot};

/// A pending passphrase prompt: the prompt text gpg wrote, the shell command
/// that triggered it, and how the core task answers it (`None` = cancelled).
pub struct PassphraseRequest {
    pub prompt: String,
    pub command: String,
    pub respond: oneshot::Sender<Option<String>>,
}

/// The channel the shell runner pauses on while the user types a passphrase.
#[derive(Clone)]
pub struct PassphraseGate {
    tx: mpsc::Sender<PassphraseRequest>,
}

impl PassphraseGate {
    pub fn new(tx: mpsc::Sender<PassphraseRequest>) -> Self {
        Self { tx }
    }

    /// Ask the user for the passphrase. `Ok(None)` means the user cancelled
    /// the prompt; `Err` means the prompt channel closed (the turn is being
    /// torn down).
    pub async fn ask(&self, prompt: String, command: String) -> Result<Option<String>, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(PassphraseRequest {
                prompt,
                command,
                respond,
            })
            .await
            .map_err(|_| "passphrase prompt channel closed".to_string())?;
        rx.await
            .map_err(|_| "passphrase prompt was dismissed".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gate_returns_the_passphrase() {
        let (tx, mut rx) = mpsc::channel::<PassphraseRequest>(8);
        let gate = PassphraseGate::new(tx);
        let ask = tokio::spawn(async move {
            gate.ask("Enter passphrase:".into(), "git commit -m test".into())
                .await
        });
        let req = rx.recv().await.unwrap();
        assert_eq!(req.prompt, "Enter passphrase:");
        assert_eq!(req.command, "git commit -m test");
        req.respond.send(Some("hunter2".into())).unwrap();
        assert_eq!(ask.await.unwrap().unwrap().as_deref(), Some("hunter2"));
    }

    #[tokio::test]
    async fn gate_reports_a_cancelled_prompt() {
        let (tx, mut rx) = mpsc::channel::<PassphraseRequest>(8);
        let gate = PassphraseGate::new(tx);
        let ask =
            tokio::spawn(async move { gate.ask("Enter passphrase:".into(), "cmd".into()).await });
        let req = rx.recv().await.unwrap();
        req.respond.send(None).unwrap();
        assert_eq!(ask.await.unwrap(), Ok(None));
    }

    #[tokio::test]
    async fn gate_errors_when_the_channel_closes() {
        let (tx, rx) = mpsc::channel::<PassphraseRequest>(8);
        let gate = PassphraseGate::new(tx);
        drop(rx);
        assert!(
            gate.ask("Enter passphrase:".into(), "cmd".into())
                .await
                .is_err()
        );
    }
}
