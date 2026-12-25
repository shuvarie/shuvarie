use std::collections::{BTreeSet, HashMap, HashSet};

use shuvarie_db::{ReasoningSegment, StoredMessage, StoredScroll, StoredSession, TextSegment};
use shuvarie_llm::{ChatMsg, ChatToolCall, ChatToolResult};
use shuvarie_llm::{Role, TokenUsage};

use crate::tool_record::ToolRecord;

/// One entry of the session's per-model usage: the model's assisted-by code
/// (the catalog's `org/model`, or the configured id for a custom model) plus
/// the non-Default scene that first used it (`None` when the model has only
/// served the Default scene). Deduped by code, ordered by first use; drives the
/// `/assisted-by` popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsage {
    pub code: String,
    pub scene: Option<String>,
}

/// A stored message's main-request usage: the persisted `request` payload when
/// the turn carried one, else the row's usage columns (older sessions and
/// redone turns persisted only the combined per-row totals). Rows without any
/// reported usage yield `None`.
fn request_usage_of(m: &StoredMessage) -> Option<TokenUsage> {
    if m.request.total_tokens.unwrap_or(0) > 0 {
        return Some(m.request);
    }
    let usage = TokenUsage::new()
        .input_tokens(Some(m.input_tokens))
        .output_tokens(Some(m.output_tokens))
        .total_tokens(Some(m.total_tokens))
        .cached_input_tokens(Some(m.cached_input_tokens))
        .reasoning_tokens(Some(m.reasoning_tokens));
    (usage.total_tokens.unwrap_or(0) > 0).then_some(usage)
}

/// The turn's display metadata on the active path: which model produced the
/// reply, under which scene, and how long the turn took. Keyed by dense
/// message index (like `reasoning` / `text_segments`) and rendered by the TUI
/// as the dimmed footer under an assistant turn. Rebuilt from the stored rows
/// on load and extended by live commits, so a reloaded session's turns keep
/// their footer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageMeta {
    /// The model's assisted-by code: the catalog's `org/model`, or the
    /// configured id for a custom model; `None` when the row predates
    /// attribution.
    pub model_code: Option<String>,
    /// Scene name; `None` = the built-in Default scene. Only meaningful
    /// alongside a `model_code`.
    pub scene: Option<String>,
    /// Wall-clock turn duration in milliseconds (prompt accepted → reply
    /// committed); `None` when the turn's timing is not known.
    pub duration_ms: Option<u64>,
}

impl MessageMeta {
    /// Nothing is known about the turn, so there is no footer to render: a
    /// scene with no model code annotates nothing.
    pub fn is_empty(&self) -> bool {
        self.model_code.is_none() && self.duration_ms.is_none()
    }

    /// The scene name as displayed: an empty scene is the Default one.
    pub fn scene_name(&self) -> Option<&str> {
        self.scene.as_deref().filter(|scene| !scene.is_empty())
    }
}

/// One tool call attached to a tree node (popup display).
#[derive(Debug, Clone)]
pub struct TreeNodeTool {
    pub name: String,
    pub ok: bool,
    pub killed: bool,
    pub worker: Option<String>,
}

/// A node of the session tree: one stored message (a user prompt, an
/// assistant reply, or a compaction summary) with its parent link and tool
/// calls. The active path runs from the leaf up through `parent` links.
#[derive(Debug, Clone)]
pub struct TreeNode {
    pub id: u64,
    pub parent: Option<u64>,
    pub role: Role,
    pub seq: u64,
    pub content: String,
    pub summary: bool,
    pub interrupted: bool,
    pub tools: Vec<TreeNodeTool>,
    /// Attachment metadata carried by the message (images, documents); the
    /// blob bytes load separately from the store.
    pub attachments: Vec<shuvarie_llm::Attachment>,
    /// The node lies on the active path (the conversation currently shown).
    pub on_path: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Session {
    pub id: Option<uuid::Uuid>,
    pub title: Option<String>,
    /// The active path (root → tip) as chat messages. Forks and reloads
    /// rebuild it from the tree; live appends extend the tip.
    pub messages: Vec<ChatMsg>,
    pub reasoning: HashMap<u64, Vec<ReasoningSegment>>,
    /// The turn's text runs keyed by dense message index, with the tool-call
    /// positions they streamed at; drives the reload interleave.
    pub text_segments: HashMap<u64, Vec<TextSegment>>,
    pub interrupted: HashMap<u64, bool>,
    /// Per-turn display metadata of the active path's messages (model, scene,
    /// duration), keyed by dense message index.
    pub message_meta: HashMap<u64, MessageMeta>,
    /// Tool calls belonging to the active path, keyed by dense message index.
    pub tool_records: Vec<ToolRecord>,
    pub tokens: u64,
    pub cost: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    /// Dense indices (within `messages`) of the summary nodes on the active
    /// path. `history_for_send` drops everything before the newest one.
    pub summaries: BTreeSet<u64>,
    /// The checkpoint standing in for the rows before its cut, when the session
    /// has been compacted.
    ///
    /// It is not part of `messages`: a compaction no longer rewrites the
    /// transcript, so this row is off the message tree and only the request view
    /// puts it in front of the kept tail ([`Self::history_for_send_until`]).
    /// Undoing a compaction is therefore a pointer write, and the whole history
    /// stays navigable while it is compacted.
    pub checkpoint: Option<Checkpoint>,
    /// The full stored tree (all branches, not just the active path); drives
    /// the `/tree` popup. Only populated on load.
    pub nodes: Vec<TreeNode>,
    /// DB id of the active path's tip: the parent new appends hang from.
    pub leaf_id: Option<u64>,
    /// The session's active scene; `None` = the built-in default scene.
    pub scene: Option<String>,
    /// The scene the model was last told about — what the DB `sessions.scene`
    /// column holds. Differs from `scene` only inside the deferral window
    /// after a mid-session switch: the switch moves `scene` at once, while
    /// the announce (interlude injection + DB write) waits for the first
    /// request under it. Seeded from storage on load and kept in step by the
    /// announce.
    pub announced_scene: Option<String>,
    /// Usage of the most recent main-stream request against the current
    /// post-compaction conversation. Maintained live by the turn loop (every
    /// main-stream usage report) and seeded from storage on load — only from
    /// requests made after the newest compaction summary, since earlier usage
    /// describes the conversation the summary replaced. The next turn seeds
    /// the LLM's measured compaction trigger and the sidebar's context anchor
    /// from it.
    pub last_usage: Option<TokenUsage>,
    /// Per-model usage on the active path, deduped by model code and ordered
    /// by first use; `scene` carries the first non-Default scene the model
    /// served. Rebuilt from the stored rows on load; live turns extend it.
    pub models_used: Vec<ModelUsage>,
    /// Chat pane scroll position persisted at the last leave of the session;
    /// the TUI seeds its scroll engine from it when the session loads.
    pub scroll: StoredScroll,
}

/// The request that resumes the active path's last turn after a failed
/// attempt: a turn retry (a connection drop, a worker failure) or an overflow
/// auto-continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnResume {
    /// The attempt produced no reply to continue from: the turn's stored
    /// prompt is replayed as the request's prompt, with the
    /// summary-truncated history before it. The prompt's node is not part of
    /// `prior`, so re-sending its attachments is the caller's to arrange.
    Replay { prompt: String, prior: Vec<ChatMsg> },
    /// The attempt left a reply row on the active path after the turn's
    /// prompt: the whole active path — the prompt node included, an empty tip
    /// dropped — is the request's conversation, so the model continues the
    /// interrupted turn instead of replaying it from its prompt. A replay redid
    /// the work the attempt had already finished and, for a session whose turn
    /// is its first prompt (the common single-task session), re-sent the whole
    /// task with no history at all — the model read it as a fresh request and
    /// started the task over. The resume re-sends the path with its *last*
    /// message promoted to the request's prompt, so nothing at all is appended
    /// to the conversation. A tip that only reasoned or ran tools is dropped
    /// when it left no tool activity behind either, since a blank assistant
    /// message with nothing to replay carries nothing.
    Continue { prior: Vec<ChatMsg> },
}

/// The checkpoint a compacted session sends in place of its older messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    /// The checkpoint row's id.
    pub id: u64,
    pub content: String,
    /// The dense index of the first row kept verbatim. Everything before it is
    /// represented by this checkpoint and is not sent.
    pub cut: usize,
    /// The row's session-wide sequence. Every message a request was measured
    /// against was written before it, which is what tells a pre-compaction usage
    /// report from a post-compaction one.
    pub seq: u64,
}

/// The reply row an interrupted turn attempt left on the active path, ready to
/// be continued by the retried attempt.
///
/// A failed attempt persists what it produced before the cut (its text runs,
/// reasoning, completed tool calls) as an interrupted row. Instead of starting
/// a second reply row under it, the resumed attempt appends to this one — runs
/// and calls alike — so a turn that finally succeeds commits a single reply
/// row, the one a turn that never failed would have written. The row's
/// interrupted marker is cleared when the retry lands.
#[derive(Debug, Clone, Default)]
pub(crate) struct Continuation {
    /// The DB row of the partial reply.
    pub message_id: u64,
    /// The row's dense index on the active path.
    pub seq: u64,
    /// The text runs the cut attempt streamed, with their tool-call
    /// boundaries.
    pub text_segments: Vec<TextSegment>,
    /// The reasoning segments the cut attempt produced.
    pub reasoning: Vec<ReasoningSegment>,
    /// The calls the cut attempt completed, in return order, already recorded
    /// on the active path.
    pub tool_records: Vec<ToolRecord>,
    /// The resumed request re-sends the row's trailing text run as its own
    /// assistant prompt (a prefill), so the model picks the sentence back up
    /// exactly where it stopped: the resumed deltas then continue that run
    /// directly instead of opening a new one. Set by the resume, not here.
    pub prefilled: bool,
}

/// The request that resumes the active path's last turn, and the reply row the
/// resumed attempt fills.
///
/// There is one derivation for every resume. A turn retry after a failed
/// attempt and the auto-continue after a context overflow differ in what the
/// *pane* shows — an overflow reloads the compacted history — never in what the
/// model is asked or which row the answer lands in.
///
/// The plan appends nothing to the conversation: the turn's own path is re-sent
/// with its last message promoted to the request's prompt, so the model reads a
/// conversation that stops exactly where it stopped — no error notice, no
/// resume cue, no repeated task — and carries on from there.
pub(crate) struct ResumePlan {
    /// The request's own last message: the turn's prompt re-sent, the tool
    /// results answering its last batch, or its trailing text run as an
    /// assistant prefill.
    pub prompt: ChatMsg,
    /// The history preceding `prompt`, truncated at the newest summary.
    pub prior: Vec<ChatMsg>,
    /// Attachment metadata for a re-sent prompt. Tool results and a prefill
    /// never carry any; a replayed turn's prompt carries its own.
    pub prompt_metas: Vec<shuvarie_llm::Attachment>,
    /// The interrupted reply row this attempt fills instead of appending a new
    /// one. `None` when the attempt produced no reply row: the plan replays the
    /// turn's prompt and the attempt writes a fresh reply.
    pub continuation: Option<Continuation>,
}

impl ResumePlan {
    /// Plan the resume of `session`'s last turn. `None` when the active path has
    /// no user turn to resume.
    pub(crate) fn of(session: &Session) -> Option<Self> {
        // Every resume continues the interrupted reply row when the attempt
        // left one. A second row under the partial would split one sentence
        // across two assistant messages and leave the reloaded session with an
        // orphaned half-reply — and an overflow auto-continue ends on a partial
        // prefill just as a retry does.
        let continuation = session.resume_continuation();
        match session.last_turn_resume()? {
            TurnResume::Replay { prompt, prior } => Some(Self {
                prompt: ChatMsg::user(prompt),
                prior,
                // A replay re-sends the turn's stored prompt, which the leaf no
                // longer reaches: its attachment metadata must ride the retried
                // request explicitly — pruned blobs arrive metadata-only.
                prompt_metas: session
                    .last_user_node()
                    .map(|node| node.attachments.clone())
                    .unwrap_or_default(),
                continuation,
            }),
            TurnResume::Continue { mut prior } => {
                // The path's last message becomes the request's prompt; the rest
                // is history.
                let prompt = prior.pop()?;
                // Only a re-sent prompt carries attachments of its own (tool
                // results and a prefill never do).
                let prompt_metas = if prompt.is_user_prompt() {
                    prompt.attachments.clone()
                } else {
                    Vec::new()
                };
                let continuation = continuation.map(|mut continuation| {
                    // An assistant prompt re-sends the reply's trailing run, so
                    // the resumed text continues that run mid-way.
                    continuation.prefilled = prompt.role == Role::Assistant;
                    continuation
                });
                Some(Self {
                    prompt,
                    prior,
                    prompt_metas,
                    continuation,
                })
            }
        }
    }
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_stored(stored: StoredSession) -> Self {
        let mut nodes: Vec<TreeNode> = stored
            .messages
            .iter()
            .map(|m| TreeNode {
                id: m.id,
                parent: m.parent_id,
                role: m.role.into(),
                seq: m.seq,
                content: m.content.clone(),
                summary: m.summary,
                interrupted: m.interrupted,
                tools: Vec::new(),
                attachments: m.attachments.clone(),
                on_path: false,
            })
            .collect();
        let mut tools_by_msg: HashMap<u64, Vec<TreeNodeTool>> = HashMap::new();
        for tc in &stored.tool_calls {
            tools_by_msg
                .entry(tc.message_id)
                .or_default()
                .push(TreeNodeTool {
                    name: tc.name.clone(),
                    ok: tc.ok,
                    killed: tc.killed,
                    worker: tc.worker.clone(),
                });
        }
        for node in &mut nodes {
            if let Some(tools) = tools_by_msg.remove(&node.id) {
                node.tools = tools;
            }
        }
        let by_id: HashMap<u64, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();

        // The active tip: `Some(EMPTY_LEAF)` marks a cleared (empty) path; a
        // stored leaf that still resolves wins; otherwise — legacy unset or
        // dangling — the newest message by seq.
        let newest = || {
            nodes
                .iter()
                .enumerate()
                .max_by_key(|(_, n)| n.seq)
                .map(|(i, _)| i)
        };
        let leaf_pos = match stored.leaf_id {
            Some(shuvarie_db::EMPTY_LEAF) => None,
            Some(id) => by_id.get(&id).copied().or_else(newest),
            None => newest(),
        };

        // Walk leaf → root, reversing into path order. The `seen` guard makes
        // a corrupt parent cycle terminate instead of looping.
        let mut path_ids: Vec<u64> = Vec::with_capacity(nodes.len());
        let mut seen: HashSet<u64> = HashSet::new();
        if let Some(pos) = leaf_pos {
            let mut cur = Some(nodes[pos].id);
            while let Some(id) = cur {
                if !seen.insert(id) {
                    break;
                }
                path_ids.push(id);
                cur = by_id.get(&id).copied().and_then(|p| nodes[p].parent);
            }
            path_ids.reverse();
            for id in &path_ids {
                if let Some(&pos) = by_id.get(id) {
                    nodes[pos].on_path = true;
                }
            }
        }
        let dense_of: HashMap<u64, usize> = path_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i))
            .collect();

        // The checkpoint is resolved before usage is read: a request made before
        // the cut describes the conversation the checkpoint replaced, so it must
        // not seed the measured trigger against a history that just shrank.
        let checkpoint = stored.summary_id.and_then(|id| {
            let row = stored.messages.iter().find(|m| m.id == id)?;
            let content = row.content.clone();
            let seq = row.seq;
            let cut = match stored.summary_cut_id {
                // A cut that is no longer on the path means the boundary is
                // dangling. Sending a checkpoint whose tail is gone would lose
                // the conversation between them, so the session sends all of it
                // instead — the same rule a missing checkpoint follows.
                Some(cut_id) => dense_of.get(&cut_id).copied()?,
                // A session compacted before cuts existed keeps everything after
                // its checkpoint.
                None => 0,
            };
            Some(Checkpoint {
                id,
                content,
                cut,
                seq,
            })
        });

        let mut s = Self {
            id: Some(stored.id),
            title: Some(stored.title),
            leaf_id: path_ids.last().copied(),
            announced_scene: stored.scene.clone(),
            scene: stored.scene,
            scroll: stored.scroll,
            ..Self::default()
        };
        // Usage anchoring: a request describes the conversation **it** was sent
        // with. Rows written after the newest checkpoint were measured against a
        // history the checkpoint has since replaced, so seeding the trigger from
        // one re-arms it with the pre-compaction size and compacts again at once.
        // The test is therefore on the rows' `seq`, which is session-wide and
        // monotonic: only requests written after the checkpoint itself qualify.
        let mut newest_checkpoint_seq: Option<u64> = path_ids
            .iter()
            .map(|id| &stored.messages[by_id[id]])
            .filter(|message| message.summary)
            .map(|message| message.seq)
            .max();
        if let Some(checkpoint) = &checkpoint {
            let seq = checkpoint.seq;
            newest_checkpoint_seq =
                Some(newest_checkpoint_seq.map_or(seq, |newest| newest.max(seq)));
        }
        for (idx, id) in path_ids.iter().enumerate() {
            let m = &stored.messages[by_id[id]];
            s.input_tokens = s.input_tokens.saturating_add(m.input_tokens);
            s.output_tokens = s.output_tokens.saturating_add(m.output_tokens);
            s.tokens = s.tokens.saturating_add(m.total_tokens);
            s.reasoning_tokens = s.reasoning_tokens.saturating_add(m.reasoning_tokens);
            s.cached_tokens = s.cached_tokens.saturating_add(m.cached_input_tokens);
            s.cost += m.cost;
            s.messages.push(ChatMsg {
                role: m.role.into(),
                content: m.content.clone(),
                attachments: m.attachments.clone(),
                // Stored rows carry text alone: a turn's tool activity lives in
                // its tool records and is spliced back in when a request is
                // built (`replay_tool_activity`).
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            });
            let idx = idx as u64;
            if !m.reasoning.is_empty() {
                s.reasoning.insert(idx, m.reasoning.clone());
            }
            if !m.text_segments.is_empty() {
                s.text_segments.insert(idx, m.text_segments.clone());
            }
            if m.interrupted {
                s.interrupted.insert(idx, true);
            }
            if m.summary {
                s.summaries.insert(idx);
            } else if newest_checkpoint_seq.is_none_or(|seq| m.seq > seq)
                && let Some(usage) = request_usage_of(m)
            {
                s.last_usage = Some(usage);
            }
            if !m.summary {
                s.record_model_use(m.model_code.as_deref(), m.scene.as_deref());
                let meta = MessageMeta {
                    model_code: m.model_code.clone(),
                    scene: m.scene.clone(),
                    duration_ms: m.duration_ms,
                };
                if !meta.is_empty() {
                    s.message_meta.insert(idx, meta);
                }
            }
        }
        s.tool_records = stored
            .tool_calls
            .iter()
            .filter_map(|tc| {
                let idx = dense_of.get(&tc.message_id).copied()?;
                let mut record = ToolRecord::from_stored(tc.clone());
                record.message_seq = idx as u64;
                Some(record)
            })
            .collect();
        s.checkpoint = checkpoint;
        // A checkpoint is off the message tree, so it would otherwise appear in
        // the `/tree` popup as a root with nothing under it. Only that row is
        // dropped: a summary a fork spliced into the tree is a branch head the
        // popup is meant to show.
        let checkpoint_id = s.checkpoint.as_ref().map(|checkpoint| checkpoint.id);
        nodes.retain(|node| node.on_path || Some(node.id) != checkpoint_id);
        s.nodes = nodes;
        s
    }

    pub fn clear(&mut self) {
        self.id = None;
        self.title = None;
        self.messages.clear();
        self.reasoning.clear();
        self.text_segments.clear();
        self.interrupted.clear();
        self.message_meta.clear();
        self.tool_records.clear();
        self.tokens = 0;
        self.cost = 0.0;
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.reasoning_tokens = 0;
        self.cached_tokens = 0;
        self.summaries.clear();
        self.checkpoint = None;
        self.nodes.clear();
        self.leaf_id = None;
        self.scene = None;
        self.announced_scene = None;
        self.last_usage = None;
        self.models_used.clear();
        self.scroll = StoredScroll::default();
    }

    pub fn push_user(&mut self, content: impl Into<String>) {
        self.messages.push(ChatMsg::user(content));
    }

    /// `push_user` carrying attachment metadata (resolved and prepared by
    /// the turn's resolve step before anything persists).
    pub fn push_user_with(
        &mut self,
        content: impl Into<String>,
        attachments: Vec<shuvarie_llm::Attachment>,
    ) {
        let mut msg = ChatMsg::user(content);
        msg.attachments = attachments;
        self.messages.push(msg);
    }

    pub fn push_assistant(&mut self, content: impl Into<String>) {
        self.messages.push(ChatMsg::assistant(content));
    }

    /// Record one model use against the session: deduped by assisted-by code,
    /// ordered by first use, with the first non-Default scene kept as the
    /// annotation. A `None` code (no model id was attributed) is a no-op.
    pub fn record_model_use(&mut self, model_code: Option<&str>, scene: Option<&str>) {
        let Some(code) = model_code else {
            return;
        };
        let scene = scene.filter(|scene| !scene.is_empty()).map(str::to_string);
        match self.models_used.iter_mut().find(|u| u.code == code) {
            Some(entry) => {
                if entry.scene.is_none() {
                    entry.scene = scene;
                }
            }
            None => self.models_used.push(ModelUsage {
                code: code.to_string(),
                scene,
            }),
        }
    }

    /// The active path's last user prompt node, if any.
    pub fn last_user_node(&self) -> Option<&TreeNode> {
        self.nodes
            .iter()
            .rev()
            .find(|n| n.on_path && n.role == Role::User)
    }

    /// The request that resumes a failed turn: the attempt's own output must
    /// reach the retried request — leaving it out is what makes a retried
    /// turn replay from its prompt and redo work the attempt had already
    /// finished.
    ///
    /// An assistant tip is the failed attempt's own reply row — the model's
    /// progress log for the turn, which the replayed request rebuilds from the
    /// row's text runs and tool records. A tip that produced neither text nor a
    /// tool call is empty and dropped, since a blank assistant message carries
    /// nothing. Either way the request continues the turn
    /// ([`TurnResume::Continue`]): the whole active path — summary-truncated,
    /// prompt node included, an empty tip dropped — rides the history, so the
    /// model picks the work already on the branch back up instead of reading
    /// the turn's prompt as a fresh request. Only a path whose tip is the user
    /// prompt itself — the attempt left no reply row at all — replays that
    /// prompt ([`TurnResume::Replay`]) with the history before it
    /// ([`Self::history_for_send_until`]). `None` when the path has no user
    /// prompt to resume from.
    pub fn last_turn_resume(&self) -> Option<TurnResume> {
        if let Some(tip) = self.messages.last()
            && tip.role == Role::Assistant
        {
            let tip_idx = self.messages.len() - 1;
            let carries_activity = self
                .tool_records
                .iter()
                .any(|record| record.message_seq as usize == tip_idx);
            let end = if tip.content.is_empty() && !carries_activity {
                tip_idx
            } else {
                self.messages.len()
            };
            let prior = self.history_for_send_until(end);
            // A lone empty assistant row has no turn behind it to resume.
            if prior.iter().any(ChatMsg::is_user_prompt) {
                return Some(TurnResume::Continue { prior });
            }
        }
        let end = self.messages.iter().rposition(|m| m.role == Role::User)?;
        Some(TurnResume::Replay {
            prompt: self.messages[end].content.clone(),
            prior: self.history_for_send_until(end),
        })
    }

    /// The interrupted reply row a resume continues, when the active path's tip
    /// is an assistant row: its DB id, dense index and the runs/calls the cut
    /// attempt left. The resumed attempt appends to that row instead of writing
    /// a second reply under it, so a turn that finally succeeds commits exactly
    /// the reply a turn that never failed would have — retry and overflow
    /// auto-continue alike ([`ResumePlan::of`]). `None` when the turn failed
    /// before producing a reply row — its prompt is then the tip and there is
    /// nothing to continue — or when the tip is a compaction summary rather than
    /// a reply.
    pub(crate) fn resume_continuation(&self) -> Option<Continuation> {
        let seq = self.messages.len().checked_sub(1)?;
        if self.messages[seq].role != Role::Assistant {
            return None;
        }
        // The path's tip node is the leaf (`from_stored` walks it from there),
        // and a compaction summary is an assistant row too — but not a reply.
        let message_id = self.leaf_id?;
        if self
            .nodes
            .iter()
            .any(|node| node.id == message_id && node.summary)
        {
            return None;
        }
        let seq = seq as u64;
        // A row from before text segments were stored (or one persisted by a
        // path that did not record runs) still has its joined `content`: keep
        // it as a single run so the resumed attempt appends after it instead
        // of the reply losing its partial.
        let mut text_segments = self.text_segments.get(&seq).cloned().unwrap_or_default();
        if text_segments.is_empty() && !self.messages[seq as usize].content.is_empty() {
            text_segments.push(TextSegment {
                after_tool: 0,
                text: self.messages[seq as usize].content.clone(),
            });
        }
        Some(Continuation {
            message_id,
            seq,
            text_segments,
            reasoning: self.reasoning.get(&seq).cloned().unwrap_or_default(),
            tool_records: self
                .tool_records
                .iter()
                .filter(|record| record.message_seq == seq)
                .cloned()
                .collect(),
            prefilled: false,
        })
    }

    /// The active path's first user prompt (root → tip): the source for LLM
    /// title drafting. Compaction summaries (assistant role) never match.
    pub fn first_user_prompt(&self) -> Option<&str> {
        self.messages
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.as_str())
    }

    pub fn last_assistant_interrupted(&self) -> bool {
        let Some(idx) = self
            .messages
            .iter()
            .rposition(|m| m.role == shuvarie_llm::Role::Assistant)
        else {
            return false;
        };
        self.interrupted
            .get(&(idx as u64))
            .copied()
            .unwrap_or(false)
    }

    pub fn add_usage(&mut self, usage: TokenUsage, cost: f64) {
        self.tokens = self.tokens.saturating_add(usage.total_tokens.unwrap_or(0));
        self.cost += cost;
        self.input_tokens = self
            .input_tokens
            .saturating_add(usage.input_tokens.unwrap_or(0));
        self.output_tokens = self
            .output_tokens
            .saturating_add(usage.output_tokens.unwrap_or(0));
        self.reasoning_tokens = self
            .reasoning_tokens
            .saturating_add(usage.reasoning_tokens.unwrap_or(0));
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(usage.cached_input_tokens.unwrap_or(0));
    }

    /// The session's cumulative usage as a [`TokenUsage`], for usage snapshots.
    pub fn usage(&self) -> TokenUsage {
        TokenUsage::new()
            .total_tokens(Some(self.tokens))
            .input_tokens(Some(self.input_tokens))
            .output_tokens(Some(self.output_tokens))
            .cached_input_tokens(Some(self.cached_tokens))
            .reasoning_tokens(Some(self.reasoning_tokens))
    }

    /// Build the chat history to send to the LLM for a new turn: everything
    /// before the pending user message (the active path's tip), truncated at
    /// the newest summary node — the summary replaces the history before it.
    /// Each assistant row that ran tools is expanded back into the
    /// assistant/tool-result run it stands for, so the request carries the
    /// earlier turns' tool activity and not just their text.
    pub fn history_for_send(&self) -> Vec<ChatMsg> {
        self.history_for_send_until(self.messages.len().saturating_sub(1))
    }

    /// [`Self::history_for_send`] over `messages[..end]` — the history
    /// preceding message index `end`, truncated at the newest summary inside
    /// the span. A turn resume passes the index of the turn's pending prompt
    /// so the partial assistant tip after it stays out of the retried
    /// request.
    ///
    /// A compacted session sends its checkpoint first and then every row from
    /// its cut: the rows before the cut stay in storage, navigable and
    /// undoable, but are not part of the request.
    pub fn history_for_send_until(&self, end: usize) -> Vec<ChatMsg> {
        if end == 0 {
            return Vec::new();
        }
        if let Some(checkpoint) = &self.checkpoint {
            let from = checkpoint.cut.min(end);
            let mut out = Vec::with_capacity(end - from + 1);
            out.push(ChatMsg::assistant(checkpoint.content.clone()));
            out.extend(self.replay_tool_activity(from, end));
            return out;
        }
        let begin = self
            .summaries
            .iter()
            .rev()
            .find(|&&s| (s as usize) < end)
            .map(|&s| s as usize)
            .unwrap_or(0);
        self.replay_tool_activity(begin, end)
    }

    /// The path span `messages[begin..end]` as a request sees it: every
    /// message as stored, except an assistant row that ran tools, which is
    /// expanded into the run it streamed as — a text-less assistant message
    /// plus its results when the row called tools before writing anything,
    /// then one assistant message per stored text run carrying the calls that
    /// run made, each followed by the results answering them.
    ///
    /// The run boundaries come from [`Session::text_segments`], whose
    /// `after_tool` counts the calls completed before each run started, and
    /// from [`Session::tool_records`], which hold the calls in the order they
    /// returned. A row from before text segments were stored falls back to its
    /// joined `content` as a single run of all its calls. Call ids are derived
    /// from the row and the call's position in it, so a call and the result
    /// answering it always pair.
    fn replay_tool_activity(&self, begin: usize, end: usize) -> Vec<ChatMsg> {
        let mut out: Vec<ChatMsg> = Vec::with_capacity(end - begin + self.tool_records.len());
        for idx in begin..end {
            let msg = &self.messages[idx];
            let tools: Vec<&ToolRecord> = self
                .tool_records
                .iter()
                .filter(|record| record.message_seq as usize == idx)
                .collect();
            if msg.role != Role::Assistant || tools.is_empty() {
                out.push(msg.clone());
                continue;
            }
            let joined;
            let segments: &[TextSegment] = match self.text_segments.get(&(idx as u64)) {
                Some(segments) if !segments.is_empty() => segments,
                _ => {
                    joined = [TextSegment {
                        after_tool: 0,
                        text: msg.content.clone(),
                    }];
                    &joined
                }
            };
            // Calls completed before the row's first run: the row called them
            // from a text-less assistant message that came first.
            let mut cursor = call_bound(segments.first().map(|s| s.after_tool), tools.len());
            if cursor > 0 {
                push_replayed_round(&mut out, idx, "", 0, cursor, &tools);
            }
            for (k, segment) in segments.iter().enumerate() {
                // The calls the run made run up to the next run's boundary, or
                // to the end of the row's calls when this is the last run.
                let boundary = segments
                    .get(k + 1)
                    .map_or(tools.len(), |s| call_bound(Some(s.after_tool), tools.len()));
                let next = boundary.max(cursor);
                push_replayed_round(&mut out, idx, &segment.text, cursor, next, &tools);
                cursor = next;
            }
        }
        out
    }
}

/// A stored `after_tool` run boundary clamped into the row's call list.
fn call_bound(after_tool: Option<u64>, calls: usize) -> usize {
    (after_tool.unwrap_or(0) as usize).min(calls)
}

/// Push one replayed step of an assistant row: the assistant message carrying
/// `text` and the calls `from..to` of the row, then — when the step called
/// anything — the user message carrying their results.
fn push_replayed_round(
    out: &mut Vec<ChatMsg>,
    message: usize,
    text: &str,
    from: usize,
    to: usize,
    tools: &[&ToolRecord],
) {
    let calls: Vec<ChatToolCall> = (from..to)
        .map(|at| replayed_call(message, at, tools[at]))
        .collect();
    out.push(ChatMsg::assistant_with(text, calls));
    if to > from {
        let results: Vec<ChatToolResult> = (from..to)
            .map(|at| replayed_result(message, at, tools[at]))
            .collect();
        out.push(ChatMsg::tool_results(results));
    }
}

/// The id a replayed call takes: its message's dense index plus its position in
/// that message's call list, stable across the session's requests so the result
/// answering it always pairs up.
fn replayed_call_id(message: usize, at: usize) -> String {
    format!("call_{message}_{at}")
}

fn replayed_call(message: usize, at: usize, record: &ToolRecord) -> ChatToolCall {
    ChatToolCall {
        id: replayed_call_id(message, at),
        name: record.name.clone(),
        args_json: record.args_json.clone(),
    }
}

fn replayed_result(message: usize, at: usize, record: &ToolRecord) -> ChatToolResult {
    ChatToolResult {
        call: replayed_call_id(message, at),
        name: record.name.clone(),
        output: replayed_output(record),
        is_error: !record.ok,
    }
}

/// The result text a replayed call reports: the recorded output, or a note when
/// the call returned nothing — an interrupted turn's cut-off call.
fn replayed_output(record: &ToolRecord) -> String {
    if !record.output.is_empty() {
        return record.output.clone();
    }
    if record.killed {
        "(no result — the call was cut off when its turn was interrupted)".to_string()
    } else {
        "(no output)".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_db::MsgRole;

    fn stored_message(seq: u64, role: MsgRole, content: &str) -> shuvarie_db::StoredMessage {
        shuvarie_db::StoredMessage {
            id: seq + 1,
            parent_id: None,
            role,
            content: content.to_string(),
            reasoning: Vec::new(),
            text_segments: Vec::new(),
            interrupted: false,
            seq,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            cost: 0.0,
            summary: false,
            request: TokenUsage::default(),
            model_code: None,
            scene: None,
            duration_ms: None,
            attachments: Vec::new(),
        }
    }

    fn stored_session(messages: Vec<shuvarie_db::StoredMessage>) -> shuvarie_db::StoredSession {
        shuvarie_db::StoredSession {
            scene: None,
            worktree: None,
            id: uuid::Uuid::now_v7(),
            title: "t".into(),
            provider: None,
            model: None,
            leaf_id: None,
            summary_id: None,
            summary_cut_id: None,
            prev_summary_id: None,
            prev_cut_id: None,
            messages,
            tool_calls: Vec::new(),
            scroll: shuvarie_db::StoredScroll::default(),
            created_at: jiff::Timestamp::now(),
            updated_at: jiff::Timestamp::now(),
        }
    }

    #[test]
    fn from_stored_seeds_last_usage_from_the_request_payload() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "hi"),
            stored_message(1, MsgRole::Assistant, "ok"),
        ]);
        stored.messages[1].input_tokens = 12_000;
        stored.messages[1].output_tokens = 200;
        stored.messages[1].total_tokens = 12_200;
        stored.messages[1].cached_input_tokens = 11_000;
        stored.messages[1].request = TokenUsage::new()
            .input_tokens(Some(20_000))
            .output_tokens(Some(200))
            .total_tokens(Some(20_200))
            .cached_input_tokens(Some(19_400));

        let session = Session::from_stored(stored);
        let last = session.last_usage.expect("request usage restored");
        assert_eq!(last.total_tokens, Some(20_200));
        assert_eq!(last.cached_input_tokens, Some(19_400));
    }

    #[test]
    fn from_stored_falls_back_to_row_usage_without_a_request_payload() {
        let mut stored = stored_session(vec![stored_message(0, MsgRole::Assistant, "ok")]);
        stored.messages[0].input_tokens = 500;
        stored.messages[0].output_tokens = 100;
        stored.messages[0].total_tokens = 600;

        let session = Session::from_stored(stored);
        let last = session.last_usage.expect("row usage restored");
        assert_eq!(last.total_tokens, Some(600));
    }

    #[test]
    fn from_stored_skips_summary_rows_and_pre_summary_usage_for_last_usage() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::Assistant, "ok"),
            stored_message(1, MsgRole::User, "summary"),
            stored_message(2, MsgRole::User, "again"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[2].id);
        stored.messages[0].total_tokens = 30;
        stored.messages[0].request = TokenUsage::new().total_tokens(Some(30));
        stored.messages[1].summary = true;
        stored.messages[1].total_tokens = 9_999;
        stored.messages[1].request = TokenUsage::new().total_tokens(Some(9_999));

        let session = Session::from_stored(stored);
        // Both usable rows predate the newest summary: the head they measured
        // was replaced by that summary, so nothing on the path describes the
        // current conversation and the anchor stays unset.
        assert!(session.last_usage.is_none());
    }

    #[test]
    fn from_stored_seeds_last_usage_from_post_summary_requests() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::Assistant, "ok"),
            stored_message(1, MsgRole::User, "summary"),
            stored_message(2, MsgRole::Assistant, "fresh"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[2].id);
        stored.messages[0].request = TokenUsage::new().total_tokens(Some(99_000));
        stored.messages[1].summary = true;
        stored.messages[2].request = TokenUsage::new().total_tokens(Some(3_000));

        let session = Session::from_stored(stored);
        let last = session.last_usage.expect("post-summary request restored");
        assert_eq!(
            last.total_tokens,
            Some(3_000),
            "pre-summary usage is ignored"
        );
    }

    /// Post-`/compact` layout: the summary is spliced mid-path and the kept
    /// tail hangs under it, but the tail's requests chronologically predate
    /// the summary (they measured the pre-compaction context).
    #[test]
    fn from_stored_seeds_last_usage_from_the_kept_compaction_tail() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "one"),
            stored_message(1, MsgRole::Assistant, "r1"),
            stored_message(2, MsgRole::User, "summary"),
            stored_message(3, MsgRole::User, "two"),
            stored_message(4, MsgRole::Assistant, "r2"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[4].id);
        stored.messages[1].request = TokenUsage::new().total_tokens(Some(30_000));
        stored.messages[2].summary = true;
        stored.messages[4].request = TokenUsage::new().total_tokens(Some(32_000));

        let session = Session::from_stored(stored);
        let last = session.last_usage.expect("kept-tail request restored");
        assert_eq!(last.total_tokens, Some(32_000));
    }

    #[test]
    fn from_stored_without_reported_usage_leaves_last_usage_none() {
        let stored = stored_session(vec![stored_message(0, MsgRole::User, "hi")]);
        let session = Session::from_stored(stored);
        assert!(session.last_usage.is_none());
    }

    #[test]
    fn from_stored_maps_text_segments_to_dense_indices() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "go"),
            stored_message(7, MsgRole::Assistant, "start\n\nresumed"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[1].id);
        stored.messages[1].text_segments = vec![
            shuvarie_db::TextSegment {
                after_tool: 0,
                text: "start".into(),
            },
            shuvarie_db::TextSegment {
                after_tool: 1,
                text: "\n\nresumed".into(),
            },
        ];

        let session = Session::from_stored(stored);
        let runs = session
            .text_segments
            .get(&1)
            .expect("segments keyed by dense index");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[1].after_tool, 1);
    }

    /// Chain helper: link each message to the previous one via `parent_id`.
    fn chain(messages: &mut [shuvarie_db::StoredMessage]) {
        for i in 1..messages.len() {
            messages[i].parent_id = Some(messages[i - 1].id);
        }
    }

    /// Record `checkpoint` as a compaction over `stored`, keeping everything
    /// from message index `cut` on. The row hangs from nothing: a checkpoint is
    /// not a link in the conversation chain.
    fn checkpoint_off_tree(
        stored: &mut shuvarie_db::StoredSession,
        mut checkpoint: shuvarie_db::StoredMessage,
        cut: usize,
    ) {
        // A checkpoint row is flagged as a summary, as `append_checkpoint` writes
        // it; only the pointers make it the view's first message.
        checkpoint.summary = true;
        stored.summary_cut_id = Some(stored.messages[cut].id);
        stored.summary_id = Some(checkpoint.id);
        stored.messages.push(checkpoint);
    }

    #[test]
    fn from_stored_walks_the_active_path_from_the_leaf() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "one"),
            stored_message(1, MsgRole::Assistant, "r1"),
            stored_message(2, MsgRole::User, "two"),
            stored_message(3, MsgRole::Assistant, "r2"),
            stored_message(3, MsgRole::User, "fork prompt"),
            stored_message(4, MsgRole::Assistant, "fork reply"),
        ]);
        chain(&mut stored.messages);
        // Fork: the last two messages branch off the first assistant.
        stored.messages[4].parent_id = Some(stored.messages[1].id);
        stored.messages[5].parent_id = Some(stored.messages[4].id);
        stored.leaf_id = Some(stored.messages[5].id);

        let session = Session::from_stored(stored);
        let path: Vec<&str> = session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(path, vec!["one", "r1", "fork prompt", "fork reply"]);
        assert_eq!(session.nodes.iter().filter(|n| n.on_path).count(), 4);
        let on_fork = session.nodes.iter().find(|n| n.content == "r2").unwrap();
        assert!(!on_fork.on_path);
    }

    #[test]
    fn from_stored_falls_back_to_newest_message_without_leaf() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "one"),
            stored_message(1, MsgRole::Assistant, "r1"),
        ]);
        chain(&mut stored.messages);

        let session = Session::from_stored(stored);
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[1].content, "r1");
    }

    #[test]
    fn from_stored_maps_attachments_to_the_path_messages_and_nodes() {
        let mut stored = stored_session(vec![stored_message(0, MsgRole::User, "see")]);
        stored.messages[0].attachments = vec![shuvarie_llm::Attachment {
            kind: shuvarie_llm::AttachmentKind::Image,
            name: "photo.png".into(),
            media_type: "image/png".into(),
            size: 2_000,
            sha256: "a2".repeat(32),
        }];

        let session = Session::from_stored(stored);
        assert_eq!(session.messages[0].attachments.len(), 1);
        assert_eq!(session.messages[0].attachments[0].name, "photo.png");
        assert_eq!(session.nodes[0].attachments.len(), 1);
        assert_eq!(session.nodes[0].attachments[0].sha256, "a2".repeat(32));
        // The node's copy is independent of the message's (no shared mutation).
        assert_ne!(
            session.nodes[0].attachments.as_ptr(),
            session.messages[0].attachments.as_ptr()
        );
    }

    #[test]
    fn from_stored_treats_a_cleared_leaf_as_an_empty_path() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "one"),
            stored_message(1, MsgRole::Assistant, "r1"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(shuvarie_db::EMPTY_LEAF);

        let session = Session::from_stored(stored);
        assert!(
            session.messages.is_empty(),
            "undoing the first prompt clears the chat"
        );
        assert!(session.nodes.iter().all(|n| !n.on_path));
        assert_eq!(session.leaf_id, None, "new appends hang from the root");
    }

    #[test]
    fn from_stored_uses_the_walked_tip_as_the_leaf() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "one"),
            stored_message(1, MsgRole::Assistant, "r1"),
        ]);
        chain(&mut stored.messages);

        let session = Session::from_stored(stored);
        assert_eq!(
            session.leaf_id,
            Some(2),
            "the fallback tip becomes the leaf"
        );
    }

    #[test]
    fn from_stored_excludes_forked_away_usage_and_tools() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "one"),
            stored_message(1, MsgRole::Assistant, "r1"),
            stored_message(2, MsgRole::User, "fork"),
        ]);
        chain(&mut stored.messages);
        stored.messages[1].input_tokens = 100;
        stored.messages[1].total_tokens = 100;
        stored.messages[2].parent_id = Some(stored.messages[0].id);
        stored.leaf_id = Some(stored.messages[0].id);
        let mut forked_tool = tool_call_of(stored.messages[2].id);
        forked_tool.name = "read_file".into();
        stored.tool_calls = vec![forked_tool];

        let session = Session::from_stored(stored);
        assert_eq!(session.tokens, 0, "forked-away branch usage excluded");
        assert!(session.tool_records.is_empty());
    }

    fn tool_call_of(message_id: u64) -> shuvarie_db::StoredToolCall {
        shuvarie_db::StoredToolCall {
            id: 9,
            message_id,
            session_id: uuid::Uuid::nil(),
            seq: 0,
            name: "read_file".into(),
            args_json: "{}".into(),
            output: String::new(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            file_change_json: String::new(),
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: String::new(),
        }
    }

    /// A compacted session sends its checkpoint and then the rows from its cut,
    /// and nothing before it — while the transcript those rows came from stays
    /// whole.
    #[test]
    fn history_for_send_projects_the_checkpoint_and_the_kept_tail() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "a2"),
            stored_message(4, MsgRole::User, "u3"),
            stored_message(5, MsgRole::Assistant, "a3"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[5].id);
        let checkpoint = stored_message(6, MsgRole::Assistant, "the checkpoint");
        checkpoint_off_tree(&mut stored, checkpoint, 1);
        let session = Session::from_stored(stored);
        // The whole path is still there: nothing was rewritten or reparented.
        assert_eq!(session.messages.len(), 6, "the transcript stays whole");
        let history: Vec<String> = session
            .history_for_send_until(6)
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(
            history,
            vec!["the checkpoint", "a1", "u2", "a2", "u3", "a3"],
            "the checkpoint leads and the rows before the cut are not sent"
        );
    }

    /// A checkpoint whose cut is gone describes rows that are not on the path
    /// any more. Sending it would drop everything between the two, so the session
    /// sends its whole transcript instead — the same rule a missing checkpoint
    /// follows.
    #[test]
    fn a_dangling_cut_sends_the_whole_transcript() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[1].id);
        let checkpoint = stored_message(2, MsgRole::Assistant, "the checkpoint");
        checkpoint_off_tree(&mut stored, checkpoint, 0);
        stored.summary_cut_id = Some(9_999);

        let session = Session::from_stored(stored);
        assert!(session.checkpoint.is_none(), "a dangling cut is dropped");
        let history: Vec<String> = session
            .history_for_send_until(2)
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(
            history,
            vec!["u1", "a1"],
            "the whole session, not a fragment"
        );
    }

    /// A checkpoint is not on the message tree, so it must not appear in the
    /// `/tree` popup as a root with nothing under it.
    #[test]
    fn a_checkpoint_stays_out_of_the_tree() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[1].id);
        let checkpoint = stored_message(2, MsgRole::Assistant, "the checkpoint");
        checkpoint_off_tree(&mut stored, checkpoint, 0);

        let session = Session::from_stored(stored);
        assert_eq!(session.nodes.len(), 2, "the tree shows the conversation");
        assert!(session.nodes.iter().all(|node| !node.summary));
    }

    /// A request describes the conversation **it** was sent with. Rows the
    /// checkpoint keeps verbatim were written before it, so their usage was
    /// measured against the full history — seeding the trigger from one re-arms
    /// it with the pre-compaction size and compacts again at once.
    #[test]
    fn a_pre_compaction_request_does_not_seed_the_trigger() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "a2"),
            stored_message(4, MsgRole::User, "u3"),
            stored_message(5, MsgRole::Assistant, "a3"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[5].id);
        // The newest reply tripped the trigger, measured against the whole
        // history the checkpoint is about to replace.
        stored.messages[5].request = TokenUsage::new().total_tokens(Some(90_000));
        let checkpoint = stored_message(6, MsgRole::Assistant, "the checkpoint");
        checkpoint_off_tree(&mut stored, checkpoint, 2);

        let session = Session::from_stored(stored);
        assert!(
            session.last_usage.is_none(),
            "a usage report from before the cut must not seed the trigger"
        );
    }

    /// A request sent after the checkpoint is measured against what the session
    /// now sends, so it is the anchor the next turn should start from.
    #[test]
    fn a_post_compaction_request_seeds_the_trigger() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "a2"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[3].id);
        stored.messages[3].request = TokenUsage::new().total_tokens(Some(90_000));
        let checkpoint = stored_message(4, MsgRole::Assistant, "the checkpoint");
        checkpoint_off_tree(&mut stored, checkpoint, 2);
        // A reply written after the checkpoint, measured against the compacted
        // view.
        let mut after = stored_message(5, MsgRole::Assistant, "a3");
        after.id = 99;
        after.parent_id = Some(stored.messages[3].id);
        after.request = TokenUsage::new().total_tokens(Some(12_000));
        stored.messages.push(after);
        stored.leaf_id = Some(99);

        let session = Session::from_stored(stored);
        assert_eq!(
            session.last_usage.and_then(|usage| usage.total_tokens),
            Some(12_000),
            "the newest request after the checkpoint is the anchor"
        );
    }

    /// A checkpoint is off the message tree, so it is hidden from the popup — but
    /// a summary a fork spliced into the tree is a branch head the popup shows.
    #[test]
    fn the_tree_hides_the_checkpoint_and_keeps_a_forked_summary() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[1].id);
        // A summary a fork with `summarize` spliced in: it hangs from a parent,
        // which is what tells it apart from a checkpoint, and it is a branch the
        // popup is meant to show.
        let mut forked = stored_message(2, MsgRole::Assistant, "a fork's summary");
        forked.summary = true;
        forked.parent_id = Some(stored.messages[0].id);
        let forked_id = forked.id;
        stored.messages.push(forked);
        let checkpoint = stored_message(3, MsgRole::Assistant, "the checkpoint");
        let checkpoint_id = checkpoint.id;
        checkpoint_off_tree(&mut stored, checkpoint, 0);

        let session = Session::from_stored(stored);
        let shown: Vec<u64> = session
            .nodes
            .iter()
            .filter(|node| node.summary)
            .map(|node| node.id)
            .collect();
        assert_eq!(
            shown,
            vec![forked_id],
            "the fork's summary stays in the tree"
        );
        assert!(
            !shown.contains(&checkpoint_id),
            "the checkpoint is represented by `Session::checkpoint`, not a tree root"
        );
        assert!(session.checkpoint.is_some());
    }

    #[test]
    fn history_for_send_stops_at_the_newest_summary() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "summary"),
            stored_message(4, MsgRole::User, "u3"),
            stored_message(5, MsgRole::Assistant, "a3"),
        ]);
        chain(&mut stored.messages);
        stored.messages[3].summary = true;
        stored.leaf_id = Some(stored.messages[5].id);

        let session = Session::from_stored(stored);
        let history: Vec<String> = session
            .history_for_send()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(history, vec!["summary", "u3"], "summary + tail, no tip");
    }

    #[test]
    fn history_for_send_without_summary_is_full_but_pending() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "pending"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let history: Vec<String> = session
            .history_for_send()
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(history, vec!["u1", "a1"]);
        assert!(session.messages[2].content == "pending");
    }

    #[test]
    fn history_for_send_until_takes_the_span_end() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "a2 partial"),
        ]);
        chain(&mut stored.messages);
        stored.messages[3].interrupted = true;
        stored.leaf_id = Some(stored.messages[3].id);

        let session = Session::from_stored(stored);
        let until_two: Vec<String> = session
            .history_for_send_until(2)
            .iter()
            .map(|m| m.content.clone())
            .collect();
        assert_eq!(
            until_two,
            vec!["u1", "a1"],
            "history up to the turn's prompt, partial tip excluded"
        );
        assert!(session.history_for_send_until(0).is_empty());
    }

    fn stored_tool_call(
        message_id: u64,
        seq: u64,
        name: &str,
        output: &str,
    ) -> shuvarie_db::StoredToolCall {
        shuvarie_db::StoredToolCall {
            id: 100 + seq,
            message_id,
            session_id: uuid::Uuid::nil(),
            seq,
            name: name.into(),
            args_json: format!(r#"{{"path":"{name}"}}"#),
            output: output.into(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            file_change_json: String::new(),
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: String::new(),
        }
    }

    fn text_run(after_tool: u64, text: &str) -> TextSegment {
        TextSegment {
            after_tool,
            text: text.into(),
        }
    }

    /// A follow-up turn's request carries the earlier turn's tool activity: the
    /// assistant row is spliced back into the message and the results answering
    /// it, not sent as its text alone.
    #[test]
    fn history_for_send_replays_a_turns_tool_activity() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "looking"),
            stored_message(2, MsgRole::User, "pending"),
        ]);
        chain(&mut stored.messages);
        stored.messages[1].text_segments = vec![text_run(0, "looking")];
        let assistant_id = stored.messages[1].id;
        stored.tool_calls = vec![stored_tool_call(
            assistant_id,
            0,
            "read_file",
            "fn main() {}",
        )];
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let history = session.history_for_send();
        assert_eq!(history.len(), 3, "{history:?}");
        assert_eq!(history[0].content, "u1");
        assert_eq!(history[1].content, "looking");
        assert_eq!(history[1].tool_calls.len(), 1);
        assert_eq!(history[1].tool_calls[0].name, "read_file");
        assert_eq!(
            history[1].tool_calls[0].args_json,
            r#"{"path":"read_file"}"#
        );
        assert_eq!(history[2].tool_results.len(), 1);
        assert_eq!(
            history[2].tool_results[0].call, history[1].tool_calls[0].id,
            "the result pairs with the call it answers"
        );
        assert_eq!(history[2].tool_results[0].output, "fn main() {}");
        assert!(!history[2].tool_results[0].is_error);
    }

    /// Text runs are separated by the tool round that ran between them: the
    /// calls sit under the run that made them, their results under that.
    #[test]
    fn history_for_send_interleaves_runs_and_tool_rounds() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "read it\n\nit is fine"),
            stored_message(2, MsgRole::User, "pending"),
        ]);
        chain(&mut stored.messages);
        stored.messages[1].text_segments =
            vec![text_run(0, "read it\n\n"), text_run(1, "it is fine")];
        let assistant_id = stored.messages[1].id;
        stored.tool_calls = vec![stored_tool_call(assistant_id, 0, "read_file", "contents")];
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let history = session.history_for_send();
        let shape: Vec<(&str, usize, usize)> = history
            .iter()
            .map(|m| (m.content.as_str(), m.tool_calls.len(), m.tool_results.len()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("u1", 0, 0),
                ("read it\n\n", 1, 0),
                ("", 0, 1),
                ("it is fine", 0, 0),
            ]
        );
    }

    /// A turn that called tools before writing anything: the calls come first,
    /// with no text above them.
    #[test]
    fn history_for_send_replays_calls_made_before_the_first_text() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "done"),
            stored_message(2, MsgRole::User, "pending"),
        ]);
        chain(&mut stored.messages);
        stored.messages[1].text_segments = vec![text_run(1, "done")];
        let assistant_id = stored.messages[1].id;
        stored.tool_calls = vec![
            stored_tool_call(assistant_id, 0, "read_file", "a"),
            stored_tool_call(assistant_id, 1, "grep", "b"),
        ];
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let history = session.history_for_send();
        let shape: Vec<(&str, usize, usize)> = history
            .iter()
            .map(|m| (m.content.as_str(), m.tool_calls.len(), m.tool_results.len()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("u1", 0, 0),
                ("", 1, 0),
                ("", 0, 1),
                ("done", 1, 0),
                ("", 0, 1),
            ]
        );
    }

    /// An interrupted tip that wrote no text but ran tools is still the turn's
    /// progress log: the resume continues it with the calls and their results,
    /// the call the cut killed among them.
    #[test]
    fn last_turn_resume_continues_a_tool_only_tip() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, ""),
        ]);
        chain(&mut stored.messages);
        stored.messages[1].interrupted = true;
        let assistant_id = stored.messages[1].id;
        let mut cut = stored_tool_call(assistant_id, 1, "run_shell", "");
        cut.ok = false;
        cut.killed = true;
        stored.tool_calls = vec![
            stored_tool_call(assistant_id, 0, "read_file", "contents"),
            cut,
        ];
        stored.leaf_id = Some(stored.messages[1].id);

        let session = Session::from_stored(stored);
        let Some(TurnResume::Continue { prior }) = session.last_turn_resume() else {
            panic!("a tool-only tip must be continued, not dropped");
        };
        let shape: Vec<(&str, usize, usize)> = prior
            .iter()
            .map(|m| (m.content.as_str(), m.tool_calls.len(), m.tool_results.len()))
            .collect();
        assert_eq!(shape, vec![("u1", 0, 0), ("", 2, 0), ("", 0, 2)]);
        assert_eq!(prior[2].tool_results[0].output, "contents");
        assert!(!prior[2].tool_results[0].is_error);
        assert!(prior[2].tool_results[1].is_error, "the killed call failed");
        assert!(
            prior[2].tool_results[1].output.contains("cut off"),
            "a call that never returned says so: {}",
            prior[2].tool_results[1].output
        );
    }

    #[test]
    fn last_turn_resume_continues_the_interrupted_reply() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "a2 partial"),
        ]);
        chain(&mut stored.messages);
        stored.messages[3].interrupted = true;
        stored.leaf_id = Some(stored.messages[3].id);

        let session = Session::from_stored(stored);
        let Some(TurnResume::Continue { prior }) = session.last_turn_resume() else {
            panic!("the partial tip is continued, not replayed");
        };
        let prior: Vec<String> = prior.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            prior,
            vec!["u1", "a1", "u2", "a2 partial"],
            "the whole path rides the request, the interrupted reply included"
        );
    }

    #[test]
    fn last_turn_resume_truncates_the_continuation_at_the_newest_summary() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
            stored_message(3, MsgRole::Assistant, "summary"),
            stored_message(4, MsgRole::User, "u3"),
            stored_message(5, MsgRole::Assistant, "a3 partial"),
        ]);
        chain(&mut stored.messages);
        stored.messages[3].summary = true;
        stored.messages[5].interrupted = true;
        stored.leaf_id = Some(stored.messages[5].id);

        let session = Session::from_stored(stored);
        let Some(TurnResume::Continue { prior }) = session.last_turn_resume() else {
            panic!("the partial tip is continued, not replayed");
        };
        let prior: Vec<String> = prior.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            prior,
            vec!["summary", "u3", "a3 partial"],
            "the summary replaces the history before it; the turn's prompt stays"
        );
    }

    #[test]
    fn last_turn_resume_replays_the_prompt_when_nothing_streamed() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let Some(TurnResume::Replay { prompt, prior }) = session.last_turn_resume() else {
            panic!("a prompt with no reply replays");
        };
        assert_eq!(prompt, "u2");
        let prior: Vec<String> = prior.iter().map(|m| m.content.clone()).collect();
        assert_eq!(prior, vec!["u1", "a1"]);
    }

    #[test]
    fn last_turn_resume_continues_after_an_empty_reply() {
        // A turn cut off after its tool batch but before any text leaves an
        // empty assistant tip. There is no reply of its own to continue, but
        // the tip must not push the retry down the replay path: for a turn
        // that is the session's first prompt, replaying re-sends the task with
        // no history and the model starts the task over. The empty row is
        // dropped from the request and the path before it carries the turn.
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, ""),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[1].id);

        let session = Session::from_stored(stored);
        let Some(TurnResume::Continue { prior }) = session.last_turn_resume() else {
            panic!("an empty reply still continues the turn");
        };
        let prior: Vec<String> = prior.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            prior,
            vec!["u1"],
            "the empty tip is dropped, the turn stays"
        );
    }

    #[test]
    fn last_turn_resume_keeps_the_earlier_partial_after_an_empty_retry() {
        // The reported failure: the retried attempt reasoned or called tools
        // and dropped before writing text, so the branch tip is an empty
        // assistant row. The retry that follows must still carry the first
        // attempt's partial reply — not fall back to replaying the turn's
        // prompt, which (for the session's only prompt) would re-send the bare
        // task and start it over.
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "do the task"),
            stored_message(1, MsgRole::Assistant, "halfway through the task"),
            stored_message(2, MsgRole::Assistant, ""),
        ]);
        chain(&mut stored.messages);
        stored.messages[1].interrupted = true;
        stored.messages[2].interrupted = true;
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let Some(TurnResume::Continue { prior }) = session.last_turn_resume() else {
            panic!("an empty retry tip must not replay the task prompt");
        };
        let prior: Vec<String> = prior.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            prior,
            vec!["do the task", "halfway through the task"],
            "the earlier partial survives on the request's history"
        );
    }

    #[test]
    fn last_turn_resume_without_a_prompt_or_a_reply_is_none() {
        let mut stored = stored_session(vec![stored_message(0, MsgRole::Assistant, "")]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[0].id);

        let session = Session::from_stored(stored);
        assert!(session.last_turn_resume().is_none());
    }

    #[test]
    fn last_user_node_finds_the_active_prompt() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::User, "u2"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[2].id);

        let session = Session::from_stored(stored);
        let node = session.last_user_node().expect("user node on path");
        assert_eq!(node.content, "u2");
        assert_eq!(node.parent, Some(2), "the parent is the assistant row");
    }

    #[test]
    fn record_model_use_dedupes_by_code_and_keeps_first_non_default_scene() {
        let mut session = Session::new();
        session.record_model_use(Some("zai-org/glm-5.3-flash"), None);
        session.record_model_use(Some("deepseek-ai/deepseek-v4"), Some("Plan"));
        session.record_model_use(Some("zai-org/glm-5.3-flash"), Some("Review"));
        session.record_model_use(Some("deepseek-ai/deepseek-v4"), None);
        session.record_model_use(None, Some("Plan"));

        assert_eq!(
            session.models_used,
            vec![
                ModelUsage {
                    code: "zai-org/glm-5.3-flash".into(),
                    scene: Some("Review".into()),
                },
                ModelUsage {
                    code: "deepseek-ai/deepseek-v4".into(),
                    scene: Some("Plan".into()),
                },
            ]
        );
    }

    #[test]
    fn from_stored_rebuilds_the_per_turn_meta_of_the_active_path() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::Assistant, "summary"),
            stored_message(3, MsgRole::User, "u2"),
            stored_message(4, MsgRole::Assistant, "a2"),
            stored_message(5, MsgRole::Assistant, "abandoned"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[4].id);
        // A timed, attributed reply; a reply the catalog never named; a
        // compaction summary (metadata is not the summary's to wear); and an
        // off-path row (no footer to show).
        stored.messages[1].model_code = Some("zai-org/glm-5.3-flash".into());
        stored.messages[1].scene = Some("Review".into());
        stored.messages[1].duration_ms = Some(12_400);
        stored.messages[2].summary = true;
        stored.messages[2].model_code = Some("anthropic/claude-summarizer".into());
        stored.messages[2].duration_ms = Some(900);
        stored.messages[4].duration_ms = Some(1_500);
        stored.messages[5].model_code = Some("off-path/model".into());

        let session = Session::from_stored(stored);
        assert_eq!(
            session.message_meta.get(&1),
            Some(&MessageMeta {
                model_code: Some("zai-org/glm-5.3-flash".into()),
                scene: Some("Review".into()),
                duration_ms: Some(12_400),
            })
        );
        assert_eq!(
            session.message_meta.get(&4),
            Some(&MessageMeta {
                model_code: None,
                scene: None,
                duration_ms: Some(1_500),
            }),
            "a turn outside the catalog still keeps its timing"
        );
        assert_eq!(
            session.message_meta.get(&0),
            None,
            "prompts carry no footer"
        );
        assert_eq!(
            session.message_meta.get(&2),
            None,
            "a summary is not a turn"
        );
        assert_eq!(session.message_meta.len(), 2, "off-path rows stay out");
    }

    #[test]
    fn from_stored_rebuilds_models_used_from_the_active_path() {
        let mut stored = stored_session(vec![
            stored_message(0, MsgRole::User, "u1"),
            stored_message(1, MsgRole::Assistant, "a1"),
            stored_message(2, MsgRole::Assistant, "summary"),
            stored_message(3, MsgRole::User, "u2"),
            stored_message(4, MsgRole::Assistant, "a2"),
            stored_message(5, MsgRole::Assistant, "abandoned"),
        ]);
        chain(&mut stored.messages);
        stored.leaf_id = Some(stored.messages[4].id);
        stored.messages[1].model_code = Some("zai-org/glm-5.3-flash".into());
        stored.messages[1].scene = None;
        stored.messages[2].summary = true;
        stored.messages[2].model_code = Some("anthropic/claude-summarizer".into());
        stored.messages[4].model_code = Some("deepseek-ai/deepseek-v4".into());
        stored.messages[4].scene = Some("Plan".into());
        stored.messages[5].model_code = Some("off-path/model".into());

        let session = Session::from_stored(stored);
        assert_eq!(
            session.models_used,
            vec![
                ModelUsage {
                    code: "zai-org/glm-5.3-flash".into(),
                    scene: None,
                },
                ModelUsage {
                    code: "deepseek-ai/deepseek-v4".into(),
                    scene: Some("Plan".into()),
                },
            ]
        );
    }
}
