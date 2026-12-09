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

use crate::registry::Sink;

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

    /// A pump over a real channel: tokens coalesce, and the final batch is delivered
    /// when the core's stream closes.
    #[tokio::test]
    async fn the_pump_coalesces_then_flushes_on_close() {
        let (sinks, receiver) = sink();
        let (tx, rx) = tokio::sync::mpsc::channel::<Event>(16);
        let (streaming, _rx) = tokio::sync::watch::channel(false);
        let pump = tokio::spawn(run(rx, sinks, streaming, None));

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
        let pump = tokio::spawn(run(rx, sinks, streaming, None));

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
