use crate::backend::{BackendError, Chat, ChatId, Message, MessageId, Text};

use super::convert::{is_fallback_name, resolve_conversation_name, resolve_sender_name};
use super::ids::{fold_lid_key, is_self_chat};
use super::media::MediaRef;
use super::sync::should_skip_conversation;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use whatsapp_rust::Client;
use whatsapp_rust::prelude::{Jid, MessageExt, MessageField, MessageInfo, wa};
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::waproto::whatsapp::Message as WaMessage;

pub(super) type SharedState = Arc<RwLock<WhatsAppState>>;

/// In-memory mirror of the account's conversations and messages, populated from
/// `Event::HistorySync` and `Event::Messages` delivered by the whatsapp-rust
/// bot. SQLite persists the session/auth credentials; this cache drives the TUI.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct WhatsAppState {
    pub(super) chats: Vec<Chat>,
    // BUG: WhatsApp is still not delivering messages properly on cold starts:
    // Messages received during our app's inactivity are not being fetched... Sometimes?
    pub(super) history: HashMap<ChatId, Vec<Message>>,
    /// Stanza is a XML-like structure exchanged between client and server.
    /// Each Stanza contains data that identifies and populates the message
    /// So basically, Stanza == Message
    pub(super) by_stanza_id: HashMap<String, (ChatId, MessageId)>,

    /// CDN references for image, video and audio messages, keyed by stanza id.
    /// Persisted with the cache so that media from earlier sessions still
    /// downloads after a restart (the raw `wa::Message` itself is not
    /// deserializable). No media bytes are ever stored — only the fields that
    /// fetch them on demand. The cache (including these hashes) is written
    /// owner-only through [`crate::file::write_owner_only`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) media_refs: HashMap<String, MediaRef>,

    /// JID -> push name cache populated from HistorySync pushnames.
    pub(super) pushnames: HashMap<String, String>,
    /// JID string -> display name learned from usync (the peer's username or
    /// verified business name), keyed the way `pushnames` are (peer PN or LID).
    /// Names the phone itself declines to sync still resolve to something
    /// human-readable across restarts.
    #[serde(default)]
    pub(super) usync_names: HashMap<String, String>,
    /// JID strings (same keys as `usync_names`) whose peer is a verified
    /// business; the TUI renders a check mark next to the name.
    #[serde(default)]
    pub(super) usync_verified: HashSet<String>,
    /// JID strings already queried through usync, kept so a peer that has no
    /// username/business name is not re-queried on every history sync.
    #[serde(default)]
    pub(super) usync_attempted: HashSet<String>,
    /// Epoch seconds of the first `Event::HistorySync` after a connect. The
    /// connect-time retry loop parks on `None`: it must not stop re-requesting
    /// the snapshot just because the chat list was seeded from the cache
    /// (`state.chats` is non-empty even when no conversation sync ever lands).
    #[serde(default)]
    pub(super) sync_seen_at: Option<i64>,
    /// LID user-part -> phone-number user-part, learned from the client's local
    /// LID↔PN cache (`Client::get_lid_pn_entry`). Lets live `@lid` messages and
    /// conversations route to the phone-keyed chat row the user opens, and gives
    /// LID senders a readable name.
    ///
    /// INFO: LID JID definitions:
    /// JID => Group/Contact ids in the format <Phone Number>@<server>
    /// LID (Long ID) => Non-Phone number id for user or group
    #[serde(default)]
    pub(super) lid_pn: HashMap<String, String>,
    /// Peer JID string -> (online, last_seen) learned from `Event::Presence`.
    #[serde(default)]
    pub(super) presence: HashMap<String, (bool, Option<i64>)>,
    /// Canonical chat key (the same string the list row uses) -> (millisecond
    /// epoch of the last pin change applied, pinned). A full-sync pin replay
    /// delivers every chat's historical pin/unpin actions in arbitrary order,
    /// so bare last-write-wins would leave `fixed` at whatever mutation
    /// happened to arrive last. Keying by change-time (newest wins) makes the
    /// replay converge to the phone's current pin state regardless of order,
    /// and lets pins survive even when they arrive before the chat row exists.
    #[serde(default)]
    pub(super) pin_state: HashMap<String, (i64, bool)>,
    /// The account's own LID and phone-number JIDs (`to_non_ad_string`), used
    /// to label the self-chat ("Myself") instead of the formatted phone number.
    /// Learned from `client.lid()`/`client.pn()` on connect and history sync
    /// (an Option so the cache survives before the first learn).
    #[serde(default)]
    pub(super) own_lid: Option<String>,
    #[serde(default)]
    pub(super) own_pn: Option<String>,
    /// Edits whose base message is not in `history` yet, keyed by
    /// `(base message id, chat)`. An edit can outrun its base — on a cold
    /// start a live edit arrives before the history chunk that carries the
    /// message it rewrites — so it is held here and replayed by
    /// [`WhatsAppState::apply_deferred_edits`] when the base lands instead of
    /// being dropped. Runtime-only (never persisted: a new session re-receives
    /// the message and the edit with it) and capped by
    /// [`PENDING_EDIT_LIMIT`], since an edit whose base never arrives is not
    /// worth keeping.
    #[serde(skip)]
    pub(super) pending_edits: HashMap<(MessageId, ChatId), Text>,
    /// Raw inbound message protos keyed by stanza id, remembered so a reply
    /// can carry the quoted preview (`ContextInfo.quoted_message`) the way
    /// WA Web does. Runtime-only (the proto does not survive serialization)
    /// and bounded by [`RAW_MESSAGE_LIMIT`]: reply attribution itself comes
    /// from `history` and never depends on this cache. No media bytes are
    /// held — only proto fields that reference CDN URLs.
    #[serde(skip)]
    pub(super) raw_messages: HashMap<String, WaMessage>,
    /// Runtime run generation, bumped after each run loop stops. Connect-time
    /// enrichment spawns as a detached task; it captures this value when
    /// spawned and bails out on any later mismatch, so a task stranded by a
    /// stop (disable or restart) can never keep doing network work or mutate
    /// this state after its generation ended — including into a later run.
    /// Runtime-only, like `pending_edits`/`raw_messages`.
    #[serde(skip)]
    pub(super) run_epoch: u64,

    /// Detached enrichment tasks scheduled by the current run. Registered here
    /// rather than on the messenger so the spawn sites (which only have the
    /// shared state) can record them; stopped runs abort them so none can keep
    /// doing network work or leak into a later run. Finished handles are pruned
    /// on registration so the list cannot grow without bound.
    #[serde(skip)]
    pub(super) enrich_tasks: Vec<JoinHandle<()>>,
}

/// How many unresolved edits to hold before dropping the newest. Generous
/// next to the handful of edits a single sync burst replays, but bounded so a
/// stream of edits for messages we never cache cannot grow state without limit.
const PENDING_EDIT_LIMIT: usize = 64;

/// How many raw inbound protos to keep for reply quoting before the cache is
/// cleared. Generous next to a burst of history sync, but bounded so a long
/// session cannot grow state without limit; past the cap replies keep their
/// attribution (stanza id + participant) and simply omit the quoted preview.
const RAW_MESSAGE_LIMIT: usize = 2048;

impl WhatsAppState {
    /// Restore a previously persisted account snapshot (chats, history,
    /// pushnames) so a cold restart does not start with an empty chat list or
    /// empty history. Missing/corrupt cache falls back to a fresh state.
    pub(super) fn load_from(cache_path: &str) -> Self {
        // `file::read_to_string` tightens the cache to owner-only as it opens
        // it (it holds message history), so no separate repair step is needed.
        match crate::file::read_to_string(Path::new(cache_path)) {
            Ok(raw) => match serde_json::from_str(&raw) {
                Ok(state) => state,
                Err(e) => {
                    warn!("Failed to parse WA cache {cache_path}: {e}; starting fresh");
                    Self::default()
                }
            },
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!("Failed to read WA cache {cache_path}: {e}; starting fresh");
                }
                Self::default()
            }
        }
    }

    /// Persist the account snapshot to the JSON cache. Best-effort:
    /// a failure only logs (the next successful save retries) and never aborts ingestion.
    pub(super) fn save_to(&self, cache_path: &Path) {
        let raw = match serde_json::to_string_pretty(self) {
            Ok(raw) => raw,
            Err(e) => {
                warn!("Failed to serialize WA state: {e}");
                return;
            }
        };

        if let Err(e) = crate::file::write_owner_only(cache_path, raw.as_bytes()) {
            warn!(
                "Failed to write WA cache {}: {e}",
                cache_path.to_string_lossy()
            );
        }
    }

    /// Remember the account's own LID and phone-number JIDs for self-chat
    /// labelling. Idempotent; both are `None` until the client knows them.
    /// Also heals cached self-chat rows (labelled with the formatted own number
    /// by earlier versions) the moment the identity is learned.
    pub(super) fn learn_own_identity(&mut self, client: &Client) {
        self.own_lid = client.lid().map(|j| j.to_non_ad_string());
        self.own_pn = client.pn().map(|j| j.to_non_ad_string());
        self.name_self_chats();
    }

    /// Re-derive cached message senders from the current pushname/LID↔PN maps.
    ///
    /// The first history sync lands before the pushnames bundle, freezing the
    /// newest 1:1 messages with bare numbers; the dup guard later skips the
    /// rows, so they never get a second chance to resolve. Sweep every stored
    /// `!from_me` message: upgrade a bare sender to anything now known (a
    /// pushname, a LID↔PN mapping, or a 1:1 chat's own display name), and
    /// re-bind already-named rows when the peer renamed — but never downgrade
    /// a known name back to a bare id when the maps lost it. Group rows whose
    /// author is the group's own JID have no recoverable identity (HistorySync
    /// omits `key.participant`) and are left untouched; group rows that did
    /// capture a real participant via the live path still resolve by name.
    /// Returns how many senders were rewritten.
    pub(super) fn resolve_stale_senders(&mut self) -> usize {
        let chats = self.chats.clone();
        let mut rewrites: Vec<(ChatId, MessageId, String)> = Vec::new();

        for (chat_key, messages) in &self.history {
            let ChatId::WhatsApp(raw) = chat_key else {
                continue;
            };

            let chat_is_group = Jid::from_str(raw).map(|j| j.is_group()).unwrap_or(false);
            let chat_contact = chats
                .iter()
                .find(|c| c.id == *chat_key)
                .map(|c| c.contact_name.clone())
                .filter(|n| !n.trim().is_empty());

            for m in messages.iter().filter(|m| !m.from_me) {
                let Some(author) = m.author_id.as_deref() else {
                    continue;
                };

                let Ok(author_jid) = Jid::from_str(author) else {
                    continue;
                };

                let bare = author_jid.user_base();
                if bare.is_empty() {
                    continue;
                }

                let resolved = resolve_sender_name("", &author_jid, &self.pushnames, &self.lid_pn);

                // Unresolvable from the maps: only a 1:1 chat's own display
                // name (usync-enriched) is a safe fallback. Group rows must
                // keep the participant's raw id — applying the group title
                // would label every message with the chat.
                let name = if resolved == bare {
                    if !chat_is_group && let Some(contact) = chat_contact.as_ref() {
                        contact.clone()
                    } else {
                        continue;
                    }
                } else {
                    resolved
                };

                // Upgrade a bare stored name to anything better; otherwise
                // only rebind to another real name when the maps know the
                // author differently. Never downgrade to a bare id.
                if (m.sender == bare || name != bare) && name != m.sender {
                    rewrites.push((chat_key.clone(), m.message_id.clone(), name));
                }
            }
        }

        let repaired = rewrites.len();
        for (chat, id, name) in rewrites {
            if let Some(h) = self.history.get_mut(&chat)
                && let Some(m) = h.iter_mut().find(|m| m.message_id == id)
            {
                m.sender = name;
            }
        }
        repaired
    }

    /// Rename any cached row that addresses the account's own LID or phone
    /// number to "Myself". WhatsApp keeps the self-thread local on the phone
    /// (it may never arrive via HistorySync), so rows seeded from the cache
    /// need this sweep to converge.
    pub(super) fn name_self_chats(&mut self) {
        for chat in self.chats.iter_mut() {
            if is_self_chat(&chat.id, self.own_lid.as_deref(), self.own_pn.as_deref()) {
                chat.contact_name = "Myself".to_string();
                chat.verified = false;
            }
        }
    }

    /// Remember the raw proto of an ingested message so a later reply can
    /// quote its content. Bounded: once full the cache is cleared and starts
    /// over with the newest message — the quoted preview is best-effort, the
    /// reply's attribution never depends on it.
    pub(super) fn remember_raw(&mut self, stanza_id: &str, message: WaMessage) {
        if self.raw_messages.len() >= RAW_MESSAGE_LIMIT {
            self.raw_messages.clear();
        }

        self.raw_messages.insert(stanza_id.to_string(), message);
    }

    /// Build the wire `ContextInfo` for replying to `reply_to` in `chat`.
    ///
    /// The quoted author's stored wire JID (`Message.author_id`, taken from
    /// `info.source.sender` on ingest) becomes `participant` for group
    /// replies — never the group, the recipient or a display name — and is
    /// omitted for direct messages, the same group-only convention
    /// `MessageKey::participant` follows upstream. A reply to our own local
    /// echo falls back to the account's own wire identity (LID first: groups
    /// address us by LID). `remote_jid` stays unset: replies are same-chat
    /// and WA Web only emits it for cross-chat quotes. The quoted preview
    /// comes from the raw proto when this session still holds it. An unknown
    /// target or an unresolvable author is an error, so a reply is never
    /// sent with ambiguous attribution.
    pub(super) fn reply_context_info(
        &self,
        chat: &ChatId,
        reply_to: &MessageId,
    ) -> Result<wa::ContextInfo, BackendError> {
        let chat_key = match chat {
            ChatId::WhatsApp(raw) => fold_lid_key(raw, self),
            other => other.clone(),
        };

        let target = self
            .history
            .get(&chat_key)
            .and_then(|msgs| msgs.iter().find(|m| m.message_id == *reply_to))
            .ok_or_else(|| {
                debug!(
                    chat = ?chat,
                    chat_key = ?chat_key,
                    reply_to = %reply_to,
                    "WA reply_context_info target missing from chat history"
                );
                BackendError::Other(format!(
                    "WhatsApp: replied message {reply_to} is not in this chat's history"
                ))
            })?;

        let is_group = match &chat_key {
            ChatId::WhatsApp(raw) => Jid::from_str(raw).is_ok_and(|j| j.is_group()),
            _ => false,
        };

        let raw_quoted = self.raw_messages.get(&**reply_to);
        debug!(
            chat = ?chat,
            chat_key = ?chat_key,
            is_group,
            reply_to = %reply_to,
            target_message_id = %target.message_id,
            target_chat_id = ?target.chat_id,
            target_sender = %target.sender,
            target_author_id = ?target.author_id,
            target_from_me = target.from_me,
            target_reply_to_id = ?target.reply_to_id,
            raw_quoted_present = raw_quoted.is_some(),
            own_lid = ?self.own_lid,
            own_pn = ?self.own_pn,
            "WA reply_context_info resolved target"
        );
        if let Some(raw) = raw_quoted {
            let raw_ctx = raw.context_info();
            debug!(
                reply_to = %reply_to,
                raw_mentioned_jid = ?raw_ctx.map(|c| c.mentioned_jid.clone()).unwrap_or_default(),
                raw_group_mentions = ?raw_ctx.map(|c| c.group_mentions.clone()).unwrap_or_default(),
                raw_context_stanza_id = ?raw_ctx.and_then(|c| c.stanza_id.as_deref()),
                raw_context_participant = ?raw_ctx.and_then(|c| c.participant.as_deref()),
                raw_context_remote_jid = ?raw_ctx.and_then(|c| c.remote_jid.as_deref()),
                "WA reply_context_info raw quoted message"
            );
        }

        let participant = if is_group {
            let author = match (&target.author_id, target.from_me) {
                (Some(author), _) => author.clone(),
                (None, true) => self
                    .own_lid
                    .clone()
                    .or_else(|| self.own_pn.clone())
                    .ok_or_else(|| {
                        BackendError::Other(
                            "WhatsApp: cannot reply before own wire identity is known".into(),
                        )
                    })?,
                (None, false) => {
                    return Err(BackendError::Other(format!(
                        "WhatsApp: replied message {reply_to} has no known author"
                    )));
                }
            };
            Some(author)
        } else {
            None
        };

        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some(reply_to.to_string());
        context.participant = participant;
        context.quoted_message = self
            .raw_messages
            .get(&**reply_to)
            .map(|m| MessageField::from_box(m.prepare_for_quote()))
            .unwrap_or_default();
        debug!(
            chat = ?chat,
            chat_key = ?chat_key,
            is_group,
            reply_to = %reply_to,
            stanza_id = ?context.stanza_id,
            participant = ?context.participant,
            remote_jid = ?context.remote_jid,
            mentioned_jid = ?context.mentioned_jid,
            group_mentions = ?context.group_mentions,
            quoted_message_present = context.quoted_message.is_set(),
            "WA reply_context_info built context"
        );
        Ok(context)
    }

    /// Rewrite the text of a stored message (by its original id) and refresh
    /// the chat list preview. Used both for edits arriving back from the server
    /// and for local edits confirmed by the send ack (which the server never
    /// re-delivers in the self-chat). Returns the updated copy, or `None` when
    /// the target is not in the cache.
    pub(super) fn edit_message_text(
        &mut self,
        chat: &ChatId,
        id: &MessageId,
        text: &Text,
    ) -> Option<Message> {
        let existing = self
            .history
            .get_mut(chat)?
            .iter_mut()
            .find(|m| m.message_id == *id)?;
        existing.text = text.clone();
        let updated = existing.clone();
        self.refresh_last_message_ts(chat);
        Some(updated)
    }

    /// Apply a WhatsApp message edit to the stored history.
    ///
    /// Edits arrive as a new `Event::Messages` entry whose stanza id is the
    /// ORIGINAL message's, carrying either the re-written body top-level
    /// (`Message.edited_message`, peeled by `get_base_message`) or the
    /// decrypted secret-encrypted variant inside
    /// `protocol_message.edited_message`. The stored copy is located by the
    /// original message id, its text swapped, the preview refreshed, and the
    /// updated message returned for a `BackendEvent::MessageUpdated` broadcast.
    ///
    /// Returns the updated message, or `None` when the stanza carries no text
    /// to apply. An edit whose base is not cached yet is *not* dropped: it is
    /// held in `pending_edits` for [`WhatsAppState::apply_deferred_edits`] to
    /// replay once the base is ingested, which is the only way an edit that
    /// outran its message survives.
    pub(super) fn apply_message_edit(
        &mut self,
        chat: &ChatId,
        info: &MessageInfo,
        wa_msg: &WaMessage,
    ) -> Option<Message> {
        let target_id = wa_msg
            .protocol_message
            .as_option()
            .and_then(|pm| pm.key.as_option())
            .and_then(|key| key.id.as_deref())
            .map(|id| MessageId(id.to_string()))
            .unwrap_or_else(|| MessageId(info.id.to_string()));

        let new_text = Text::from_markup(
            wa_msg
                .protocol_message
                .as_option()
                .and_then(|pm| pm.edited_message.as_option())
                .and_then(|m| m.get_base_message().text_content())
                .or_else(|| wa_msg.get_base_message().text_content())
                .unwrap_or(""),
        );

        if new_text.is_empty() {
            return None;
        }

        if let Some(updated) = self.edit_message_text(chat, &target_id, &new_text) {
            return Some(updated);
        }

        if self.pending_edits.len() < PENDING_EDIT_LIMIT {
            self.pending_edits
                .insert((target_id, chat.clone()), new_text);
        }
        None
    }

    /// Replay the edits held in `pending_edits` whose base message is now
    /// cached, returning each edited message for broadcast. Called after every
    /// ingest so an edit that arrived before its base converges as soon as the
    /// message lands, whether that is a live batch or a history-sync chunk.
    pub(super) fn apply_deferred_edits(&mut self, chat: &ChatId) -> Vec<Message> {
        // Resolved before applying: an edit mutates `history` and drops its
        // own `pending_edits` entry, so the candidate set is collected first.
        let ready: Vec<(MessageId, Text)> = self
            .pending_edits
            .iter()
            .filter(|((_, pending_chat), _)| pending_chat == chat)
            .filter(|((id, _), _)| {
                self.history
                    .get(chat)
                    .is_some_and(|h| h.iter().any(|m| &m.message_id == id))
            })
            .map(|((id, _), text)| (id.clone(), text.clone()))
            .collect();

        let mut applied = Vec::new();
        for (id, text) in ready {
            if let Some(updated) = self.edit_message_text(chat, &id, &text) {
                applied.push(updated);
                self.pending_edits.remove(&(id, chat.clone()));
            }
        }
        applied
    }

    /// Apply a pin/unpin event for a chat, keyed by its change timestamp.
    /// WhatsApp full-sync replays every chat's historical pin actions in
    /// arbitrary order, so bare last-write-wins would leave `fixed` at
    /// whatever mutation arrived last; the newest change-time always wins
    /// here, making the replay converge to the phone's current pin state.
    /// The pin state is recorded even when no row exists yet (pins commonly
    /// replay before the first history sync lands) so a later
    /// `upsert_conversation` can honor it.
    ///
    /// Returns `true` when the chat row's `fixed` flag actually changed.
    pub(super) fn apply_pin(&mut self, chat: &ChatId, pinned: bool, ts_millis: i64) -> bool {
        let ChatId::WhatsApp(key) = chat else {
            return false;
        };

        let stale = self
            .pin_state
            .get(key)
            .is_some_and(|(applied_ts, _)| *applied_ts >= ts_millis);
        if stale {
            return false;
        }

        self.pin_state.insert(key.clone(), (ts_millis, pinned));

        let Some(chat_row) = self.chats.iter_mut().find(|c| c.id == *chat) else {
            return false;
        };

        if chat_row.fixed == pinned {
            return false;
        }

        chat_row.fixed = pinned;
        true
    }

    /// Store a live message's non-empty push name under its author JID (and
    /// the author's phone-number twin when a LID↔PN mapping is known). A newly
    /// learned name also heals a 1:1 chat row still showing a fallback label
    /// and re-resolves stored message senders. Returns true when the cache
    /// changed.
    pub(super) fn learn_push_name(&mut self, sender: &Jid, name: &str, chat: &ChatId) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }

        let mut changed = false;
        let sender_key = sender.to_non_ad_string();
        if self.pushnames.get(&sender_key).map(String::as_str) != Some(name) {
            self.pushnames.insert(sender_key, name.to_string());
            changed = true;
        }

        if sender.is_lid()
            && let Some(pn_user) = self.lid_pn.get(sender.user_base()).cloned()
        {
            let pn_key = Jid::pn(&pn_user).to_non_ad_string();
            if self.pushnames.get(&pn_key).map(String::as_str) != Some(name) {
                self.pushnames.insert(pn_key, name.to_string());
                changed = true;
            }
        }

        if !changed {
            debug!("WA push name for {sender} unchanged: {name:?}");
            return false;
        }
        debug!("WA learned push name for {sender}: {name:?}");

        let peer_jid = match chat {
            ChatId::WhatsApp(raw) => Jid::from_str(raw).ok(),
            _ => None,
        };
        let is_group_chat = peer_jid.as_ref().is_some_and(|jid| jid.is_group());
        let pn_fallback = peer_jid
            .as_ref()
            .filter(|jid| jid.is_lid())
            .and_then(|jid| {
                self.lid_pn
                    .get(jid.user_base())
                    .map(|pn| Jid::pn(pn).to_non_ad_string())
            });
        if !is_group_chat
            && let Some(peer) = peer_jid
            && let Some(row) = self.chats.iter_mut().find(|c| c.id == *chat)
        {
            let fallback = is_fallback_name(&row.contact_name, &peer)
                || pn_fallback.as_deref().is_some_and(|pn_key| {
                    Jid::from_str(pn_key).is_ok_and(|pn| is_fallback_name(&row.contact_name, &pn))
                });
            if fallback {
                debug!("WA healed fallback chat name for {chat:?} -> {name:?}");
                row.contact_name = name.to_string();
            }
        }

        self.resolve_stale_senders();
        true
    }

    /// Apply an authoritative group subject to the chat row, inserting the row
    /// when the group is not in the list yet. Empty subjects are ignored.
    /// Returns true when a row was created or renamed.
    pub(super) fn set_group_subject(&mut self, chat: ChatId, subject: &str) -> bool {
        let subject = subject.trim();
        if subject.is_empty() {
            return false;
        }
        match self.chats.iter_mut().find(|c| c.id == chat) {
            Some(row) => {
                if row.contact_name == subject {
                    debug!("WA group subject unchanged for {chat:?}: {subject:?}");
                    return false;
                }
                debug!(
                    "WA group subject renamed {chat:?}: {:?} -> {subject:?}",
                    row.contact_name
                );
                row.contact_name = subject.to_string();
                true
            }
            None => {
                debug!("WA group subject inserted group row {chat:?}: {subject:?}");
                self.chats.push(Chat {
                    id: chat,
                    contact_name: subject.to_string(),
                    ..Default::default()
                });
                true
            }
        }
    }

    /// Insert or update the chat list entry for `chat` from a freshly normalized
    /// message, bumping recency timestamp and unread state. Used by the live
    /// `Event::Messages` path.
    pub(super) fn upsert_chat_from_message(&mut self, chat: ChatId, msg: &Message) {
        let last_message_ts = msg.timestamp;
        // A group row must never borrow its sender's name ("You" for our own
        // message, the creator's name for someone else's): until metadata
        // resolves the real subject, key it by the raw group JID.
        let group_fallback = match &chat {
            ChatId::WhatsApp(raw) if Jid::from_str(raw).is_ok_and(|j| j.is_group()) => {
                Some(raw.clone())
            }
            _ => None,
        };

        match self.chats.iter_mut().find(|c| c.id == chat) {
            Some(c) => {
                c.last_message_ts = Some(last_message_ts);

                if is_self_chat(&chat, self.own_lid.as_deref(), self.own_pn.as_deref()) {
                    c.contact_name = "Myself".to_string();
                    c.verified = false;
                }

                if !msg.from_me {
                    c.unread = true;
                    c.unread_count += 1;
                }
            }
            None => {
                let sender = if msg.from_me {
                    if is_self_chat(&chat, self.own_lid.as_deref(), self.own_pn.as_deref()) {
                        "Myself".to_string()
                    } else {
                        "You".to_string()
                    }
                } else {
                    msg.sender.clone()
                };

                let contact_name = if let Some(group_name) = group_fallback {
                    debug!("WA new group row {group_name:?} has no subject yet; using raw JID");
                    group_name
                } else if sender.is_empty() || sender == "Unknown" {
                    match &chat {
                        ChatId::WhatsApp(jid) => Jid::from_str(jid)
                            .map(|j| j.user_base().to_string())
                            .unwrap_or_else(|_| jid.clone()),
                        _ => "Unknown".to_string(),
                    }
                } else {
                    sender
                };

                self.chats.push(Chat {
                    id: chat.clone(),
                    contact_name,
                    last_message_ts: Some(last_message_ts),
                    unread: !msg.from_me,
                    unread_count: if msg.from_me { 0 } else { 1 },
                    ..Default::default()
                });
            }
        }
    }

    /// Upsert the given conversation into the chat list using history-sync
    /// metadata (name, unread, pinned). Preserves any newer `last_message` set
    /// by live data. Conversations that are not really chats on the phone (see
    /// [`should_skip_conversation`]) are not inserted.
    pub(super) fn upsert_conversation(&mut self, conv: &wa::Conversation, chat: ChatId) {
        if let Some(reason) = should_skip_conversation(conv) {
            debug!("WA skipping conversation id={:?} reason={reason}", &conv.id);
            return;
        }

        let (contact_name, verified) =
            if is_self_chat(&chat, self.own_lid.as_deref(), self.own_pn.as_deref()) {
                ("Myself".to_string(), false)
            } else {
                resolve_conversation_name(
                    conv,
                    &self.pushnames,
                    &self.usync_names,
                    &self.usync_verified,
                    &self.lid_pn,
                )
            };

        let unread_count = conv.unread_count.unwrap_or(0) as i32;

        // WhatsApp syncs `pinned` as None in practice (pins arrive only via
        // PinUpdate), so a sync must never clobber an applied pin back to
        // false. Write `fixed` only when the conversation carries a pin
        // value, falling back to any recorded pin state (pins often replay
        // before the row exists and are remembered by `apply_pin`).
        let fixed = conv
            .pinned
            .map(|pinned| pinned > 0)
            .or_else(|| match &chat {
                ChatId::WhatsApp(key) => self.pin_state.get(key).map(|(_, pinned)| *pinned),
                _ => None,
            });

        let exists = self.chats.iter().any(|c| c.id == chat);
        let name_for_log = contact_name.clone();

        // Periodic syncs occasionally carry a conversation whose resolved name
        // is just the raw id/number (no saved name or pushname available, e.g.
        // a group with an empty subject or a LID thread before its mapping is
        // known). Never downgrade a known display name to a raw/fallback label
        // — keep the existing name until a record with a real name arrives.
        let conv_jid = Jid::from_str(&conv.id).ok();
        let is_fallback_name = |name: &str| match conv_jid.as_ref() {
            Some(jid) => is_fallback_name(name, jid),
            None => name == conv.id,
        };
        let new_is_fallback = is_fallback_name(&contact_name);

        match self.chats.iter_mut().find(|c| c.id == chat) {
            Some(c) => {
                if !new_is_fallback || is_fallback_name(&c.contact_name) {
                    c.contact_name = contact_name;
                    c.verified = verified;
                }

                // The HistorySync snapshot is the server's authoritative unread
                // state (reading on the phone lowers it there); do not keep a
                // stale grow-only high-water mark that resurrects read chats.
                c.unread_count = unread_count;
                c.unread = unread_count > 0;
                if let Some(fixed) = fixed {
                    c.fixed = fixed;
                }
            }
            None => self.chats.push(Chat {
                id: chat,
                contact_name,
                unread: unread_count > 0,
                unread_count,
                fixed: fixed.unwrap_or(false),
                verified,
                ..Default::default()
            }),
        }
        debug!(
            "WA upsert_conversation id={:?} name={:?} existed={}",
            &conv.id, name_for_log, exists,
        );
    }

    /// Refresh the `last_message_ts` for a chat from its newest stored history
    /// message (used by history sync after ingestion).
    pub(super) fn refresh_last_message_ts(&mut self, chat: &ChatId) {
        let last_message_ts = self
            .history
            .get(chat)
            .and_then(|h| h.iter().max_by_key(|m| m.timestamp))
            .map(|lm| lm.timestamp);

        if let Some(c) = self.chats.iter_mut().find(|c| c.id == *chat) {
            c.last_message_ts = last_message_ts;
        }
    }
}
