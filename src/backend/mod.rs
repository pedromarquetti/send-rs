/// The mock provider is used for testing and demo mode.
pub mod markup;
pub mod mock;
pub mod telegram;
pub mod text;
pub mod whatsapp;

pub use text::{Text, TextLink, TextSpan, TextStyle};

use std::{fmt::Display, path::Path, str::FromStr, sync};

use anyhow::Result;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::broadcast;
use whatsapp_rust::Jid;

use crate::{
    backend::{mock::MockMessenger, telegram::TelegramMessenger, whatsapp::WhatsAppMessenger},
    config::ProvidersConfig,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
/// Main struct that defines available Messengers
pub enum Provider {
    Telegram,
    WhatsApp,
}

impl Provider {
    pub fn all() -> &'static [Provider] {
        &[Provider::Telegram, Provider::WhatsApp]
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Telegram => "Telegram",
            Self::WhatsApp => "WhatsApp",
        }
    }

    /// Check if provider is enabled in config file
    pub fn is_enabled(&self, providers: &ProvidersConfig) -> bool {
        match self {
            Provider::Telegram => providers.telegram.enabled,
            Provider::WhatsApp => providers.whatsapp,
        }
    }

    /// Toggle enabled in config
    pub fn toggle_enabled(&self, providers: &mut ProvidersConfig) {
        match self {
            Provider::Telegram => providers.telegram.enabled ^= true,
            Provider::WhatsApp => providers.whatsapp ^= true,
        }
    }

    pub fn has_credentials(&self, providers: &ProvidersConfig) -> bool {
        match self {
            Provider::Telegram => providers.telegram.has_credentials(),
            Provider::WhatsApp => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginStepState {
    /// Login completed successfully.
    Done,
    /// Login step accepted, advance to next step.
    NextStep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSteps {
    Phone,
    Password,
    Code,
    /// Event-driven pairing that shows a QR code instead of a text input.
    /// Carries the current QR payload (e.g. the WhatsApp pairing URL).
    QrCode(String),
}

impl Display for AuthSteps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Phone => f.write_str("phone"),
            Self::Code => f.write_str("code"),
            Self::Password => f.write_str("password"),
            Self::QrCode(_) => f.write_str("qr code"),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub enum ChatId {
    Telegram(i64),
    WhatsApp(String),
    #[default]
    // TODO: add a Myself conversation for storing messages
    Myself,
}

impl ChatId {
    /// Converts `&str` to ChatId, needed for whatsapp-rust
    pub fn jid_to_chat_id(data: &str) -> Self {
        match Jid::from_str(data) {
            Ok(jid) => Self::WhatsApp(jid.to_non_ad_string()),
            Err(_) => ChatId::WhatsApp(data.to_string()),
        }
    }

    pub fn to_provider(&self) -> Provider {
        match &self {
            ChatId::Telegram(_) => Provider::Telegram,
            ChatId::WhatsApp(_) => Provider::WhatsApp,
            ChatId::Myself => {
                panic!("ChatId does not have a Provider")
            }
        }
    }

    /// The provider platform this chat belongs to.
    pub fn platform(&self) -> &'static str {
        match self {
            ChatId::Telegram(_) => "Telegram",
            ChatId::WhatsApp(_) => "WhatsApp",
            ChatId::Myself => "",
        }
    }

    /// Short display tag used in the chat list.
    pub fn tag(&self) -> &'static str {
        match self {
            ChatId::Telegram(_) => "TG",
            ChatId::WhatsApp(_) => "WA",
            ChatId::Myself => "ME",
        }
    }
}

impl Display for ChatId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self {
            Self::Myself => f.write_str("Myself"),
            Self::Telegram(id) => f.write_str(&format!("{id}")),
            Self::WhatsApp(id) => f.write_str(id),
        }
    }
}

impl Serialize for ChatId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&match self {
            ChatId::Telegram(id) => format!("tg:{id}"),
            ChatId::WhatsApp(jid) => format!("wa:{jid}"),
            ChatId::Myself => "me".to_string(),
        })
    }
}

impl<'de> serde::Deserialize<'de> for ChatId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.split_once(':') {
            Some(("tg", id)) => id
                .parse::<i64>()
                .map(ChatId::Telegram)
                .map_err(serde::de::Error::custom),
            Some(("wa", jid)) => Ok(ChatId::WhatsApp(jid.to_string())),
            _ if raw == "me" => Ok(ChatId::Myself),
            _ => Err(serde::de::Error::custom("invalid ChatId")),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    pub id: ChatId,
    pub contact_name: String,
    /// Newest message timestamp (epoch seconds) for this chat; the recency
    /// signal used for chat list ordering.
    pub last_message_ts: Option<i64>,
    pub status: Option<String>,
    /// True when the user has pinned/fixed this chat at the top of the list.
    pub fixed: bool,
    /// keeps track of current chat scroll
    /// TODO: make this configurable? should the user be able to config if the chat keeps track of
    /// scroll?
    pub scroll: usize,
    // Keeps track of unread state for the chat
    pub unread: bool,
    pub unread_count: i32,
    /// Whether the peer is a verified business (WhatsApp usync); the chat list
    /// and chat pane render a check mark next to the name.
    #[serde(default)]
    pub verified: bool,
}

impl Chat {
    pub fn status_label(&self) -> Option<&str> {
        self.status
            .as_deref()
            .filter(|status| !status.trim().is_empty())
    }
}

/// A universal message identifier. Opaque to the UI; backends interpret it
/// (e.g. Telegram parses it to a numeric i32 for edit/delete calls).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct MessageId(pub String);

impl MessageId {
    /// Parse this id as a raw i32 (Telegram message ids). Returns `None` for
    /// non-numeric ids (mock, WhatsApp, local/synthetic echoes).
    pub fn to_i32(&self) -> Option<i32> {
        self.0.parse().ok()
    }

    /// Whether this id refers to a local, not-yet-confirmed outgoing echo
    /// (created optimistically by the TUI while the send is in flight).
    pub fn is_local(&self) -> bool {
        self.0.starts_with("local-")
    }
}

impl From<String> for MessageId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for MessageId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl std::ops::Deref for MessageId {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Display for MessageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Context about the original message a reply quotes: who wrote it, when, and
/// a preview of its text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyContext {
    pub id: MessageId,
    pub sender: String,
    pub text: Text,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageAction {
    // TODO: implement "forward" -> forward messages to other users
    Copy,
    Open,
    Reply,
    Edit,
    Delete,
    /// TUI-only pseudo-action shown on failed (outgoing) messages to re-send.
    Retry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Image,
    /// Audio media carries its playback metadata inline so a `MessageMedia` or
    /// `OutboundMessage::Media` whose kind is audio always has the data nearby.
    /// `duration_secs` is `None` when the provider does not report a length
    /// (outbound recordings always set it); `is_voice` is `true` for voice
    /// notes; `waveform` is a downsampled amplitude envelope on the 0..=127
    /// scale both providers use, `None` when unknown.
    Audio {
        #[serde(default)]
        duration_secs: Option<u32>,
        #[serde(default)]
        is_voice: bool,
        #[serde(default)]
        waveform: Option<Vec<u8>>,
    },
    Video,
    Document,
    /// Static sticker (WebP/PNG); rendered through the image pipeline.
    Sticker,
    /// Animated sticker (WebM/TGS/lottie); rendered through the video pipeline.
    AnimatedSticker,
    /// Silent looping video message; rendered through the video pipeline.
    Gif,
    /// Round/portrait video message; rendered through the video pipeline.
    VideoNote,
    Unsupported,
}

impl MediaKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Image => "Image",
            Self::Audio { .. } => "Audio",
            Self::Video => "Video",
            Self::Document => "Document",
            Self::Sticker | Self::AnimatedSticker => "Sticker",
            Self::Gif => "GIF",
            Self::VideoNote => "Video note",
            Self::Unsupported => "Media",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageMedia {
    pub kind: MediaKind,
    pub caption: Option<Text>,
    pub file_name: Option<String>,
}

/// Message that will be sent by us
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundMessage {
    Text {
        text: Text,
    },
    /// Media used to send any type of [`MediaKind`]; voice-note recordings ride
    /// this variant (`MediaKind::Audio` with `is_voice: true`).
    Media {
        kind: MediaKind,
        data: sync::Arc<[u8]>,
        file_name: String,
        caption: Option<Text>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub message_id: MessageId,
    pub chat_id: ChatId,
    pub sender: String,
    /// The author's raw provider-specific id (e.g. a WhatsApp participant LID).
    /// Opaque to the UI; used to route per-author protocol actions such as
    /// group read receipts. Providers that have no such id leave it unset.
    #[serde(default)]
    pub author_id: Option<String>,
    pub text: Text,
    pub timestamp: i64,
    pub from_me: bool,
    pub msg_actions: Vec<MessageAction>,

    pub media: Option<MessageMedia>,
    pub reply_to_id: Option<MessageId>,

    /// Set when this message quotes an earlier one (the reply target).
    /// TODO: Add more context to messages in message list:
    /// message item in Chat should show "XXX replied to 'yyy'" instead of "{who} replied"
    pub reply_ctx: Option<ReplyContext>,
    /// Truthy for an optimistic outgoing echo still awaiting confirmation.
    /// When `pending` and `failed` are both false the message is confirmed.
    pub pending: bool,
    /// Outgoing message that failed to send (no auto-delete; shown grayed
    /// with a Retry action available).
    pub failed: bool,
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Connected,
    Disconnected(String),
    /// Provider became rate limited; `retry_after_secs` is the wait before the
    /// next attempt. Emitted once per flood-wait onset; the TUI renders a live
    /// countdown from the deadline instead of a one-shot status string.
    RateLimited {
        retry_after_secs: u64,
    },
    /// The provider's session was revoked/expired/invalidated. The TUI disables
    /// the provider and lets the user re-login manually.
    AuthInvalid(String),
    Status(String),
    MessageReceived(Message),
    MessageUpdated(Message),
    MessageDeleted {
        chat: Option<ChatId>,
        message_ids: Vec<MessageId>,
    },
    UnreadUpdated {
        chat: ChatId,
        unread: bool,
        unread_count: i32,
    },
    ChatUpdated(Chat),
    /// A chat was deleted on a linked device (removed entirely from the list).
    ChatRemoved {
        chat: Chat,
    },
    /// A complete provider chat-list snapshot, emitted once per history sync so
    /// a large burst is not flood-sent as many tiny events.
    ChatList(Vec<Chat>),
    QrCode(String),
    Error(String, BackendError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    #[error("not authenticated")]
    NotAuthenticated,
    #[error("Telegram rate limited; retry after {0} seconds")]
    FloodWait(u64),
    #[error("operation failed: {0}")]
    Other(String),
}

impl From<anyhow::Error> for BackendError {
    fn from(err: anyhow::Error) -> Self {
        BackendError::Other(err.to_string())
    }
}

impl From<grammers_client::InvocationError> for BackendError {
    fn from(err: grammers_client::InvocationError) -> Self {
        use grammers_client::InvocationError;
        match err {
            InvocationError::Authentication(_) => BackendError::NotAuthenticated,
            InvocationError::Rpc(error)
                if error.code == 420 && error.name == "FLOOD_WAIT" && error.value.is_some() =>
            {
                BackendError::FloodWait(error.value.unwrap() as u64)
            }
            other => BackendError::Other(format!("Telegram: {other}")),
        }
    }
}

impl From<whatsapp_rust::ClientError> for BackendError {
    fn from(err: whatsapp_rust::ClientError) -> Self {
        use whatsapp_rust::ClientError;
        match err {
            ClientError::NotLoggedIn => BackendError::NotAuthenticated,
            ClientError::NotConnected => BackendError::Other("WhatsApp: not connected".into()),
            other => BackendError::Other(format!("WhatsApp: {other}")),
        }
    }
}

impl From<whatsapp_rust::SendError> for BackendError {
    fn from(err: whatsapp_rust::SendError) -> Self {
        use whatsapp_rust::SendError;
        match err {
            SendError::NotLoggedIn => BackendError::NotAuthenticated,
            SendError::Client(e) => BackendError::from(e),
            other => BackendError::Other(format!("WhatsApp: {other}")),
        }
    }
}

impl From<whatsapp_rust::ReceiptError> for BackendError {
    fn from(err: whatsapp_rust::ReceiptError) -> Self {
        use whatsapp_rust::ReceiptError;
        match err {
            ReceiptError::Read(e) | ReceiptError::Played(e) => BackendError::from(e),
            other => BackendError::Other(format!("WhatsApp: {other}")),
        }
    }
}

impl From<whatsapp_rust::ClientUploadError> for BackendError {
    fn from(err: whatsapp_rust::ClientUploadError) -> Self {
        BackendError::Other(format!("WhatsApp: {err}"))
    }
}

impl From<whatsapp_rust::download::ClientDownloadError> for BackendError {
    fn from(err: whatsapp_rust::download::ClientDownloadError) -> Self {
        BackendError::Other(format!("WhatsApp: {err}"))
    }
}

#[async_trait::async_trait]
pub trait Messenger: Send + Sync {
    async fn is_authenticated(&self) -> bool;
    /// Fetch the chat list.
    async fn chats(&self) -> Result<Vec<Chat>, BackendError>;
    /// mark a chat as read
    async fn set_read(&mut self, chat: &ChatId) -> Result<(), BackendError>;
    /// Requests the Messenger provider for chat history.
    async fn history(&self, chat: &ChatId) -> Result<Vec<Message>, BackendError>;
    /// Fetch an older page of chat history, starting before `offset_id` when provided.
    /// The default implementation falls back to the full history load for providers that do not
    /// implement paginated loading yet.
    async fn history_page(
        &self,
        chat: &ChatId,
        offset_id: Option<i32>,
        limit: usize,
    ) -> Result<Vec<Message>, BackendError> {
        let _ = offset_id;
        let _ = limit;
        self.history(chat).await
    }
    /// Fetch full details for the message quoted by `message_id`, if any.
    async fn reply_context(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<ReplyContext>, BackendError>;
    /// Handles sending Client >>> Messenger (provider) messages.
    /// `reply_to` quotes an earlier message id when `Some`. Returns the
    /// confirmed sent message so the caller can reconcile an echo with reality.
    async fn send(
        &self,
        chat: &ChatId,
        msg: &OutboundMessage,
        reply_to: Option<MessageId>,
    ) -> Result<Message, BackendError>;
    /// Delete an already-sent message.
    async fn delete(&self, chat: &ChatId, id: &MessageId) -> Result<(), BackendError>;
    /// Edit an already-sent message, replacing its text.
    async fn edit(&self, chat: &ChatId, id: &MessageId, text: &Text) -> Result<(), BackendError>;
    /// Raw, decrypted media bytes for a message, fetched on demand. Returns
    /// `Ok(None)` when the message has no fetchable media. Nothing is cached.
    async fn media_bytes(
        &self,
        _chat: &ChatId,
        _message_id: &MessageId,
    ) -> Result<Option<Vec<u8>>, BackendError> {
        Ok(None)
    }
    /// Download a message's media to `dest`, the final path (the caller
    /// creates its parent). Returns `Ok(true)` when bytes were written and
    /// `Ok(false)` when the message has no fetchable media — the same split as
    /// [`Messenger::media_bytes`]. Implementations write to a scratch sibling
    /// and rename on success, so an existing `dest` is always complete.
    ///
    /// The default buffers [`Messenger::media_bytes`] in memory; providers
    /// override it to stream large files straight to disk.
    async fn download_media(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
        dest: &Path,
    ) -> Result<bool, BackendError> {
        let Some(bytes) = self.media_bytes(chat, message_id).await? else {
            return Ok(false);
        };
        let part = crate::file::download_part_path(dest);
        if let Err(e) = std::fs::write(&part, &bytes) {
            if let Err(err) = std::fs::remove_file(&part) {
                return Err(BackendError::Other(format!("remove file failed: {err}")));
            };
            return Err(BackendError::Other(format!("download write failed: {e}")));
        }
        crate::file::commit_download(&part, dest)
            .map_err(|e| BackendError::Other(format!("download finalize failed: {e}")))?;
        Ok(true)
    }
    /// Messenger provider >>> Client message handling
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent>;
    /// Move the provider from `constructed/dormant` to `started`.
    ///
    /// The lifecycle every provider follows is:
    ///
    /// ```text
    /// constructed/dormant -> explicitly enabled -> started -> connected/paired
    /// constructed/dormant -> disabled (no transport, no provider fetch)
    /// started -> disabled (`disconnect` stops the transport in place)
    /// stopped -> explicitly enabled again -> fresh start from the same session
    /// started -> graceful shutdown
    /// ```
    ///
    /// Only this call (and the actions that reach it) may open a transport, so
    /// `new`, `subscribe`, `is_authenticated` and a disabled-provider chat-list
    /// poll all stay inert. The TUI calls it once per enabled provider, after
    /// every event receiver is registered, so a late subscription can never drop
    /// the first `Connected` / `QrCode` event. Implementations must be
    /// idempotent: enabling a provider later may call this again, including
    /// after a [`Messenger::disconnect`], which must produce a fresh run built
    /// from the provider's durable session (no logout, no pairing screen).
    ///
    /// Returns `Err` when the run could not be brought up (e.g. the durable
    /// store could not be reopened), letting the caller roll the lifecycle
    /// back. The default is a no-op for providers whose transport is already
    /// live by the time they are constructed.
    async fn start(&self) -> Result<(), BackendError> {
        Ok(())
    }
    /// Optional provider-specific status for a chat, such as Telegram online/last-seen information.
    /// The default is `None`; a provider may fill this in later without changing the UI contract.
    async fn status(&self, _chat: &ChatId) -> Result<Option<String>, BackendError> {
        Ok(None)
    }
    /// Abort an in-flight chat-list refresh (e.g. a flood-wait the user wants to
    /// defer to the next sync tick). The provider aborts the wait early so the
    /// refresh finishes promptly instead of sleeping out the full backoff.
    async fn cancel_chat_refresh(&self) {}
    /// Force the transport to reconnect after entering a "connection lost"
    /// state. Default is a no-op for providers without a persistent transport.
    async fn reconnect(&self) -> Result<(), BackendError> {
        Ok(())
    }
    /// Stop the provider in place: signal the transport to stop reconnecting,
    /// await the run task, stop background tasks, flush cached state. The
    /// durable session (`wa.db`/`wp_cache.json` equivalents) is kept — this is
    /// a disable, not a logout — so a later [`Messenger::start`] may build a
    /// fresh run from it. Idempotent: repeated calls, including calls during
    /// startup, reconnect or shutdown, are safe no-ops after the first.
    async fn disconnect(&mut self) -> Result<(), BackendError>;
    /// Abort an in-progress login flow, discarding any pending tokens/state.
    async fn cancel_login(&mut self) {}

    /// Human-readable names for each login step (e.g. ["Phone", "Code", "Password"]).
    /// Empty vec means this provider has no text-based login flow.
    fn login_steps(&self) -> Vec<AuthSteps> {
        Vec::new()
    }

    /// Placeholder text shown in the input field for the given step index.
    fn login_placeholder(&self, _step: usize) -> &'static str {
        ""
    }

    /// Submit user input for the given step index.
    /// Return `Ok(LoginOutcome::Done)` on successful login,
    /// `Ok(LoginOutcome::NextStep)` to advance, or `Err` on failure.
    async fn login_step(
        &mut self,
        _step: usize,
        _input: &str,
    ) -> Result<LoginStepState, BackendError> {
        Err(BackendError::Other("login not supported".into()))
    }
}

pub enum MessengerKind {
    Telegram(TelegramMessenger),
    WhatsApp(WhatsAppMessenger),
    Mock(Provider, MockMessenger),
    #[cfg(test)]
    Stub(Provider, Box<dyn Messenger>),
}

impl Clone for MessengerKind {
    fn clone(&self) -> Self {
        match self {
            Self::Telegram(m) => Self::Telegram(m.clone()),
            Self::WhatsApp(m) => Self::WhatsApp(m.clone()),
            Self::Mock(p, m) => Self::Mock(*p, m.clone()),
            #[cfg(test)]
            Self::Stub(..) => panic!("MessengerKind::Stub is not cloneable"),
        }
    }
}

macro_rules! delegate_match {
    ($self:expr, $name:ident, ($($args:expr),*), async) => {
        match $self {
            Self::Telegram(m) => m.$name($($args),*).await,
            Self::WhatsApp(m) => m.$name($($args),*).await,
            Self::Mock(_, m) => m.$name($($args),*).await,
            #[cfg(test)]
            Self::Stub(_, m) => m.$name($($args),*).await,
        }
    };
    ($self:expr, $name:ident, ($($args:expr),*), sync) => {
        match $self {
            Self::Telegram(m) => m.$name($($args),*),
            Self::WhatsApp(m) => m.$name($($args),*),
            Self::Mock(_, m) => m.$name($($args),*),
            #[cfg(test)]
            Self::Stub(_, m) => m.$name($($args),*),
        }
    };
}

macro_rules! delegate {
    () => {};
    (, $(#[$meta:meta])* async fn $name:ident(&self $(, $p:ident : $t:ty)*) -> $r:ty ; $($rest:tt)*) => {
        $(#[$meta])*
        pub async fn $name(&self $(, $p: $t)*) -> $r {
            delegate_match!(self, $name, ($($p),*), async)
        }
        delegate!($($rest)*);
    };
    (, async fn $name:ident(&mut self $(, $p:ident : $t:ty)*) -> $r:ty ; $($rest:tt)*) => {
        pub async fn $name(&mut self $(, $p: $t)*) -> $r {
            delegate_match!(self, $name, ($($p),*), async)
        }
        delegate!($($rest)*);
    };
    (, fn $name:ident(&self $(, $p:ident : $t:ty)*) -> $r:ty ; $($rest:tt)*) => {
        pub fn $name(&self $(, $p: $t)*) -> $r {
            delegate_match!(self, $name, ($($p),*), sync)
        }
        delegate!($($rest)*);
    };
    (, fn $name:ident(&mut self $(, $p:ident : $t:ty)*) -> $r:ty ; $($rest:tt)*) => {
        pub fn $name(&mut self $(, $p: $t)*) -> $r {
            delegate_match!(self, $name, ($($p),*), sync)
        }
        delegate!($($rest)*);
    };
}

impl MessengerKind {
    pub fn provider(&self) -> Provider {
        match self {
            Self::Telegram(_) => Provider::Telegram,
            Self::WhatsApp(_) => Provider::WhatsApp,
            Self::Mock(p, _) => *p,
            #[cfg(test)]
            Self::Stub(provider, _) => *provider,
        }
    }

    delegate! {
        , async fn is_authenticated(&self) -> bool ;
        , async fn chats(&self) -> Result<Vec<Chat>, BackendError> ;
        , async fn set_read(&mut self, chat: &ChatId) -> Result<(), BackendError> ;
        , async fn history(&self, chat: &ChatId) -> Result<Vec<Message>, BackendError> ;
        , async fn history_page(&self, chat: &ChatId, offset_id: Option<i32>, limit: usize) -> Result<Vec<Message>, BackendError> ;
        , async fn reply_context(&self, chat: &ChatId, message_id: &MessageId) -> Result<Option<ReplyContext>, BackendError> ;
        , async fn send(&self, chat: &ChatId, msg: &OutboundMessage, reply_to: Option<MessageId>) -> Result<Message, BackendError> ;
        , async fn delete(&self, chat: &ChatId, id: &MessageId) -> Result<(), BackendError> ;
        , async fn edit(&self, chat: &ChatId, id: &MessageId, text: &Text) -> Result<(), BackendError> ;
        , async fn media_bytes(&self, chat: &ChatId, message_id: &MessageId) -> Result<Option<Vec<u8>>, BackendError> ;
        , async fn download_media(&self, chat: &ChatId, message_id: &MessageId, dest: &Path) -> Result<bool, BackendError> ;
        , fn subscribe(&self) -> broadcast::Receiver<BackendEvent> ;
        , async fn start(&self) -> Result<(), BackendError> ;
        , async fn status(&self, chat: &ChatId) -> Result<Option<String>, BackendError> ;
        , async fn cancel_chat_refresh(&self) -> () ;
        , async fn reconnect(&self) -> Result<(), BackendError> ;
        , async fn disconnect(&mut self) -> Result<(), BackendError> ;
        , async fn cancel_login(&mut self) -> () ;
        , fn login_steps(&self) -> Vec<AuthSteps> ;
        , fn login_placeholder(&self, step: usize) -> &'static str ;
        , async fn login_step(&mut self, step: usize, input: &str) -> Result<LoginStepState, BackendError> ;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_id_is_unique_per_platform() {
        let telegram = ChatId::Telegram(42);
        let telegram_again = ChatId::Telegram(42);
        let whatsapp = ChatId::WhatsApp("42@s.whatsapp.net".into());
        assert_eq!(telegram, telegram_again);
        assert_ne!(telegram, whatsapp);
    }

    #[test]
    fn dialog_carries_chat_list_fields() {
        let chat = Chat {
            id: ChatId::WhatsApp("5511999999999@s.whatsapp.net".into()),
            contact_name: "Alice".into(),
            last_message_ts: Some(1_700_000_000),
            unread: true,
            unread_count: 1,
            ..Default::default()
        };
        assert_eq!(chat.contact_name, "Alice");
        assert_eq!(chat.last_message_ts, Some(1_700_000_000));
        assert!(chat.unread);
    }

    #[test]
    fn chat_status_label_ignores_empty_status() {
        let mut chat = Chat::default();
        assert_eq!(chat.status_label(), None);

        chat.status = Some("   ".into());
        assert_eq!(chat.status_label(), None);

        chat.status = Some("online".into());
        assert_eq!(chat.status_label(), Some("online"));
    }

    #[test]
    fn local_message_ids_are_distinguished_from_server_ids() {
        assert!(MessageId::from("local-1").is_local());
        assert!(!MessageId::from("12345").is_local());
        assert_eq!(MessageId::from("12345").to_i32(), Some(12345));
        assert_eq!(MessageId::from("local-1").to_i32(), None);
    }

    #[test]
    fn audio_media_kind_round_trips_metadata() {
        // Cached audio media store the playback metadata inside the kind
        // variant; a serialize/deserialize cycle preserves it.
        let with_fields = MessageMedia {
            kind: MediaKind::Audio {
                duration_secs: Some(12),
                is_voice: true,
                waveform: Some(vec![1, 2, 3]),
            },
            caption: None,
            file_name: None,
        };
        let encoded = serde_json::to_string(&with_fields).unwrap();
        let restored: MessageMedia = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            restored.kind,
            MediaKind::Audio {
                duration_secs: Some(12),
                is_voice: true,
                waveform: Some(vec![1, 2, 3]),
            }
        );

        // Unknown metadata fields default so messages from providers that do
        // not report a duration still construct clean audio.
        let bare: MessageMedia = serde_json::from_str(
            r#"{"kind":{"Audio":{"is_voice":true}},"caption":null,"file_name":null}"#,
        )
        .unwrap();
        assert_eq!(
            bare.kind,
            MediaKind::Audio {
                duration_secs: None,
                is_voice: true,
                waveform: None,
            }
        );
    }

    #[test]
    fn outbound_message_distinguishes_text_from_media() {
        let text = OutboundMessage::Text { text: "hi".into() };
        let media = OutboundMessage::Media {
            kind: MediaKind::Image,
            data: vec![1, 2, 3].into(),
            file_name: "photo.jpg".into(),
            caption: Some("caption".into()),
        };
        assert!(std::mem::discriminant(&text) != std::mem::discriminant(&media));
        assert_eq!(media, media.clone());
        assert_ne!(
            media,
            OutboundMessage::Media {
                kind: MediaKind::Audio {
                    duration_secs: Some(2),
                    is_voice: true,
                    waveform: None,
                },
                data: vec![1, 2, 3].into(),
                file_name: "photo.jpg".into(),
                caption: Some("caption".into()),
            }
        );
    }
}
