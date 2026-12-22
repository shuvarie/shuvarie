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
//! Loopback pinentry never re-prompts after a wrong passphrase, so a command
//! that failed with a rejected passphrase is re-run with a fresh prompt, up to
//! [`MAX_PASSPHRASE_ATTEMPTS`] attempts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{mpsc, oneshot};

/// How many attempts a command gets when gpg rejects the passphrase: the first
/// attempt plus two retries. The command is re-run for each retry, because
/// loopback pinentry exits instead of asking again.
pub const MAX_PASSPHRASE_ATTEMPTS: usize = 3;

/// A pending passphrase prompt: the prompt text gpg wrote, the shell command
/// that triggered it, which attempt of the command this is, and how the core
/// task answers it (`None` = cancelled).
pub struct PassphraseRequest {
    pub prompt: String,
    pub command: String,
    /// The `/btw` side-question fork that asked, when one did: the core
    /// forwards the prompt as a side-question event for that fork's tab.
    pub side: Option<u64>,
    /// 1-based attempt number for the command run: bumped when the command is
    /// re-run after gpg rejected the previous passphrase.
    pub attempt: usize,
    /// The attempt count the run gives up at.
    pub max_attempts: usize,
    pub respond: oneshot::Sender<Option<String>>,
}

/// The channel the shell runner pauses on while the user types a passphrase.
#[derive(Clone)]
pub struct PassphraseGate {
    tx: mpsc::Sender<PassphraseRequest>,
    attempt: usize,
    max_attempts: usize,
    /// The side-question fork this gate belongs to (`None` for the main
    /// session's turn): tagged onto every prompt it sends.
    side: Option<u64>,
    /// Prompts on this gate that were answered with a passphrase (cancelled or
    /// dismissed prompts do not count). Each attempt gets its own count so the
    /// runner can tell whether a passphrase was supplied before retrying.
    answers: Arc<AtomicUsize>,
}

impl PassphraseGate {
    pub fn new(tx: mpsc::Sender<PassphraseRequest>) -> Self {
        Self {
            tx,
            attempt: 1,
            max_attempts: 1,
            side: None,
            answers: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// A gate for one `/btw` side-question fork: the same prompt channel, with
    /// its prompts tagged with the fork's id so the TUI shows them in that
    /// fork's tab.
    pub fn tagged(&self, side: u64) -> Self {
        Self {
            tx: self.tx.clone(),
            attempt: 1,
            max_attempts: 1,
            side: Some(side),
            answers: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// A gate for one attempt of a command run that may be retried after a
    /// rejected passphrase: prompts are tagged with `attempt`/`max_attempts`
    /// and the returned gate counts its own answered prompts.
    pub fn for_attempt(&self, attempt: usize, max_attempts: usize) -> Self {
        Self {
            tx: self.tx.clone(),
            attempt,
            max_attempts,
            side: self.side,
            answers: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// How many prompts on this gate were answered with a passphrase.
    pub fn answers(&self) -> usize {
        self.answers.load(Ordering::Relaxed)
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
                side: self.side,
                attempt: self.attempt,
                max_attempts: self.max_attempts,
                respond,
            })
            .await
            .map_err(|_| "passphrase prompt channel closed".to_string())?;
        let answer = rx
            .await
            .map_err(|_| "passphrase prompt was dismissed".to_string())?;
        if answer.is_some() {
            self.answers.fetch_add(1, Ordering::Relaxed);
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gate_returns_the_passphrase() {
        let (tx, mut rx) = mpsc::channel::<PassphraseRequest>(8);
        let gate = PassphraseGate::new(tx);
        let ask = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.ask("Enter passphrase:".into(), "git commit -m test".into())
                    .await
            }
        });
        let req = rx.recv().await.unwrap();
        assert_eq!(req.prompt, "Enter passphrase:");
        assert_eq!(req.command, "git commit -m test");
        assert_eq!((req.attempt, req.max_attempts), (1, 1));
        req.respond.send(Some("hunter2".into())).unwrap();
        assert_eq!(ask.await.unwrap().unwrap().as_deref(), Some("hunter2"));
        assert_eq!(gate.answers(), 1);
    }

    #[tokio::test]
    async fn gate_reports_a_cancelled_prompt() {
        let (tx, mut rx) = mpsc::channel::<PassphraseRequest>(8);
        let gate = PassphraseGate::new(tx);
        let ask = tokio::spawn({
            let gate = gate.clone();
            async move { gate.ask("Enter passphrase:".into(), "cmd".into()).await }
        });
        let req = rx.recv().await.unwrap();
        req.respond.send(None).unwrap();
        assert_eq!(ask.await.unwrap(), Ok(None));
        assert_eq!(gate.answers(), 0, "a cancelled prompt is not an answer");
    }

    #[tokio::test]
    async fn for_attempt_tags_requests_and_counts_its_own_answers() {
        let (tx, mut rx) = mpsc::channel::<PassphraseRequest>(8);
        let base = PassphraseGate::new(tx);
        let retry = base.for_attempt(2, MAX_PASSPHRASE_ATTEMPTS);
        let ask =
            tokio::spawn(async move { retry.ask("Enter passphrase:".into(), "cmd".into()).await });
        let req = rx.recv().await.unwrap();
        assert_eq!(
            (req.attempt, req.max_attempts),
            (2, MAX_PASSPHRASE_ATTEMPTS)
        );
        req.respond.send(Some("hunter2".into())).unwrap();
        assert_eq!(ask.await.unwrap(), Ok(Some("hunter2".into())));
        assert_eq!(base.answers(), 0, "the parent gate's count is untouched");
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
