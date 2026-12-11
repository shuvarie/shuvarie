//! The control plane: length-delimited JSON over the front door.
//!
//! Small, cold, and readable on purpose — `Control` carries the conversation
//! *about* the system (who am I, what exists, attach, stop), never the hot
//! payloads. `Command` and `Event` travel only on the per-attachment typed
//! channels, so a stream frame can never be mistaken for a control reply and the
//! cold plane never carries a chat message.
//!
//! Two rules make the JSON half safe to evolve:
//!
//! - Every field added after the first release is `#[serde(default)]`, so an old
//!   client reads a new server's replies. An *unknown variant* is a protocol
//!   error rather than a skipped frame (serde cannot skip one), which is why
//!   [`PROTOCOL_MIN`]// [`PROTOCOL_MAX`] gate the set of names either side may send.
//! - Nothing here may borrow a payload type from the typed stream's tree. One-way
//!   only: the control plane stays encodable as JSON forever.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use shuvarie_core::permissions::PermissionAnswer;

/// The oldest protocol this build still understands.
///
/// Neither `1` nor `2` was released, so there is nothing to stay compatible with: `2`
/// removed a dead `Event` variant (the per-channel lock, which no longer exists) and `3`
/// added the catalogue's `parent_id` plus view-state and relay messages. Postcard's
/// discriminants shift with either kind of change, so both forced a bump.
pub const PROTOCOL_MIN: u32 = 3;
/// What this build speaks. A change to a typed-stream type is a bump here, because
/// postcard is not self-describing and "same protocol" has to mean "same schema".
pub const PROTOCOL_MAX: u32 = 3;

/// How a client is attached to a channel.
///
/// `Control` may send commands and is offered that channel's permission asks;
/// `Watch` receives events and is refused input. A channel has at most one
/// controlling view — a second `Control` attach for the same channel is refused
/// rather than silently racing the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewRole {
    Control,
    Watch,
}

impl ViewRole {
    pub fn is_control(self) -> bool {
        matches!(self, ViewRole::Control)
    }

    pub fn label(self) -> &'static str {
        match self {
            ViewRole::Control => "control",
            ViewRole::Watch => "watch",
        }
    }
}

/// What a client says about itself before anything else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_min: u32,
    pub protocol_max: u32,
    pub client: String,
    pub pid: u32,
}

impl ClientHello {
    /// Whether this build and the server overlap. `Ok(protocol)` is the version
    /// both sides speak.
    pub fn negotiate(&self, server_min: u32, server_max: u32) -> Result<u32, String> {
        let low = self.protocol_min.max(server_min);
        let high = self.protocol_max.min(server_max);
        if low > high {
            return Err(format!(
                "no protocol in common: this client speaks {}..={}, the server speaks \
                 {server_min}..={server_max}. Run `shuvarie server restart` (or `shuvarie \
                 update` if the server is newer).",
                self.protocol_min, self.protocol_max
            ));
        }
        Ok(high)
    }
}

/// Everything `status` reports, and the header of the client's status row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServerInfo {
    pub pid: u32,
    /// The server binary's crate version.
    pub version: String,
    /// The protocol the server speaks.
    pub protocol: u32,
    pub started_at_ms: i64,
    pub uptime_ms: i64,
    /// Channels with a live agent loop right now.
    pub hosted_channels: usize,
    /// Attached views across all clients.
    pub attached_views: usize,
    /// Open file descriptors, where the platform can count them.
    #[serde(default)]
    pub open_fds: Option<usize>,
    /// A hash of the provider-relevant environment the daemon was started with, never the
    /// values ([`crate::compat::env_fingerprint`]).
    ///
    /// Empty from a daemon built before this field existed; a client reads empty as "no
    /// opinion" rather than as drift, since there is nothing for the user to fix.
    #[serde(default)]
    pub env_fingerprint: String,
    pub data_dir: PathBuf,
    pub socket: PathBuf,
}

/// A channel as the catalogue (and the picker) sees it.
///
/// Deliberately *not* `shuvarie_db::ChannelSummary`: the control plane's JSON is a
/// published shape, so it gets its own type and converts at the edge. That also
/// keeps the transport crate from depending on the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEntry {
    pub id: uuid::Uuid,
    /// The readable handle (`"brisk-falcon"`).
    pub name: String,
    pub title: String,
    /// The workspace this channel belongs to, as stored (canonicalized).
    pub workspace: PathBuf,
    /// Set for a child channel (a worker, or `/send`-spawned work): the picker draws it
    /// indented under this parent rather than as a sibling.
    #[serde(default)]
    pub parent_id: Option<uuid::Uuid>,
    /// `root` or `worker`.
    pub kind: String,
    /// `ask`, `allow` or `deny`.
    pub approval: String,
    pub updated_at_ms: i64,
    pub message_count: u64,
    /// The picker's "in use" chip: the server is hosting a live agent for it.
    #[serde(default)]
    pub hosted: bool,
}

/// A workspace as the catalogue sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub id: uuid::Uuid,
    pub path: PathBuf,
    pub name: String,
    pub last_used_at_ms: i64,
    pub channel_count: usize,
}

/// The control plane's message type, both directions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Control {
    // ---- client → server ----
    /// Always first: negotiates the protocol and names the client.
    Hello {
        hello: ClientHello,
    },
    /// The catalogue, for the picker, the welcome screen and the sidebar.
    Catalogue {
        /// Restrict to one workspace root; `None` = the client's own, or every
        /// workspace when `all`.
        #[serde(default)]
        workspace: Option<PathBuf>,
        #[serde(default)]
        all: bool,
    },
    /// Spawn a host for a new channel and report it. The caller then attaches.
    CreateChannel {
        workspace: PathBuf,
        /// The config file this channel should run under, when the client has one.
        #[serde(default)]
        config: Option<PathBuf>,
        /// The trust the creating client decided on: the client is the trust
        /// authority, and the server records nothing.
        grants: shuvarie_config::TrustGrants,
        /// Run the channel on an in-memory store (`--transient`).
        #[serde(default)]
        transient: bool,
        /// Create as a child channel of this one.
        #[serde(default)]
        parent: Option<uuid::Uuid>,
        /// How the channel answers its own permission gates when no client is attached.
        /// Defaults to `Ask`, which is what an interactive channel wants.
        #[serde(default)]
        approval: shuvarie_db::ApprovalPolicy,
    },
    /// Ask to be attached. `events` is an `ipc::IpcOneShotServer` name the client
    /// just created; the server connects to it and replies
    /// `ChannelWire::Hello` on the resulting channel.
    Attach {
        channel: uuid::Uuid,
        role: ViewRole,
        events: String,
    },
    Detach {
        channel: uuid::Uuid,
    },
    /// Record this client's strip order: the first channel is position 0.
    ///
    /// View state is the client's, so the order is a fact about *this* client — but the
    /// only durable place to keep it is the daemon's database, and the client never opens
    /// that. Sending the whole order (rather than one "moved" message) means a
    /// disagreement is impossible: the last client to act wins, entirely.
    SetStrip {
        channels: Vec<uuid::Uuid>,
    },
    /// This client's strip, in order: what a restart restores.
    Strip,
    /// Deliver a message into another channel's agent.
    ///
    /// `to` is resolved by the *client* from the catalogue (it has the names), so the
    /// server never guesses between two channels with one handle. `from` is only a label
    /// for the receiving channel's transcript; nothing routes a reply back, which is what
    /// keeps this from being a way for two agents to ping-pong unprompted.
    SendTo {
        #[serde(default)]
        from: Option<uuid::Uuid>,
        to: uuid::Uuid,
        text: String,
    },
    /// Answer a channel's pending permission ask.
    ///
    /// The ask itself arrives as `Event::PermissionRequested` on the typed stream, so this
    /// carries only the answer. It is a *control-plane* message rather than a `Command`
    /// because the daemon has to know which view answered: the first answer settles the
    /// ask for every attached view, and a watcher's answer is refused.
    PermissionDecide {
        channel: uuid::Uuid,
        /// The ask's id, as the `PermissionRequested` event carried it.
        ask: u64,
        decision: PermissionAnswer,
    },
    ImportSession {
        path: PathBuf,
    },
    ExportChannel {
        #[serde(default)]
        channel: Option<uuid::Uuid>,
        #[serde(default)]
        dest: Option<PathBuf>,
    },
    Status,
    /// Delete the channels of workspaces whose directory has gone. `dry_run` counts
    /// them without deleting.
    Vacuum {
        #[serde(default)]
        dry_run: bool,
    },
    /// Stop hosting and exit. `force` interrupts in-flight turns.
    Shutdown {
        #[serde(default)]
        force: bool,
    },

    // ---- server → client ----
    Welcome {
        protocol: u32,
        info: ServerInfo,
    },
    /// The `Catalogue` reply. Named apart from the request because an enum cannot
    /// hold two variants called `Catalogue`.
    CatalogueReply {
        workspaces: Vec<WorkspaceEntry>,
        channels: Vec<ChannelEntry>,
    },
    Created {
        channel: ChannelEntry,
    },
    /// A successful export: where the file landed.
    Exported {
        channel: uuid::Uuid,
        path: PathBuf,
    },
    StripReply {
        channels: Vec<uuid::Uuid>,
    },
    Detached {
        channel: uuid::Uuid,
    },
    StatusReply {
        info: ServerInfo,
    },
    /// The `Vacuum` reply: how many channels were (or would be) removed.
    Vacuumed {
        channels: usize,
    },
    Ok,
    Error {
        message: String,
    },
    /// The channel this client is attached to went away (deleted, or its host died).
    ChannelGone {
        channel: uuid::Uuid,
        reason: String,
    },
    /// Something worth showing that is not a failure: "server shutting down",
    /// version drift, a channel that had to be recovered.
    Notice {
        message: String,
    },
}

impl Control {
    /// A short name for logs and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            Control::Hello { .. } => "hello",
            Control::Catalogue { .. } => "catalogue",
            Control::CreateChannel { .. } => "create_channel",
            Control::Attach { .. } => "attach",
            Control::Detach { .. } => "detach",
            Control::SetStrip { .. } => "set_strip",
            Control::Strip => "strip",
            Control::SendTo { .. } => "send_to",
            Control::PermissionDecide { .. } => "permission_decide",
            Control::ImportSession { .. } => "import_session",
            Control::ExportChannel { .. } => "export_channel",
            Control::Status => "status",
            Control::Vacuum { .. } => "vacuum",
            Control::Shutdown { .. } => "shutdown",
            Control::Welcome { .. } => "welcome",
            Control::CatalogueReply { .. } => "catalogue_reply",
            Control::Created { .. } => "created",
            Control::Exported { .. } => "exported",
            Control::StripReply { .. } => "strip_reply",
            Control::Detached { .. } => "detached",
            Control::StatusReply { .. } => "status_reply",
            Control::Vacuumed { .. } => "vacuumed",
            Control::Ok => "ok",
            Control::Error { .. } => "error",
            Control::ChannelGone { .. } => "channel_gone",
            Control::Notice { .. } => "notice",
        }
    }

    /// Whether this is a client→server message. The connection handler needs it to
    /// refuse a client that tries to send a reply.
    pub fn is_request(&self) -> bool {
        matches!(
            self,
            Control::Hello { .. }
                | Control::Catalogue { .. }
                | Control::CreateChannel { .. }
                | Control::Attach { .. }
                | Control::Detach { .. }
                | Control::SetStrip { .. }
                | Control::Strip
                | Control::SendTo { .. }
                | Control::PermissionDecide { .. }
                | Control::ImportSession { .. }
                | Control::ExportChannel { .. }
                | Control::Status
                | Control::Vacuum { .. }
                | Control::Shutdown { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> ClientHello {
        ClientHello {
            protocol_min: PROTOCOL_MIN,
            protocol_max: PROTOCOL_MAX,
            client: "test".into(),
            pid: 42,
        }
    }

    fn one_of_each() -> Vec<Control> {
        let channel = uuid::Uuid::from_u128(7);
        vec![
            Control::Hello { hello: hello() },
            Control::Catalogue {
                workspace: Some(PathBuf::from("/w")),
                all: false,
            },
            Control::CreateChannel {
                workspace: PathBuf::from("/w"),
                config: Some(PathBuf::from("/cfg.kdl")),
                grants: shuvarie_config::TrustGrants::all(),
                transient: false,
                parent: Some(channel),
                approval: shuvarie_db::ApprovalPolicy::Allow,
            },
            Control::Attach {
                channel,
                role: ViewRole::Watch,
                events: "shuvarie-one-shot-xyz".into(),
            },
            Control::Detach { channel },
            Control::SetStrip {
                channels: vec![channel],
            },
            Control::Strip,
            Control::SendTo {
                from: Some(channel),
                to: channel,
                text: "hello".into(),
            },
            Control::PermissionDecide {
                channel,
                ask: 7,
                decision: PermissionAnswer::AllowSession,
            },
            Control::PermissionDecide {
                channel,
                ask: 7,
                decision: PermissionAnswer::AllowSession,
            },
            Control::ImportSession {
                path: PathBuf::from("/c.json"),
            },
            Control::ExportChannel {
                channel: Some(channel),
                dest: None,
            },
            Control::Status,
            Control::Vacuum { dry_run: false },
            Control::Shutdown { force: true },
            Control::Welcome {
                protocol: PROTOCOL_MAX,
                info: ServerInfo::default(),
            },
            Control::CatalogueReply {
                workspaces: vec![WorkspaceEntry {
                    id: channel,
                    path: PathBuf::from("/w"),
                    name: "w".into(),
                    last_used_at_ms: 1,
                    channel_count: 2,
                }],
                channels: vec![ChannelEntry {
                    id: channel,
                    name: "brisk-falcon".into(),
                    title: "t".into(),
                    workspace: PathBuf::from("/w"),
                    parent_id: None,
                    kind: "root".into(),
                    approval: "ask".into(),
                    updated_at_ms: 3,
                    message_count: 4,
                    hosted: true,
                }],
            },
            Control::Created {
                channel: ChannelEntry {
                    id: channel,
                    name: "n".into(),
                    title: "t".into(),
                    workspace: PathBuf::from("/w"),
                    parent_id: None,
                    kind: "root".into(),
                    approval: "ask".into(),
                    updated_at_ms: 0,
                    message_count: 0,
                    hosted: true,
                },
            },
            Control::Detached { channel },
            Control::Exported {
                channel,
                path: PathBuf::from("/tmp/c.json"),
            },
            Control::StatusReply {
                info: ServerInfo::default(),
            },
            Control::Vacuumed { channels: 2 },
            Control::Ok,
            Control::Error {
                message: "boom".into(),
            },
            Control::ChannelGone {
                channel,
                reason: "host died".into(),
            },
            Control::Notice {
                message: "bye".into(),
            },
        ]
    }

    /// Guard rail 1: every variant survives a JSON round trip. A new variant whose
    /// payload is not serde-clean fails here rather than on a user's socket.
    #[test]
    fn every_control_variant_round_trips_through_json() {
        for control in one_of_each() {
            let json = serde_json::to_string(&control).unwrap();
            let back: Control = serde_json::from_str(&json).unwrap();
            assert_eq!(back, control, "{json}");
        }
    }

    /// A request and a reply are distinguishable, so the handler can refuse a
    /// client that sends a reply.
    #[test]
    fn requests_and_replies_are_distinguishable() {
        for control in one_of_each() {
            let expect_request = matches!(
                control,
                Control::Hello { .. }
                    | Control::Catalogue { .. }
                    | Control::CreateChannel { .. }
                    | Control::Attach { .. }
                    | Control::Detach { .. }
                    | Control::SetStrip { .. }
                    | Control::Strip
                    | Control::SendTo { .. }
                    | Control::PermissionDecide { .. }
                    | Control::ImportSession { .. }
                    | Control::ExportChannel { .. }
                    | Control::Status
                    | Control::Vacuum { .. }
                    | Control::Shutdown { .. }
            );
            assert_eq!(control.is_request(), expect_request, "{control:?}");
        }
    }

    /// Guard rail 2: a packet from the first release still decodes, so a new server
    /// is readable by an old client. This is the golden packet — when a field is
    /// added, extend it with `#[serde(default)]` and add a second fixture.
    #[test]
    fn golden_packets_from_the_first_release_still_decode() {
        let attach = r#"{"op":"attach","channel":"017f22e2-79b0-7cc3-98c4-dc0c0c07398f","role":"control","events":"one-shot"}"#;
        let control: Control = serde_json::from_str(attach).unwrap();
        assert!(matches!(control, Control::Attach { ref role, .. } if role.is_control()));

        // A reply whose optional fields the old server never sent.
        let reply = r#"{"op":"catalogue_reply","workspaces":[],"channels":[]}"#;
        let control: Control = serde_json::from_str(reply).unwrap();
        assert!(matches!(control, Control::CatalogueReply { .. }));

        // `#[serde(default)]` fields may be absent entirely.
        let hello =
            r#"{"op":"hello","hello":{"protocol_min":1,"protocol_max":1,"client":"old","pid":9}}"#;
        assert!(matches!(
            serde_json::from_str::<Control>(hello).unwrap(),
            Control::Hello { .. }
        ));
    }

    #[test]
    fn protocol_negotiation_picks_the_highest_shared_version() {
        let client = ClientHello {
            protocol_min: 1,
            protocol_max: 3,
            client: "c".into(),
            pid: 1,
        };
        assert_eq!(client.negotiate(1, 2).unwrap(), 2);
        assert_eq!(client.negotiate(2, 9).unwrap(), 3);
        // No overlap names both ranges and the fix.
        let error = client.negotiate(4, 5).unwrap_err();
        assert!(
            error.contains("1..=3") && error.contains("4..=5"),
            "{error}"
        );
        assert!(error.contains("server restart"), "{error}");
    }
}
