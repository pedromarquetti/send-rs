use crate::backend::{AuthSteps, OutboundMessage};
use crate::helpers::relative;

use super::{
    BackendError, BackendEvent, Chat, ChatId, LoginStepState, MediaKind, Message, MessageAction,
    MessageId, MessageMedia, Messenger, ReplyContext, Text, TextLink, TextSpan, TextStyle,
};
use anyhow::Result;
use grammers_client::client::UpdatesConfiguration;
use grammers_client::media::Attribute;
use grammers_client::peer::Dialog;
use grammers_client::sender::SenderPool;
use grammers_client::session::storages::SqliteSession;
use grammers_client::update::Update;
use grammers_client::{Client, SignInError, message};
use grammers_session::updates::UpdatesLike;
use grammers_tl_types as tl;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::sync::{RwLock, broadcast, mpsc};
use tracing::{debug, error, info, warn};

type CachedChats = Option<(Instant, Vec<Chat>)>;

/// How long a fetched dialog snapshot is considered fresh. Shared by the chat
/// list refresh (`chats`) and the per-chat peer resolver (`resolve_chat_peer`)
/// so they agree on when a cache write actually populated the dialog list.
const DIALOG_CACHE_TTL: Duration = Duration::from_secs(5);

fn message_actions(from_me: bool) -> Vec<MessageAction> {
    let mut actions = vec![MessageAction::Reply];
    if from_me {
        actions.extend([MessageAction::Edit, MessageAction::Delete]);
    }

    actions
}

fn telegram_media_kind(msg: &message::Message) -> Option<MediaKind> {
    match msg.media()? {
        grammers_client::media::Media::Photo(_) => Some(MediaKind::Image),
        grammers_client::media::Media::Document(doc) => {
            let raw = &doc.raw;

            // Round/portrait video messages (`tl::types::MessageMediaDocument`
            // sets `round`); they are videos, but the TUI labels them as video
            // notes. Check this before `video` so they never become `Video`.
            if raw.round {
                return Some(MediaKind::VideoNote);
            }

            // Telegram GIFs are MP4/WebM documents marked `Animated`; check
            // before the generic video branch, which would swallow them.
            if doc.is_animated() {
                return Some(MediaKind::Gif);
            }

            if raw.video {
                return Some(MediaKind::Video);
            }

            if raw.voice {
                return Some(MediaKind::Audio {
                    // `doc.duration()` reads the `DocumentAttributeAudio`
                    // attribute, so voice notes report their length before the
                    // TUI decodes the file.
                    duration_secs: doc.duration().map(|d| d.round() as u32),
                    is_voice: true,
                    waveform: None,
                });
            };

            Some(MediaKind::Document)
        }

        grammers_client::media::Media::Sticker(sticker) => {
            let animated = sticker.is_animated()
                || matches!(
                    sticker.document.mime_type(),
                    Some("video/webm" | "application/x-tgsticker")
                );

            Some(if animated {
                MediaKind::AnimatedSticker
            } else {
                MediaKind::Sticker
            })
        }
        grammers_client::media::Media::Geo(_) => Some(MediaKind::Unsupported),
        grammers_client::media::Media::Dice(_) => Some(MediaKind::Unsupported),
        grammers_client::media::Media::Venue(_) => Some(MediaKind::Unsupported),
        grammers_client::media::Media::GeoLive(_) => Some(MediaKind::Unsupported),
        grammers_client::media::Media::WebPage(_) => None,
        grammers_client::media::Media::Contact(_) => Some(MediaKind::Unsupported),
        grammers_client::media::Media::Poll(_) => Some(MediaKind::Unsupported),
        _ => Some(MediaKind::Unsupported),
    }
}

/// Convert Telegram message text (or a media caption) and its UTF-16
/// formatting entities into provider-neutral styled [`Text`].
fn telegram_text_with_entities(text: &str, entities: Option<&[tl::enums::MessageEntity]>) -> Text {
    let Some(entities) = entities else {
        return Text::from(text);
    };

    let total_utf16: usize = text.chars().map(char::len_utf16).sum();
    let char_boundary = |target: usize, round_up: bool| -> usize {
        let mut pos = 0usize;
        for (idx, ch) in text.chars().enumerate() {
            let next = pos + ch.len_utf16();
            if target < next {
                return if round_up && target > pos {
                    idx + 1
                } else {
                    idx
                };
            }
            if target == next {
                return idx + 1;
            }
            pos = next;
        }
        text.chars().count()
    };

    let mut spans = Vec::new();
    let mut links = Vec::new();
    for entity in entities {
        let length = i64::from(entity.length());
        if length <= 0 {
            continue;
        }
        let offset = i64::from(entity.offset());
        let end = offset.saturating_add(length);
        let start_u16 = offset.clamp(0, total_utf16 as i64) as usize;
        let end_u16 = end.clamp(0, total_utf16 as i64) as usize;

        if start_u16 >= end_u16 {
            continue;
        }

        let mut link_url = None;
        let style = match entity {
            tl::enums::MessageEntity::Bold(_) => TextStyle {
                bold: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Italic(_) => TextStyle {
                italic: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Underline(_) => TextStyle {
                underline: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Strike(_) => TextStyle {
                strikethrough: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Code(_) => TextStyle {
                code: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Pre(_) => TextStyle {
                code_block: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Blockquote(_) => TextStyle {
                blockquote: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Spoiler(_) => TextStyle {
                spoiler: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::TextUrl(entity) => {
                link_url = Some(entity.url.clone());
                TextStyle {
                    link: true,
                    ..TextStyle::default()
                }
            }
            tl::enums::MessageEntity::Url(_) => TextStyle {
                link: true,
                ..TextStyle::default()
            },
            tl::enums::MessageEntity::Mention(_)
            | tl::enums::MessageEntity::MentionName(_)
            | tl::enums::MessageEntity::InputMessageEntityMentionName(_) => TextStyle {
                link: true,
                ..TextStyle::default()
            },
            _ => continue,
        };

        let start = char_boundary(start_u16, false);
        let end = char_boundary(end_u16, true);
        if start < end {
            spans.push(TextSpan { start, end, style });
            let url = match entity {
                tl::enums::MessageEntity::TextUrl(_) => link_url,
                tl::enums::MessageEntity::Url(_) => Some(
                    text.chars()
                        .skip(start)
                        .take(end - start)
                        .collect::<String>(),
                ),
                _ => None,
            };
            if let Some(url) = url {
                links.push(TextLink { start, end, url });
            }
        }
    }

    Text::from_spans_and_links(text, spans, links)
}

/// Convert provider-neutral styled [`Text`] into Telegram message entities.
///
/// Telegram entity offsets and lengths are UTF-16 code units, while [`Text`]
/// spans index Unicode scalar values, so ranges are translated through a
/// character-boundary table. Supported styles map one entity per flag; link
/// targets become `TextUrl` entities.
fn telegram_entities_from_text(text: &Text) -> Vec<tl::enums::MessageEntity> {
    let plain = text.plain();
    let mut char_to_utf16 = Vec::with_capacity(plain.chars().count() + 1);
    let mut utf16_pos = 0usize;
    char_to_utf16.push(0);
    for ch in plain.chars() {
        utf16_pos += ch.len_utf16();
        char_to_utf16.push(utf16_pos);
    }
    let char_len = char_to_utf16.len() - 1;
    let range = |start: usize, end: usize| -> Option<(i32, i32)> {
        let start = start.min(char_len);
        let end = end.min(char_len);
        if start >= end {
            return None;
        }
        let offset = i32::try_from(char_to_utf16[start]).ok()?;
        let length = i32::try_from(char_to_utf16[end] - char_to_utf16[start]).ok()?;
        (length > 0).then_some((offset, length))
    };

    let mut entities: Vec<tl::enums::MessageEntity> = Vec::new();
    for span in text.spans() {
        let Some((offset, length)) = range(span.start, span.end) else {
            continue;
        };
        let style = span.style;
        if style.bold {
            entities.push(tl::types::MessageEntityBold { offset, length }.into());
        }
        if style.italic {
            entities.push(tl::types::MessageEntityItalic { offset, length }.into());
        }
        if style.underline {
            entities.push(tl::types::MessageEntityUnderline { offset, length }.into());
        }
        if style.strikethrough {
            entities.push(tl::types::MessageEntityStrike { offset, length }.into());
        }
        if style.code_block {
            entities.push(
                tl::types::MessageEntityPre {
                    offset,
                    length,
                    language: String::new(),
                }
                .into(),
            );
        } else if style.code {
            entities.push(tl::types::MessageEntityCode { offset, length }.into());
        }
        if style.blockquote {
            entities.push(
                tl::types::MessageEntityBlockquote {
                    collapsed: false,
                    offset,
                    length,
                }
                .into(),
            );
        }
        if style.spoiler {
            entities.push(tl::types::MessageEntitySpoiler { offset, length }.into());
        }
    }

    for link in text.links() {
        let Some((offset, length)) = range(link.start, link.end) else {
            continue;
        };
        if link.url.trim().is_empty() {
            continue;
        }
        entities.push(
            tl::types::MessageEntityTextUrl {
                offset,
                length,
                url: link.url.clone(),
            }
            .into(),
        );
    }

    entities.sort_by_key(|entity| (entity.offset(), entity.length()));
    entities
}

fn telegram_message_media(msg: &message::Message) -> Option<MessageMedia> {
    let kind = telegram_media_kind(msg)?;
    let caption = (!msg.text().trim().is_empty())
        .then(|| telegram_text_with_entities(msg.text(), msg.fmt_entities().map(Vec::as_slice)));

    // Document-backed media carry a file name; Photos do not.
    let file_name = match msg.media() {
        Some(grammers_client::media::Media::Document(doc)) => doc.name().map(str::to_string),
        _ => None,
    };

    Some(MessageMedia {
        kind,
        caption,
        file_name,
    })
}

fn telegram_message_text(msg: &message::Message) -> Text {
    if let Some(media) = telegram_message_media(msg) {
        return media
            .caption
            .filter(|caption| !caption.trim().is_empty())
            .unwrap_or_else(|| format!("{}, click to show", media.kind.label()).into());
    }

    telegram_text_with_entities(msg.text(), msg.fmt_entities().map(Vec::as_slice))
}

fn telegram_message_sender(msg: &message::Message, from_me: bool) -> String {
    if from_me {
        return "You".to_string();
    }

    msg.sender()
        .and_then(|p| p.name())
        .or_else(|| msg.peer().and_then(|p| p.name()))
        .unwrap_or("Unknown")
        .to_string()
}

fn telegram_message_id(msg: &message::Message) -> MessageId {
    msg.id().to_string().into()
}

fn telegram_message_reply_to(msg: &message::Message) -> Option<MessageId> {
    msg.reply_to_message_id().map(|id| id.to_string().into())
}

fn normalize_telegram_message(
    msg: &message::Message,
    chat: &ChatId,
    own_chat: Option<&ChatId>,
    reply_ctx: Option<ReplyContext>,
    pending: bool,
    failed: bool,
) -> Message {
    let from_me = msg.outgoing() || own_chat == Some(chat);
    let sender = telegram_message_sender(msg, from_me);
    let media = telegram_message_media(msg);

    let text = match &media {
        Some(media) => match media.caption.as_ref() {
            Some(caption) => {
                let prefix = format!("{}: ", media.kind.label());
                let offset = prefix.chars().count();
                Text::from_spans_and_links(
                    format!("{prefix}{}", caption.plain()),
                    caption.spans().iter().map(|span| TextSpan {
                        start: span.start + offset,
                        end: span.end + offset,
                        style: span.style,
                    }),
                    caption.links().iter().map(|link| TextLink {
                        start: link.start + offset,
                        end: link.end + offset,
                        url: link.url.clone(),
                    }),
                )
            }
            None => format!("{}, click to show", media.kind.label()).into(),
        },
        None => telegram_text_with_entities(msg.text(), msg.fmt_entities().map(Vec::as_slice)),
    };

    Message {
        message_id: telegram_message_id(msg),
        chat_id: chat.clone(),
        sender,
        author_id: None,
        text,
        timestamp: msg.date().timestamp(),
        from_me,
        msg_actions: message_actions(from_me),
        media,
        reply_to_id: telegram_message_reply_to(msg),
        reply_ctx,
        pending,
        failed,
    }
}

async fn self_user_id(client: &Client) -> Option<ChatId> {
    client
        .get_me()
        .await
        .ok()
        .and_then(|user| user.id().bare_id().map(ChatId::Telegram))
}

fn message_chat_id(msg: &message::Message) -> Option<ChatId> {
    msg.peer()
        .and_then(|peer| peer.id().bare_id())
        .or_else(|| msg.peer_id().bare_id())
        .filter(|id| *id != 0)
        .map(ChatId::Telegram)
}

fn pretty_peer_name(msg: &message::Message, fallback: &str) -> String {
    msg.peer()
        .and_then(|peer| peer.name())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

fn telegram_status_label(status: &grammers_tl_types::enums::UserStatus) -> Option<String> {
    match status {
        grammers_tl_types::enums::UserStatus::Empty => None,
        grammers_tl_types::enums::UserStatus::Online(_) => Some("online".to_string()),
        grammers_tl_types::enums::UserStatus::Offline(status) => {
            Some(format!("last seen {}", relative(status.was_online)))
        }
        grammers_tl_types::enums::UserStatus::Recently(_) => Some("recently".to_string()),
        grammers_tl_types::enums::UserStatus::LastWeek(_) => Some("last week".to_string()),
        grammers_tl_types::enums::UserStatus::LastMonth(_) => Some("last month".to_string()),
    }
}

/// The active login step. Stored between `request_code` and `sign_in` calls
/// so the TUI can collect user input across multiple frames.
///
/// Added clippy::large_enum_variant because the mem-usage here is temporary
#[allow(clippy::large_enum_variant)]
pub enum LoginToken {
    CodeRequested {
        token: grammers_client::client::LoginToken,
    },
    PasswordRequired {
        token: grammers_client::client::PasswordToken,
    },
}

#[derive(Clone)]
pub struct TelegramMessenger {
    session: Arc<SqliteSession>,
    api_id: u32,
    client: Arc<RwLock<Client>>,
    api_hash: String,
    tx: broadcast::Sender<BackendEvent>,
    login_token: Arc<RwLock<Option<LoginToken>>>,
    cached_dialogs: Arc<StdMutex<Vec<Dialog>>>,
    chat_refresh: Arc<Mutex<()>>,
    cached_chats: Arc<Mutex<CachedChats>>,
    reply_contexts: Arc<Mutex<HashMap<(ChatId, MessageId), ReplyContext>>>,
    flood_wait_until: Arc<Mutex<Option<Instant>>>,
    sync_update_state_secs: u64,
    shutdown: Arc<AtomicBool>,
    cancel_refresh: Arc<AtomicBool>,
    connection_lost: Arc<AtomicBool>,
    /// Whether the provider is enabled in the config. A disabled messenger
    /// never starts its update listener, so it makes no requests and emits no
    /// `Disconnected`/`Status` events.
    enabled: Arc<AtomicBool>,
    /// The pool's `updates` receiver, kept here so the update listener can be
    /// started lazily on the first [`Self::subscribe`] (mirroring WhatsApp's
    /// lazy bot start). Holding it here also means an enabled-but-not-yet-started
    /// messenger stays silent: no listener, no events.
    updates: Arc<StdMutex<Option<mpsc::UnboundedReceiver<UpdatesLike>>>>,
}

impl TelegramMessenger {
    /// Open (or create) the session, build a [`SenderPool`] and [`Client`].
    /// Spawns the pool runner in a background task.
    /// Does **not** attempt to log in – call [`Messenger::is_authenticated`]
    /// or [`Messenger::login`] afterwards.
    ///
    /// The update listener is started lazily on the first [`Self::subscribe`]
    /// and only when `enabled`, so a configured-but-disabled account is retained
    /// without making any network requests or emitting any events.
    pub async fn new(
        session_dir: PathBuf,
        api_id: u32,
        api_hash: &str,
        sync_update_state_secs: u64,
        enabled: bool,
    ) -> Result<Self, BackendError> {
        let session_path = session_dir.join("tg_session.sqlite");
        let session = Arc::new(
            SqliteSession::open(&session_path)
                .await
                .map_err(|e| BackendError::Other(format!("failed to open TG session: {e}")))?,
        );

        let pool = SenderPool::new(Arc::clone(&session), api_id as i32);

        // The runner must be spawned; it drives all network I/O.
        let runner = pool.runner;
        let updates = pool.updates;
        tokio::spawn(async move { runner.run().await });

        let client = Client::new(pool.handle);

        let (tx, _) = broadcast::channel(128);

        let messenger = Self {
            session,
            api_id,
            client: Arc::new(RwLock::new(client)),
            api_hash: api_hash.to_string(),
            tx,
            login_token: Arc::new(RwLock::new(None)),
            cached_dialogs: Arc::new(StdMutex::new(Vec::new())),
            chat_refresh: Arc::new(Mutex::new(())),
            cached_chats: Arc::new(Mutex::new(None)),
            reply_contexts: Arc::new(Mutex::new(HashMap::new())),
            flood_wait_until: Arc::new(Mutex::new(None)),
            sync_update_state_secs,
            shutdown: Arc::new(AtomicBool::new(false)),
            cancel_refresh: Arc::new(AtomicBool::new(false)),
            connection_lost: Arc::new(AtomicBool::new(false)),
            enabled: Arc::new(AtomicBool::new(enabled)),
            updates: Arc::new(StdMutex::new(Some(updates))),
        };

        Ok(messenger)
    }

    async fn current_client(&self) -> Client {
        self.client.read().await.clone()
    }

    async fn replace_client_with_new_pool(&self) -> mpsc::UnboundedReceiver<UpdatesLike> {
        let pool = SenderPool::new(Arc::clone(&self.session), self.api_id as i32);
        let runner = pool.runner;
        tokio::spawn(async move { runner.run().await });
        let client = Client::new(pool.handle);
        *self.client.write().await = client;
        pool.updates
    }

    /// Start the update listener now if the provider is enabled and the
    /// startup `updates` receiver has not been consumed yet. Mirrors WhatsApp's
    /// lazy bot start: registering the first subscriber before the listener
    /// runs guarantees the initial `Connected` event is never dropped by the
    /// `broadcast` channel for a not-yet-registered receiver.
    fn maybe_start_listener(&self) {
        if !self.enabled.load(Ordering::SeqCst) {
            return;
        }

        let updates = self.updates.lock().unwrap().take();
        if let Some(updates) = updates {
            self.spawn_update_listener(updates);
        }
    }

    /// Reflect the configured enabled state on the messenger. A disabled
    /// messenger never starts its listener (no requests, no events); enabling
    /// it later starts the listener if it has not been started already.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        self.maybe_start_listener();
    }

    fn spawn_update_listener(&self, updates: mpsc::UnboundedReceiver<UpdatesLike>) {
        const MAX_RECONNECT_ATTEMPTS: u32 = 5;

        let telegram = self.clone();

        tokio::spawn(async move {
            let mut current_updates = Some(updates);
            let mut reconnect_attempt = 0u32;

            loop {
                let Some(updates) = current_updates.take() else {
                    break;
                };

                if telegram.shutdown.load(Ordering::SeqCst) {
                    break;
                }

                let current_client = telegram.current_client().await;

                let config = UpdatesConfiguration {
                    catch_up: false,
                    ..Default::default()
                };

                let mut stream = match current_client.stream_updates(updates, config).await {
                    Ok(s) => s,
                    Err(e) => {
                        let reason = format!("Telegram update stream failed to start: {e}");
                        warn!(reason);
                        let _ = telegram.tx.send(BackendEvent::Disconnected(reason.clone()));
                        let Some(delay) = telegram
                            .handle_stream_failure(
                                &reason,
                                reconnect_attempt,
                                !current_client.is_authorized().await.unwrap_or(false),
                                MAX_RECONNECT_ATTEMPTS,
                            )
                            .await
                        else {
                            break;
                        };
                        reconnect_attempt += 1;
                        if telegram.shutdown.load(Ordering::SeqCst) || delay.is_zero() {
                            break;
                        }
                        tokio::time::sleep(delay).await;
                        current_updates = Some(telegram.replace_client_with_new_pool().await);
                        continue;
                    }
                };

                telegram.connection_lost.store(false, Ordering::SeqCst);
                reconnect_attempt = 0;
                let _ = telegram.tx.send(BackendEvent::Connected);
                telegram.clear_status();

                info!("Telegram update stream started");

                let mut own_chat = self_user_id(&current_client).await;
                let mut sync_interval = tokio::time::interval(std::time::Duration::from_secs(
                    telegram.sync_update_state_secs,
                ));
                let mut stream_reason = None;

                loop {
                    if telegram.shutdown.load(Ordering::SeqCst) {
                        if let Err(e) = stream.sync_update_state().await {
                            error!("Failed to sync update state before shutdown: {e}");
                        }
                        break;
                    }

                    tokio::select! {
                        biased;

                        _ = sync_interval.tick() => {
                            if let Err(e) = stream.sync_update_state().await {
                                error!("Failed to sync update state: {e}");
                            } else {
                                debug!("Update state synced to session");
                            }
                        }

                        update = stream.next() => {
                            match update {
                                Ok(update) => match update {
                                    Update::NewMessage(msg) => {
                                        let Some(chat_id) = message_chat_id(&msg) else {
                                            debug!(msg_id = msg.id(), "Skipping new message without usable peer metadata");
                                            continue;
                                        };

                                        if own_chat.is_none() {
                                            own_chat = self_user_id(&current_client).await;
                                        }

                                        let reply_ctx = reply_context(&current_client, &msg).await;

                                        let from_me =
                                            msg.outgoing() || own_chat.as_ref() == Some(&chat_id);

                                        let sender = telegram_message_sender(&msg, from_me);
                                        let text = telegram_message_text(&msg);

                                        let text_preview: String =
                                            text.plain().chars().take(80).collect();
                                        debug!(
                                            sender,
                                            chat_id = ?chat_id,
                                            text_preview,
                                            "MessageReceived"
                                        );

                                        let message = normalize_telegram_message(
                                            &msg,
                                            &chat_id,
                                            own_chat.as_ref(),
                                            reply_ctx,
                                            false,
                                            false,
                                        );

                                        let last_message_ts = msg.date().timestamp();
                                        let _ = telegram.tx.send(BackendEvent::MessageReceived(message.clone()));

                                        *telegram.cached_chats.lock().await = None;

                                        let _ = telegram.tx.send(BackendEvent::ChatUpdated(Chat {
                                            id: chat_id,
                                            contact_name: pretty_peer_name(&msg, &sender),
                                            last_message_ts: Some(last_message_ts),
                                            status: None,
                                            fixed: false,
                                            verified: false,
                                            scroll: 0,
                                            unread: false,
                                            unread_count: 0,
                                        }));
                                    }
                                    Update::MessageEdited(msg) => {
                                        let Some(chat_id) = message_chat_id(&msg) else {
                                            debug!(msg_id = msg.id(), "Skipping edited message without usable peer metadata");
                                            continue;
                                        };

                                        if own_chat.is_none() {
                                            own_chat = self_user_id(&current_client).await;
                                        }

                                        let last_message_ts = msg.date().timestamp();
                                        let message = normalize_telegram_message(
                                            &msg,
                                            &chat_id,
                                            own_chat.as_ref(),
                                            None,
                                            false,
                                            false,
                                        );

                                        let _ = telegram.tx.send(BackendEvent::MessageUpdated(message));

                                        *telegram.cached_chats.lock().await = None;

                                        debug!(
                                            chat_id = ?chat_id,
                                            last_message_ts,
                                            "MessageUpdated"
                                        );
                                    }
                                    Update::MessageDeleted(del) => {
                                        let chat = del.channel_id().map(ChatId::Telegram);
                                        let message_ids = del
                                            .messages()
                                            .iter()
                                            .map(|id| id.to_string().into())
                                            .collect::<Vec<_>>();

                                        if message_ids.is_empty() {
                                            continue;
                                        }

                                        debug!(chat = ?chat, ids = message_ids.len(), "MessageDeleted");
                                        let _ = telegram.tx.send(BackendEvent::MessageDeleted { chat, message_ids });

                                        *telegram.cached_chats.lock().await = None;
                                    }
                                    Update::Raw(raw) => {
                                        if let tl::enums::Update::UserStatus(ref u) = *raw {
                                            let chat_id = ChatId::Telegram(u.user_id);
                                            let status = telegram_status_label(&u.status);
                                            debug!(
                                                chat_id = ?chat_id,
                                                status = ?status,
                                                "UserStatus update"
                                            );
                                            let _ = telegram.tx.send(BackendEvent::ChatUpdated(Chat {
                                                id: chat_id,
                                                contact_name: String::new(),
                                                last_message_ts: None,
                                                status,
                                                fixed: false,
                                                verified: false,
                                                scroll: 0,
                                                unread: false,
                                                unread_count: 0,
                                            }));
                                        } else if let tl::enums::Update::ReadHistoryInbox(ref u) = *raw {
                                            let peer_id = match &u.peer {
                                                tl::enums::Peer::User(u) => u.user_id,
                                                tl::enums::Peer::Chat(c) => c.chat_id,
                                                tl::enums::Peer::Channel(c) => c.channel_id,
                                            };

                                            let chat_id = ChatId::Telegram(peer_id);
                                            debug!(
                                                chat_id = ?chat_id,
                                                still_unread = u.still_unread_count,
                                                max_id = u.max_id,
                                                "ReadHistoryInbox"
                                            );
                                            let _ = telegram.tx.send(BackendEvent::UnreadUpdated {
                                                chat: chat_id,
                                                unread: u.still_unread_count > 0,
                                                unread_count: u.still_unread_count,
                                            });

                                            *telegram.cached_chats.lock().await = None;
                                        } else if let tl::enums::Update::ReadChannelInbox(ref u) = *raw {
                                            let chat_id = ChatId::Telegram(u.channel_id);
                                            debug!(
                                                chat_id = ?chat_id,
                                                still_unread = u.still_unread_count,
                                                max_id = u.max_id,
                                                "ReadChannelInbox"
                                            );
                                            let _ = telegram.tx.send(BackendEvent::UnreadUpdated {
                                                chat: chat_id,
                                                unread: u.still_unread_count > 0,
                                                unread_count: u.still_unread_count,
                                            });

                                            *telegram.cached_chats.lock().await = None;
                                        } else {
                                            debug!("Telegram update (unhandled): {raw:?}");
                                        }
                                    }
                                    _ => {}
                                },
                                Err(e) => {
                                    let reason = format!("Telegram update stream error: {e}");
                                    stream_reason = Some(reason.clone());
                                    if let Err(sync_err) = stream.sync_update_state().await {
                                        error!("Failed to sync update state before reconnect: {sync_err}");
                                    }
                                    let _ = telegram.tx.send(BackendEvent::Disconnected(reason));
                                    break;
                                }
                            }
                        }
                    }
                }

                if telegram.shutdown.load(Ordering::SeqCst) {
                    break;
                }

                let Some(reason) = stream_reason else {
                    break;
                };

                let Some(delay) = telegram
                    .handle_stream_failure(
                        &reason,
                        reconnect_attempt,
                        !current_client.is_authorized().await.unwrap_or(false),
                        MAX_RECONNECT_ATTEMPTS,
                    )
                    .await
                else {
                    break;
                };

                reconnect_attempt += 1;

                if delay.is_zero() {
                    break;
                }

                tokio::time::sleep(delay).await;

                if telegram.shutdown.load(Ordering::SeqCst) {
                    break;
                }

                current_updates = Some(telegram.replace_client_with_new_pool().await);
            }
        });
    }

    /// React to an update-stream failure.
    ///
    /// Returns `Some(delay)` when the listener should sleep and then retry with a
    /// fresh client pool, and `None` when the listener is done: shutdown /
    /// irrecoverable, a session that is no longer valid, or the bounded reconnect
    /// window was exhausted (the TUI shows a "connection lost" state and the user
    /// can press the retry key to [`TelegramMessenger::reconnect`]).
    async fn handle_stream_failure(
        &self,
        reason: &str,
        reconnect_attempt: u32,
        unauthenticated: bool,
        max_attempts: u32,
    ) -> Option<Duration> {
        if Self::is_session_invalid(reason, unauthenticated) {
            self.connection_lost.store(true, Ordering::SeqCst);
            let _ = self.tx.send(BackendEvent::AuthInvalid(reason.to_string()));
            return None;
        }

        if reconnect_attempt >= max_attempts {
            self.connection_lost.store(true, Ordering::SeqCst);
            let _ = self
                .tx
                .send(BackendEvent::Status("Telegram connection lost".to_string()));
            return None;
        }

        self.connection_lost.store(false, Ordering::SeqCst);
        let delay = Self::reconnect_delay(reason, reconnect_attempt, unauthenticated);
        if delay.is_zero() {
            return None;
        }
        let _ = self.tx.send(BackendEvent::Status(format!(
            "Telegram disconnected — reconnecting in {}s",
            delay.as_secs()
        )));
        Some(delay)
    }

    fn is_session_invalid(reason: &str, unauthenticated: bool) -> bool {
        let lowercase = reason.to_ascii_lowercase();
        lowercase.contains("not authenticated")
            || lowercase.contains("session_password_needed")
            || lowercase.contains("session_revoked")
            || lowercase.contains("session_invalid")
            || lowercase.contains("auth_key_unregistered")
            || lowercase.contains("auth_key_invalid")
            || lowercase.contains("invalid session")
            || lowercase.contains("invalid auth")
            || unauthenticated
    }

    fn reconnect_delay(reason: &str, attempt: u32, unauthenticated: bool) -> Duration {
        let lowercase = reason.to_ascii_lowercase();

        if lowercase.contains("dropped")
            || lowercase.contains("quit")
            || lowercase.contains("shutdown")
        {
            return Duration::ZERO;
        }

        if lowercase.contains("flood_wait") {
            return Duration::from_secs(30);
        }

        if Self::is_session_invalid(reason, unauthenticated) {
            return Duration::from_secs(30);
        }

        let backoff = 1u32 << attempt.min(5);
        Duration::from_secs(backoff.min(30) as u64)
    }

    async fn status_for_peer_ref(
        &self,
        client: &Client,
        peer_ref: &grammers_session::types::PeerRef,
    ) -> Result<Option<String>, BackendError> {
        let peer = client.resolve_peer(*peer_ref).await?;
        let grammers_client::peer::Peer::User(user) = peer else {
            return Ok(None);
        };

        Ok(telegram_status_label(user.status()))
    }

    fn cache_dialogs(&self, dialogs: Vec<Dialog>) {
        *self.cached_dialogs.lock().unwrap() = dialogs;
    }

    fn find_dialog_peer_ref(
        &self,
        bare_id: i64,
    ) -> Option<grammers_client::session::types::PeerRef> {
        self.cached_dialogs
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.peer.id().bare_id() == Some(bare_id))
            .map(|d| d.peer_ref())
    }

    /// Resolve the peer for a chat id.
    ///
    /// Hits the dialog cache first; on a miss it refreshes the dialog list once
    /// and retries. The TUI renders chats from the persisted chat-list cache
    /// before the first dialog fetch completes, so a miss here is usually a
    /// startup race rather than a genuinely absent dialog.
    ///
    /// A refetch is only attempted while the dialog cache is cold (no fetch, or
    /// one older than [`DIALOG_CACHE_TTL`]); this prevents the chat-poll refresh
    /// from re-listing dialogs on every tick for a chat that is simply not a
    /// dialog. The `chat_refresh` mutex serializes the refetch behind any
    /// in-flight `chats()` fetch (which then populates the cache we re-check),
    /// so concurrent chat-opens reuse a single dialog listing.
    ///
    /// A failed refetch propagates its error (`FloodWait`, not-authenticated,
    /// connection loss); only a successful fetch that still lacks the peer
    /// yields the "not found in dialog cache" message.
    async fn resolve_chat_peer(
        &self,
        bare_id: i64,
    ) -> Result<grammers_client::session::types::PeerRef, BackendError> {
        if let Some(peer_ref) = self.find_dialog_peer_ref(bare_id) {
            return Ok(peer_ref);
        }

        let _refresh = self.chat_refresh.lock().await;

        if let Some(peer_ref) = self.find_dialog_peer_ref(bare_id) {
            return Ok(peer_ref);
        }

        let cache = {
            let cached = self.cached_chats.lock().await;
            match cached.as_ref() {
                Some((loaded_at, _)) => loaded_at.elapsed() >= DIALOG_CACHE_TTL,
                None => true,
            }
        };

        if cache {
            let chats = match self.fetch_chats_once().await {
                Ok(chats) => chats,
                Err(error) => return Err(error),
            };

            // Mirror `chats()` so the dialog cache carries a freshness stamp
            // even when the refetch came through a per-chat resolver; without
            // it, every later miss would re-list dialogs again.
            *self.cached_chats.lock().await = Some((Instant::now(), chats));

            if let Some(peer_ref) = self.find_dialog_peer_ref(bare_id) {
                return Ok(peer_ref);
            }
        }

        Err(BackendError::Other(format!(
            "chat {bare_id} not found in dialog cache"
        )))
    }

    /// Fetch a message's downloadable media by id. `None` when the message id
    /// is not numeric, the message is gone, or it carries no media.
    async fn fetch_media(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<(grammers_client::media::Media, i32)>, BackendError> {
        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Err(BackendError::Other("not a Telegram chat".into())),
        };
        let Some(id) = message_id.to_i32() else {
            return Ok(None);
        };

        let peer_ref = self.resolve_chat_peer(bare_id).await?;
        let client = self.current_client().await;
        let Some(msg) = client
            .get_messages_by_id(peer_ref, &[id])
            .await?
            .into_iter()
            .flatten()
            .next()
        else {
            return Ok(None);
        };
        Ok(msg.media().map(|media| (media, id)))
    }

    async fn fetch_chats_once(&self) -> Result<Vec<Chat>, BackendError> {
        info!("Fetching Telegram dialogs...");

        let client = self.current_client().await;
        let mut dialogs_iter = client.iter_dialogs();
        let mut chats = Vec::new();
        let mut raw_dialogs = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();

        while let Some(dialog) = dialogs_iter.next().await? {
            let peer = dialog.peer();
            let Some(bare_id) = peer.id().bare_id().filter(|id| *id != 0) else {
                debug!("Skipping Telegram dialog without usable peer id");
                continue;
            };
            let id = ChatId::Telegram(bare_id);
            let contact_name = peer.name().unwrap_or("Unknown").to_string();

            if !seen_ids.insert(bare_id) {
                warn!(
                    bare_id,
                    contact_name = %contact_name,
                    "Skipping duplicate Telegram dialog peer"
                );
                continue;
            }

            let last_message_ts = dialog
                .last_message
                .as_ref()
                .map(|msg| msg.date().timestamp());

            let unread_count = match &dialog.raw {
                grammers_client::tl::enums::Dialog::Dialog(d) => d.unread_count,
                grammers_client::tl::enums::Dialog::Folder(_) => 0,
            };
            let fixed = match &dialog.raw {
                grammers_client::tl::enums::Dialog::Dialog(d) => d.pinned,
                grammers_client::tl::enums::Dialog::Folder(d) => d.pinned,
            };
            let status = self
                .status_for_peer_ref(&client, &dialog.peer_ref())
                .await
                .ok()
                .flatten();

            chats.push(Chat {
                id,
                contact_name,
                last_message_ts,
                status,
                fixed,
                verified: false,
                unread: unread_count > 0,
                unread_count,
                scroll: 0,
            });
            raw_dialogs.push(dialog);
        }

        info!(
            dialogs = chats.len(),
            names = ?chats
                .iter()
                .map(|chat| (&chat.contact_name, &chat.id))
                .collect::<Vec<_>>(),
            "Loaded Telegram dialogs"
        );

        self.cache_dialogs(raw_dialogs);

        Ok(chats)
    }

    fn clear_status(&self) {
        let _ = self.tx.send(BackendEvent::Status(String::new()));
    }

    /// Sleep for `wait`, checking the cancellation flag so an in-flight refresh
    /// aborts promptly when the user presses the cancel key. Returns
    /// `Err(FloodWait(remaining))` on cancellation so the caller defers the
    /// retry to the next chat-list sync tick.
    async fn sleep_with_cancel(&self, wait: Duration) -> Result<(), BackendError> {
        let start = Instant::now();
        loop {
            if self.cancel_refresh.load(Ordering::SeqCst) {
                let remaining = wait.saturating_sub(start.elapsed()).as_secs().max(1);
                warn!(remaining, "Telegram refresh cancelled by user");
                return Err(BackendError::FloodWait(remaining));
            }

            if start.elapsed() >= wait {
                return Ok(());
            }

            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Fetches the quoted original message for an incoming reply and builds its
/// context for display. Returns `None` when `msg` is not a reply.
async fn reply_context(_client: &Client, msg: &message::Message) -> Option<ReplyContext> {
    msg.reply_to_message_id()?;

    let target: message::Message = match msg.get_reply().await {
        Ok(Some(m)) => m,
        _ => return None,
    };

    let id = target.id().to_string().into();
    let sender = if target.outgoing() {
        "You".to_string()
    } else {
        target
            .sender()
            .and_then(|p| p.name())
            .unwrap_or("Unknown")
            .to_string()
    };

    let text = telegram_text_with_entities(target.text(), target.fmt_entities().map(Vec::as_slice));
    let timestamp = target.date().timestamp();

    Some(ReplyContext {
        id,
        sender,
        text,
        timestamp,
    })
}

/// Maps [`MediaKind`] -> [`Attribute`]
///
/// Photos use [`InputMessage::photo`] instead; plain documents and stickers need
/// no extra attribute beyond the auto-added filename. Audio kinds are the
/// metadata-driven case: a voice note becomes `Attribute::Voice { duration,
/// waveform }`, a regular audio file `Attribute::Audio`, using the real
/// `duration_secs` (not a zero placeholder).
fn telegram_media_attribute(kind: MediaKind) -> Option<Attribute> {
    match kind {
        MediaKind::Audio {
            duration_secs,
            is_voice: true,
            waveform,
        } => Some(Attribute::Voice {
            duration: Duration::from_secs(u64::from(duration_secs.unwrap_or(0))),
            waveform,
        }),
        MediaKind::Audio {
            duration_secs,
            is_voice: false,
            ..
        } => Some(Attribute::Audio {
            duration: Duration::from_secs(u64::from(duration_secs.unwrap_or(0))),
            title: None,
            performer: None,
        }),
        MediaKind::Video | MediaKind::Gif => Some(Attribute::Video {
            round_message: false,
            supports_streaming: false,
            duration: Duration::ZERO,
            w: 0,
            h: 0,
        }),
        MediaKind::VideoNote => Some(Attribute::Video {
            round_message: true,
            supports_streaming: false,
            duration: Duration::ZERO,
            w: 0,
            h: 0,
        }),
        MediaKind::Image
        | MediaKind::Document
        | MediaKind::Sticker
        | MediaKind::AnimatedSticker
        | MediaKind::Unsupported => None,
    }
}

#[async_trait::async_trait]
impl Messenger for TelegramMessenger {
    async fn status(&self, chat: &ChatId) -> Result<Option<String>, BackendError> {
        let ChatId::Telegram(bare_id) = chat else {
            return Ok(None);
        };

        let client = self.current_client().await;
        let peer_ref = self.resolve_chat_peer(*bare_id).await?;

        self.status_for_peer_ref(&client, &peer_ref).await
    }

    async fn is_authenticated(&self) -> bool {
        self.current_client()
            .await
            .is_authorized()
            .await
            .unwrap_or(false)
    }

    async fn cancel_chat_refresh(&self) {
        self.cancel_refresh.store(true, Ordering::SeqCst);
    }

    async fn reconnect(&self) -> Result<(), BackendError> {
        let _ = self
            .tx
            .send(BackendEvent::Status(String::from("reconnecting...")));

        info!("reconnecting Telegram...");

        if self.shutdown.load(Ordering::SeqCst) || !self.enabled.load(Ordering::SeqCst) {
            return Ok(());
        }

        if !self.connection_lost.swap(false, Ordering::SeqCst) {
            return Ok(());
        }

        self.clear_status();
        let updates = self.replace_client_with_new_pool().await;
        self.spawn_update_listener(updates);
        Ok(())
    }

    async fn chats(&self) -> Result<Vec<Chat>, BackendError> {
        const MAX_REFRESH_WAIT: u64 = 120;

        self.cancel_refresh.store(false, Ordering::SeqCst);

        loop {
            let refresh = self.chat_refresh.lock().await;
            {
                let cached = self.cached_chats.lock().await;
                if let Some((loaded_at, chats)) = cached.as_ref()
                    && loaded_at.elapsed() < DIALOG_CACHE_TTL
                {
                    debug!("Using cached Telegram dialogs");
                    return Ok(chats.clone());
                }
            }

            let cooldown = {
                let mut wait_until = self.flood_wait_until.lock().await;
                match *wait_until {
                    Some(until) if until > Instant::now() => Some(until),
                    Some(_) => {
                        *wait_until = None;
                        None
                    }
                    None => None,
                }
            };

            if let Some(until) = cooldown {
                let wait = until.saturating_duration_since(Instant::now());
                drop(refresh);
                let _ = self.tx.send(BackendEvent::RateLimited {
                    retry_after_secs: wait.as_secs().max(1),
                });
                self.sleep_with_cancel(wait).await?;
                continue;
            }

            match self.fetch_chats_once().await {
                Ok(chats) => {
                    *self.cached_chats.lock().await = Some((Instant::now(), chats.clone()));
                    self.clear_status();
                    return Ok(chats);
                }

                Err(BackendError::FloodWait(seconds)) if seconds <= MAX_REFRESH_WAIT => {
                    let until = Instant::now() + std::time::Duration::from_secs(seconds);
                    *self.flood_wait_until.lock().await = Some(until);
                    drop(refresh);
                    let _ = self.tx.send(BackendEvent::RateLimited {
                        retry_after_secs: seconds.max(1),
                    });
                    self.sleep_with_cancel(std::time::Duration::from_secs(seconds))
                        .await?;
                }
                Err(BackendError::FloodWait(seconds)) => {
                    drop(refresh);
                    let until = Instant::now() + std::time::Duration::from_secs(seconds);
                    *self.flood_wait_until.lock().await = Some(until);
                    let _ = self.tx.send(BackendEvent::RateLimited {
                        retry_after_secs: seconds.max(1),
                    });
                    return Err(BackendError::FloodWait(seconds));
                }
                Err(error) => {
                    drop(refresh);
                    return Err(error);
                }
            }
        }
    }

    async fn set_read(&mut self, chat: &ChatId) -> Result<(), BackendError> {
        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Ok(()),
        };
        let peer_ref = self.resolve_chat_peer(bare_id).await?;
        debug!(bare_id, "Marking chat as read");
        let client = self.current_client().await;
        client.mark_as_read(peer_ref).await?;
        Ok(())
    }

    async fn history(&self, chat: &ChatId) -> Result<Vec<Message>, BackendError> {
        self.history_page(chat, None, 100).await
    }

    async fn history_page(
        &self,
        chat: &ChatId,
        offset_id: Option<i32>,
        limit: usize,
    ) -> Result<Vec<Message>, BackendError> {
        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Err(BackendError::Other("not a Telegram chat".into())),
        };

        let peer_ref = self.resolve_chat_peer(bare_id).await?;

        debug!(bare_id, offset_id, limit, "Fetching paged message history");

        let client = self.current_client().await;
        let own_chat = self_user_id(&client).await;
        let mut messages_rev = Vec::new();
        let mut msg_iter = client.iter_messages(peer_ref).limit(limit.max(1));

        if let Some(offset) = offset_id {
            msg_iter = msg_iter.offset_id(offset);
        }

        while let Some(msg) = msg_iter.next().await? {
            let message =
                normalize_telegram_message(&msg, chat, own_chat.as_ref(), None, false, false);
            messages_rev.push(message);
        }

        messages_rev.reverse();
        debug!(bare_id, count = messages_rev.len(), "History page loaded");
        Ok(messages_rev)
    }

    async fn reply_context(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<ReplyContext>, BackendError> {
        let cache_key = (chat.clone(), message_id.clone());

        if let Some(context) = self.reply_contexts.lock().await.get(&cache_key).cloned() {
            return Ok(Some(context));
        }

        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Err(BackendError::Other("not a Telegram chat".into())),
        };

        let peer_ref = self.resolve_chat_peer(bare_id).await?;
        let id = message_id.to_i32().ok_or_else(|| {
            BackendError::Other("telegram reply needs a numeric message id".into())
        })?;

        let client = self.current_client().await;
        let message = client
            .get_messages_by_id(peer_ref, &[id])
            .await?
            .into_iter()
            .next()
            .flatten();

        match message {
            Some(message) => {
                let context = reply_context(&client, &message).await;

                if let Some(context) = &context {
                    self.reply_contexts
                        .lock()
                        .await
                        .insert(cache_key, context.clone());
                }

                Ok(context)
            }
            None => Ok(None),
        }
    }

    async fn send(
        &self,
        chat: &ChatId,
        msg: &OutboundMessage,
        reply_to: Option<MessageId>,
    ) -> Result<Message, BackendError> {
        // Reject unsupported media before any network work so the error is
        // surfaced (and testable) offline.
        if let OutboundMessage::Media {
            kind: MediaKind::Unsupported,
            ..
        } = msg
        {
            return Err(BackendError::Other(
                "Telegram: unsupported media kind".into(),
            ));
        }

        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Err(BackendError::Other("not a Telegram chat".into())),
        };

        let peer_ref = self.resolve_chat_peer(bare_id).await?;
        let client = self.current_client().await;

        let reply_id = reply_to.as_ref().and_then(|id| id.to_i32());

        let input = match msg {
            OutboundMessage::Text { text } => {
                let mut input = message::InputMessage::new()
                    .text(text.plain().to_string())
                    .fmt_entities(telegram_entities_from_text(text));
                if let Some(reply_id) = reply_id {
                    input = input.reply_to(Some(reply_id));
                }
                input
            }
            OutboundMessage::Media {
                kind,
                data,
                file_name,
                caption,
                ..
            } => {
                let uploaded = client
                    .upload_stream(&mut Cursor::new(&data[..]), data.len(), file_name.clone())
                    .await
                    .map_err(|e| BackendError::Other(format!("Telegram: upload failed: {e}")))?;

                let (caption, caption_entities) = match caption {
                    Some(caption) => (
                        caption.plain().to_string(),
                        telegram_entities_from_text(caption),
                    ),
                    None => (String::new(), Vec::new()),
                };
                let mut input = match *kind {
                    MediaKind::Image => message::InputMessage::new()
                        .text(caption)
                        .fmt_entities(caption_entities)
                        .photo(uploaded),
                    MediaKind::Audio { .. }
                    | MediaKind::Video
                    | MediaKind::Gif
                    | MediaKind::VideoNote
                    | MediaKind::Document
                    | MediaKind::Sticker
                    | MediaKind::AnimatedSticker => {
                        let mut input = message::InputMessage::new()
                            .text(caption)
                            .fmt_entities(caption_entities)
                            .document(uploaded);

                        if let Some(attribute) = telegram_media_attribute(kind.clone()) {
                            input = input.attribute(attribute);
                        }

                        input
                    }
                    MediaKind::Unsupported => unreachable!("rejected above"),
                };

                if let Some(reply_id) = reply_id {
                    input = input.reply_to(Some(reply_id));
                }

                input
            }
        };

        debug!(bare_id, "Sending message");

        let client = self.current_client().await;
        let sent = client.send_message(peer_ref, input).await?;

        let own_chat = Some(chat);
        let message = normalize_telegram_message(&sent, chat, own_chat, None, false, false);

        Ok(Message {
            reply_to_id: reply_to.clone(),
            ..message
        })
    }

    async fn delete(&self, chat: &ChatId, id: &MessageId) -> Result<(), BackendError> {
        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Err(BackendError::Other("not a Telegram chat".into())),
        };
        let msg_id = id.to_i32().ok_or_else(|| {
            BackendError::Other("telegram delete needs a numeric message id".into())
        })?;

        let peer_ref = self.resolve_chat_peer(bare_id).await?;

        debug!(bare_id, msg_id, "Deleting message");

        let client = self.current_client().await;
        client.delete_messages(peer_ref, &[msg_id]).await?;

        Ok(())
    }

    async fn edit(&self, chat: &ChatId, id: &MessageId, text: &Text) -> Result<(), BackendError> {
        let bare_id = match chat {
            ChatId::Telegram(id) => *id,
            _ => return Err(BackendError::Other("not a Telegram chat".into())),
        };
        let msg_id = id.to_i32().ok_or_else(|| {
            BackendError::Other("telegram edit needs a numeric message id".into())
        })?;

        let peer_ref = self.resolve_chat_peer(bare_id).await?;

        let input = message::InputMessage::new()
            .text(text.plain().to_string())
            .fmt_entities(telegram_entities_from_text(text));
        let client = self.current_client().await;

        client.edit_message(peer_ref, msg_id, input).await?;
        Ok(())
    }

    async fn media_bytes(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<Vec<u8>>, BackendError> {
        let Some((media, id)) = self.fetch_media(chat, message_id).await? else {
            return Ok(None);
        };

        debug!(message_id = id, "Fetching media bytes on demand");
        let client = self.current_client().await;

        let mut bytes = Vec::new();
        let mut download = client.iter_download(&media);
        while let Some(chunk) = download.next().await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok((!bytes.is_empty()).then_some(bytes))
    }

    async fn download_media(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
        dest: &Path,
    ) -> Result<bool, BackendError> {
        let Some((media, id)) = self.fetch_media(chat, message_id).await? else {
            return Ok(false);
        };

        debug!(message_id = id, path = %dest.display(), "Downloading Telegram media to file");
        let client = self.current_client().await;
        let part = crate::file::download_part_path(dest);
        if let Err(e) = client.download_media(&media, &part).await {
            let _ = std::fs::remove_file(&part);
            return Err(e.into());
        }
        crate::file::commit_download(&part, dest)
            .map_err(|e| BackendError::Other(format!("Telegram: finalize download: {e}")))?;
        Ok(true)
    }

    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        let receiver = self.tx.subscribe();
        // Register the receiver above before starting the listener so the
        // initial `Connected` event is delivered and not dropped by the
        // `broadcast` channel having no subscribers yet.
        self.maybe_start_listener();
        receiver
    }

    async fn disconnect(&mut self) -> Result<(), BackendError> {
        self.shutdown.store(true, Ordering::SeqCst);

        let client = self.current_client().await;

        client.disconnect();

        let _ = self.tx.send(BackendEvent::Disconnected(
            "Telegram disconnected".to_string(),
        ));
        Ok(())
    }

    async fn cancel_login(&mut self) {
        *self.login_token.write().await = None;
    }

    fn login_steps(&self) -> Vec<AuthSteps> {
        vec![AuthSteps::Phone, AuthSteps::Code, AuthSteps::Password]
    }

    fn login_placeholder(&self, step: usize) -> &'static str {
        match step {
            0 => "+1234567890",
            1 => "12345",
            2 => "your 2FA password",
            _ => "",
        }
    }

    async fn login_step(
        &mut self,
        step: usize,
        input: &str,
    ) -> Result<LoginStepState, BackendError> {
        match step {
            0 => {
                info!(phone = input, "Telegram login: requesting code");
                let client = self.current_client().await;
                let token = client.request_login_code(input, &self.api_hash).await?;
                *self.login_token.write().await = Some(LoginToken::CodeRequested { token });
                Ok(LoginStepState::NextStep)
            }
            1 => {
                let token = self.login_token.write().await.take().ok_or_else(|| {
                    BackendError::Other("no login token – call request_code first".into())
                })?;

                match token {
                    LoginToken::CodeRequested { token } => {
                        info!("Telegram login: submitting code");

                        match self.current_client().await.sign_in(&token, input).await {
                            Ok(_user) => {
                                info!("Telegram login: success");
                                Ok(LoginStepState::Done)
                            }
                            Err(SignInError::PasswordRequired(password_token)) => {
                                info!("Telegram login: 2FA password required");
                                *self.login_token.write().await =
                                    Some(LoginToken::PasswordRequired {
                                        token: password_token,
                                    });
                                Ok(LoginStepState::NextStep)
                            }
                            Err(SignInError::InvalidCode) => {
                                warn!("Telegram login: invalid code");
                                Err(BackendError::Other("invalid code".into()))
                            }
                            Err(SignInError::SignUpRequired) => {
                                warn!("Telegram login: sign-up required");
                                Err(BackendError::Other(
                                "sign-up required – create an account with an official Telegram client first"
                                    .into(),
                            ))
                            }
                            Err(other) => {
                                error!("Telegram login failed: {other}");
                                Err(BackendError::Other(format!("sign-in failed: {other}")))
                            }
                        }
                    }
                    LoginToken::PasswordRequired { .. } => Err(BackendError::Other(
                        "call check_password instead of sign_in".into(),
                    )),
                }
            }
            2 => {
                let token = self
                    .login_token
                    .write()
                    .await
                    .take()
                    .ok_or_else(|| BackendError::Other("no password token".into()))?;

                match token {
                    LoginToken::PasswordRequired { token } => {
                        info!("Telegram login: submitting 2FA password");

                        match self
                            .current_client()
                            .await
                            .check_password(token, input.as_bytes())
                            .await
                        {
                            Ok(_user) => {
                                info!("Telegram login: 2FA success");
                                Ok(LoginStepState::Done)
                            }
                            Err(SignInError::InvalidPassword(_)) => {
                                warn!("Telegram login: invalid password");
                                Err(BackendError::Other("invalid password".into()))
                            }
                            Err(other) => {
                                error!("Telegram password check failed: {other}");
                                Err(BackendError::Other(format!(
                                    "password check failed: {other}"
                                )))
                            }
                        }
                    }
                    LoginToken::CodeRequested { .. } => Err(BackendError::Other(
                        "call sign_in instead of check_password".into(),
                    )),
                }
            }
            _ => Err(BackendError::Other("unknown login step".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_messenger(enabled: bool) -> (TelegramMessenger, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "senders_tg_lazy_{}_{}",
            std::process::id(),
            std::thread::current()
                .name()
                .unwrap_or("")
                .replace(':', "_")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let messenger = TelegramMessenger::new(
            dir.clone(),
            12345,
            "0123456789abcdef0123456789abcdef",
            1,
            enabled,
        )
        .await
        .expect("messenger constructs offline");
        (messenger, dir)
    }

    fn updates_stored(messenger: &TelegramMessenger) -> bool {
        messenger.updates.lock().unwrap().is_some()
    }

    fn span(start: usize, end: usize, style: TextStyle) -> TextSpan {
        TextSpan { start, end, style }
    }

    fn entity_list(text: &str, entities: Option<&[tl::enums::MessageEntity]>) -> Text {
        telegram_text_with_entities(text, entities)
    }

    #[test]
    fn telegram_entities_from_text_maps_styles_and_utf16_offsets() {
        let plain = "😀 bold code\nblock quote";
        let all = TextStyle {
            bold: true,
            italic: true,
            underline: true,
            strikethrough: true,
            spoiler: true,
            ..TextStyle::default()
        };
        let text = Text::from_spans(
            plain,
            [
                TextSpan {
                    start: 2,
                    end: 6,
                    style: all,
                },
                TextSpan {
                    start: 7,
                    end: 11,
                    style: TextStyle {
                        code: true,
                        ..TextStyle::default()
                    },
                },
                TextSpan {
                    start: 12,
                    end: 17,
                    style: TextStyle {
                        code_block: true,
                        ..TextStyle::default()
                    },
                },
                TextSpan {
                    start: 18,
                    end: 23,
                    style: TextStyle {
                        blockquote: true,
                        ..TextStyle::default()
                    },
                },
            ],
        );
        let entities = telegram_entities_from_text(&text);
        let has = |offset: i32, length: i32, pred: fn(&tl::enums::MessageEntity) -> bool| {
            entities.iter().any(|entity| {
                entity.offset() == offset && entity.length() == length && pred(entity)
            })
        };

        assert!(has(3, 4, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Bold(_)
        )));
        assert!(has(3, 4, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Italic(_)
        )));
        assert!(has(3, 4, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Underline(_)
        )));
        assert!(has(3, 4, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Strike(_)
        )));
        assert!(has(3, 4, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Spoiler(_)
        )));
        assert!(has(8, 4, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Code(_)
        )));
        assert!(has(13, 5, |entity| match entity {
            tl::enums::MessageEntity::Pre(pre) => pre.language.is_empty(),
            _ => false,
        }));
        assert!(has(19, 5, |entity| matches!(
            entity,
            tl::enums::MessageEntity::Blockquote(_)
        )));
        assert_eq!(entities.len(), 8);
    }

    #[test]
    fn telegram_entities_from_text_preserves_link_targets() {
        let text = Text::from_spans_and_links(
            "😀 click here",
            [],
            [TextLink {
                start: 2,
                end: 7,
                url: "https://example.com/full".into(),
            }],
        );
        let entities = telegram_entities_from_text(&text);
        assert_eq!(entities.len(), 1);
        match &entities[0] {
            tl::enums::MessageEntity::TextUrl(entity) => {
                assert_eq!(entity.offset, 3);
                assert_eq!(entity.length, 5);
                assert_eq!(entity.url, "https://example.com/full");
            }
            other => panic!("expected TextUrl entity, got {other:?}"),
        }

        let detected = Text::new("see https://example.com/x");
        let entities = telegram_entities_from_text(&detected);
        assert!(entities.iter().any(|entity| match entity {
            tl::enums::MessageEntity::TextUrl(entity) => {
                entity.url == "https://example.com/x"
            }
            _ => false,
        }));
    }

    #[test]
    fn telegram_entities_map_basic_styles_and_partial_overlap() {
        let entities = [
            tl::types::MessageEntityBold {
                offset: 0,
                length: 5,
            }
            .into(),
            tl::types::MessageEntityItalic {
                offset: 3,
                length: 5,
            }
            .into(),
        ];
        let text = entity_list("hello world", Some(&entities));
        assert_eq!(text.plain(), "hello world");
        assert_eq!(
            text.spans(),
            &[
                span(
                    0,
                    3,
                    TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    3,
                    5,
                    TextStyle {
                        bold: true,
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    5,
                    8,
                    TextStyle {
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn telegram_entities_map_nested_styles() {
        let entities = [
            tl::types::MessageEntityBold {
                offset: 0,
                length: 3,
            }
            .into(),
            tl::types::MessageEntityItalic {
                offset: 1,
                length: 1,
            }
            .into(),
        ];
        let text = entity_list("abc", Some(&entities));
        assert_eq!(
            text.spans(),
            &[
                span(
                    0,
                    1,
                    TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    1,
                    2,
                    TextStyle {
                        bold: true,
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    2,
                    3,
                    TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn telegram_entities_map_remaining_formatting_styles() {
        let text = "abcdefghijk";
        let entities = [
            tl::types::MessageEntityUnderline {
                offset: 0,
                length: 1,
            }
            .into(),
            tl::types::MessageEntityStrike {
                offset: 1,
                length: 1,
            }
            .into(),
            tl::types::MessageEntityCode {
                offset: 2,
                length: 1,
            }
            .into(),
            tl::types::MessageEntityPre {
                offset: 3,
                length: 1,
                language: String::new(),
            }
            .into(),
            tl::types::MessageEntityBlockquote {
                collapsed: false,
                offset: 4,
                length: 1,
            }
            .into(),
            tl::types::MessageEntitySpoiler {
                offset: 5,
                length: 1,
            }
            .into(),
            tl::types::MessageEntityTextUrl {
                offset: 6,
                length: 1,
                url: "https://example.com".into(),
            }
            .into(),
            tl::types::MessageEntityUrl {
                offset: 7,
                length: 1,
            }
            .into(),
            tl::types::MessageEntityMention {
                offset: 8,
                length: 1,
            }
            .into(),
            tl::types::MessageEntityMentionName {
                offset: 9,
                length: 1,
                user_id: 123,
            }
            .into(),
            tl::types::MessageEntityBold {
                offset: 10,
                length: 1,
            }
            .into(),
        ];
        let text = entity_list(text, Some(&entities));
        assert_eq!(
            text.spans(),
            &[
                span(
                    0,
                    1,
                    TextStyle {
                        underline: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    1,
                    2,
                    TextStyle {
                        strikethrough: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    2,
                    3,
                    TextStyle {
                        code: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    3,
                    4,
                    TextStyle {
                        code_block: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    4,
                    5,
                    TextStyle {
                        blockquote: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    5,
                    6,
                    TextStyle {
                        spoiler: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    6,
                    10,
                    TextStyle {
                        link: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    10,
                    11,
                    TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn telegram_text_url_and_url_entities_preserve_link_targets() {
        let entities = [tl::types::MessageEntityTextUrl {
            offset: 0,
            length: 10,
            url: "https://example.com/full-target?x=1".into(),
        }
        .into()];
        let text = entity_list("click here", Some(&entities));
        assert_eq!(
            text.links(),
            &[TextLink {
                start: 0,
                end: 10,
                url: "https://example.com/full-target?x=1".into(),
            }]
        );
        assert_eq!(
            text.spans(),
            &[span(
                0,
                10,
                TextStyle {
                    link: true,
                    ..TextStyle::default()
                }
            )]
        );

        let url = "https://example.com/path_(x)";
        let entities = [tl::types::MessageEntityUrl {
            offset: 0,
            length: url.chars().count() as i32,
        }
        .into()];
        let text = entity_list(url, Some(&entities));
        assert_eq!(
            text.links(),
            &[TextLink {
                start: 0,
                end: url.chars().count(),
                url: url.into(),
            }]
        );
    }

    #[test]
    fn telegram_entities_convert_utf16_offsets_over_emoji() {
        let entities = [
            tl::types::MessageEntityBold {
                offset: 1,
                length: 2,
            }
            .into(),
            tl::types::MessageEntityItalic {
                offset: 1,
                length: 3,
            }
            .into(),
        ];
        let text = entity_list("a😀b", Some(&entities));
        assert_eq!(text.plain(), "a😀b");
        assert_eq!(
            text.spans(),
            &[
                span(
                    1,
                    2,
                    TextStyle {
                        bold: true,
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    2,
                    3,
                    TextStyle {
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );

        let split = [tl::types::MessageEntityUnderline {
            offset: 2,
            length: 1,
        }
        .into()];
        let text = entity_list("a😀b", Some(&split));
        assert_eq!(
            text.spans(),
            &[span(
                1,
                2,
                TextStyle {
                    underline: true,
                    ..TextStyle::default()
                }
            )]
        );
    }

    #[test]
    fn telegram_entities_clamp_out_of_range_and_ignore_empty() {
        let entities = [
            tl::types::MessageEntityBold {
                offset: 3,
                length: 100,
            }
            .into(),
            tl::types::MessageEntityItalic {
                offset: 99,
                length: 5,
            }
            .into(),
            tl::types::MessageEntityUnderline {
                offset: -2,
                length: 4,
            }
            .into(),
            tl::types::MessageEntityStrike {
                offset: 2,
                length: 0,
            }
            .into(),
            tl::types::MessageEntityCode {
                offset: 1,
                length: -3,
            }
            .into(),
            tl::types::MessageEntitySpoiler {
                offset: -5,
                length: 2,
            }
            .into(),
        ];
        let text = entity_list("hello", Some(&entities));
        assert_eq!(
            text.spans(),
            &[
                span(
                    0,
                    2,
                    TextStyle {
                        underline: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    3,
                    5,
                    TextStyle {
                        bold: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn telegram_unsupported_entities_remain_plain() {
        let entities = [
            tl::types::MessageEntityHashtag {
                offset: 0,
                length: 5,
            }
            .into(),
            tl::types::MessageEntityBotCommand {
                offset: 6,
                length: 4,
            }
            .into(),
            tl::types::MessageEntityEmail {
                offset: 11,
                length: 5,
            }
            .into(),
            tl::types::MessageEntityUnknown {
                offset: 0,
                length: 16,
            }
            .into(),
        ];
        let text = entity_list("hello @cmd a@b.c", Some(&entities));
        assert_eq!(text.plain(), "hello @cmd a@b.c");
        assert!(text.spans().is_empty());
        assert_eq!(entity_list("plain", None).plain(), "plain");
        assert!(entity_list("plain", None).spans().is_empty());
    }

    #[test]
    fn telegram_caption_entities_are_mapped() {
        let entities = [tl::types::MessageEntityBold {
            offset: 6,
            length: 7,
        }
        .into()];
        let caption = entity_list("photo caption", Some(&entities));
        assert_eq!(caption.plain(), "photo caption");
        assert_eq!(
            caption.spans(),
            &[span(
                6,
                13,
                TextStyle {
                    bold: true,
                    ..TextStyle::default()
                }
            )]
        );
    }

    #[test]
    fn media_attribute_maps_kinds() {
        use grammers_client::media::Attribute;

        // A voice-note kind yields `Attribute::Voice` carrying the *real*
        // duration and waveform from the kind (payload -> attribute flow).
        let voice = telegram_media_attribute(MediaKind::Audio {
            duration_secs: Some(14),
            is_voice: true,
            waveform: Some(vec![7, 9, 11]),
        })
        .unwrap();
        match voice {
            Attribute::Voice { duration, waveform } => {
                assert_eq!(duration.as_secs(), 14);
                assert_eq!(waveform, Some(vec![7, 9, 11]));
            }
            _ => panic!("expected Voice attribute"),
        }

        // A non-voice audio file stays `Attribute::Audio` but keeps its length.
        let audio = telegram_media_attribute(MediaKind::Audio {
            duration_secs: Some(180),
            is_voice: false,
            waveform: None,
        })
        .unwrap();
        match audio {
            Attribute::Audio {
                duration,
                title: None,
                performer: None,
            } => assert_eq!(duration.as_secs(), 180),
            _ => panic!("expected Audio attribute"),
        }

        assert!(matches!(
            telegram_media_attribute(MediaKind::Video),
            Some(Attribute::Video {
                round_message: false,
                ..
            })
        ));
        assert!(matches!(
            telegram_media_attribute(MediaKind::Gif),
            Some(Attribute::Video {
                round_message: false,
                ..
            })
        ));
        assert!(matches!(
            telegram_media_attribute(MediaKind::VideoNote),
            Some(Attribute::Video {
                round_message: true,
                ..
            })
        ));
        for kind in [
            MediaKind::Image,
            MediaKind::Document,
            MediaKind::Sticker,
            MediaKind::AnimatedSticker,
            MediaKind::Unsupported,
        ] {
            assert!(telegram_media_attribute(kind.clone()).is_none(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn unsupported_media_kind_is_rejected_offline() {
        let (messenger, dir) = test_messenger(false).await;
        let media = OutboundMessage::Media {
            kind: MediaKind::Unsupported,
            data: vec![].into(),
            file_name: "x.bin".into(),
            caption: None,
        };
        let err = messenger
            .send(&ChatId::Telegram(1), &media, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unsupported media kind"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn listener_is_lazy_and_gated_on_enabled() {
        let (messenger, dir) = test_messenger(false).await;

        // Construction never starts the listener: the `updates` receiver stays
        // parked in the messenger.
        assert!(updates_stored(&messenger), "no eager listener");

        // A disabled messenger that is subscribed to must not spawn the
        // listener either (no requests, no events) — the receiver is kept.
        let receiver = messenger.subscribe();
        assert!(updates_stored(&messenger), "disabled subscribe stays inert");
        drop(receiver);

        // Enabling consumes the receiver exactly once and starts the listener;
        // further enable calls are no-ops.
        messenger.set_enabled(true);
        assert!(
            !updates_stored(&messenger),
            "enabled subscribe starts listener"
        );
        messenger.set_enabled(true);
        assert!(!updates_stored(&messenger), "listener started only once");

        messenger.shutdown.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_chat_peer_skips_refetch_when_cache_is_fresh() {
        let (messenger, dir) = test_messenger(false).await;

        // A fresh dialog snapshot (recent `cached_chats`) means the dialog list
        // was already enumerated; a peer that is not in it is genuinely absent.
        // The resolver must report that without attempting another network
        // round-trip (which would fail offline).
        *messenger.cached_chats.lock().await = Some((Instant::now(), Vec::new()));

        let err = messenger.resolve_chat_peer(999).await.unwrap_err();
        assert!(
            matches!(err, BackendError::Other(ref msg) if msg.contains("chat 999 not found in dialog cache")),
            "expected not-found error, got {err:?}"
        );

        messenger.shutdown.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
