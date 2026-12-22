use crate::helpers::now;

use super::{
    BackendError, BackendEvent, Chat, ChatId, MediaKind, Message, MessageAction, MessageId,
    MessageMedia, Messenger, ReplyContext, Text,
};
#[cfg(test)]
use super::{MessengerKind, Provider};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::time::{Duration, sleep};

const NEWS_ID: ChatId = ChatId::Telegram(101);
const FAMILY_ID: ChatId = ChatId::Telegram(102);
const ALICE_ID: ChatId = ChatId::Telegram(103);
const ECHO_ID: ChatId = ChatId::Telegram(104);
const ECHO_SENDER: &str = "Echo Bot";

const FIXTURE_IMAGE_W: u32 = 16;
const FIXTURE_IMAGE_H: u32 = 16;

#[derive(Clone)]
pub struct MockMessenger {
    name: &'static str,
    state: Arc<Mutex<State>>,
    tx: broadcast::Sender<BackendEvent>,
    incoming_chat: ChatId,
    echo_chat: ChatId,
}

struct State {
    chats: Vec<Chat>,
    history: HashMap<ChatId, Vec<Message>>,
    outgoing_seq: u64,
    authenticated: bool,
    connected: bool,
}

struct MockData {
    chats: Vec<Chat>,
    history: HashMap<ChatId, Vec<Message>>,
    incoming_chat: ChatId,
    echo_chat: ChatId,
}

impl MockMessenger {
    pub fn new(name: &'static str) -> Self {
        let (tx, _) = broadcast::channel(128);
        let data = mock_data(name);
        Self {
            name,
            state: Arc::new(Mutex::new(State {
                chats: data.chats,
                history: data.history,
                outgoing_seq: 0,
                authenticated: true,
                connected: true,
            })),
            tx,
            incoming_chat: data.incoming_chat,
            echo_chat: data.echo_chat,
        }
    }

    pub fn spawn_incoming_messages(&self) {
        self.spawn_incoming_messages_every(Duration::from_secs(15));
    }

    fn spawn_incoming_messages_every(&self, interval: Duration) {
        let tx = self.tx.clone();
        let chat = self.incoming_chat.clone();
        let state = self.state.clone();
        let name = self.name;
        tokio::spawn(async move {
            let mut n = 0u64;
            loop {
                sleep(interval).await;
                n += 1;
                let msg = Message {
                    message_id: format!("mock-{name}-incoming-{n}").into(),
                    chat_id: chat.clone(),
                    sender: format!("{name} Mock"),
                    author_id: None,
                    text: format!("simulated incoming message #{n}").into(),
                    timestamp: now(),
                    from_me: false,
                    msg_actions: Vec::new(),
                    media: None,
                    reply_to_id: None,
                    reply_ctx: None,
                    pending: false,
                    failed: false,
                };
                let Ok(mut state) = state.lock() else {
                    return;
                };
                state
                    .history
                    .entry(chat.clone())
                    .or_default()
                    .push(msg.clone());
                drop(state);
                if tx.send(BackendEvent::MessageReceived(msg)).is_err() {
                    return;
                }
            }
        });
    }
}

#[async_trait::async_trait]
impl Messenger for MockMessenger {
    async fn status(&self, _chat: &super::ChatId) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    async fn is_authenticated(&self) -> bool {
        self.state
            .lock()
            .map(|s| s.authenticated && s.connected)
            .unwrap_or(false)
    }

    async fn chats(&self) -> Result<Vec<Chat>, BackendError> {
        let state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        Ok(state.chats.clone())
    }

    async fn set_read(&mut self, chat: &ChatId) -> Result<(), BackendError> {
        let mut state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        for entry in &mut state.chats {
            if entry.id == *chat {
                entry.unread = false;
                entry.unread_count = 0;
                break;
            }
        }
        Ok(())
    }

    async fn history(&self, chat: &ChatId) -> Result<Vec<Message>, BackendError> {
        let state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        let messages = state.history.get(chat).cloned().unwrap_or_default();
        Ok(messages)
    }

    async fn reply_context(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<ReplyContext>, BackendError> {
        let state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        let context = state
            .history
            .get(chat)
            .and_then(|messages| {
                messages
                    .iter()
                    .find(|message| message.message_id == *message_id)
            })
            .and_then(|message| {
                message.reply_to_id.as_ref().and_then(|reply_id| {
                    state
                        .history
                        .get(chat)
                        .into_iter()
                        .flatten()
                        .find(|original| original.message_id == *reply_id)
                        .map(|original| ReplyContext {
                            id: original.message_id.clone(),
                            sender: original.sender.clone(),
                            text: original.text.clone(),
                            timestamp: original.timestamp,
                        })
                })
            });
        Ok(context)
    }

    async fn send(
        &self,
        chat: &ChatId,
        msg_in: &crate::backend::OutboundMessage,
        reply_to: Option<MessageId>,
    ) -> Result<Message, BackendError> {
        let (text, media) = match msg_in {
            crate::backend::OutboundMessage::Text { text } => (text.clone(), None),
            crate::backend::OutboundMessage::Media {
                kind,
                file_name,
                caption,
                ..
            } => {
                let media = Some(MessageMedia {
                    kind: kind.clone(),
                    caption: caption.clone(),
                    file_name: Some(file_name.clone()),
                });
                let text = caption
                    .clone()
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or_else(|| format!("{}, click to show", kind.label()).into());
                (text, media)
            }
        };
        let mut state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        state.outgoing_seq += 1;
        let reply_context = reply_to.as_ref().and_then(|id| {
            state
                .history
                .get(chat)
                .and_then(|messages| messages.iter().find(|message| message.message_id == *id))
                .map(|message| ReplyContext {
                    id: message.message_id.clone(),
                    sender: message.sender.clone(),
                    text: message.text.clone(),
                    timestamp: message.timestamp,
                })
        });
        let msg = Message {
            message_id: format!("mock-outgoing-{}", state.outgoing_seq).into(),
            chat_id: chat.clone(),
            sender: "You".into(),
            author_id: None,
            text: text.clone(),
            timestamp: now(),
            from_me: true,
            msg_actions: vec![MessageAction::Edit, MessageAction::Delete],
            media: media.clone(),
            reply_to_id: reply_to.clone(),
            reply_ctx: reply_context,
            pending: false,
            failed: false,
        };
        state
            .history
            .entry(chat.clone())
            .or_default()
            .push(msg.clone());
        let updated_chat = state
            .chats
            .iter()
            .find(|c| c.id == *chat)
            .cloned()
            .map(|mut c| {
                c.last_message_ts = Some(msg.timestamp);
                c
            });
        drop(state);

        self.tx
            .send(BackendEvent::MessageReceived(msg.clone()))
            .map_err(|_| BackendError::Other("event channel closed".into()))?;
        if let Some(chat) = updated_chat {
            self.tx
                .send(BackendEvent::ChatUpdated(chat))
                .map_err(|_| BackendError::Other("event channel closed".into()))?;
        }

        if chat == &self.echo_chat {
            self.spawn_echo(chat.clone(), &text, media);
        }
        Ok(msg)
    }

    async fn delete(&self, chat: &ChatId, id: &MessageId) -> Result<(), BackendError> {
        let mut state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        if let Some(msgs) = state.history.get_mut(chat) {
            msgs.retain(|m| m.message_id != *id);
        }
        Ok(())
    }

    async fn edit(&self, chat: &ChatId, id: &MessageId, text: &Text) -> Result<(), BackendError> {
        let mut state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        if let Some(msgs) = state.history.get_mut(chat)
            && let Some(m) = msgs.iter_mut().find(|m| m.message_id == *id)
        {
            m.text = text.clone();
        }
        Ok(())
    }

    async fn media_bytes(
        &self,
        chat: &ChatId,
        message_id: &MessageId,
    ) -> Result<Option<Vec<u8>>, BackendError> {
        let state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        let kind = state.history.get(chat).and_then(|messages| {
            messages
                .iter()
                .find(|m| m.message_id == *message_id)
                .and_then(|m| m.media.as_ref())
                .map(|media| media.kind.clone())
        });
        drop(state);
        match kind {
            Some(MediaKind::Image | MediaKind::Sticker) => {}
            Some(MediaKind::Audio { .. }) => return Ok(Some(fixture_wav_bytes())),
            _ => return Ok(None),
        }

        let image = ::image::RgbImage::from_fn(FIXTURE_IMAGE_W, FIXTURE_IMAGE_H, |x, y| {
            let on = ((x / 2) + (y / 2)) % 2 == 0;
            if on {
                ::image::Rgb([70, 150, 220])
            } else {
                ::image::Rgb([245, 215, 130])
            }
        });
        let mut bytes = Vec::new();
        ::image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                ::image::ImageFormat::Png,
            )
            .map_err(|e| {
                BackendError::Other(format!(
                    "{} mock failed to encode fixture image: {e}",
                    self.name
                ))
            })?;
        Ok(Some(bytes))
    }

    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.tx.subscribe()
    }

    async fn disconnect(&mut self) -> Result<(), BackendError> {
        let mut state = self
            .state
            .lock()
            .map_err(|e| BackendError::Other(format!("{} mock state poisoned: {e}", self.name)))?;
        state.connected = false;
        Ok(())
    }
}

impl MockMessenger {
    fn spawn_echo(&self, chat: ChatId, text: &Text, media: Option<MessageMedia>) {
        let tx = self.tx.clone();
        let state = self.state.clone();
        let sender = ECHO_SENDER.to_string();
        let text = text.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(150)).await;
            let Ok(mut state) = state.lock() else {
                return;
            };
            state.outgoing_seq += 1;
            let msg = Message {
                message_id: format!("mock-echo-{}", state.outgoing_seq).into(),
                chat_id: chat.clone(),
                sender: sender.clone(),
                author_id: None,
                text: text.clone(),
                timestamp: now(),
                from_me: false,
                msg_actions: Vec::new(),
                media: media.clone(),
                reply_to_id: None,
                reply_ctx: None,
                pending: false,
                failed: false,
            };
            state
                .history
                .entry(chat.clone())
                .or_default()
                .push(msg.clone());
            let updated_chat = state
                .chats
                .iter()
                .find(|c| c.id == chat)
                .cloned()
                .map(|mut c| {
                    c.last_message_ts = Some(msg.timestamp);
                    c
                });
            drop(state);
            if tx.send(BackendEvent::MessageReceived(msg)).is_err() {
                return;
            }
            if let Some(chat) = updated_chat {
                let _ = tx.send(BackendEvent::ChatUpdated(chat));
            }
        });
    }
}

fn mock_data(name: &'static str) -> MockData {
    let mut history: HashMap<ChatId, Vec<Message>> = HashMap::new();
    match name {
        "Telegram" => {
            let chats = vec![
                Chat {
                    id: NEWS_ID.clone(),
                    contact_name: "Telegram News".into(),
                    last_message_ts: Some(100),
                    unread: false,
                    unread_count: 0,
                    ..Default::default()
                },
                Chat {
                    id: FAMILY_ID.clone(),
                    contact_name: "Family Group".into(),
                    last_message_ts: Some(200),
                    unread: true,
                    unread_count: 3,
                    ..Default::default()
                },
                Chat {
                    id: ALICE_ID.clone(),
                    contact_name: "Alice".into(),
                    last_message_ts: Some(300),
                    unread: false,
                    unread_count: 0,
                    ..Default::default()
                },
                Chat {
                    id: ECHO_ID.clone(),
                    contact_name: ECHO_SENDER.into(),
                    last_message_ts: None,
                    unread: false,
                    unread_count: 0,
                    ..Default::default()
                },
            ];

            history.insert(FAMILY_ID.clone(), long_history(FAMILY_ID.clone()));
            history.insert(
                NEWS_ID.clone(),
                vec![
                    message(
                        "tg-1",
                        &NEWS_ID,
                        "Telegram News",
                        "MTProto v0.10 is out!",
                        false,
                    ),
                    message(
                        "tg-2",
                        &NEWS_ID,
                        "Telegram News",
                        "Pure-Rust client library.",
                        false,
                    ),
                ],
            );
            let mut photo = message("tg-5", &ALICE_ID, "Alice", "", false);
            photo.media = Some(MessageMedia {
                kind: MediaKind::Image,
                caption: Some("sunset over the lake".into()),
                file_name: Some("sunset.png".into()),
            });
            let mut voice = message("tg-6", &ALICE_ID, "Alice", "", false);
            voice.media = Some(MessageMedia {
                kind: MediaKind::Audio {
                    duration_secs: Some(2),
                    is_voice: true,
                    waveform: None,
                },
                caption: Some("voice note".into()),
                file_name: Some("voice.ogg".into()),
            });
            // Video has no fixture bytes: `media_bytes` yields `Ok(None)` so
            // the popup exercises its graceful-degradation path.
            let mut clip = message("tg-7", &ALICE_ID, "Alice", "", false);
            clip.media = Some(MessageMedia {
                kind: MediaKind::Video,
                caption: Some("clip".into()),
                file_name: Some("clip.mp4".into()),
            });
            history.insert(
                ALICE_ID.clone(),
                vec![
                    message("tg-3", &ALICE_ID, "Alice", "Are you coming tonight?", false),
                    message("tg-4", &ALICE_ID, "You", "ok, see you", true),
                    photo,
                    voice,
                    clip,
                ],
            );
            MockData {
                chats,
                history,
                incoming_chat: FAMILY_ID,
                echo_chat: ECHO_ID,
            }
        }
        _ => {
            let bob = ChatId::WhatsApp("5511999990001@s.whatsapp.net".into());
            let design = ChatId::WhatsApp("5511999990002@s.whatsapp.net".into());
            let echo = ChatId::WhatsApp("5511999990003@s.whatsapp.net".into());
            let chats = vec![
                Chat {
                    id: bob.clone(),
                    contact_name: "Bob".into(),
                    last_message_ts: Some(400),
                    unread: true,
                    unread_count: 5,
                    ..Default::default()
                },
                Chat {
                    id: design.clone(),
                    contact_name: "Design Team".into(),
                    last_message_ts: Some(500),
                    unread: false,
                    unread_count: 0,
                    ..Default::default()
                },
                Chat {
                    id: echo.clone(),
                    contact_name: ECHO_SENDER.into(),
                    last_message_ts: None,
                    unread: false,
                    unread_count: 0,
                    ..Default::default()
                },
            ];
            history.insert(
                bob.clone(),
                vec![
                    message("wa-0a", &bob, "Bob", "suh", false),
                    message("wa-0b", &bob, "You", "suh", true),
                ],
            );
            history.insert(
                design.clone(),
                vec![
                    message("wa-1", &design, "Lia", "new figma board is up", false),
                    message("wa-2", &design, "You", "looks good!", true),
                ],
            );
            MockData {
                chats,
                history,
                incoming_chat: bob,
                echo_chat: echo,
            }
        }
    }
}

fn long_history(chat: ChatId) -> Vec<Message> {
    let senders = ["Mum", "Dad", "Alex", "Sara", "Omar", "You"];
    let lines = [
        "hello everyone",
        "any plans for the weekend?",
        "I'm free on saturday",
        "let's do a video call",
        "works for me",
        "did you see the news?",
        "yes, crazy stuff",
        "we should talk about it live",
        "bringing pizza",
        "count me in",
        "what time?",
        "7pm sounds good",
        "can we do 8?",
        "sure",
        "I'll set a reminder",
        "perfect",
        "also, remember mom's birthday",
        "oh right, it's next tuesday",
        "I got her a plant",
        "she loves plants",
        "nice one",
        "who's bringing the cake?",
        "I will",
        "awesome",
        "see you all soon",
        "anyone seen the cat?",
        "she's under the couch again",
        "classic",
        "ok meeting adjourned",
        "bye!",
    ];
    lines
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let from_me = senders[i % senders.len()] == "You";
            message(
                &format!("mock-{i}"),
                &chat,
                if from_me {
                    "You"
                } else {
                    senders[i % senders.len()]
                },
                text,
                from_me,
            )
        })
        .collect()
}

fn message(id: &str, chat: &ChatId, sender: &str, text: &str, from_me: bool) -> Message {
    Message {
        message_id: id.into(),
        chat_id: chat.clone(),
        sender: sender.into(),
        author_id: None,
        text: text.into(),
        timestamp: now(),
        from_me,
        msg_actions: Vec::new(),
        media: None,
        reply_to_id: None,
        reply_ctx: None,
        pending: false,
        failed: false,
    }
}

/// A tiny 440 Hz sine WAV (8 kHz, mono, 16-bit PCM) so the mock backend can
/// feed the audio player pipeline an actually decodable voice-note stand-in.
fn fixture_wav_bytes() -> Vec<u8> {
    let sample_rate: u32 = 8000;
    let channels: u16 = 1;
    let bits: u16 = 16;
    let byte_rate = sample_rate * 2;
    let sample_count = sample_rate as usize;
    let data_len = sample_count * 2;

    let mut bytes = Vec::with_capacity(44 + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&(channels * bits / 8).to_le_bytes());
    bytes.extend_from_slice(&bits.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for i in 0..sample_count {
        let t = i as f64 / f64::from(sample_rate);
        let sample = (t * 440.0 * std::f64::consts::TAU).sin() * 0.3;
        bytes.extend_from_slice(&((sample * f64::from(i16::MAX)) as i16).to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chats_expose_platform_name() {
        let mock = MockMessenger::new("Telegram");
        let chats = mock.chats().await.unwrap();
        assert!(!chats.is_empty());
        // The messenger kinds routed through `MessengerKind::Stub` carry the
        // provider explicitly; it is no longer derived from the mock's name.
        assert_eq!(
            MessengerKind::Stub(Provider::Telegram, Box::new(mock)).provider(),
            Provider::Telegram
        );
    }

    #[tokio::test]
    async fn send_emits_message_and_updates_history() {
        let mock = MockMessenger::new("Telegram");
        let mut rx = mock.subscribe();
        let chat = mock.chats().await.unwrap().remove(0).id;
        mock.send(
            &chat,
            &crate::backend::OutboundMessage::Text { text: "hi".into() },
            None,
        )
        .await
        .unwrap();

        let mut saw_message = false;
        let mut saw_chat = false;
        let mut sent_ts = 0;
        while let Ok(event) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            match event.unwrap() {
                BackendEvent::MessageReceived(msg) => {
                    if msg.from_me && msg.text == "hi" {
                        sent_ts = msg.timestamp;
                        saw_message = true;
                    }
                }
                BackendEvent::ChatUpdated(c) => {
                    saw_chat = c.last_message_ts == Some(sent_ts);
                }
                _ => {}
            }
            if saw_message && saw_chat {
                break;
            }
        }
        assert!(saw_message, "expected a MessageReceived event");
        assert!(saw_chat, "expected a ChatUpdated event");
    }

    #[tokio::test]
    async fn media_send_stores_media_and_echoes_it_back() {
        let mock = MockMessenger::new("Telegram");
        let mut rx = mock.subscribe();
        let echo = mock.echo_chat.clone();
        let media = crate::backend::OutboundMessage::Media {
            kind: crate::backend::MediaKind::Audio {
                duration_secs: Some(2),
                is_voice: true,
                waveform: Some(vec![64; 16]),
            },
            data: vec![1, 2, 3].into(),
            file_name: "voice.ogg".into(),
            caption: None,
        };

        let sent = mock.send(&echo, &media, None).await.unwrap();
        assert_eq!(sent.text, "Audio, click to show");
        let sent_media = sent.media.expect("sent message carries media");
        assert_eq!(
            sent_media.kind,
            MediaKind::Audio {
                duration_secs: Some(2),
                is_voice: true,
                waveform: Some(vec![64; 16]),
            }
        );

        let bytes = mock
            .media_bytes(&echo, &sent.message_id)
            .await
            .unwrap()
            .expect("audio media yielded bytes");
        assert_eq!(&bytes[..4], b"RIFF", "fixture must be a WAV container");

        let echoed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Ok(BackendEvent::MessageReceived(msg))
                        if !msg.from_me && msg.chat_id == echo =>
                    {
                        break msg;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => panic!("channel closed before echo"),
                }
            }
        })
        .await
        .expect("echo reply never arrived");

        assert_eq!(echoed.sender, ECHO_SENDER);
        let echoed_media = echoed.media.expect("echo carries media back");
        assert_eq!(
            echoed_media.kind,
            MediaKind::Audio {
                duration_secs: Some(2),
                is_voice: true,
                waveform: Some(vec![64; 16]),
            }
        );
    }

    #[test]
    fn mock_data_is_deterministic() {
        let data = mock_data("Telegram");
        assert_eq!(data.chats.len(), 4);
        assert!(data.history.values().all(|msgs| !msgs.is_empty()));
        assert_eq!(data.incoming_chat, ChatId::Telegram(102));
        assert_eq!(data.echo_chat, ChatId::Telegram(104));
        assert!(
            data.chats
                .iter()
                .any(|c| c.id == data.echo_chat && c.contact_name == ECHO_SENDER)
        );
    }

    #[tokio::test]
    async fn echo_chat_replies_to_sent_message() {
        let mock = MockMessenger::new("Telegram");
        let mut rx = mock.subscribe();
        let echo = mock.echo_chat.clone();
        mock.send(
            &echo,
            &crate::backend::OutboundMessage::Text {
                text: "hello there".into(),
            },
            None,
        )
        .await
        .unwrap();

        let echoed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Ok(BackendEvent::MessageReceived(msg))
                        if !msg.from_me && msg.chat_id == echo =>
                    {
                        break msg;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => panic!("channel closed before echo"),
                }
            }
        })
        .await
        .expect("echo reply never arrived");

        assert_eq!(echoed.text, "hello there");
        assert_eq!(echoed.sender, ECHO_SENDER);
        let history = mock.history(&echo).await.unwrap();
        assert!(history.iter().any(|m| m.message_id == echoed.message_id));
    }

    #[tokio::test]
    async fn send_and_edit_preserve_styled_text_and_echo_it() {
        let mock = MockMessenger::new("Telegram");
        let mut rx = mock.subscribe();
        let echo = mock.echo_chat.clone();
        let text = Text::from_markup("*bold* _italic_");

        let sent = mock
            .send(
                &echo,
                &crate::backend::OutboundMessage::Text { text: text.clone() },
                None,
            )
            .await
            .unwrap();
        assert_eq!(sent.text, text);

        let history = mock.history(&echo).await.unwrap();
        assert_eq!(history.last().unwrap().text, text);

        let echoed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Ok(BackendEvent::MessageReceived(msg))
                        if !msg.from_me && msg.chat_id == echo =>
                    {
                        break msg;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => panic!("channel closed before echo"),
                }
            }
        })
        .await
        .expect("echo reply never arrived");
        assert_eq!(echoed.text, text);

        let edited = Text::from_markup("~gone~ `code`");
        mock.edit(&echo, &sent.message_id, &edited).await.unwrap();
        let history = mock.history(&echo).await.unwrap();
        let stored = history
            .iter()
            .find(|message| message.message_id == sent.message_id)
            .expect("sent message stays in history");
        assert_eq!(stored.text, edited);
    }

    #[tokio::test]
    async fn incoming_messages_are_persisted_to_history() {
        let mock = MockMessenger::new("Telegram");
        let incoming = mock.incoming_chat.clone();
        mock.spawn_incoming_messages_every(Duration::from_millis(50));

        tokio::time::sleep(Duration::from_millis(250)).await;

        let history = mock.history(&incoming).await.unwrap();
        assert!(
            history.iter().any(|m| m.sender == "Telegram Mock"),
            "expected a persisted incoming message"
        );
    }

    #[tokio::test]
    async fn media_bytes_returns_png_for_image_message() {
        let mock = MockMessenger::new("Telegram");
        let bytes = mock
            .media_bytes(&ALICE_ID, &MessageId::from("tg-5"))
            .await
            .unwrap()
            .expect("image message should yield bytes");
        let decoded =
            ::image::load_from_memory(&bytes).expect("mock media bytes must be a valid PNG");
        assert_eq!(decoded.width(), FIXTURE_IMAGE_W);
        assert_eq!(decoded.height(), FIXTURE_IMAGE_H);
    }

    #[tokio::test]
    async fn media_bytes_returns_wav_for_audio_message() {
        let mock = MockMessenger::new("Telegram");
        let bytes = mock
            .media_bytes(&ALICE_ID, &MessageId::from("tg-6"))
            .await
            .unwrap()
            .expect("audio message should yield bytes");
        assert_eq!(
            &bytes[..4],
            b"RIFF",
            "fixture bytes must be a WAV container"
        );
        assert!(bytes.len() > 44);
        assert_eq!(bytes, fixture_wav_bytes());
    }

    #[tokio::test]
    async fn media_bytes_returns_none_for_video_message() {
        let mock = MockMessenger::new("Telegram");
        assert!(
            mock.media_bytes(&ALICE_ID, &MessageId::from("tg-7"))
                .await
                .unwrap()
                .is_none(),
            "video has no fixture bytes, so the popup must degrade gracefully"
        );
    }

    #[tokio::test]
    async fn default_download_media_writes_the_fetched_bytes_atomically() {
        let mock = MockMessenger::new("Telegram");
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.png");

        let wrote = mock
            .download_media(&ALICE_ID, &MessageId::from("tg-5"), &dest)
            .await
            .unwrap();

        assert!(wrote, "an image message yields a completed download");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            mock.media_bytes(&ALICE_ID, &MessageId::from("tg-5"))
                .await
                .unwrap()
                .unwrap()
        );
        assert!(
            !crate::file::download_part_path(&dest).exists(),
            "the scratch file must be renamed away"
        );
    }

    #[tokio::test]
    async fn default_download_media_reports_missing_media_without_writing() {
        let mock = MockMessenger::new("Telegram");
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("photo.png");

        let wrote = mock
            .download_media(&ALICE_ID, &MessageId::from("nope"), &dest)
            .await
            .unwrap();

        assert!(!wrote, "no fetchable media must report Ok(false)");
        assert!(!dest.exists(), "nothing may be written for a missing media");
        assert!(!crate::file::download_part_path(&dest).exists());
    }

    #[tokio::test]
    async fn media_bytes_returns_none_for_non_image_or_unknown_message() {
        let mock = MockMessenger::new("Telegram");
        assert!(
            mock.media_bytes(&ALICE_ID, &MessageId::from("tg-3"))
                .await
                .unwrap()
                .is_none(),
            "text message must yield no media"
        );
        assert!(
            mock.media_bytes(&ALICE_ID, &MessageId::from("nope"))
                .await
                .unwrap()
                .is_none(),
            "unknown message id must yield no media"
        );
    }
}
