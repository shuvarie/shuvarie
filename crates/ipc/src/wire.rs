//! The typed stream: what crosses an attachment.
//!
//! The control plane (JSON) says *about* the system; this says what the system
//! is doing, and it travels only on `ipc-channel`, one pair per direction per
//! attachment:
//!
//! ```text
//! client                          server
//!   │  ipc::channel::<ChannelWire>()   │
//!   │  ── attach { events: name } ──▶  │
//!   │                                 │  IpcSender::<ChannelWire>::connect(name)
//!   │  ◀── ChannelWire::Hello { ──────│
//!   │        commands: IpcSender<Command>,
//!   │        snapshot }               │
//!   │  ── Command … (commands) ─────▶ │
//!   │  ◀── ChannelWire::Event  … ─────│
//! ```
//!
//! Why the indirection: `ipc::IpcSender` serializes as a *thread-local descriptor
//! placeholder*, and `IpcSender::send` collects those descriptors out of band, so
//! a channel end cannot travel inside the control plane's JSON. A one-shot *name*
//! can, which is why the handshake is a string: the client creates an
//! `IpcOneShotServer`, sends its name, and the server connects and hands back the
//! sender the client will use for commands. One pair per direction per
//! attachment, bootstrapped by one string.
//!
//! The codec is postcard, because that is what `IpcSender::send` uses. Postcard is
//! not self-describing, so **same protocol ⇒ same schema**: adding a field to
//! [`Command`] or [`Event`] changes the layout and must bump
//! [`PROTOCOL_MAX`](crate::PROTOCOL_MAX). The tests at the bottom of this file are
//! what enforce that.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use shuvarie_core::{Command, Event};
use shuvarie_db::StoredScroll;

use crate::control::ViewRole;

/// The first thing on an attachment: the sender back to the server, and what the
/// channel is doing right now.
///
/// The snapshot exists so a resumed channel is not a blank screen: the client
/// renders it immediately and then sends `LoadSession` for the body, the same
/// message it sends at startup. That is the whole of "replay": attach, snapshot,
/// `LoadSession`.
// `Hello` is much larger than `Event`: it carries an `Event`'s worth of payload plus a
// descriptor. Boxing it would add an allocation to a message sent once per attachment,
// so the size difference is the cheaper trade.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChannelWire {
    /// First message on the stream, sent by the server.
    Hello {
        /// The server's command sender: what the client sends `Command`s into.
        commands: ipc_channel::ipc::IpcSender<Command>,
        snapshot: ChannelSnapshot,
    },
    /// Everything else.
    Event(Event),
}

/// What a client learns at attach, before any event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSnapshot {
    pub channel: uuid::Uuid,
    /// The readable handle (`"brisk-falcon"`).
    pub name: String,
    pub title: String,
    /// The workspace root this channel's tools resolve against.
    pub workspace: PathBuf,
    /// Set for a worker channel: the channel that spawned it.
    pub parent: Option<uuid::Uuid>,
    /// The role this attachment was granted.
    pub role: ViewRole,
    /// This view's stored strip position and scroll.
    pub scroll: StoredScroll,
    /// A turn is streaming right now, so the client should expect deltas.
    pub streaming: bool,
    /// Messages already persisted. The body itself arrives after `LoadSession`.
    pub message_count: u64,
    /// The protocol the server speaks, so the client can refuse a mismatch before
    /// rendering anything.
    pub protocol: u32,
}

impl ChannelSnapshot {
    /// Whether this attachment may type. A `Watch` view never sends commands.
    pub fn can_type(&self) -> bool {
        self.role.is_control()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guard rail 1a: the wire types are serde-clean. This is a compile-time
    /// assertion, so a new `Event` or `Command` variant carrying a payload that
    /// does not implement serde fails the build rather than the first attach.
    #[test]
    fn the_wire_types_satisfy_ipc_channels_bounds() {
        fn assert_wire<T: Serialize + serde::de::DeserializeOwned>() {}
        assert_wire::<Command>();
        assert_wire::<Event>();
        assert_wire::<ChannelWire>();
        assert_wire::<ChannelSnapshot>();
    }

    /// Guard rail 1b: representative values survive the real codec — a full
    /// `ipc::channel()` pair, not just `postcard::to_stdvec`. This is what proves
    /// the *descriptor* path works, which a plain encode/decode cannot.
    #[test]
    fn a_channel_wire_survives_a_real_ipc_channel() {
        let (sender, receiver) = ipc_channel::ipc::channel::<ChannelWire>().unwrap();
        let (commands, _commands_rx) = ipc_channel::ipc::channel::<Command>().unwrap();
        let snapshot = ChannelSnapshot {
            channel: uuid::Uuid::from_u128(1),
            name: "brisk-falcon".into(),
            title: "t".into(),
            workspace: PathBuf::from("/w"),
            parent: None,
            role: ViewRole::Control,
            scroll: StoredScroll::default(),
            streaming: false,
            message_count: 3,
            protocol: crate::PROTOCOL_MAX,
        };
        sender
            .send(ChannelWire::Hello {
                commands,
                snapshot: snapshot.clone(),
            })
            .unwrap();
        sender.send(ChannelWire::Event(Event::Pong)).unwrap();
        drop(sender);

        match receiver.recv().unwrap() {
            ChannelWire::Hello { snapshot: got, .. } => assert_eq!(got, snapshot),
            other => panic!("expected Hello, got {other:?}"),
        }
        assert!(matches!(
            receiver.recv().unwrap(),
            ChannelWire::Event(Event::Pong)
        ));
    }

    /// Guard rail 3: the postcard layout of a representative `Event` is pinned.
    /// Any change to `Event`'s encoding fails here, and the fix is a
    /// `PROTOCOL_MAX` bump — not editing the expected bytes.
    #[test]
    fn the_event_layout_is_pinned() {
        let bytes = postcard::to_stdvec(&Event::Pong).unwrap();
        assert_eq!(
            bytes,
            vec![0u8],
            "Event::Pong must stay one byte (variant 0). A change here means the \
             typed stream is incompatible: bump PROTOCOL_MAX in ipc::control."
        );

        // A variant with a payload: the discriminant, then the string, length-
        // prefixed. Pinned so a field added to a payload is noticed even when the
        // discriminant is unchanged.
        let bytes = postcard::to_stdvec(&Event::ModelsError {
            provider_name: "p".into(),
            error: "e".into(),
        })
        .unwrap();
        // Discriminant 2, then each string as a length byte plus its bytes.
        assert_eq!(
            bytes,
            vec![2u8, 1, b'p', 1, b'e'],
            "Event::ModelsError's layout changed: bump PROTOCOL_MAX"
        );
    }

    /// An `Event` round trips through postcard with its payload intact — the
    /// nested-payload case, where a silently-dropped field would otherwise ship.
    #[test]
    fn events_with_nested_payloads_round_trip() {
        let events = [
            Event::ModelsError {
                provider_name: "openai".into(),
                error: "401 öä".into(),
            },
            Event::SkillsLoaded {
                skills: vec![shuvarie_core::Skill {
                    name: "n".into(),
                    description: "d".into(),
                    tags: vec!["t".into()],
                    category: Some("c".into()),
                    path: PathBuf::from("/s"),
                    global: true,
                    disable_model_invocation: false,
                    builtin: Some("body".into()),
                }],
                warnings: vec![],
            },
        ];
        for event in events {
            // Compared as bytes rather than as values: `Event` has no `PartialEq`
            // (it carries floats), and a byte comparison is the stronger check
            // anyway — it proves nothing was dropped in either direction.
            let bytes = postcard::to_stdvec(&event).unwrap();
            let back: Event = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(postcard::to_stdvec(&back).unwrap(), bytes);
        }
    }

    /// The snapshot's role is the only thing that decides whether a client may
    /// type, so it is worth an explicit test rather than trusting the field.
    #[test]
    fn only_a_controlling_snapshot_may_type() {
        let mut snapshot = ChannelSnapshot {
            channel: uuid::Uuid::from_u128(1),
            name: "n".into(),
            title: "t".into(),
            workspace: PathBuf::from("/w"),
            parent: None,
            role: ViewRole::Watch,
            scroll: StoredScroll::default(),
            streaming: false,
            message_count: 0,
            protocol: crate::PROTOCOL_MAX,
        };
        assert!(!snapshot.can_type());
        snapshot.role = ViewRole::Control;
        assert!(snapshot.can_type());
    }

    /// The seam's payload types, each round-tripped through postcard.
    ///
    /// This is the guard rail that matters, and the reason it exists: postcard is not
    /// self-describing, so a `#[serde(skip_serializing_if)]` — harmless in JSON, where
    /// a field may simply be absent — shifts every field after it, because a skipped
    /// `Option` writes no tag byte and the decoder reads the next field's bytes as one.
    /// The failure is not a nice error at the call site: it is `DeserializeBadOption`
    /// on a live socket, mid-turn.
    ///
    /// The earlier version of this module only round-tripped `Pong` and two variants,
    /// which is exactly why `TokenUsage` shipped broken: its `Option` fields carried
    /// `skip_serializing_if`, so every turn's terminal event failed to decode on the
    /// client and the client saw a dead stream instead of a finished answer.
    #[test]
    fn the_seams_payload_types_round_trip_through_postcard() {
        fn round_trip<T>(value: T, what: &str)
        where
            T: Serialize + serde::de::DeserializeOwned,
        {
            let bytes = postcard::to_stdvec(&value).unwrap_or_else(|e| panic!("{what}: {e}"));
            let back: T = postcard::from_bytes(&bytes)
                .unwrap_or_else(|e| panic!("{what}: {e} ({} bytes)", bytes.len()));
            assert_eq!(
                postcard::to_stdvec(&back).unwrap(),
                bytes,
                "{what} does not round trip"
            );
        }

        // The turn's terminal events: where this first broke.
        round_trip(
            shuvarie_llm::TokenUsage::new()
                .input_tokens(12)
                .output_tokens(3)
                .total_tokens(15),
            "TokenUsage (all reported)",
        );
        round_trip(
            shuvarie_llm::TokenUsage::new().input_tokens(1),
            "TokenUsage (mostly absent)",
        );
        round_trip(
            Event::StreamDone {
                text: "hi".into(),
                usage: shuvarie_llm::TokenUsage::new().input_tokens(1),
            },
            "Event::StreamDone",
        );
        round_trip(
            Event::TurnMeta {
                meta: shuvarie_core::MessageMeta {
                    model_code: Some("org/model".into()),
                    scene: None,
                    duration_ms: Some(42),
                },
            },
            "Event::TurnMeta",
        );
        // A tool call's display payloads, whose diff rows carry the other
        // `skip_serializing_if` in the tree.
        round_trip(
            Event::ToolFinished {
                name: "read_file".into(),
                ok: true,
                output: "x".into(),
                worker: None,
                spawn: None,
                file_change: None,
                streams: Some(shuvarie_llm::ShellStreams::default()),
                duration_ms: 5,
                call_id: "c1".into(),
            },
            "Event::ToolFinished",
        );
    }
}
