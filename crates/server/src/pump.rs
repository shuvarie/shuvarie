//! One event pump per hosted channel, with delta coalescing.
//!
//! The core produces one event per token; a client at 60 fps cannot use more than
//! one batch per frame, and a socket write per token is wasted work. So the pump
//! batches: it collects events until a 16 ms tick, an 8 KiB payload, or the next
//! *non-additive* event, then sends one copy per attached view.
//!
//! Only four events are additive — `TokenReceived`, `ReasoningReceived`,
//! `ToolOutput` and `BashOutput` — and merging them concatenates their text,
//! because each is a tail append. Anything else is a boundary: a batch must never
//! reorder past a tool call, or the pane would render output before the call that
//! produced it.
//!
//! `Event` has no `PartialEq`, so coalescing is matched variant by variant rather
//! than by comparing values. A variant not listed as additive is its own batch,
//! which is the safe default: the cost of a wrong merge is corrupted output.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use shuvarie_core::Event;
use shuvarie_ipc::{ChannelWire, PROTOCOL_MAX};
use tokio::sync::Mutex;
use tokio::sync::mpsc::Receiver;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::registry::{Sink, Unattended};
use shuvarie_core::permissions::PermissionAnswer;

/// The channels the daemon is hosting, as the pump's batch filter sees them.
///
/// `in_use` used to be a database column fed by a heartbeat. It is the registry's
/// answer now, and the pump is where it is applied: every `SessionsLoaded` the TUI
/// renders passes through here, so a channel's "in use" chip is right without the
/// client knowing what a host is.
///
/// `None` when the pump was built without a registry (tests, and a host that is not
/// served by this daemon's catalogue): the summaries keep the store's `false`.
pub type Hosted = Option<crate::registry::Registry>;

/// How long a batch stays open.
pub const TICK: Duration = Duration::from_millis(16);
/// A batch is flushed early once its payload reaches this size, so a burst is not
/// held for a whole tick.
pub const MAX_BATCH_BYTES: usize = 8 * 1024;

/// Runs a host's pump until the core's event stream closes.
///
/// The `streaming` watch is the pump's other job: it publishes "a turn is running"
/// so `Attach` can tell a client whether to expect deltas, without asking the core.
pub async fn run(
    mut events: Receiver<Event>,
    sinks: Arc<Mutex<HashMap<u64, Sink>>>,
    streaming: watch::Sender<bool>,
    hosted: Hosted,
    unattended: Unattended,
) {
    let mut batch: Vec<Event> = Vec::new();
    let mut bytes = 0usize;
    // An absolute deadline, not a fresh sleep each time: recreating a relative timer
    // would restart it on every event and starve the flush under a steady stream.
    let mut open_until: Option<Instant> = None;

    loop {
        let received = match open_until {
            Some(deadline) => tokio::select! {
                biased;
                event = events.recv() => Some(event),
                _ = tokio::time::sleep_until(deadline) => None,
            },
            None => Some(events.recv().await),
        };

        let mut event = match received {
            // The tick fired: flush what has accumulated and wait for more.
            None => {
                flush(&sinks, &mut batch, &mut bytes).await;
                open_until = None;
                continue;
            }
            // The core is gone. Deliver what is left and retire.
            Some(None) => {
                flush(&sinks, &mut batch, &mut bytes).await;
                return;
            }
            Some(Some(event)) => event,
        };

        stamp_hosted(&mut event, hosted.as_ref()).await;
        answer_unattended_ask(&event, &sinks, &unattended).await;
        publish_streaming(&event, &streaming);
        if !is_additive(&event) {
            // A boundary: whatever came before must land first, and this event is its
            // own batch so it can never be reordered against a neighbour.
            flush(&sinks, &mut batch, &mut bytes).await;
            deliver(&sinks, std::slice::from_ref(&event)).await;
            open_until = None;
            continue;
        }

        bytes += approximate_size(&event);
        push_additive(&mut batch, event);
        if bytes >= MAX_BATCH_BYTES {
            flush(&sinks, &mut batch, &mut bytes).await;
            open_until = None;
        } else if open_until.is_none() {
            open_until = Some(Instant::now() + TICK);
        }
    }
}

/// Delivers and empties the batch.
async fn flush(sinks: &Arc<Mutex<HashMap<u64, Sink>>>, batch: &mut Vec<Event>, bytes: &mut usize) {
    if batch.is_empty() {
        return;
    }
    deliver(sinks, batch).await;
    batch.clear();
    *bytes = 0;
}

/// Sends one batch to every attached view.
///
/// A view whose protocol does not match is skipped rather than sent bytes it cannot
/// decode: postcard has no self-description, so a mismatch would be a silently
/// garbage frame. A sink that errors has closed; it is left in the map for the
/// connection task to drop on `Detach`, because removing it here would need the map
/// lock for a write while iterating.
async fn deliver(sinks: &Arc<Mutex<HashMap<u64, Sink>>>, batch: &[Event]) {
    if batch.is_empty() {
        return;
    }
    let sinks = sinks.lock().await;
    for sink in sinks.values() {
        if sink.protocol != PROTOCOL_MAX {
            continue;
        }
        for event in batch {
            // A closed view is a `Detach` that has not been processed yet, or a client
            // that died; either way there is nothing to do but move on.
            if sink.sender.send(ChannelWire::Event(event.clone())).is_err() {
                break;
            }
        }
    }
}

/// Variants whose payload is a tail append, and so can be concatenated with an
/// adjacent event of the same shape.
fn is_additive(event: &Event) -> bool {
    matches!(
        event,
        Event::TokenReceived { .. }
            | Event::ReasoningReceived { .. }
            | Event::ToolOutput { .. }
            | Event::BashOutput { .. }
    )
}

/// Merges `event` into the open batch when the batch ends with a mergeable event of
/// the same shape, else pushes it.
fn push_additive(batch: &mut Vec<Event>, event: Event) {
    if let Some(last) = batch.last_mut()
        && merge(last, &event)
    {
        return;
    }
    batch.push(event);
}

/// Concatenates two additive events, returning whether they could merge. Two
/// `ToolOutput`s only merge when they concern the same tool and call: different
/// tools must stay separate or the pane would attribute output to the wrong call.
fn merge(into: &mut Event, other: &Event) -> bool {
    match (into, other) {
        (Event::TokenReceived { content: into }, Event::TokenReceived { content: other }) => {
            into.push_str(other);
            true
        }
        (
            Event::ReasoningReceived { content: into },
            Event::ReasoningReceived { content: other },
        ) => {
            into.push_str(other);
            true
        }
        (
            Event::ToolOutput {
                tool: into_tool,
                worker: into_worker,
                call_id: into_call,
                stdout: into_stdout,
                stderr: into_stderr,
            },
            Event::ToolOutput {
                tool,
                worker,
                call_id,
                stdout,
                stderr,
            },
        ) if into_tool == tool && into_worker == worker && into_call == call_id => {
            into_stdout.push_str(stdout);
            into_stderr.push_str(stderr);
            true
        }
        (
            Event::BashOutput {
                id: into_id,
                stdout: into_stdout,
                stderr: into_stderr,
            },
            Event::BashOutput { id, stdout, stderr },
        ) if into_id == id => {
            into_stdout.push_str(stdout);
            into_stderr.push_str(stderr);
            true
        }
        _ => false,
    }
}

/// A cheap size estimate for the batch cap. Exact encoding is not worth a
/// serialization pass per event; string lengths dominate.
fn approximate_size(event: &Event) -> usize {
    match event {
        Event::TokenReceived { content } | Event::ReasoningReceived { content } => content.len(),
        Event::ToolOutput { stdout, stderr, .. } => stdout.len() + stderr.len(),
        Event::BashOutput { stdout, stderr, .. } => stdout.len() + stderr.len(),
        // Never reached: only additive events are accumulated.
        _ => 64,
    }
}

/// A turn starts streaming on `TurnStarted` and stops on the events that settle it.
fn publish_streaming(event: &Event, streaming: &watch::Sender<bool>) {
    let running = match event {
        Event::TurnStarted { .. } => Some(true),
        Event::StreamDone { .. } | Event::StreamError { .. } => Some(false),
        _ => None,
    };
    if let Some(running) = running {
        // `send_if_modified` so an unchanged value does not wake every `Attach`
        // waiting on the watch.
        streaming.send_if_modified(|current| {
            if *current == running {
                false
            } else {
                *current = running;
                true
            }
        });
    }
}

/// Marks each channel in a `SessionsLoaded` as hosted or not, from the registry.
///
/// The one event that carries a channel list, so the one place the daemon's ownership
/// meets the store's facts. Doing it here rather than in the core is what lets
/// `crates/db` forget that clients exist at all.
async fn stamp_hosted(event: &mut Event, hosted: Option<&crate::registry::Registry>) {
    let Event::SessionsLoaded { sessions } = event else {
        return;
    };
    let Some(registry) = hosted else {
        return;
    };
    let ids: std::collections::HashSet<_> = registry.hosted_ids().await.into_iter().collect();
    for session in sessions.iter_mut() {
        session.in_use = ids.contains(&session.id);
    }
}

/// Answers a permission ask on behalf of a channel nobody is watching.
///
/// An `Ask` policy waits for a view, which is the interactive default: the ask has already
/// been delivered to whatever views exist, and the core's pending-ask map holds it open
/// until one answers. `Allow` and `Deny` answer immediately, because a channel created to
/// run unattended must not hang on a prompt no human will ever see — that is the whole
/// reason `ApprovalPolicy` exists.
///
/// A channel with a controlling view attached is left alone even under `Allow`/`Deny`: a
/// person is there, so the person decides.
async fn answer_unattended_ask(
    event: &Event,
    sinks: &Arc<Mutex<HashMap<u64, Sink>>>,
    unattended: &Unattended,
) {
    let Event::PermissionRequested { id, .. } = event else {
        return;
    };
    let decision = match unattended.approval {
        // Someone is watching: the ask is theirs. `control_taken` rather than "any sinks",
        // because a channel with only watchers has nobody who *may* answer.
        shuvarie_db::ApprovalPolicy::Ask => return,
        shuvarie_db::ApprovalPolicy::Allow => PermissionAnswer::Allow,
        shuvarie_db::ApprovalPolicy::Deny => PermissionAnswer::Deny,
    };
    if sinks
        .lock()
        .await
        .values()
        .any(|sink| sink.role.is_control())
    {
        return;
    }
    // A send that fails means the core is gone, which is also the end of the ask.
    let _ = unattended
        .commands
        .send(shuvarie_core::Command::PermissionDecide { id: *id, decision })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str) -> Event {
        Event::TokenReceived {
            content: text.to_string(),
        }
    }

    #[test]
    fn adjacent_tokens_merge_into_one() {
        let mut batch = vec![token("a")];
        push_additive(&mut batch, token("b"));
        push_additive(&mut batch, token("c"));
        assert_eq!(batch.len(), 1);
        match &batch[0] {
            Event::TokenReceived { content } => assert_eq!(content, "abc"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn different_tools_do_not_merge() {
        let mut batch = vec![Event::ToolOutput {
            tool: "read_file".into(),
            worker: None,
            call_id: None,
            stdout: "a".into(),
            stderr: String::new(),
        }];
        push_additive(
            &mut batch,
            Event::ToolOutput {
                tool: "write_file".into(),
                worker: None,
                call_id: None,
                stdout: "b".into(),
                stderr: String::new(),
            },
        );
        assert_eq!(batch.len(), 2, "output must stay with its tool");
    }

    #[test]
    fn same_tool_and_call_merge() {
        let mut batch = vec![Event::ToolOutput {
            tool: "run_shell".into(),
            worker: None,
            call_id: Some("c1".into()),
            stdout: "a".into(),
            stderr: String::new(),
        }];
        push_additive(
            &mut batch,
            Event::ToolOutput {
                tool: "run_shell".into(),
                worker: None,
                call_id: Some("c1".into()),
                stdout: "b".into(),
                stderr: "e".into(),
            },
        );
        assert_eq!(batch.len(), 1);
        match &batch[0] {
            Event::ToolOutput { stdout, stderr, .. } => {
                assert_eq!(stdout, "ab");
                assert_eq!(stderr, "e");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn different_bash_ids_do_not_merge() {
        let mut batch = vec![Event::BashOutput {
            id: 1,
            stdout: "a".into(),
            stderr: String::new(),
        }];
        push_additive(
            &mut batch,
            Event::BashOutput {
                id: 2,
                stdout: "b".into(),
                stderr: String::new(),
            },
        );
        assert_eq!(batch.len(), 2);
    }

    /// The property that matters: a non-additive event is never merged, so a batch
    /// cannot reorder across a boundary.
    #[test]
    fn only_the_four_delta_variants_are_additive() {
        assert!(is_additive(&token("x")));
        assert!(is_additive(&Event::ReasoningReceived {
            content: "x".into()
        }));
        assert!(!is_additive(&Event::Pong));
        assert!(!is_additive(&Event::TurnStarted {
            content: String::new(),
            attachments: Vec::new(),
            steered: false,
        }));
    }

    fn sink() -> (
        Arc<Mutex<HashMap<u64, Sink>>>,
        ipc_channel::ipc::IpcReceiver<ChannelWire>,
    ) {
        let (sender, receiver) = ipc_channel::ipc::channel::<ChannelWire>().unwrap();
        let sinks: Arc<Mutex<HashMap<u64, Sink>>> = Arc::new(Mutex::new(HashMap::new()));
        sinks.try_lock().unwrap().insert(
            1,
            Sink {
                sender,
                role: shuvarie_ipc::ViewRole::Control,
                protocol: PROTOCOL_MAX,
            },
        );
        (sinks, receiver)
    }

    /// An unattended `Ask` channel leaves the ask open for a view to answer.
    ///
    /// The default policy must not decide anything on its own: an interactive channel's
    /// ask belongs to the person looking at it.
    #[tokio::test]
    async fn an_ask_policy_leaves_the_ask_for_a_view() {
        let (sinks, _receiver) = sink();
        let (commands, mut rx) = tokio::sync::mpsc::channel(8);
        let unattended = Unattended {
            approval: shuvarie_db::ApprovalPolicy::Ask,
            commands,
        };
        answer_unattended_ask(&ask(1), &sinks, &unattended).await;
        assert!(
            rx.try_recv().is_err(),
            "an `Ask` channel must not answer for itself"
        );
    }

    /// An unattended `Allow`/`Deny` channel answers immediately — the reason the policy
    /// exists, since nobody is there to see the prompt.
    #[tokio::test]
    async fn allow_and_deny_answer_without_a_view() {
        for (policy, expected) in [
            (shuvarie_db::ApprovalPolicy::Allow, PermissionAnswer::Allow),
            (shuvarie_db::ApprovalPolicy::Deny, PermissionAnswer::Deny),
        ] {
            // No sinks at all, which is the unattended case.
            let sinks: Arc<Mutex<HashMap<u64, Sink>>> = Arc::new(Mutex::new(HashMap::new()));
            let (commands, mut rx) = tokio::sync::mpsc::channel(8);
            let unattended = Unattended {
                approval: policy,
                commands,
            };
            answer_unattended_ask(&ask(7), &sinks, &unattended).await;
            match rx.try_recv().expect("the policy answered") {
                shuvarie_core::Command::PermissionDecide { id, decision } => {
                    assert_eq!(id, 7, "the answer names the ask it settles");
                    assert_eq!(decision, expected);
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    /// A channel with a *controlling* view is left alone even under `Allow`/`Deny`: a
    /// person is there, so the person decides. A channel with only watchers has nobody who
    /// **may** answer, so the policy still applies.
    #[tokio::test]
    async fn a_controlling_view_outranks_the_policy_but_a_watcher_does_not() {
        let (commands, mut rx) = tokio::sync::mpsc::channel(8);
        let unattended = Unattended {
            approval: shuvarie_db::ApprovalPolicy::Allow,
            commands,
        };

        // Watchers only: the policy answers, because a watcher may not.
        let (sender, _receiver) = ipc_channel::ipc::channel::<ChannelWire>().unwrap();
        let sinks: Arc<Mutex<HashMap<u64, Sink>>> = Arc::new(Mutex::new(HashMap::new()));
        sinks.try_lock().unwrap().insert(
            1,
            Sink {
                sender,
                role: shuvarie_ipc::ViewRole::Watch,
                protocol: PROTOCOL_MAX,
            },
        );
        answer_unattended_ask(&ask(1), &sinks, &unattended).await;
        assert!(
            rx.try_recv().is_ok(),
            "a watcher cannot answer, so the policy does"
        );

        // A controller attached: the ask is theirs.
        let (sender, _receiver) = ipc_channel::ipc::channel::<ChannelWire>().unwrap();
        let sinks: Arc<Mutex<HashMap<u64, Sink>>> = Arc::new(Mutex::new(HashMap::new()));
        sinks.try_lock().unwrap().insert(
            1,
            Sink {
                sender,
                role: shuvarie_ipc::ViewRole::Control,
                protocol: PROTOCOL_MAX,
            },
        );
        answer_unattended_ask(&ask(2), &sinks, &unattended).await;
        assert!(rx.try_recv().is_err(), "a controlling view owns the ask");
    }

    /// Only an ask is the policy's business; every other event passes through untouched.
    #[tokio::test]
    async fn the_policy_ignores_events_that_are_not_asks() {
        let (commands, mut rx) = tokio::sync::mpsc::channel(8);
        let unattended = Unattended {
            approval: shuvarie_db::ApprovalPolicy::Allow,
            commands,
        };
        let sinks: Arc<Mutex<HashMap<u64, Sink>>> = Arc::new(Mutex::new(HashMap::new()));
        for event in [Event::Pong, token("x")] {
            answer_unattended_ask(&event, &sinks, &unattended).await;
        }
        assert!(rx.try_recv().is_err());
    }

    fn ask(id: u64) -> Event {
        Event::PermissionRequested {
            id,
            description: "run_shell".into(),
            allow_session: true,
            allow_dir: false,
        }
    }

    /// A pump over a real channel: tokens coalesce, and the final batch is delivered
    /// when the core's stream closes.
    #[tokio::test]
    async fn the_pump_coalesces_then_flushes_on_close() {
        let (sinks, receiver) = sink();
        let (tx, rx) = tokio::sync::mpsc::channel::<Event>(16);
        let (streaming, _rx) = tokio::sync::watch::channel(false);
        let (commands, _rx) = tokio::sync::mpsc::channel(8);
        let unattended = Unattended {
            // `Ask` never answers on its own, which is what a test with no client wants.
            approval: shuvarie_db::ApprovalPolicy::Ask,
            commands,
        };
        let pump = tokio::spawn(run(rx, sinks, streaming, None, unattended));

        tx.send(token("he")).await.unwrap();
        tx.send(token("llo")).await.unwrap();
        drop(tx);
        pump.await.unwrap();

        let ChannelWire::Event(event) = receiver.recv().unwrap() else {
            panic!("expected an event");
        };
        match event {
            Event::TokenReceived { content } => assert_eq!(content, "hello"),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// A boundary event forces the open batch out first, so ordering survives.
    #[tokio::test]
    async fn a_boundary_event_flushes_the_batch_before_it() {
        let (sinks, receiver) = sink();
        let (tx, rx) = tokio::sync::mpsc::channel::<Event>(16);
        let (streaming, _rx) = tokio::sync::watch::channel(false);
        let (commands, _rx) = tokio::sync::mpsc::channel(8);
        let unattended = Unattended {
            // `Ask` never answers on its own, which is what a test with no client wants.
            approval: shuvarie_db::ApprovalPolicy::Ask,
            commands,
        };
        let pump = tokio::spawn(run(rx, sinks, streaming, None, unattended));

        tx.send(token("a")).await.unwrap();
        tx.send(Event::Pong).await.unwrap();
        drop(tx);
        pump.await.unwrap();

        let ChannelWire::Event(first) = receiver.recv().unwrap() else {
            panic!("expected an event");
        };
        let ChannelWire::Event(second) = receiver.recv().unwrap() else {
            panic!("expected an event");
        };
        assert!(matches!(first, Event::TokenReceived { .. }));
        assert!(matches!(second, Event::Pong), "order must hold");
    }
}
