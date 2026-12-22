use ::image::DynamicImage;
use anyhow::Result;
use ratatui::crossterm::ExecutableCommand;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::{StatefulWidget, Widget};
use ratatui::{DefaultTerminal, Frame};
use ratatui_image::picker::{Picker, ProtocolType};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Duration, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use crate::backend::{
    self, AuthSteps, BackendError, BackendEvent, Chat, ChatId, MediaKind, Message, MessageAction,
    MessageId, MessengerKind, Provider,
};
use crate::config::{Config, Keymap};
use crate::helpers::available_message_actions;
use crate::notify::{DesktopNotifier, Notifier};
use crate::tui::chat::chat_list::ChatList;
use crate::tui::chat::chat_widget::ChatWidget;
use crate::tui::image::{ImageWidgetState, VideoWidgetState};
use crate::tui::loading::{LoadingArea, LoadingWidget};
use crate::tui::paste::PasteInput;
use std::path::{Path, PathBuf};
// Re-exported so the notifier can key its deduplication on the same message
// identity the player uses, without reaching into a private module.
use crate::tui::player::{
    FfmpegAudioEngine, FfmpegEngine, PlayState, PlaybackState, Player, RodioEngine,
};
pub use crate::tui::player::{PlayKey, PlayTrack};
use crate::tui::popup::{AudioPopup, ConfirmAction, ImagePopup, PopupKind, VideoPopup};
use crate::tui::settings::Settings;
use crate::tui::state::{AppState, Focus, MediaAction, Mode, RetryDraft, Screen};
use crate::tui::status_bar::StatusBarWidget;

mod chat;
mod image;
mod loading;
mod login;
mod paste;
mod player;
mod popup;
mod search;
mod settings;
mod state;
mod status_bar;

enum UiEvent {
    Key(KeyEvent),
    /// One paste from either source: terminal bracketed paste or the
    /// paste-media key's clipboard probe. Handled by `AppState::handle_paste`.
    Paste(PasteInput),
    /// Result of a background media upload. The draft travels back so a failed
    /// send can be retried from its failed message without a second copy.
    MediaSendFinished {
        local_id: MessageId,
        draft: RetryDraft,
        result: Box<Result<backend::Message, BackendError>>,
    },
    WindowFocused(bool),
    Shutdown,
    Backend(Provider, Box<BackendEvent>),
    /// Wake signal: a background image (re)encode finished; redraw to apply it.
    Redraw,
    HistoryRefreshResult(ChatId, Result<Vec<backend::Message>, BackendError>),
    /// Result of a backgrounded lazy-history load (scroll-up with the chat at its
    /// topmost message); applied by `AppState::apply_history_page`.
    HistoryPageResult(ChatId, Result<Vec<backend::Message>, BackendError>),
    ChatLoaded {
        chat: Chat,
        generation: u64,
        result: Result<Vec<backend::Message>, BackendError>,
        status: Option<String>,
    },
    /// Result of a backgrounded per-provider chat-list sync. The `u64` is the
    /// lifecycle epoch the fetch started under; results from before a provider
    /// disable are discarded by `AppState::apply_synced_chats`.
    ChatList(Provider, Result<Vec<Chat>, BackendError>, u64),
    /// Result of a backgrounded chat-list fetch across all providers, tagged
    /// with the lifecycle epoch it started under (see [`UiEvent::ChatList`]).
    ChatsLoaded {
        chats: Vec<Chat>,
        errors: Vec<BackendError>,
        epoch: u64,
    },
    /// Result of a backgrounded `Messenger::media_bytes` fetch for the image
    /// popup; applied by `App::apply_image_media` (a no-op if the popup for
    /// `message_id` is no longer open).
    ImageMedia {
        chat: ChatId,
        message_id: MessageId,
        result: Result<Option<Vec<u8>>, BackendError>,
    },
    /// Result of a backgrounded `Messenger::media_bytes` fetch for the audio
    /// popup; bytes are handed to the player worker (guarded by the popup still
    /// showing that message).
    AudioMedia {
        chat: ChatId,
        message_id: MessageId,
        result: Result<Option<Vec<u8>>, BackendError>,
    },
    /// Result of a backgrounded `Messenger::media_bytes` fetch for the video
    /// popup; bytes are handed to the video player worker (guarded by the
    /// popup still showing that message).
    /// are being rendered as portrait
    VideoMedia {
        chat: ChatId,
        message_id: MessageId,
        result: Result<Option<Vec<u8>>, BackendError>,
    },
    /// Result of a background `Messenger::download_media` for the open flow.
    MediaDownloaded {
        path: PathBuf,
        result: Result<bool, BackendError>,
    },
    /// Result of a blocking OS open request (link/text target or downloaded
    /// file).
    OpenFinished {
        target: PathBuf,
        result: std::io::Result<()>,
    },
    /// Snapshot of the active session from a player worker; applied by
    /// `AppState::apply_playback_state` (a no-op if no session is active for
    /// that message).
    PlaybackState(PlaybackState),
    Resize,
}

/// Wake the UI for a video redraw without letting wakes pile up while the
/// renderer falls behind the decoder.
///
/// The video path keeps at most one `UiEvent::Redraw` in flight: `pending`
/// latches until the event loop receives the wake and re-arms it, so a slow
/// renderer drops obsolete wakes instead of buffering one per decoded frame.
/// The image widget keeps sending an unconditional wake per (re)encode, so its
/// behavior is unchanged.
pub(in crate::tui) fn video_redraw_wake(tx: &mpsc::UnboundedSender<UiEvent>, pending: &AtomicBool) {
    if !pending.swap(true, Ordering::SeqCst) {
        let _ = tx.send(UiEvent::Redraw);
    }
}

/// Upper bound on backend teardown once the terminal is back. Long enough for
/// the normal path (a connected provider flushes in milliseconds), short enough
/// that a wedged one cannot hold the process open.
const BACKEND_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn run(
    config: Config,
    keymap: Keymap,
    messengers: Vec<MessengerKind>,
    open_settings: bool,
) -> Result<()> {
    let mut terminal = ratatui::init();
    // The terminal belongs to the TUI until the restore below, so every exit path
    // has to undo raw mode and the alt screen — not just the clean one. A failed
    // setup step or an error out of `run_app` returns through the same path.
    let app = async {
        // Let the terminal send pasted text as a single bracketed-paste event instead of a stream of
        // raw keys, so multi-line paste cannot trigger Enter=send mid-paste.
        std::io::stdout().execute(EnableBracketedPaste)?;

        std::io::stdout().execute(EnterAlternateScreen)?;
        std::io::stdout().execute(EnableFocusChange)?;

        // Push-to-talk needs a clean Press→Release lifecycle: report event types
        // (release/repeat kinds) and disambiguate modified keys as CSI-u sequences.
        // Terminals that reject these flags keep working via the second-press
        // fallback in `handle_main_key`.
        //
        // TODO: holding the PTT record key on kitty yields a Press stream with no
        // Release, because `a` is a text key and kitty only reports text keys as
        // events under REPORT_ALL_KEYS_AS_ESCAPE_CODES (bit 8); sending on release
        // therefore falls back to the gated second press. Worth checking whether
        // enabling bit 8 (real key-up finishing) is a worthwhile compat fix.
        std::io::stdout().execute(PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
        ))?;

        run_app(&mut terminal, config, keymap, messengers, open_settings).await
    }
    .await;

    // Give the terminal back before anything else, including propagating an
    // error out of the TUI. A provider that is mid-connect makes `disconnect`
    // wait for that attempt to finish (up to the transport's own connect
    // timeout), and holding the screen in raw mode for it leaves a frozen TUI on
    // Ctrl+C. Shutdown is best-effort from here.
    let _ = std::io::stdout().execute(PopKeyboardEnhancementFlags);
    let _ = std::io::stdout().execute(DisableBracketedPaste);

    let _ = std::io::stdout().execute(DisableFocusChange);
    let _ = std::io::stdout().execute(LeaveAlternateScreen);

    ratatui::restore();

    let mut app = app?;

    // The TUI is de-rendered and the shell is back, so tell the user what the
    // process is doing: teardown below can still take up to
    // BACKEND_SHUTDOWN_TIMEOUT, and an idle terminal reads as a hung process.
    println!("Shutting down...");

    match tokio::time::timeout(BACKEND_SHUTDOWN_TIMEOUT, app.shutdown()).await {
        Ok(()) => {}
        Err(_) => warn!(
            timeout_secs = BACKEND_SHUTDOWN_TIMEOUT.as_secs(),
            "Backend teardown did not finish in time; exiting anyway"
        ),
    }

    Ok(())
}

fn spawn_signal_listener(tx: mpsc::UnboundedSender<UiEvent>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            let mut sigint = signal(SignalKind::interrupt()).expect("SIGINT listener");
            let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM listener");

            tokio::select! {
                _ = sigint.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
                _ = sigterm.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
            }
        }

        #[cfg(windows)]
        {
            use tokio::signal::windows::{
                ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown,
            };

            let mut sigint = ctrl_c().expect("Ctrl-C listener");
            let mut sigbreak = ctrl_break().expect("Ctrl-Break listener");
            let mut sigclose = ctrl_close().expect("Ctrl-Close listener");
            let mut siglogoff = ctrl_logoff().expect("Ctrl-Logoff listener");
            let mut sigshutdown = ctrl_shutdown().expect("Ctrl-Shutdown listener");

            tokio::select! {
                _ = sigint.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
                _ = sigbreak.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
                _ = sigclose.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
                _ = siglogoff.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
                _ = sigshutdown.recv() => {
                    let _ = tx.send(UiEvent::Shutdown);
                }
            }
        }
    });
}

async fn run_app(
    terminal: &mut DefaultTerminal,
    config: Config,
    keymap: Keymap,
    messengers: Vec<MessengerKind>,
    open_settings: bool,
) -> Result<App> {
    let (tx, mut rx) = mpsc::unbounded_channel::<UiEvent>();

    // Query the terminal's image protocol once, before the input reader starts
    // competing for stdin. Any failure degrades to halfblocks instead of
    // aborting the app.
    let mut picker = match Picker::from_query_stdio() {
        Ok(picker) => picker,
        Err(err) => {
            warn!(%err, "failed to query terminal image protocol; using halfblocks");
            Picker::halfblocks()
        }
    };

    // ratatui-image can misdetect iTerm2 (ratatui/ratatui-image#158); pin the
    // native protocol when running inside it.
    let is_iterm2 = std::env::var("TERM_PROGRAM").is_ok_and(|v| v == "iTerm.app")
        || std::env::var("LC_TERMINAL").is_ok_and(|v| v == "iTerm2");

    if is_iterm2 && picker.protocol_type() != ProtocolType::Iterm2 {
        picker.set_protocol_type(ProtocolType::Iterm2);
    }

    info!(protocol = ?picker.protocol_type(), "terminal image protocol selected");

    spawn_terminal_reader(tx.clone(), keymap.record_voice);
    spawn_signal_listener(tx.clone());

    // handling new events for each messenger type
    for messenger in messengers.iter() {
        // Every provider is subscribed, enabled or not: subscribing only
        // installs a receiver, and a dormant provider has nothing to emit yet.
        // Gating the subscription on the config instead would leave a provider
        // enabled later from settings with no receiver attached.
        let mut backend_rx = messenger.subscribe();
        let forward_tx = tx.clone();
        let provider = messenger.provider();

        // TODO: review provider message receive pipeline:
        // Messages are being delivered > notification is firing > but takes a little longer
        // for the UI to load the new message -> Notifications should only fire if the TUI
        // already has the msg
        tokio::spawn(async move {
            loop {
                match backend_rx.recv().await {
                    Ok(event) => {
                        if forward_tx
                            .send(UiEvent::Backend(provider, Box::new(event)))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            provider = ?provider,
                            skipped,
                            "Backend event lagged; dropping missed events"
                        );
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let mut app = App::new(
        config,
        keymap,
        messengers,
        open_settings,
        picker,
        tx.clone(),
    )
    .await;

    // Lifecycle step: every backend receiver above is registered, so an enabled
    // provider can be started without a `broadcast` channel dropping its first
    // `Connected` / `QrCode` event. Providers the configuration leaves disabled
    // stay dormant: no transport, no provider fetch.
    app.state.start_enabled_providers().await;

    info!("TUI started");

    let telegram_needs_login = if app.state.config.providers.telegram.enabled {
        match app.state.provider_to_messenger(Provider::Telegram) {
            Some(messenger) => !messenger.is_authenticated().await,
            None => false,
        }
    } else {
        false
    };

    if telegram_needs_login {
        app.state.start_login(Provider::Telegram)?;
    }

    // Engage the chat-list loading indicator for the non-blocking startup
    // fetch; `apply_fetched` releases it when results arrive.
    app.state
        .start_loading(LoadingArea::ChatList, "Fetching chats...".to_string());

    // Kick off the initial chat list fetch in the background so the UI renders
    // immediately (non-blocking startup). Results arrive via `ChatsLoaded`,
    // tagged with the epoch they started under so a disable that lands while
    // the fetch is in flight discards its WhatsApp rows.
    let chat_loader_tx = tx.clone();
    let loader_messengers = app.state.messengers.clone();
    let provider_configs = app.state.config.providers.clone();

    {
        let provider_configs = provider_configs.clone();
        let epoch = app.state.lifecycle_epoch;

        tokio::spawn(async move {
            let (chats, errors) =
                crate::tui::state::fetch_all_chats(&loader_messengers, &provider_configs).await;
            let _ = chat_loader_tx.send(UiEvent::ChatsLoaded {
                chats,
                errors,
                epoch,
            });
        });
    };

    let mut chat_poll_interval = tokio::time::interval(Duration::from_secs(
        app.state.config.chat_poll_interval_secs,
    ));

    chat_poll_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let chat_list_period = Duration::from_secs(app.state.config.chat_list_sync_secs);
    let mut chatlist_sync_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + chat_list_period,
        chat_list_period,
    );

    chatlist_sync_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut status_clock = tokio::time::interval(Duration::from_secs(1));
    status_clock.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // Drives spinners (pending media uploads, chat-list loading) while one is
    // visible. The guard keeps the loop from redrawing ten times a second when
    // nothing is animating.
    let mut animation_interval = tokio::time::interval(Duration::from_millis(100));
    animation_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        terminal.draw(|frame| app.draw(frame))?;

        tokio::select! {
            biased;

            // Wakes the loop every second so the live flood-wait countdown and
            // reconnect hint re-render without needing an input or a backend
            // event to drive the redraw.
            _ = status_clock.tick() => {}

            _ = animation_interval.tick(),
                if !app.uploads.is_empty() || app.state.loading.is_some() => {}

            _ = chat_poll_interval.tick() => {
                let chat_id = match app.state.chat_state.open_chat.as_ref() {
                    Some(open) => open.chat.id.clone(),
                    None => continue,
                };

            let messenger_idx = app.state.messengers.iter().position(|m| {
                m.provider() == chat_id.to_provider()
                    });

                if let Some(idx) = messenger_idx {
                    if app.state.history_refresh_in_flight {
                        continue;
                    }

                    app.state.history_refresh_in_flight = true;
                    let messenger = app.state.messengers[idx].clone();
                    let tx = tx.clone();
                    let chat_for_task = chat_id.clone();

                    tokio::spawn(async move {
                        let result = messenger.history(&chat_for_task).await;
                        let _ = tx.send(UiEvent::HistoryRefreshResult(chat_for_task, result));
                    });
                }
            }

            // load chatlist task
            _ = chatlist_sync_interval.tick() => {
                if !app.state.chats_loaded {
                    continue;
                }

                if app.state.chatlist_sync_in_flight {
                    continue;
                }

                // Only enabled providers are fetched, so `pending` counts
                // exactly what is spawned below: one disabled provider must
                // not strand the counter (and with it every later sync).
                // Enabled state is read live, not from the startup snapshot —
                // a provider disabled since then must not be polled again.
                let enabled: Vec<_> = app
                    .state
                    .messengers
                    .iter()
                    .filter(|messenger| {
                        messenger
                            .provider()
                            .is_enabled(&app.state.config.providers)
                    })
                    .cloned()
                    .collect();

                if enabled.is_empty() {
                    continue;
                }

                app.state.chatlist_sync_in_flight = true;
                app.state.chatlist_sync_pending = enabled.len();

                app.state.start_loading(
                    LoadingArea::ChatList,
                    "Syncing chats...".to_string(),
                );

                let epoch = app.state.lifecycle_epoch;

                for messenger in enabled {
                    let tx = tx.clone();

                    tokio::spawn(async move {
                        let provider = messenger.provider();
                        let result = messenger.chats().await;
                        let _ = tx.send(UiEvent::ChatList(provider, result, epoch));
                    });
                }
            }

            event = rx.recv() => {
                let Some(event) = event else {
                    break;
                };
                match event {
                    UiEvent::WindowFocused(state) => app.state.set_window_focus(state),
                    UiEvent::Key(key) => app.handle_key(key).await,
                    UiEvent::Shutdown => {
                        app.state.running = false;
                        break;
                    }
                    UiEvent::Backend(provider, backend_event) => {
                        debug!(
                            provider = ?provider,
                            event = ?std::mem::discriminant(backend_event.as_ref()),
                            "TUI processing backend event, pending render"
                        );

                        let rebuild = matches!(*backend_event, BackendEvent::Connected)
                            && provider.is_enabled(&app.state.config.providers);

                        // Asked before the event is consumed: the notice reads
                        // the pre-update chat list, which is exactly the state
                        // the event is about to act on. A disabled provider
                        // never announces: its events are stale leftovers from
                        // the stop.
                        let notice = match backend_event.as_ref() {
                            BackendEvent::MessageReceived(message)
                                if provider.is_enabled(&app.state.config.providers) =>
                            {
                                app.state.notice_for_message(provider, message)
                            }
                            _ => None,
                        };

                        app.state
                            .handle_backend_event(provider, *backend_event);

                        if let Some(notice) = notice {
                            let dispatch = app.notifier.dispatch(&notice, Instant::now());
                            // One message, one noise: a desktop notification
                            // only stays silent if we really did play a cue.
                            let played_cue = dispatch.cue.is_some();

                            if let Some(desktop) = dispatch.os {
                                // Showing a notification is a blocking round
                                // trip to the session bus, so it must not run
                                // on the event loop. The result is logged and
                                // dropped: a failed toast is not worth
                                // interrupting the user for.
                                let notice = notice.clone();
                                tokio::task::spawn_blocking(move || {
                                    if let Err(error) = desktop.notify(&notice, played_cue) {
                                        warn!(%error, "OS notification failed");
                                    }
                                });
                            }

                            if let Some(cue) = dispatch.cue {
                                // Non-blocking, and the engine drops the cue if
                                // the user is listening to something.
                                app.player.cue(cue);
                            }
                        }

                        // On a newly established connection (e.g. WhatsApp just
                        // paired via QR), refresh the shared chat list so the
                        // new provider's dialogs appear without a restart.
                        if rebuild {
                            app.state.start_loading(
                                LoadingArea::ChatList,
                                "Fetching chats...".to_string(),
                            );

                            let chat_loader_tx = tx.clone();
                            let loader_messengers = app.state.messengers.clone();
                            let loader_providers = app.state.config.providers.clone();
                            let epoch = app.state.lifecycle_epoch;

                            tokio::spawn(async move {
                                let (chats, errors) = crate::tui::state::fetch_all_chats(
                                    &loader_messengers,
                                    &loader_providers,
                                )
                                .await;
                                let _ = chat_loader_tx.send(UiEvent::ChatsLoaded {
                                    chats,
                                    errors,
                                    epoch,
                                });
                            });
                        }
                    }
                    UiEvent::Redraw => {
                        // A video wake was consumed: re-arm the latch so the
                        // next decoded frame can wake the loop again.
                        app.video_redraw_pending.store(false, Ordering::SeqCst);
                    }
                    UiEvent::HistoryRefreshResult(chat_id, result) => {
                        app.state.history_refresh_in_flight = false;
                        if app.state.chat_state.open_chat.as_ref().map(|open| &open.chat.id)
                            != Some(&chat_id)
                        {
                            continue;
                        }
                        if let Ok(history) = result {
                            debug!(chat = ?chat_id, msgs = history.len(), "Poll refresh OK");
                            app.state.update_chat_list_from_poll(&chat_id, &history);
                            app.state.chat_state.refresh_chat_history(&chat_id, history);
                        } else if let Err(e) = result {
                            error!(chat = ?chat_id, error = %e, "Poll refresh failed");
                        }
                    }
                    UiEvent::HistoryPageResult(chat_id, result) => {
                        if app.state.chat_state.open_chat.as_ref().map(|open| &open.chat.id)
                            != Some(&chat_id)
                        {
                            continue;
                        }
                        app.state.apply_history_page(&chat_id, result);
                    }
                        UiEvent::ChatLoaded {
                            chat,
                            generation,
                            result,
                            status,
                        } => app.state.apply_chat_load(chat, generation, result, status),
                    UiEvent::ChatList(provider, result, epoch) => {
                        app.state.apply_synced_chats(provider, result, epoch);
                    }
                    UiEvent::ChatsLoaded { chats, errors, epoch } => {
                        debug!(
                            chats = chats.len(),
                            errors = errors.len(),
                            "ChatsLoaded applied"
                        );
                        app.state.apply_fetched(chats, errors, epoch);
                    }
                    UiEvent::ImageMedia {
                        chat,
                        message_id,
                        result,
                    } => app.apply_image_media(chat, message_id, result).await,
                    UiEvent::AudioMedia {
                        chat,
                        message_id,
                        result,
                    } => app.apply_audio_media(chat, message_id, result).await,
                    UiEvent::VideoMedia {
                        chat,
                        message_id,
                        result,
                    } => app.apply_video_media(chat, message_id, result).await,
                    UiEvent::MediaDownloaded { path, result } => {
                        app.apply_media_downloaded(path, result);
                    }
                    UiEvent::OpenFinished { target, result } => {
                        app.apply_open_finished(target, result);
                    }
                    UiEvent::PlaybackState(playback) => {
                        app.handle_playback_state(playback);
                    }
                    UiEvent::Paste(input) => app.state.handle_paste(input),
                    UiEvent::MediaSendFinished {
                        local_id,
                        draft,
                        result,
                    } => {
                        app.uploads.remove(&local_id);

                        // A popup showing the optimistic message would keep
                        // rendering a stale "uploading" body; close it.
                        if matches!(
                            app.state.pop_up.as_ref().map(|p| &p.popup_type),
                            Some(PopupKind::Message(msg)) if msg.message_id == local_id
                        ) {
                            app.state.dismiss_popup();
                        }

                        app.state.finish_media_send(local_id, draft, *result);
                    }
                    UiEvent::Resize=>{}
                }
                if !app.state.running {
                    break;
                }
            }
        }
    }

    // Shutdown is deliberately left to the caller: it owns the terminal and
    // must hand it back before this app's backends are torn down.
    Ok(app)
}

fn spawn_terminal_reader(tx: mpsc::UnboundedSender<UiEvent>, record_key: KeyEvent) {
    std::thread::spawn(move || {
        loop {
            match event::read() {
                Ok(Event::FocusGained) => {
                    debug!("Event::FocusGained");
                    if tx.send(UiEvent::WindowFocused(true)).is_err() {
                        break;
                    }
                }
                Ok(Event::FocusLost) => {
                    debug!("Event::FocusLost");
                    if tx.send(UiEvent::WindowFocused(false)).is_err() {
                        break;
                    }
                }
                Ok(Event::Resize(..)) => {
                    if tx.send(UiEvent::Resize).is_err() {
                        break;
                    }
                }

                // Press and Repeat are the events the whole UI already consumes
                // (Repeat keeps hold-down scrolling/typing working on
                // terminals that report kinds). Release is forwarded ONLY for
                // the push-to-talk record key so PTT gets a clean key-up signal
                // while no stray Release can ever reach the write box.
                Ok(Event::Key(key))
                    if key.kind == KeyEventKind::Press
                        || key.kind == KeyEventKind::Repeat
                        || (key.kind == KeyEventKind::Release
                            && key.code == record_key.code
                            && key.modifiers == record_key.modifiers) =>
                {
                    if tx.send(UiEvent::Key(key)).is_err() {
                        break;
                    };
                }
                Ok(Event::Paste(text)) => {
                    if tx.send(UiEvent::Paste(PasteInput::Terminal(text))).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
}

type OpenTargetFn = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

struct App {
    state: AppState,
    picker: Picker,
    player: Player,
    /// The video engine writes each decoded frame into this slot; the video
    /// popup's widget holds a clone and picks it up at draw time, so the
    /// engine never has to hand a frame back (D6).
    video_frames: Arc<Mutex<Option<DynamicImage>>>,
    video_player: Player,
    video_audio_player: Player,
    /// Shared redraw latch for the video path: the decoder and the encode
    /// worker both set it before waking through `video_redraw_wake`, and the
    /// event loop re-arms it every time it receives a `UiEvent::Redraw`, so a
    /// renderer that falls behind drops obsolete wakes instead of queueing one
    /// per decoded frame.
    video_redraw_pending: Arc<AtomicBool>,
    notifier: Notifier,
    tx: mpsc::UnboundedSender<UiEvent>,
    /// OS opener used for links, plain-text targets and downloaded media.
    /// Injectable so tests never launch real applications.
    open_target: OpenTargetFn,
    /// Root folder for media downloads opened from messages.
    download_root: PathBuf,
    chat_load_task: Option<tokio::task::JoinHandle<()>>,
    /// In-flight media uploads, keyed by the optimistic message id. Cancelling
    /// aborts the task, which drops the send future and its network request.
    uploads: HashMap<MessageId, tokio::task::JoinHandle<()>>,
    /// Pressed keys of an in-progress multi-key binding. Empty when no prefix is armed.
    key_sequence: Vec<KeyEvent>,
}

impl App {
    async fn new(
        config: Config,
        keymap: Keymap,
        messengers: Vec<MessengerKind>,
        open_settings: bool,
        picker: Picker,
        tx: mpsc::UnboundedSender<UiEvent>,
    ) -> Self {
        // Built from the config before it is handed to the state: the sound
        // files are read once, here, not on the first message.
        let notifier = Notifier::new(&config.notifications, Arc::new(DesktopNotifier));

        // One slot, cloned into the engine factory and later into the popup's
        // widget, so decoded frames flow engine -> widget without a round trip.
        let video_frames = Arc::new(Mutex::new(None));
        let video_redraw_pending = Arc::new(AtomicBool::new(false));
        let engine_frames = Arc::clone(&video_frames);
        let engine_wake = tx.clone();
        let engine_pending = Arc::clone(&video_redraw_pending);
        let video_player = Player::new(
            move || {
                Box::new(FfmpegEngine::new(
                    engine_frames,
                    engine_wake,
                    engine_pending,
                ))
            },
            tx.clone(),
        );

        Self {
            state: AppState::new(config, keymap, messengers, open_settings).await,
            picker,
            player: Player::new(|| Box::new(RodioEngine::default()), tx.clone()),
            video_frames,
            video_player,
            video_audio_player: Player::new(|| Box::new(FfmpegAudioEngine::new()), tx.clone()),
            video_redraw_pending,
            notifier,
            tx,
            open_target: Arc::new(|path: &Path| open::that(path)),
            download_root: crate::file::download_dir(),
            chat_load_task: None,
            uploads: HashMap::new(),
            key_sequence: Vec::new(),
        }
    }

    fn start_chat_load(&mut self, index: usize) {
        self.cancel_chat_load();
        let Some((chat, generation, mut messenger)) = self.state.begin_chat_load(index) else {
            return;
        };

        let tx = self.tx.clone();
        self.chat_load_task = Some(tokio::spawn(async move {
            // Subscribe to presence and read the current user status while the
            // chat loads; WhatsApp only sends presence updates to chats it was
            // asked to track, so asking here is what makes Online/Last Seen
            // appear at all.
            let status = messenger.status(&chat.id).await.unwrap_or(None);
            let result = match messenger.set_read(&chat.id).await {
                Ok(()) => messenger.history(&chat.id).await,
                Err(e) => Err(e),
            };
            let _ = tx.send(UiEvent::ChatLoaded {
                chat,
                generation,
                result,
                status,
            });
        }));
    }

    fn cancel_chat_load(&mut self) {
        if let Some(task) = self.chat_load_task.take() {
            task.abort();
        }
        self.state.cancel_chat_load();
    }

    /// Run a media send in the background. The optimistic message is already in
    /// the chat; the task reports back through `UiEvent::MediaSendFinished`.
    fn spawn_upload(&mut self, local_id: MessageId, draft: RetryDraft) {
        let Some(messenger) = self.state.chat_owner(&draft.chat).cloned() else {
            self.state.finish_media_send(
                local_id,
                draft,
                Err(BackendError::Other("no messenger for this chat".into())),
            );
            return;
        };

        let tx = self.tx.clone();
        let id = local_id.clone();
        let handle = tokio::spawn(async move {
            let result = messenger
                .send(&draft.chat, &draft.msg, draft.message_id.clone())
                .await;
            let _ = tx.send(UiEvent::MediaSendFinished {
                local_id: id,
                draft,
                result: Box::new(result),
            });
        });

        self.uploads.insert(local_id, handle);
    }

    /// Probe the clipboard for the open chat. The read runs off the UI thread
    /// because X11 selection transfer can block; the answer arrives as
    /// `UiEvent::Paste` tagged with a generation so a late result cannot paste
    /// into a chat (or focus) the user has since left.
    fn request_paste_media(&mut self) {
        let Some(chat) = self
            .state
            .chat_state
            .open_chat
            .as_ref()
            .map(|open| open.chat.id.clone())
        else {
            return;
        };

        let generation = self.state.paste_generation.wrapping_add(1);
        self.state.paste_generation = generation;

        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let content = paste::read_clipboard();
            let _ = tx.send(UiEvent::Paste(PasteInput::Clipboard {
                chat,
                generation,
                content,
            }));
        });
    }

    fn load_more_history(&mut self) {
        let Some(chat_id) = self
            .state
            .chat_state
            .open_chat
            .as_ref()
            .map(|open| open.chat.id.clone())
        else {
            return;
        };

        let Some(messenger) = self
            .state
            .provider_to_messenger(chat_id.to_provider())
            .cloned()
        else {
            return;
        };

        let Some(open) = self.state.chat_state.open_chat.as_ref() else {
            return;
        };

        if !open.has_more_history {
            return;
        }

        // Telegram paginates by numeric message id; WhatsApp's ids are opaque
        // (`to_i32()` → `None`), so the backend anchors on its own oldest cached
        // message instead. Fetch in a background task: WhatsApp's on-demand sync
        // can take seconds, and waiting on it inline would freeze the UI.
        let offset_id = open.history.first().and_then(|msg| msg.message_id.to_i32());

        self.cancel_chat_load();
        self.state
            .start_loading(LoadingArea::Inline, "Loading older messages...".to_string());
        let tx = self.tx.clone();
        let task_chat = chat_id.clone();
        self.chat_load_task = Some(tokio::spawn(async move {
            let result = messenger.history_page(&task_chat, offset_id, 25).await;
            let _ = tx.send(UiEvent::HistoryPageResult(task_chat, result));
        }));
    }

    /// Resolve a message to its open target and ask for confirmation. Media
    /// always wins over links/text; otherwise a provider-neutral link target
    /// beats the rendered plain text. The resolved action is captured by the
    /// question so selection changes cannot redirect it.
    fn request_open_message(&mut self, msg: &Message) {
        if let Some(media) = &msg.media {
            let display_name = crate::file::download_display_name(media, &msg.message_id);
            self.state.create_question(
                format!("Do you want to open '{display_name}'?"),
                ConfirmAction::OpenMedia {
                    chat: msg.chat_id.clone(),
                    message_id: msg.message_id.clone(),
                    media: media.clone(),
                },
            );
            return;
        }

        let target = msg
            .text
            .links()
            .first()
            .map(|link| link.url.clone())
            .or_else(|| {
                let plain = msg.text.plain().trim();
                (!plain.is_empty()).then(|| plain.to_string())
            });

        let Some(target) = target else {
            self.state.create_popup(PopupKind::Error(format!(
                "Nothing to open in message {} from {}: it has no media, link, or text",
                msg.message_id, msg.sender
            )));
            return;
        };

        self.state.create_question(
            format!("Do you want to open '{target}'?"),
            ConfirmAction::OpenTarget(target),
        );
    }

    /// Hand `target` to the OS opener without blocking the UI thread, then
    /// report the result back through `UiEvent::OpenFinished`.
    fn spawn_open(&self, target: PathBuf) {
        let opener = Arc::clone(&self.open_target);
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = opener(&target);
            let _ = tx.send(UiEvent::OpenFinished { target, result });
        });
    }

    /// Apply a completed media download for the open flow. On success the
    /// downloaded file itself is opened; missing media and download failures
    /// become verbose error popups.
    fn apply_media_downloaded(&mut self, path: PathBuf, result: Result<bool, BackendError>) {
        self.state.finish_loading(LoadingArea::Inline);
        match result {
            Ok(true) => self.spawn_open(path),
            Ok(false) => self.state.create_popup(PopupKind::Error(format!(
                "The message has no downloadable media (nothing was written to '{}')",
                path.display()
            ))),
            Err(error) => self.state.create_popup(PopupKind::Error(format!(
                "Failed to download media to '{}': {error}",
                path.display()
            ))),
        }
    }

    /// Apply a completed OS open request. Success is silent; a failure becomes
    /// a verbose error popup instead of leaving the user guessing.
    fn apply_open_finished(&mut self, target: PathBuf, result: std::io::Result<()>) {
        match result {
            Ok(()) => debug!(target = %target.display(), "opened target"),
            Err(error) => self.state.create_popup(PopupKind::Error(format!(
                "Failed to open '{}': {error}",
                target.display()
            ))),
        }
    }

    fn open_image_popup(&mut self, msg: Message) {
        debug!("Opening image for {:?}", msg.message_id);
        let Some(messenger) = self.state.chat_owner(&msg.chat_id).cloned() else {
            return;
        };

        let chat = msg.chat_id.clone();
        let message_id = msg.message_id.clone();

        self.state.create_popup(PopupKind::Image(ImagePopup {
            msg,
            view: ImageWidgetState::new(self.tx.clone()),
        }));

        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = messenger.media_bytes(&chat, &message_id).await;
            let _ = tx.send(UiEvent::ImageMedia {
                chat,
                message_id,
                result,
            });
        });
    }

    async fn apply_image_media(
        &mut self,
        chat: ChatId,
        message_id: MessageId,
        result: Result<Option<Vec<u8>>, BackendError>,
    ) {
        let Some(popup) = self.state.pop_up.as_mut() else {
            return;
        };

        let PopupKind::Image(image_popup) = &mut popup.popup_type else {
            return;
        };

        // Only apply if the popup still shows the same message.
        if image_popup.msg.chat_id != chat || image_popup.msg.message_id != message_id {
            return;
        }

        let view = &mut image_popup.view;

        match result {
            Ok(Some(bytes)) => {
                // Decode off the async runtime; image decoding is CPU-bound.
                let decoded =
                    tokio::task::spawn_blocking(move || ::image::load_from_memory(&bytes)).await;

                match decoded {
                    Ok(Ok(image)) => view.set_image(&self.picker, image),
                    Ok(Err(e)) => {
                        error!("Err Failed to decode image {e}");
                        view.set_error(format!("Failed to decode image: {e}"))
                    }
                    Err(e) => {
                        error!("Image decode task failed: {e}");
                        view.set_error(format!("Image decode task failed: {e}"))
                    }
                }
            }

            Ok(None) => {
                warn!("Media not available error!");
                view.set_error("Media not available".to_string())
            }
            Err(e) => {
                error!("Failed to load image: {e}");
                view.set_error(format!("Failed to load image: {e}"))
            }
        }
    }

    async fn apply_audio_media(
        &mut self,
        chat: ChatId,
        message_id: MessageId,
        result: Result<Option<Vec<u8>>, BackendError>,
    ) {
        let same_target = match self.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Audio(AudioPopup { msg, .. })) => {
                msg.chat_id == chat && msg.message_id == message_id
            }
            _ => false,
        };

        if !same_target {
            return;
        }

        let source = PlayKey {
            chat,
            message_id,
            track: PlayTrack::Media,
        };

        // Failure reasons differ: `Ok(None)` means the provider has no media
        // (e.g. WhatsApp still lacks a cached CDN reference), `Err` is a real
        // download/decrypt failure. Both land in `error_note` so the popup
        // shows why instead of a bare ⚠.
        let note = match result {
            Ok(Some(bytes)) => {
                debug!(chat = ?source.chat, msg = %source.message_id, "Audio media loaded, awaiting play");
                // Load only; playback starts on the first space press so
                // opening a popup never surprises the user with sound.
                self.player.load(source, bytes);
                return;
            }
            Ok(None) => {
                warn!(chat = ?source.chat, msg = %source.message_id, "No audio media available");
                "audio not available yet — waiting on WhatsApp history re-sync".to_string()
            }
            Err(e) => {
                error!(chat = ?source.chat, msg = %source.message_id, error = %e, "Audio media download failed");
                format!("download failed: {e}")
            }
        };

        if let Some(popup) = self.state.pop_up.as_mut()
            && let PopupKind::Audio(audio) = &mut popup.popup_type
        {
            audio.error_note = Some(note);
        }

        self.state.playback = Some(PlaybackState {
            source,
            status: PlayState::Error,
            position: 0.0,
            duration: 0.0,
            updated_at: Instant::now(),
        });
    }

    fn open_audio_popup(&mut self, msg: Message) {
        debug!("Opening audio for {:?}", msg.message_id);
        let Some(messenger) = self.state.chat_owner(&msg.chat_id).cloned() else {
            return;
        };

        let chat = msg.chat_id.clone();
        let message_id = msg.message_id.clone();

        // Seed the session so early worker reports are accepted by
        // `apply_playback_state`'s same-source guard. The provider-reported
        // duration (Telegram/WhatsApp audio metadata) is shown until the first
        // decode reports the real playback length. Audio metadata lives inside
        // the kind variant, and this popup only opens for audio media.
        let known_duration = msg
            .media
            .as_ref()
            .and_then(|m| match &m.kind {
                MediaKind::Audio { duration_secs, .. } => *duration_secs,
                _ => None,
            })
            .unwrap_or(0) as f64;

        self.state.playback = Some(PlaybackState {
            source: PlayKey {
                chat: chat.clone(),
                message_id: message_id.clone(),
                track: PlayTrack::Media,
            },
            status: PlayState::Loading,
            position: 0.0,
            duration: known_duration,
            updated_at: Instant::now(),
        });

        self.state.create_popup(PopupKind::Audio(AudioPopup {
            msg,
            playback: None,
            error_note: None,
        }));

        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = messenger.media_bytes(&chat, &message_id).await;

            let _ = tx.send(UiEvent::AudioMedia {
                chat,
                message_id,
                result,
            });
        });
    }

    fn open_video_popup(&mut self, msg: Message) {
        debug!("Opening video for {:?}", msg.message_id);
        let Some(messenger) = self.state.chat_owner(&msg.chat_id).cloned() else {
            return;
        };

        let chat = msg.chat_id.clone();
        let message_id = msg.message_id.clone();

        // A new video must never inherit the previous one's frame decoder or
        // audio track. Both workers are stopped before the new source is
        // seeded; their late reports are dropped by the source guard below.
        self.video_player.stop();
        self.video_audio_player.stop();
        self.state.video_audio = None;

        // Seed the session so early worker reports are accepted by
        // `apply_playback_state`'s same-source guard, which routes to this slot.
        self.state.video = Some(PlaybackState {
            source: PlayKey {
                chat: chat.clone(),
                message_id: message_id.clone(),
                track: PlayTrack::VideoFrames,
            },
            status: PlayState::Loading,
            position: 0.0,
            duration: 0.0,
            updated_at: Instant::now(),
        });

        self.state.create_popup(PopupKind::Video(VideoPopup {
            msg,
            view: VideoWidgetState::new(
                Arc::clone(&self.video_frames),
                self.picker.clone(),
                self.tx.clone(),
                Arc::clone(&self.video_redraw_pending),
            ),
            playback: None,
            audio: None,
            error_note: None,
        }));

        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = messenger.media_bytes(&chat, &message_id).await;

            let _ = tx.send(UiEvent::VideoMedia {
                chat,
                message_id,
                result,
            });
        });
    }

    async fn apply_video_media(
        &mut self,
        chat: ChatId,
        message_id: MessageId,
        result: Result<Option<Vec<u8>>, BackendError>,
    ) {
        let same_target = match self.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Video(VideoPopup { msg, .. })) => {
                msg.chat_id == chat && msg.message_id == message_id
            }
            _ => false,
        };

        if !same_target {
            return;
        }

        let source = PlayKey {
            chat,
            message_id,
            track: PlayTrack::VideoFrames,
        };

        // Same split as audio: `Ok(None)` is the provider having no bytes yet,
        // `Err` is a genuine download/decrypt failure. Both become a note in
        // the popup's bottom border plus an `Error` snapshot, so the transport
        // line shows ⚠ instead of pretending playback is possible.
        let note = match result {
            Ok(Some(bytes)) => {
                debug!(chat = ?source.chat, msg = %source.message_id, "Video media loaded, awaiting play");
                let audio_source = PlayKey {
                    track: PlayTrack::VideoAudio,
                    ..source.clone()
                };

                // Seed the audio slot before enqueueing the load: its first
                // reports arrive as soon as the worker starts and would
                // otherwise be dropped by the same-source guard.
                self.state.video_audio = Some(PlaybackState {
                    source: audio_source.clone(),
                    status: PlayState::Loading,
                    position: 0.0,
                    duration: 0.0,
                    updated_at: Instant::now(),
                });

                // Load only; playback starts on the first space press, so
                // opening a video never starts decoding unasked.
                self.video_player.load(source.clone(), bytes.clone());
                self.video_audio_player.load(audio_source, bytes);
                return;
            }
            Ok(None) => {
                warn!(chat = ?source.chat, msg = %source.message_id, "No video media available");
                "video not available yet — waiting on WhatsApp history re-sync".to_string()
            }
            Err(e) => {
                error!(chat = ?source.chat, msg = %source.message_id, error = %e, "Video media download failed");
                format!("download failed: {e}")
            }
        };

        if let Some(popup) = self.state.pop_up.as_mut()
            && let PopupKind::Video(video) = &mut popup.popup_type
        {
            // The border note and the placeholder both say it; the note is
            // what the user reads first.
            video.view.set_error(note.clone());
            video.error_note = Some(note);
        }

        self.state.video = Some(PlaybackState {
            source: PlayKey {
                track: PlayTrack::VideoFrames,
                ..source
            },
            status: PlayState::Error,
            position: 0.0,
            duration: 0.0,
            updated_at: Instant::now(),
        });
    }

    /// Apply one player report and arbitrate the shared video lifecycle.
    ///
    /// Frames are authoritative: when the visible video fails, its audio
    /// session is stopped too. The reverse is deliberately not true — a
    /// missing or unsupported audio track must never turn a valid frame
    /// session into a video error. Reports from a different source are dropped
    /// by `AppState::apply_playback_state` before they can touch either slot.
    fn handle_playback_state(&mut self, playback: PlaybackState) {
        let track = playback.source.track;
        let status = playback.status;
        let source = playback.source.clone();

        let previous_status = self
            .state
            .video
            .as_ref()
            .filter(|current| current.source == source)
            .map(|current| current.status);

        self.state.apply_playback_state(playback);

        let frames_active = self
            .state
            .video
            .as_ref()
            .is_some_and(|current| current.source == source);
        if !frames_active || track != PlayTrack::VideoFrames {
            return;
        }

        // A worker stopped by `open_video_popup`'s reset reports `Stopped`
        // while the new session is still `Loading`; that is not the video
        // ending, so it must not touch the freshly loaded audio track.
        let reset_report =
            status == PlayState::Stopped && matches!(previous_status, Some(PlayState::Loading));

        if !reset_report && status == PlayState::Error {
            debug!("video session failed, stopping its audio");
            self.video_audio_player.stop();

            // The player protocol carries no error text, so point the user at
            // the log instead of leaving the popup on its loading placeholder.
            // A download failure already set a more specific note; never
            // overwrite it.
            if let Some(popup) = self.state.pop_up.as_mut()
                && let PopupKind::Video(video) = &mut popup.popup_type
                && video.error_note.is_none()
            {
                video.error_note =
                    Some("video playback failed — see sender.log for details".to_string());
            }
        } else if !reset_report && status == PlayState::Stopped {
            // EOF is not a failure: pause instead of stopping so the replay
            // path can seek both sessions back to the start with their bytes
            // intact.
            debug!("video session ended, pausing its audio");
            self.video_audio_player.pause();
        }
    }

    /// Dismiss the current popup, stopping an active media session. Closing an
    /// audio or video popup must silence playback and drop its state so
    /// reopening starts from a fresh fetch (no position is retained).
    fn dismiss_popup(&mut self) {
        // Read before the popup is dropped below.
        let popup_type = self.state.pop_up.as_ref().map(|p| &p.popup_type);

        let was_audio = popup_type.is_some_and(|p| matches!(p, PopupKind::Audio(_)));
        let was_video = popup_type.is_some_and(|p| matches!(p, PopupKind::Video(_)));

        // `AppState::dismiss_popup` clears the stored playback snapshot.
        // TODO: check the memory storage/usage of media when rendering a popup:
        // Memory is apparently not being freed on dismiss
        // toggling play/pause is consuming (increasing?) mem usage
        self.state.dismiss_popup();

        if was_audio {
            debug!("audio popup dismissed, stopping playback");
            self.player.stop();
        }
        if was_video {
            debug!("video popup dismissed, stopping playback");
            self.video_player.stop();
            self.video_audio_player.stop();
        }
    }

    /// Copy a message's text to the clipboard. Shared by the message popup's
    /// Copy action and the multi-key `copy` binding (`yy` by default).
    fn copy_message(&mut self, id: &MessageId) {
        if self.state.chat_state.open_chat.is_none() {
            return;
        }
        let Some(message) = self.state.chat_state.find_message(id).cloned() else {
            return;
        };

        let data = message.text.plain().to_string();

        match self.state.copy_to_clipboard(data.clone()) {
            Ok(()) => self
                .state
                .create_popup(PopupKind::Info(format!("Copied '{data}' to clipboard!"))),
            Err(err) => {
                debug!("error copying to clipboard {err}");
                self.state.create_popup(PopupKind::Error(format!("{err}")));
            }
        }
    }

    async fn shutdown(&mut self) {
        self.cancel_chat_load();
        self.player.stop();
        self.video_player.stop();
        self.video_audio_player.stop();

        for messenger in &mut self.state.messengers {
            if let Err(err) = messenger.disconnect().await {
                error!(
                    provider = ?messenger.provider(),
                    error = %err,
                    "Messenger shutdown failed"
                );
            }
        }
        self.state.running = false;
    }

    async fn handle_key(&mut self, mut key: KeyEvent) {
        // Num/Caps Lock are layout status, not modifiers. kitty tags every
        // non-text key (CSI-u reporting) with the active lock bits, which
        // would otherwise poison each `key == binding` comparison: the keymap
        // is parsed with an empty KeyEventState. Strip them here so bindings
        // keep working regardless of lock state.
        key.state
            .remove(KeyEventState::CAPS_LOCK | KeyEventState::NUM_LOCK);

        // TODO: add a overlay menu / screen to display all the keymappings
        if key == self.state.keymap.quit {
            self.state.running = false;
            return;
        }

        // A key can still be delivered in the gap before the terminal reports
        // focus (or by a multiplexer that never reports it at all). Ignoring it
        // keeps a stray keystroke from moving the selection, typing into the
        // write box or sending a message into a window the user left.
        if !self.state.focused {
            debug!("key ignored while the window is unfocused");
            return;
        }

        // Keep the input mode in sync with which pane is focused, so
        // app-level bindings can be gated on whether a text box has focus.
        self.state.update_mode();

        // Ignore combined keymaps on some screens
        if self.state.pop_up.is_some()
            || self.state.screen == Screen::Login
            || self.state.screen == Screen::Settings
        {
            self.key_sequence.clear();
        }

        // Push-to-talk owns the keyboard while recording: key-up sends, and on
        // terminals that report no event types a deliberate second press sends
        // and Esc cancels; anything else is ignored so navigation or the OS
        // auto-repeat can't interrupt the take. Releases never carry a fresh
        // press, so `record_key_pressed` gates only Press events.
        if self.state.recording_active() {
            let record_key = self.state.keymap.record_voice;
            let is_record_key =
                key.code == record_key.code && key.modifiers == record_key.modifiers;

            if key == self.state.keymap.dismiss {
                self.state.cancel_recording();
                return;
            }

            let finish_take = match key.kind {
                // Key-up always sends.
                KeyEventKind::Release => true,
                // Terminals without event types auto-repeat a Press; only a
                // deliberate press (aged past the repeat delay/cadence) sends.
                KeyEventKind::Press => self.state.record_key_pressed(Instant::now()),
                // OS-level hold-repeat: never a send in itself.
                _ => false,
            };

            if is_record_key
                && finish_take
                && let Some((local_id, draft)) = self.state.finish_recording().await
            {
                self.spawn_upload(local_id, draft);
            }

            return;
        }

        if self.state.pop_up.is_some() {
            // Pressing the record key over a message popup records a voice note
            // sent as a reply to the popup's message (popup dismisses, the
            // write box shows the pending reply).
            let record_key = self.state.keymap.record_voice;
            if key.code == record_key.code
                && key.modifiers == record_key.modifiers
                && key.kind == KeyEventKind::Press
                && let Some(msg_id) = self.state.reply_recording_target()
            {
                self.dismiss_popup();
                self.state.reply_to_message(&msg_id);
                self.state.record_key_pressed(Instant::now());
                self.state.start_recording();
                return;
            }
            self.handle_popup_key(key).await;
            return;
        }

        match self.state.screen {
            Screen::Settings => self.handle_settings_key(key).await,
            Screen::Main => self.handle_main_key(key).await,
            Screen::Login => self.handle_login_key(key).await,
        }
    }

    async fn handle_settings_key(&mut self, key: KeyEvent) {
        let km = self.state.keymap.clone();
        if key == km.dismiss || key == km.open_settings {
            self.state.screen = Screen::Main;
        } else if key == km.scroll_up {
            let index = self
                .state
                .settings_state
                .selected()
                .unwrap_or(0)
                .saturating_sub(1);
            self.state.settings_state.select(Some(index));
        } else if key == km.scroll_down {
            let index = self.state.settings_state.selected().unwrap_or(0);
            if index + 1 < Provider::all().len() {
                self.state.settings_state.select(Some(index + 1));
            }
        } else if key == km.select {
            let index = self.state.settings_state.selected().unwrap_or(0);
            let Some(&provider) = Provider::all().get(index) else {
                return;
            };
            self.state.toggle_provider(provider).await;
        }
    }

    async fn handle_login_key(&mut self, key: KeyEvent) {
        let km = self.state.keymap.clone();
        if key == km.dismiss {
            self.state.cancel_login().await;
        } else if key == km.send {
            self.state.submit_login().await;
        } else if let Some(ref mut ls) = self.state.login_state {
            ls.login_input.input(key);
        }
    }

    async fn handle_main_key(&mut self, key: KeyEvent) {
        let km = self.state.keymap.clone();
        let searching = self.state.chat_list_search_active() || self.state.message_search_active();

        // App-level bindings are inert while a text box has focus; only the
        // explicitly captured keys (esc/ctrl+c/enter, tab in the write box)
        // are handled, everything else reaches the text widget.
        let insert = self.state.mode == Mode::Insert;

        let record_key = km.record_voice;
        let is_record_key = key.code == record_key.code && key.modifiers == record_key.modifiers;

        if self.state.focus != Focus::Write && key == km.help {
            self.state
                .create_popup(PopupKind::Info(self.state.print_help()));
            return;
        }

        // list of main key sequence KeyEvents. Add here to properly handle future pushing
        // of keys.
        if self.state.focus != Focus::Write
            && !searching
            && self.key_sequence.is_empty()
            && (key.code.is_char('y')
                || key.code.is_char('d')
                || key.code.is_char('c')
                || key.code.is_char('r'))
        {
            self.key_sequence.push(key);
            return;
        }

        // Multi-key bindings: the first press only arms a prefix. The next Press
        // completes it or aborts it; Esc cancels it outright. A mismatch still
        // reaches the normal handling below, so `y` followed by `j` scrolls
        // instead of being swallowed.
        let sequence_active = !insert && !searching && !self.key_sequence.is_empty();

        debug!(
            "sequence active {sequence_active} with key_seq {:?}",
            self.key_sequence
        );

        if sequence_active {
            if key.kind != KeyEventKind::Press {
                // The release of the first key must not disarm the prefix.
                return;
            } else if key == km.dismiss {
                self.key_sequence.clear();
                return;
            } else {
                self.key_sequence.push(key);
                if self.key_sequence.len() > 1 && km.copy == self.key_sequence {
                    if let Some(message) = self.state.chat_state.selected_message() {
                        let id = message.message_id.clone();
                        self.copy_message(&id);
                    }
                    self.key_sequence.clear();
                    return;
                } else if self.key_sequence.len() > 1 && km.change == self.key_sequence {
                    if let Some(message) = self.state.chat_state.selected_message() {
                        let id = message.message_id.clone();
                        self.state.edit_message(&id);
                    }
                    self.key_sequence.clear();
                    return;
                } else if self.key_sequence.len() > 1 && km.delete == self.key_sequence {
                    if let Some(message) = self.state.chat_state.selected_message() {
                        let id = message.message_id.clone();
                        self.state.create_popup(PopupKind::Question {
                            prompt: String::from("Delete message? "),
                            action: ConfirmAction::DeleteMessage(id),
                        });
                    }
                    self.key_sequence.clear();
                    return;
                } else if self.key_sequence.len() > 1 && km.reply_msg == self.key_sequence {
                    if let Some(message) = self.state.chat_state.selected_message() {
                        let id = message.message_id.clone();
                        self.state.reply_to_message(&id);
                    }
                    self.key_sequence.clear();
                    return;
                } else {
                    // No match, clearing
                    self.key_sequence.clear();
                }
            }
        } else {
            self.key_sequence.clear();
        }

        // Esc while a flood-wait countdown is active cancels the in-flight
        // refresh and defers it to the next chat-list sync tick, instead of
        // cycling focus like a regular dismiss.
        if !insert
            && key == km.dismiss
            && !searching
            && self.state.rate_limit.is_some()
            && self.state.cancel_rate_limit_wait().await
        {
            return;
        }

        // Manually force a reconnection after a provider entered the
        // "connection lost" state. No-op for providers without a persistent
        // transport or when no reconnect is pending.
        if !insert && key == km.retry_connection {
            if let Some(messenger) = self.state.provider_to_messenger(Provider::Telegram)
                && let Err(e) = messenger.reconnect().await
            {
                warn!(error = %e, "Manual reconnect failed");
            }
            return;
        }

        // While an active chat-list search is showing, Esc is handled inside the
        // ChatList branch (cancel the search) instead of cycling focus.
        if !insert && key == km.dismiss && !searching {
            if self.state.focus == Focus::Chat && self.state.chat_state.open_chat.is_none() {
                self.cancel_chat_load();
                self.state.focus = Focus::ChatList;
                return;
            }
            self.state.cycle_focus();
            return;
        }

        if !insert && key == km.open_settings {
            self.state.screen = Screen::Settings;
            return;
        }

        // Tab exits the write box even while typing (insert mode).
        if key == km.pane_next && (!insert || self.state.focus == Focus::Write) {
            self.state.cycle_focus();
            return;
        }

        // Jump from chat list to Write Box in selected chat
        if !insert && key == km.focus_write {
            match &self.state.chat_state.open_chat {
                Some(_) => {
                    self.state.focus = Focus::Write;
                    return;
                }
                None => match self.state.selected_chat_idx() {
                    Some(chat) => {
                        self.start_chat_load(chat);
                        self.state.focus = Focus::Write;
                        return;
                    }
                    None => {
                        return;
                    }
                },
            }
        }

        match self.state.focus {
            Focus::ChatList => {
                if self.state.chat_list_search_typing() {
                    if key == km.dismiss {
                        self.state.chat_state.clear_search();
                    } else if key == km.select {
                        self.state.chat_state.commit_search();
                    } else {
                        self.state.chat_state.search_input(key);
                    }
                    return;
                }

                if key == km.dismiss && searching {
                    self.state.chat_state.clear_search();
                } else if key == km.search_text {
                    self.state.chat_state.begin_search();
                } else if key == km.scroll_up {
                    self.state.chat_state.chat_list_state.select_previous();
                } else if key == km.scroll_to_bottom {
                    self.state.chat_state.chat_list_state.select_last();
                } else if key == km.scroll_to_top {
                    self.state.chat_state.chat_list_state.select_first();
                } else if key == km.scroll_down {
                    self.state.chat_state.chat_list_state.select_next();
                } else if key == km.select
                    && !self.state.chat_state.chats.is_empty()
                    && self.state.chat_state.chat_list_state.selected().is_some()
                {
                    match self.state.selected_chat_idx() {
                        Some(chat) => self.start_chat_load(chat),
                        None => {
                            self.state
                                .create_popup(PopupKind::Error(String::from("No chat selected")));
                        }
                    };
                }
            }
            Focus::Chat => {
                if self.state.message_search_typing() {
                    if key == km.dismiss {
                        self.state.chat_state.clear_message_search();
                    } else if key == km.select {
                        self.state.chat_state.commit_message_search();
                    } else {
                        self.state.chat_state.message_search_input(key);
                    }
                    return;
                }

                if key == km.dismiss && self.state.message_search_active() {
                    self.state.chat_state.clear_message_search();
                    return;
                }

                // Push-to-talk start: with a chat open, a fresh press begins a
                // voice-note recording (letters are otherwise unused here).
                if is_record_key
                    && key.kind == KeyEventKind::Press
                    && self.state.chat_state.open_chat.is_some()
                {
                    self.state.record_key_pressed(Instant::now());
                    self.state.start_recording();
                    return;
                }

                if key == km.search_text {
                    self.state.chat_state.begin_message_search();
                    return;
                }

                if key == km.scroll_up {
                    if self
                        .state
                        .chat_state
                        .message_list_state
                        .selected()
                        .is_some_and(|current| current == 0)
                    {
                        // In a filtered view, the first visible match may not
                        // be the oldest loaded history item. Loading another
                        // page is the only way to discover older matches.
                        self.load_more_history();
                    } else {
                        self.state.chat_state.message_list_state.select_previous();
                    }
                }

                if key == km.scroll_down {
                    let len = self.state.chat_state.message_list_len();
                    if len > 0 {
                        let current = self
                            .state
                            .chat_state
                            .message_list_state
                            .selected()
                            .unwrap_or(0);
                        self.state
                            .chat_state
                            .message_list_state
                            .select(Some(current.saturating_add(1).min(len - 1)));
                    }
                }

                if key == km.scroll_to_top {
                    let len = self.state.chat_state.message_list_len();
                    self.state
                        .chat_state
                        .message_list_state
                        .select((len > 0).then_some(0));
                }

                if key == km.scroll_to_bottom {
                    let len = self.state.chat_state.message_list_len();
                    self.state
                        .chat_state
                        .message_list_state
                        .select((len > 0).then_some(len - 1));
                }

                if key.code == KeyCode::PageUp {
                    if let Some(current) = self.state.chat_state.message_list_state.selected()
                        && current > 0
                    {
                        let page = self.state.chat_state.visible_page;
                        let new = current.saturating_sub(page);
                        self.state.chat_state.message_list_state.select(Some(new));
                    } else if self.state.chat_state.message_list_len() > 0 {
                        self.load_more_history();
                    }
                }
                if key.code == KeyCode::PageDown {
                    // TODO: use scroll_up_by/ scroll_down_by here
                    let page = self.state.chat_state.visible_page;

                    let len = self.state.chat_state.message_list_len();
                    if len == 0 {
                        return;
                    }

                    let current = self
                        .state
                        .chat_state
                        .message_list_state
                        .selected()
                        .unwrap_or(0);
                    let new = current.saturating_add(page);
                    self.state
                        .chat_state
                        .message_list_state
                        .select(Some(new.min(len - 1)));
                }

                if key == km.open
                    // TODO: Check for unnecessary clones
                    && let Some(msg) = self.state.chat_state.selected_message().cloned()
                {
                    self.request_open_message(&msg);
                }

                if key == km.select
                    && let Some(msg) = self.state.chat_state.selected_message()
                {
                    let mut msg = msg.clone();

                    // msg reply code
                    if msg.reply_ctx.is_none()
                        && msg.reply_to_id.is_some()
                        && let Some(messenger) = self.state.chat_owner(&msg.chat_id)
                    {
                        match messenger.reply_context(&msg.chat_id, &msg.message_id).await {
                            Ok(context) => msg.reply_ctx = context,
                            Err(error) => {
                                debug!(
                                    message = %msg.message_id,
                                    %error,
                                    "Unable to load reply context for popup"
                                );
                            }
                        }
                    }

                    // Offer actions appropriate to the message's state.
                    msg.msg_actions = available_message_actions(&msg);

                    // A pending or failed upload has no bytes to fetch; always
                    // use the plain message popup so the user can cancel or
                    // retry it.
                    if msg.pending || msg.failed {
                        self.state.create_popup(PopupKind::Message(msg));
                        return;
                    }

                    match msg.media.as_ref().map(|m| m.kind.clone()) {
                        Some(MediaKind::Image | MediaKind::Sticker) => self.open_image_popup(msg),
                        Some(MediaKind::Audio { .. }) => self.open_audio_popup(msg),
                        Some(
                            MediaKind::Video
                            | MediaKind::Gif
                            | MediaKind::AnimatedSticker
                            | MediaKind::VideoNote,
                        ) => self.open_video_popup(msg),
                        _ => self.state.create_popup(PopupKind::Message(msg)),
                    }
                }
            }
            Focus::Write => {
                // Esc leaves the write box (saving the draft); the global
                // dismiss binding is gated off while a text box has focus, so
                // it is captured here instead.
                if key == km.dismiss {
                    self.state.cycle_focus();
                    return;
                }

                if key.kind == KeyEventKind::Release {
                    // Only the record key's Release is ever forwarded; never
                    // let a key-up land in the draft.
                    return;
                }

                if key.kind != KeyEventKind::Press {
                    // Paste-sourced keys are never send/newline actions.
                    self.state.write.input(key);
                } else if key == km.send {
                    self.state.send_message().await;
                } else if key == km.paste_media {
                    self.request_paste_media();
                } else if key == km.newline || key.code == KeyCode::Enter {
                    // A configured newline key (Shift+Enter by default) inserts a newline.
                    // Any Enter with a modifier (Alt/Ctrl) also inserts a newline, since many
                    // terminals cannot report modifiers on Enter and treat it as plain Enter.
                    self.state.write.insert_newline();
                } else {
                    self.state.write.input(key);
                }
            }
            Focus::Popup => {} // this will never happen > key event is captured before
        }
    }

    async fn handle_popup_key(&mut self, key: KeyEvent) {
        // A confirmation question is modal: handle it before the generic
        // dismiss so Esc means "discard the captured action" and only 1/2 are
        // accepted. Every other key is ignored.
        if matches!(
            self.state.pop_up.as_ref().map(|popup| &popup.popup_type),
            Some(PopupKind::Question { .. })
        ) {
            self.handle_question_key(key).await;
            return;
        }

        if key == self.state.keymap.dismiss {
            self.dismiss_popup();
        }

        let km = self.state.keymap.clone();

        // Playback controls only apply while a media popup is open. Read here
        // (before borrowing `pop_up` mutably); after a dismissal `pop_up` is
        // gone, so the match below returns before the action can leak.
        let media_action = self.state.media_controls(&key, &km);

        let popup = match self.state.pop_up.as_mut() {
            Some(p) => p,
            None => return,
        };

        if key == km.scroll_up {
            popup.scroll_idx = popup.scroll_idx.saturating_sub(1);
        } else if key == km.scroll_to_top {
            popup.scroll_idx = 0
        } else if key == km.scroll_down {
            popup.scroll_idx = popup.scroll_idx.saturating_add(1);
        }

        if let Some(action) = media_action {
            // The popup on screen decides which engine (and which state slot)
            // the control applies to, so an audio popup can never drive the
            // video player and vice versa.
            let is_video = matches!(
                self.state.pop_up.as_ref().map(|p| &p.popup_type),
                Some(PopupKind::Video(_))
            );

            let player = if is_video {
                &self.video_player
            } else {
                &self.player
            };
            let session = if is_video {
                &self.state.video
            } else {
                &self.state.playback
            };

            match action {
                MediaAction::PlayPause => {
                    let playing = session
                        .as_ref()
                        .is_some_and(|p| p.status == PlayState::Playing);

                    if playing {
                        player.pause();
                        if is_video {
                            self.video_audio_player.pause();
                        }
                    } else {
                        // Replaying a finished video starts a fresh session:
                        // bring both workers back to zero before play so the
                        // retained audio bytes cannot resume at the old EOF.
                        if is_video
                            && session
                                .as_ref()
                                .is_some_and(|current| current.status == PlayState::Stopped)
                        {
                            self.video_player.pause();
                            self.video_audio_player.pause();
                            self.video_player.seek_to(0.0);
                            self.video_audio_player.seek_to(0.0);
                        }

                        player.play();
                        if is_video {
                            self.video_audio_player.play();
                        }
                    }
                }
                MediaAction::Seek { delta_secs } => {
                    debug!(video = is_video, "Seeking {delta_secs}");
                    if !is_video {
                        player.seek_by(f64::from(delta_secs));
                        return;
                    }

                    // Frames are the seek authority. Compute one absolute
                    // target from the visible session, then pause, seek and
                    // conditionally resume both workers so they cannot drift
                    // by sampling their positions at different moments.
                    let now = Instant::now();
                    let (position, duration) = session
                        .as_ref()
                        .map(|current| (current.display_position(now), current.duration))
                        .unwrap_or((0.0, 0.0));
                    let wanted = position + f64::from(delta_secs);
                    let target = if duration > 0.0 {
                        wanted.clamp(0.0, duration)
                    } else {
                        wanted.max(0.0)
                    };
                    let was_playing = session
                        .as_ref()
                        .is_some_and(|current| current.status == PlayState::Playing);

                    self.video_player.pause();
                    self.video_audio_player.pause();
                    self.video_player.seek_to(target);
                    self.video_audio_player.seek_to(target);
                    if was_playing {
                        self.video_player.play();
                        self.video_audio_player.play();
                    }
                }
            }
            return;
        }

        let action = {
            if let PopupKind::Error(_) = &popup.popup_type
                && self.state.retry_draft.is_some()
                && key == KeyCode::Char('1').into()
            {
                self.dismiss_popup();
                self.state.retry_message().await;
                return;
            } else if let PopupKind::Message(msg)
            | PopupKind::Image(ImagePopup { msg, .. })
            | PopupKind::Audio(AudioPopup { msg, .. })
            | PopupKind::Video(VideoPopup { msg, .. }) = &popup.popup_type
                && let KeyCode::Char(c) = key.code
                && let Some(digit) = c.to_digit(10)
            {
                let idx = (digit as usize).saturating_sub(1);
                (idx < msg.msg_actions.len()).then(|| (msg.msg_actions[idx].clone(), msg.clone()))
            } else {
                None
            }
        };

        if let Some((action, msg)) = action {
            self.dismiss_popup();
            let msg_id = msg.message_id.clone();
            match action {
                MessageAction::Reply => self.state.reply_to_message(&msg_id),
                MessageAction::Open => self.request_open_message(&msg),
                MessageAction::Edit => {
                    self.state.edit_message(&msg_id);
                }
                MessageAction::Delete => {
                    // A pending or failed upload is local-only: Delete cancels
                    // it or discards the failed bubble instead of asking the
                    // provider to delete a message it never received.
                    let local_upload = self
                        .state
                        .chat_state
                        .find_message(&msg_id)
                        .is_some_and(|message| message.pending || message.failed);

                    if local_upload {
                        if let Some(handle) = self.uploads.remove(&msg_id) {
                            handle.abort();
                        }
                        self.state.failed_uploads.remove(&msg_id);
                        self.state.chat_state.remove_message(&msg_id);
                    } else {
                        self.state.create_question(
                            "Do you really want to delete this message?",
                            ConfirmAction::DeleteMessage(msg_id),
                        );
                    }
                }
                MessageAction::Retry => {
                    if let Some(draft) = self.state.begin_retry(&msg_id) {
                        self.spawn_upload(msg_id, draft);
                    }
                }
                MessageAction::Copy => self.copy_message(&msg_id),
            }
        }
    }

    /// Answer the open confirmation question. Only `1` (yes) and `2`/Esc (no)
    /// are accepted; every other key is ignored so a stray keystroke cannot
    /// fire the captured action.
    async fn handle_question_key(&mut self, key: KeyEvent) {
        let km = self.state.keymap.clone();
        let confirm = key == KeyCode::Char('1').into();
        let no = key == KeyCode::Char('2').into();
        let cancel = key == km.dismiss;
        if !confirm && !no && !cancel {
            return;
        }

        // Extract the action before dismissing: dismissal drops the popup and
        // its payload. Execution happens after focus has been restored.
        let action = self.state.take_confirm_action();
        self.dismiss_popup();

        let Some(action) = action else {
            return;
        };

        if !confirm {
            debug!(?action, "confirmation cancelled");

            // Declining a path-text paste puts the text back, exactly as a
            // normal paste would have. Esc discards it.
            if no
                && let ConfirmAction::SendMedia {
                    fallback_text: Some(text),
                    ..
                } = action
                && self.state.focus == Focus::Write
            {
                self.state.write.insert_str(&text);
            }
            return;
        }

        debug!(?action, "confirmation accepted");
        match action {
            ConfirmAction::DeleteMessage(id) => self.state.delete_message(&id).await,
            ConfirmAction::SendMedia { chat, outgoing, .. } => {
                if let Some((local_id, draft)) = self.state.begin_media_send(chat, outgoing) {
                    self.spawn_upload(local_id, draft);
                }
            }
            ConfirmAction::OpenMedia {
                chat,
                message_id,
                media,
            } => {
                let display_name = crate::file::download_display_name(&media, &message_id);
                let Some(messenger) = self.state.chat_owner(&chat).cloned() else {
                    self.state.create_popup(PopupKind::Error(format!(
                        "No messenger available to download '{display_name}' for {}",
                        chat.platform()
                    )));
                    return;
                };

                if let Err(error) = crate::file::create_dir_all(&self.download_root) {
                    self.state.create_popup(PopupKind::Error(format!(
                        "Failed to create download directory '{}': {error}",
                        self.download_root.display()
                    )));
                    return;
                }

                let dest =
                    crate::file::unique_download_path(&self.download_root, &media, &message_id);
                self.state.start_loading(
                    LoadingArea::Inline,
                    format!("Downloading {display_name}..."),
                );

                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let result = messenger.download_media(&chat, &message_id, &dest).await;
                    let _ = tx.send(UiEvent::MediaDownloaded { path: dest, result });
                });
            }
            ConfirmAction::OpenTarget(target) => {
                self.spawn_open(PathBuf::from(target));
            }
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        if let Some(loading) = &mut self.state.loading {
            loading.spinner.tick();
        }
        self.state.animation.tick();

        match self.state.screen {
            Screen::Main => self.draw_main(frame),
            Screen::Settings => {
                Settings::new(&self.state.config.providers).render(
                    frame.area(),
                    frame.buffer_mut(),
                    &mut self.state.settings_state,
                );
            }

            Screen::Login => {
                if let Some(login_state) = self.state.login_state.as_ref() {
                    let provider = login_state.provider;
                    let step = login_state.step;
                    if let Some(messenger) = self.state.provider_to_messenger(provider) {
                        let steps = messenger.login_steps();
                        let placeholder = messenger.login_placeholder(step);
                        let masked = steps.get(step) == Some(&AuthSteps::Password);

                        if let Some(ls) = self.state.login_state.as_mut() {
                            if ls.submitting
                                && let Some(loading) = self.state.loading.as_ref()
                                && loading.area == LoadingArea::FullScreen
                            {
                                let step_label =
                                    steps.get(step).map(|s| s.to_string()).unwrap_or_default();
                                LoadingWidget::new(
                                    &format!(" {} — {} ", provider.name(), step_label),
                                    Some(format!("Waiting for {} ...", loading.context)),
                                    loading.spinner.frame(),
                                )
                                .render(frame.area(), frame.buffer_mut());
                                return;
                            }

                            ls.login_input.set_placeholder_text(placeholder);

                            if masked {
                                ls.login_input.set_mask_char('●');
                            } else {
                                ls.login_input.clear_mask_char();
                            }

                            login::LoginScreen {
                                provider_name: provider.name(),
                                steps: &steps,
                            }
                            .render(
                                frame.area(),
                                frame.buffer_mut(),
                                ls,
                            );
                        }
                    }
                }
            }
        }

        // add this here to the popup actually clears the content below it
        if let Some(popup_state) = &mut self.state.pop_up {
            // Keep each media popup's render mirror in sync with the live
            // session (authoritative source: `AppState::playback`/`video`).
            if let PopupKind::Audio(audio) = &mut popup_state.popup_type {
                audio.playback = self.state.playback.clone();
            }

            if let PopupKind::Video(video) = &mut popup_state.popup_type {
                video.playback = self.state.video.clone();
                video.audio = self.state.video_audio.clone();
            }

            let tag = self.state.chat_state.get_tag();
            let focused = self.state.focused;

            popup_state.focused = focused;

            popup::PopUp::new(tag.unwrap_or(""), self.state.animation.frame()).render(
                frame.area(),
                frame.buffer_mut(),
                popup_state,
            );
        }
    }

    fn draw_main(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let vertical = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).split(area);

        let horizontal =
            Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)])
                .split(vertical[0]);

        let visible = self.state.chat_state.visible_indices();
        let visible_chats: Vec<&Chat> = if visible.is_empty() {
            self.state.chat_state.chats.iter().collect()
        } else {
            visible
                .iter()
                .filter_map(|&idx| self.state.chat_state.chats.get(idx))
                .collect()
        };
        let chatlist_loading_frame = self
            .state
            .loading
            .as_ref()
            .filter(|l| l.area == LoadingArea::ChatList)
            .map(|l| l.spinner.frame());

        ChatList::new(
            self.state.chat_state.get_tag(),
            visible_chats,
            self.state.focus,
            self.state.focused,
            &self.state.chat_state.search,
            chatlist_loading_frame,
        )
        .render(
            horizontal[0],
            frame.buffer_mut(),
            &mut self.state.chat_state.chat_list_state,
        );

        if !self.state.chats_loaded && self.state.chat_state.chats.is_empty() {
            LoadingWidget::new(
                " Sender ",
                Some("Fetching chats...".to_string()),
                chatlist_loading_frame.unwrap_or(0),
            )
            .render(horizontal[0], frame.buffer_mut());
        }

        let (message_search_bar, message_needle) = {
            let search = &self.state.chat_state.message_search;
            (
                search.title_line(),
                search
                    .is_active()
                    .then(|| search.query_text().trim().to_string()),
            )
        };

        let recording = self
            .state
            .recording_active()
            .then(|| (self.state.recording_seconds(), self.state.recording_rms()));

        ChatWidget::new(
            self.state.focus,
            self.state.focused,
            &mut self.state.write,
            self.state.config.max_write_lines,
            message_search_bar,
            message_needle,
            self.state.loading.as_ref(),
            recording,
            self.state.animation.frame(),
        )
        .render(
            horizontal[1],
            frame.buffer_mut(),
            &mut self.state.chat_state,
        );

        let name = self
            .state
            .chat_state
            .selected_chat()
            .map(|c| c.contact_name.clone());

        StatusBarWidget::new(name, self.state.status_hint(), self.state.build_key_str())
            .render(vertical[1], frame.buffer_mut());

        if let Some(open) = &self.state.chat_state.open_chat {
            debug!(
                chat = %open.chat.contact_name,
                chat_id= %open.chat.id,
                history_len = open.history.len(),
                focus = ?self.state.focus,
                "TUI render complete"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MessageMedia;
    use crate::backend::OutboundMessage;
    use crate::backend::Text;
    use crate::backend::mock::MockMessenger;
    use crate::tui::chat::OpenChat;
    use ratatui::crossterm::event::{KeyCode, KeyEventKind, KeyEventState, KeyModifiers};

    const TONE_WAV: &[u8] = include_bytes!("player/engine/fixtures/tone.wav");

    async fn test_app() -> App {
        let config = Config::default();
        let keymap = config.keys.parse().unwrap();
        let mock = Box::new(MockMessenger::new("Telegram"));
        App::new(
            config,
            keymap,
            vec![MessengerKind::Stub(Provider::Telegram, mock)],
            false,
            ratatui_image::picker::Picker::halfblocks(),
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await
    }

    use crate::tui::player::MediaEngine;
    use std::sync::Mutex as StdMutex;

    struct RecordingCalls {
        calls: Vec<(&'static str, f64)>,
        position: f64,
        duration: f64,
        status: PlayState,
    }

    impl Default for RecordingCalls {
        fn default() -> Self {
            Self {
                calls: Vec::new(),
                position: 0.0,
                duration: 0.0,
                status: PlayState::Stopped,
            }
        }
    }

    impl RecordingCalls {
        fn record(&mut self, call: &'static str) {
            self.calls.push((call, self.position));
        }
    }

    /// A synchronous engine that records every transport command, so tests can
    /// assert that the TUI routes the same action to both video players.
    struct RecordingEngine(Arc<StdMutex<RecordingCalls>>);

    impl RecordingEngine {
        fn new(duration: f64) -> (Self, Arc<StdMutex<RecordingCalls>>) {
            let calls = Arc::new(StdMutex::new(RecordingCalls {
                duration,
                ..RecordingCalls::default()
            }));
            (Self(Arc::clone(&calls)), calls)
        }
    }

    impl MediaEngine for RecordingEngine {
        fn load(&mut self, _bytes: &[u8]) -> Result<f64, String> {
            let mut inner = self.0.lock().unwrap();
            inner.position = 0.0;
            inner.status = PlayState::Paused;
            inner.record("load");
            Ok(inner.duration)
        }

        fn play(&mut self) {
            let mut inner = self.0.lock().unwrap();
            inner.record("play");
            inner.status = PlayState::Playing;
        }

        fn pause(&mut self) {
            let mut inner = self.0.lock().unwrap();
            inner.record("pause");
            inner.status = PlayState::Paused;
        }

        fn seek(&mut self, position_secs: f64) {
            let mut inner = self.0.lock().unwrap();
            inner.position = position_secs;
            inner.calls.push(("seek", position_secs));
        }

        fn stop(&mut self) {
            let mut inner = self.0.lock().unwrap();
            inner.record("stop");
            inner.position = 0.0;
            inner.status = PlayState::Stopped;
        }

        fn position(&self) -> f64 {
            self.0.lock().unwrap().position
        }

        fn duration(&self) -> f64 {
            self.0.lock().unwrap().duration
        }

        fn status(&mut self) -> PlayState {
            self.0.lock().unwrap().status
        }

        fn is_busy(&self) -> bool {
            matches!(
                self.0.lock().unwrap().status,
                PlayState::Playing | PlayState::Paused
            )
        }

        fn play_cue(&mut self, _bytes: &[u8]) -> Result<(), String> {
            Ok(())
        }
    }

    fn install_recording_video_players(
        app: &mut App,
    ) -> (Arc<StdMutex<RecordingCalls>>, Arc<StdMutex<RecordingCalls>>) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (video, video_calls) = RecordingEngine::new(10.0);
        app.video_player = Player::new(move || Box::new(video), tx.clone());
        let (audio, audio_calls) = RecordingEngine::new(10.0);
        app.video_audio_player = Player::new(move || Box::new(audio), tx);
        (video_calls, audio_calls)
    }

    async fn wait_for_call(calls: &Arc<StdMutex<RecordingCalls>>, expected: &'static str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if calls
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(call, _)| *call == expected)
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected}; recorded {:?}",
                calls.lock().unwrap().calls
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn last_seek(calls: &Arc<StdMutex<RecordingCalls>>) -> f64 {
        calls
            .lock()
            .unwrap()
            .calls
            .iter()
            .rev()
            .find_map(|(call, position)| (*call == "seek").then_some(*position))
            .expect("the player must have received a seek")
    }

    fn audio_demo_message() -> Message {
        Message {
            message_id: MessageId::from("audio-1"),
            chat_id: ChatId::Myself,
            sender: "Maria".into(),
            author_id: None,
            text: "".into(),
            timestamp: 100,
            from_me: false,
            msg_actions: vec![MessageAction::Reply, MessageAction::Delete],
            media: Some(MessageMedia {
                kind: MediaKind::Audio {
                    duration_secs: Some(2),
                    is_voice: true,
                    waveform: None,
                },
                caption: Some("voice note".into()),
                file_name: Some("voice.ogg".into()),
            }),
            reply_to_id: None,
            reply_ctx: None,
            pending: false,
            failed: false,
        }
    }

    fn audio_chat() -> Chat {
        Chat {
            id: ChatId::Myself,
            contact_name: "Maria".into(),
            last_message_ts: Some(100),
            status: None,
            fixed: false,
            scroll: 0,
            unread: false,
            unread_count: 0,
            verified: false,
        }
    }

    fn outgoing_message(id: &str, text: &str) -> Message {
        Message {
            message_id: MessageId::from(id),
            chat_id: ChatId::Myself,
            sender: "me".into(),
            author_id: None,
            text: text.into(),
            timestamp: 100,
            from_me: true,
            msg_actions: vec![MessageAction::Delete],
            media: None,
            reply_to_id: None,
            reply_ctx: None,
            pending: false,
            failed: false,
        }
    }

    /// An app whose open chat holds two deletable (local) outgoing messages.
    async fn app_with_outgoing_messages() -> App {
        let mut app = test_app().await;
        let chat = audio_chat();
        app.state.chat_state.chats = vec![chat.clone()];
        app.state.chat_state.chat_list_state.select(Some(0));
        app.state.chat_state.open_chat = Some(OpenChat {
            chat,
            history: vec![
                outgoing_message("local-a", "first"),
                outgoing_message("local-b", "second"),
            ],
            has_more_history: false,
        });
        app.state.focus = Focus::Chat;
        app
    }

    fn telegram_chat() -> Chat {
        Chat {
            id: ChatId::Telegram(101),
            contact_name: "Alice".into(),
            last_message_ts: Some(100),
            status: None,
            fixed: false,
            scroll: 0,
            unread: false,
            unread_count: 0,
            verified: false,
        }
    }

    /// An app with a real (mock-backed) Telegram chat open and Write focused, so
    /// confirmed sends have a messenger to reach. Uses `MessengerKind::Mock`
    /// because the background upload clones the messenger, and `Stub` is not
    /// cloneable. The UI receiver exposes the upload result to tests that need
    /// to apply it.
    async fn app_with_open_telegram_chat() -> (
        App,
        tokio::sync::broadcast::Receiver<BackendEvent>,
        mpsc::UnboundedReceiver<UiEvent>,
    ) {
        let config = Config::default();
        let keymap = config.keys.parse().unwrap();
        let mock = MockMessenger::new("Telegram");
        let (tx, rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            config,
            keymap,
            vec![MessengerKind::Mock(Provider::Telegram, mock)],
            false,
            ratatui_image::picker::Picker::halfblocks(),
            tx,
        )
        .await;
        let keep_alive = app.state.messengers[0].subscribe();
        let chat = telegram_chat();
        app.state.chat_state.chats = vec![chat.clone()];
        app.state.chat_state.chat_list_state.select(Some(0));
        app.state.chat_state.open_chat = Some(OpenChat {
            chat,
            history: Vec::new(),
            has_more_history: false,
        });
        app.state.focus = Focus::Write;
        (app, keep_alive, rx)
    }

    fn open_flow_message(id: &str, text: impl Into<Text>, media: Option<MessageMedia>) -> Message {
        Message {
            message_id: MessageId::from(id),
            chat_id: ChatId::Telegram(103),
            sender: "Alice".into(),
            author_id: None,
            text: text.into(),
            timestamp: 100,
            from_me: false,
            msg_actions: Vec::new(),
            media,
            reply_to_id: None,
            reply_ctx: None,
            pending: false,
            failed: false,
        }
    }

    /// An app with one selected message in Alice's mocked Telegram chat,
    /// isolated download storage, and an opener that only records calls.
    #[allow(clippy::type_complexity)]
    async fn app_for_open_flow(
        message: Message,
    ) -> (
        App,
        tempfile::TempDir,
        Arc<StdMutex<Vec<PathBuf>>>,
        tokio::sync::broadcast::Receiver<BackendEvent>,
        mpsc::UnboundedReceiver<UiEvent>,
    ) {
        let (mut app, keep_alive, rx) = app_with_open_telegram_chat().await;
        let dir = tempfile::tempdir().unwrap();
        app.download_root = dir.path().join("downloads");

        let opened = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&opened);
        app.open_target = Arc::new(move |target: &Path| -> std::io::Result<()> {
            recorded.lock().unwrap().push(target.to_path_buf());
            Ok(())
        });

        let open_chat = app.state.chat_state.open_chat.as_mut().unwrap();
        open_chat.chat.id = ChatId::Telegram(103);
        open_chat.history = vec![message];
        app.state.focus = Focus::Chat;
        app.state.chat_state.message_list_state.select(Some(0));
        (app, dir, opened, keep_alive, rx)
    }

    async fn recv_ui(rx: &mut mpsc::UnboundedReceiver<UiEvent>) -> UiEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("ui event should arrive")
            .expect("ui channel stays open")
    }

    fn pasted_media() -> OutboundMessage {
        OutboundMessage::Media {
            kind: MediaKind::Image,
            data: Arc::from(&b"fake png"[..]),
            file_name: "clipboard-image.png".into(),
            caption: None,
        }
    }

    /// Apply a background upload result the way the event loop does, without
    /// running the loop.
    fn apply_media_send(app: &mut App, event: UiEvent) {
        match event {
            UiEvent::MediaSendFinished {
                local_id,
                draft,
                result,
            } => {
                app.uploads.remove(&local_id);
                app.state.finish_media_send(local_id, draft, *result);
            }
            _ => panic!("expected a media send result"),
        }
    }

    #[tokio::test]
    async fn question_yes_deletes_and_no_or_esc_cancels() {
        let mut app = app_with_outgoing_messages().await;

        // No (2) discards the captured action.
        app.state.create_question(
            "delete?",
            ConfirmAction::DeleteMessage(MessageId::from("local-a")),
        );
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('2')))
            .await;
        assert!(app.state.pop_up.is_none());
        assert_eq!(app.state.focus, Focus::Chat);
        assert_eq!(
            app.state
                .chat_state
                .open_chat
                .as_ref()
                .unwrap()
                .history
                .len(),
            2
        );

        // Esc also discards it.
        app.state.create_question(
            "delete?",
            ConfirmAction::DeleteMessage(MessageId::from("local-a")),
        );
        app.handle_popup_key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(app.state.pop_up.is_none());
        assert_eq!(
            app.state
                .chat_state
                .open_chat
                .as_ref()
                .unwrap()
                .history
                .len(),
            2
        );

        // Yes (1) executes the captured action.
        app.state.create_question(
            "delete?",
            ConfirmAction::DeleteMessage(MessageId::from("local-a")),
        );
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;
        assert!(app.state.pop_up.is_none());
        let history = &app.state.chat_state.open_chat.as_ref().unwrap().history;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].message_id, MessageId::from("local-b"));
    }

    #[tokio::test]
    async fn delete_question_uses_the_captured_message_after_selection_changes() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.message_list_state.select(Some(0));

        app.state.create_question(
            "delete?",
            ConfirmAction::DeleteMessage(MessageId::from("local-a")),
        );

        // Move the selection to the other message while the prompt is open.
        app.state.chat_state.message_list_state.select(Some(1));

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        // The originally captured message is deleted, not the selected one.
        let history = &app.state.chat_state.open_chat.as_ref().unwrap().history;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].message_id, MessageId::from("local-b"));
    }

    #[tokio::test]
    async fn send_media_question_is_not_confused_with_the_selected_message() {
        let (mut app, _keep_alive, _ui_rx) = app_with_open_telegram_chat().await;
        app.state.chat_state.open_chat.as_mut().unwrap().history = vec![
            outgoing_message("local-a", "first"),
            outgoing_message("local-b", "second"),
        ];
        app.state.chat_state.message_list_state.select(Some(0));

        app.state.create_question(
            "Do you want to send clipboard-image.png?",
            ConfirmAction::SendMedia {
                chat: ChatId::Telegram(101),
                outgoing: pasted_media(),
                fallback_text: None,
            },
        );

        // Focus/selection churn must not retarget a captured send.
        app.state.chat_state.message_list_state.select(Some(1));

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        // Confirming a send never deletes the selected message: both originals
        // survive and the new media message is appended.
        assert!(app.state.pop_up.is_none());
        let history = &app.state.chat_state.open_chat.as_ref().unwrap().history;
        assert_eq!(history.len(), 3);
        assert!(
            history
                .iter()
                .any(|message| message.message_id == MessageId::from("local-a"))
        );
        assert!(
            history
                .iter()
                .any(|message| message.message_id == MessageId::from("local-b"))
        );
    }

    #[tokio::test]
    async fn confirming_pasted_media_sends_it_and_keeps_the_write_draft() {
        let (mut app, _keep_alive, mut ui_rx) = app_with_open_telegram_chat().await;
        app.state.write.insert_str("unrelated draft");

        app.state.create_question(
            "Do you want to send clipboard-image.png?",
            ConfirmAction::SendMedia {
                chat: ChatId::Telegram(101),
                outgoing: pasted_media(),
                fallback_text: None,
            },
        );

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        // The upload is a background task: an optimistic bubble is appended
        // immediately and the Write draft is untouched.
        assert!(
            app.state.pop_up.is_none(),
            "unexpected popup: {:?}",
            app.state.pop_up.as_ref().map(|popup| &popup.popup_type)
        );
        assert_eq!(app.state.write.lines().join("\n"), "unrelated draft");

        {
            let history = &app.state.chat_state.open_chat.as_ref().unwrap().history;
            assert_eq!(history.len(), 1);
            assert!(history[0].pending, "the bubble must start as pending");
            assert!(
                history[0].message_id.0.starts_with("local-upload-"),
                "got {}",
                history[0].message_id
            );
        }

        // Deliver the task result the way the event loop does.
        let event = tokio::time::timeout(Duration::from_secs(2), ui_rx.recv())
            .await
            .expect("upload task should finish")
            .expect("ui channel stays open");
        apply_media_send(&mut app, event);

        assert_eq!(app.state.write.lines().join("\n"), "unrelated draft");

        let history = &app.state.chat_state.open_chat.as_ref().unwrap().history;
        assert_eq!(history.len(), 1);
        let sent = &history[0];
        assert!(!sent.pending);
        assert!(sent.from_me);
        let media = sent.media.as_ref().expect("media echo");
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(media.file_name.as_deref(), Some("clipboard-image.png"));
        assert_eq!(media.caption, None);
    }

    #[tokio::test]
    async fn cancelling_a_pending_upload_removes_its_bubble_and_aborts_the_task() {
        let (mut app, _keep_alive, mut ui_rx) = app_with_open_telegram_chat().await;

        app.state.create_question(
            "Do you want to send clipboard-image.png?",
            ConfirmAction::SendMedia {
                chat: ChatId::Telegram(101),
                outgoing: pasted_media(),
                fallback_text: None,
            },
        );
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        let local_id = {
            let history = &app.state.chat_state.open_chat.as_ref().unwrap().history;
            assert_eq!(history.len(), 1);
            assert!(history[0].pending);
            history[0].message_id.clone()
        };
        assert!(app.uploads.contains_key(&local_id));

        // Select the pending message: it opens the plain Message popup offering
        // the cancel action.
        app.state.focus = Focus::Chat;
        app.state.chat_state.message_list_state.select(Some(0));
        let select = app.state.keymap.select;
        app.handle_main_key(select).await;

        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Message(msg)) => {
                assert!(msg.pending);
                assert_eq!(msg.msg_actions, vec![MessageAction::Delete]);
            }
            _ => panic!("a pending upload must open the Message popup"),
        }

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        assert!(app.state.pop_up.is_none());
        assert!(app.uploads.is_empty(), "cancel aborts the upload task");
        assert!(app.state.chat_state.find_message(&local_id).is_none());
        assert!(
            app.state.failed_uploads.is_empty(),
            "a cancelled upload has nothing to retry"
        );

        // The aborted task must not report a result afterwards.
        tokio::task::yield_now().await;
        assert!(
            ui_rx.try_recv().is_err(),
            "an aborted upload must stay silent"
        );
    }

    #[tokio::test]
    async fn declining_a_path_text_paste_restores_it_and_esc_discards_it() {
        let (mut app, _keep_alive, _ui_rx) = app_with_open_telegram_chat().await;
        app.state.write.insert_str("draft ");

        let path_question = || ConfirmAction::SendMedia {
            chat: ChatId::Telegram(101),
            outgoing: pasted_media(),
            fallback_text: Some("/tmp/photo.png".into()),
        };

        // No puts the original text back and never sends.
        app.state.create_question("send?", path_question());
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('2')))
            .await;
        assert!(app.state.pop_up.is_none());
        assert_eq!(app.state.write.lines().join("\n"), "draft /tmp/photo.png");
        assert!(
            app.state
                .chat_state
                .open_chat
                .as_ref()
                .unwrap()
                .history
                .is_empty()
        );

        // Esc discards without inserting and never sends.
        app.state.create_question("send?", path_question());
        app.handle_popup_key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(app.state.pop_up.is_none());
        assert_eq!(app.state.write.lines().join("\n"), "draft /tmp/photo.png");
        assert!(
            app.state
                .chat_state
                .open_chat
                .as_ref()
                .unwrap()
                .history
                .is_empty()
        );
    }

    #[tokio::test]
    async fn declining_clipboard_media_does_not_insert_or_send() {
        let (mut app, _keep_alive, _ui_rx) = app_with_open_telegram_chat().await;
        app.state.write.insert_str("draft");

        app.state.create_question(
            "Do you want to send clipboard-image.png?",
            ConfirmAction::SendMedia {
                chat: ChatId::Telegram(101),
                outgoing: pasted_media(),
                fallback_text: None,
            },
        );
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('2')))
            .await;

        assert!(app.state.pop_up.is_none());
        assert_eq!(app.state.write.lines().join("\n"), "draft");
        assert!(
            app.state
                .chat_state
                .open_chat
                .as_ref()
                .unwrap()
                .history
                .is_empty()
        );
    }

    #[tokio::test]
    async fn confirming_media_for_a_chat_that_is_no_longer_open_aborts() {
        let (mut app, _keep_alive, _ui_rx) = app_with_open_telegram_chat().await;

        app.state.create_question(
            "Do you want to send clipboard-image.png?",
            ConfirmAction::SendMedia {
                chat: ChatId::Telegram(101),
                outgoing: pasted_media(),
                fallback_text: None,
            },
        );

        // The chat changed while the question was on screen.
        app.state.chat_state.open_chat.as_mut().unwrap().chat.id = ChatId::Telegram(202);

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        assert!(matches!(
            app.state.pop_up.as_ref().map(|popup| &popup.popup_type),
            Some(PopupKind::Error(_))
        ));
        assert!(
            app.state
                .chat_state
                .open_chat
                .as_ref()
                .unwrap()
                .history
                .is_empty()
        );
    }

    #[tokio::test]
    async fn popup_open_action_uses_each_popup_kind_message_not_chat_selection() {
        let mut chat = telegram_chat();
        chat.id = ChatId::Telegram(103);
        let mut selected = open_flow_message(
            "selected-msg",
            "selected https://example.com/selected",
            Some(MessageMedia {
                kind: MediaKind::Image,
                caption: None,
                file_name: Some("selected.png".into()),
            }),
        );
        selected.msg_actions = available_message_actions(&selected);

        for kind in ["message", "image", "audio", "video"] {
            let mut app = test_app().await;
            app.state.chat_state.open_chat = Some(OpenChat {
                chat: chat.clone(),
                history: vec![selected.clone()],
                has_more_history: false,
            });
            app.state.chat_state.message_list_state.select(Some(0));

            let mut target = match kind {
                "message" => open_flow_message("message-popup", "https://example.com/popup", None),
                "image" => open_flow_message(
                    "image-popup",
                    "",
                    Some(MessageMedia {
                        kind: MediaKind::Image,
                        caption: None,
                        file_name: Some("popup.png".into()),
                    }),
                ),
                "audio" => open_flow_message(
                    "audio-popup",
                    "",
                    Some(MessageMedia {
                        kind: MediaKind::Audio {
                            duration_secs: Some(2),
                            is_voice: true,
                            waveform: None,
                        },
                        caption: None,
                        file_name: Some("voice.ogg".into()),
                    }),
                ),
                "video" => open_flow_message(
                    "video-popup",
                    "",
                    Some(MessageMedia {
                        kind: MediaKind::Video,
                        caption: None,
                        file_name: Some("clip.mp4".into()),
                    }),
                ),
                _ => unreachable!(),
            };
            target.msg_actions = available_message_actions(&target);
            assert_eq!(
                target.msg_actions.get(2),
                Some(&MessageAction::Open),
                "{kind} popup must expose Open as action 3"
            );

            let popup = match kind {
                "message" => PopupKind::Message(target.clone()),
                "image" => PopupKind::Image(ImagePopup {
                    msg: target.clone(),
                    view: ImageWidgetState::new(app.tx.clone()),
                }),
                "audio" => PopupKind::Audio(AudioPopup {
                    msg: target.clone(),
                    playback: None,
                    error_note: None,
                }),
                "video" => PopupKind::Video(VideoPopup {
                    msg: target.clone(),
                    view: VideoWidgetState::new(
                        Arc::new(Mutex::new(None)),
                        ratatui_image::picker::Picker::halfblocks(),
                        app.tx.clone(),
                        Arc::new(AtomicBool::new(false)),
                    ),
                    playback: None,
                    audio: None,
                    error_note: None,
                }),
                _ => unreachable!(),
            };
            app.state.create_popup(popup);

            app.handle_popup_key(KeyEvent::from(KeyCode::Char('3')))
                .await;

            match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
                Some(PopupKind::Question { prompt, action }) => match kind {
                    "message" => {
                        assert_eq!(prompt, "Do you want to open 'https://example.com/popup'?");
                        assert!(matches!(
                            action,
                            ConfirmAction::OpenTarget(target)
                                if target == "https://example.com/popup"
                        ));
                    }
                    "image" => {
                        assert_eq!(prompt, "Do you want to open 'popup.png'?");
                        assert!(matches!(
                            action,
                            ConfirmAction::OpenMedia { message_id, .. }
                                if *message_id == MessageId::from("image-popup")
                        ));
                    }
                    "audio" => {
                        assert_eq!(prompt, "Do you want to open 'voice.ogg'?");
                        assert!(matches!(
                            action,
                            ConfirmAction::OpenMedia { message_id, .. }
                                if *message_id == MessageId::from("audio-popup")
                        ));
                    }
                    "video" => {
                        assert_eq!(prompt, "Do you want to open 'clip.mp4'?");
                        assert!(matches!(
                            action,
                            ConfirmAction::OpenMedia { message_id, .. }
                                if *message_id == MessageId::from("video-popup")
                        ));
                    }
                    _ => unreachable!(),
                },
                other => panic!(
                    "expected the {kind} popup Open action to ask for confirmation, got {other:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn audio_popup_digit_routes_to_message_action() {
        let mut app = test_app().await;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![audio_demo_message()],
            has_more_history: false,
        });
        app.state.create_popup(PopupKind::Audio(AudioPopup {
            msg: audio_demo_message(),
            playback: None,
            error_note: None,
        }));

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        // Digit 1 = Reply: the popup is dismissed and the write box enters
        // reply mode for the audio message.
        assert!(app.state.pop_up.is_none());
        assert_eq!(app.state.focus, Focus::Write);
        let reply = app
            .state
            .chat_state
            .pending_reply
            .as_ref()
            .expect("reply should be armed");
        assert_eq!(reply.message_id, MessageId::from("audio-1"));
    }

    #[tokio::test]
    async fn dismissing_audio_popup_is_clean() {
        let mut app = test_app().await;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![audio_demo_message()],
            has_more_history: false,
        });
        app.state.create_popup(PopupKind::Audio(AudioPopup {
            msg: audio_demo_message(),
            playback: None,
            error_note: None,
        }));

        assert!(
            app.state
                .pop_up
                .as_ref()
                .is_some_and(|p| matches!(p.popup_type, PopupKind::Audio(_)))
        );

        // Esc dismissal closes the popup and leaves no session behind.
        app.handle_popup_key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(app.state.pop_up.is_none());
        assert!(app.state.playback.is_none());
    }

    #[tokio::test]
    async fn opening_audio_does_not_autoplay() {
        let config = Config::default();
        let keymap = config.keys.parse().unwrap();
        let mock = Box::new(MockMessenger::new("Telegram"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            config,
            keymap,
            vec![MessengerKind::Stub(Provider::Telegram, mock)],
            false,
            ratatui_image::picker::Picker::halfblocks(),
            tx,
        )
        .await;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![audio_demo_message()],
            has_more_history: false,
        });
        app.state.create_popup(PopupKind::Audio(AudioPopup {
            msg: audio_demo_message(),
            playback: None,
            error_note: None,
        }));

        // Mirrors `open_audio_popup`: the same-source session is seeded so the
        // worker's reports are accepted (see `apply_playback_state` guard).
        let seeded_source = PlayKey {
            chat: audio_chat().id,
            message_id: MessageId::from("audio-1"),
            track: PlayTrack::Media,
        };
        app.state.playback = Some(PlaybackState {
            source: seeded_source,
            status: PlayState::Loading,
            position: 0.0,
            duration: 0.0,
            updated_at: Instant::now(),
        });

        // Feeding the downloaded bytes must load the session only; playback
        // starts on the first space press, never on open.
        app.apply_audio_media(
            ChatId::Myself,
            MessageId::from("audio-1"),
            Ok(Some(TONE_WAV.to_vec())),
        )
        .await;

        let mut saw_loading = false;
        loop {
            match rx.recv().await.unwrap() {
                UiEvent::PlaybackState(state) => {
                    app.state.apply_playback_state(state.clone());
                    if state.status == PlayState::Loading {
                        saw_loading = true;
                        continue;
                    }
                    assert_eq!(
                        state.status,
                        PlayState::Paused,
                        "load must leave media paused, not playing"
                    );
                    break;
                }
                _ => continue,
            }
        }
        assert!(saw_loading);

        let playback = app.state.playback.as_ref().unwrap();
        assert_eq!(playback.status, PlayState::Paused);
        assert!(playback.position.abs() < 0.001, "must sit at the start");
        assert!((playback.duration - 1.0).abs() < 0.05);
    }

    fn video_demo_message() -> Message {
        let mut msg = audio_demo_message();
        msg.message_id = MessageId::from("video-1");
        msg.media = Some(MessageMedia {
            kind: MediaKind::Video,
            caption: Some("clip".into()),
            file_name: Some("clip.mp4".into()),
        });
        msg
    }

    fn video_popup() -> PopupKind {
        PopupKind::Video(VideoPopup {
            msg: video_demo_message(),
            view: VideoWidgetState::new(
                Arc::new(Mutex::new(None)),
                ratatui_image::picker::Picker::halfblocks(),
                tokio::sync::mpsc::unbounded_channel().0,
                Arc::new(AtomicBool::new(false)),
            ),
            playback: None,
            audio: None,
            error_note: None,
        })
    }

    #[test]
    fn video_redraw_wake_coalesces_wakes_until_the_event_loop_rearms() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let pending = AtomicBool::new(false);

        // A burst of decoded frames while the renderer is too slow to keep up:
        // only the first wake is worth taking.
        for _ in 0..100 {
            video_redraw_wake(&tx, &pending);
        }
        assert_eq!(rx.len(), 1, "a burst of wakes must coalesce to one pending");

        // The event loop receives the wake and re-arms the latch for the next
        // frame the renderer is about to draw.
        assert!(matches!(rx.blocking_recv(), Some(UiEvent::Redraw)));
        pending.store(false, Ordering::SeqCst);

        for _ in 0..100 {
            video_redraw_wake(&tx, &pending);
        }
        assert_eq!(rx.len(), 1, "each re-armed burst still yields one wake");
    }

    /// The `Loading` snapshot `open_video_popup` seeds; worker reports are only
    /// accepted for a session with this source.
    fn seed_video_session(app: &mut App) -> PlayKey {
        let source = PlayKey {
            chat: ChatId::Myself,
            message_id: MessageId::from("video-1"),
            track: PlayTrack::VideoFrames,
        };
        app.state.video = Some(PlaybackState {
            source: source.clone(),
            status: PlayState::Loading,
            position: 0.0,
            duration: 0.0,
            updated_at: Instant::now(),
        });
        source
    }

    #[tokio::test]
    async fn video_transport_controls_reach_both_players() {
        let mut app = test_app().await;
        let (video, audio) = install_recording_video_players(&mut app);
        app.state.create_popup(video_popup());
        let source = seed_video_session(&mut app);
        app.state.video.as_mut().unwrap().status = PlayState::Paused;
        app.state.video_audio = Some(PlaybackState {
            source: PlayKey {
                track: PlayTrack::VideoAudio,
                ..source
            },
            status: PlayState::Paused,
            position: 0.0,
            duration: 10.0,
            updated_at: Instant::now(),
        });

        let space = KeyEvent::from(KeyCode::Char(' '));
        app.handle_popup_key(space).await;
        wait_for_call(&video, "play").await;
        wait_for_call(&audio, "play").await;

        // A video report says it is now playing; the next space is a pause and
        // must reach the audio session as well.
        app.state.video.as_mut().unwrap().status = PlayState::Playing;
        app.state.video_audio.as_mut().unwrap().status = PlayState::Playing;
        app.handle_popup_key(space).await;
        wait_for_call(&video, "pause").await;
        wait_for_call(&audio, "pause").await;
    }

    #[tokio::test]
    async fn replaying_a_finished_video_restarts_both_sessions_at_zero() {
        let mut app = test_app().await;
        let (video, audio) = install_recording_video_players(&mut app);
        app.state.create_popup(video_popup());
        let source = seed_video_session(&mut app);
        let state = |track, status| PlaybackState {
            source: PlayKey {
                track,
                ..source.clone()
            },
            status,
            position: 10.0,
            duration: 10.0,
            updated_at: Instant::now(),
        };
        app.state.video = Some(state(PlayTrack::VideoFrames, PlayState::Stopped));
        app.state.video_audio = Some(state(PlayTrack::VideoAudio, PlayState::Paused));

        app.handle_popup_key(KeyEvent::from(KeyCode::Char(' ')))
            .await;
        wait_for_call(&video, "play").await;
        wait_for_call(&audio, "play").await;

        assert_eq!(last_seek(&video), 0.0);
        assert_eq!(last_seek(&audio), 0.0);
        let calls: Vec<_> = video
            .lock()
            .unwrap()
            .calls
            .iter()
            .map(|(call, _)| *call)
            .collect();
        assert_eq!(calls, ["pause", "seek", "play"]);
    }

    #[tokio::test]
    async fn video_seek_uses_one_absolute_target_and_resumes_only_if_playing() {
        let mut app = test_app().await;
        let (video, audio) = install_recording_video_players(&mut app);
        app.state.create_popup(video_popup());
        let source = seed_video_session(&mut app);
        let state = |track, status| PlaybackState {
            source: PlayKey {
                track,
                ..source.clone()
            },
            status,
            position: 3.0,
            duration: 10.0,
            updated_at: Instant::now(),
        };
        app.state.video = Some(state(PlayTrack::VideoFrames, PlayState::Paused));
        app.state.video_audio = Some(state(PlayTrack::VideoAudio, PlayState::Paused));

        let seek_forward = KeyEvent::from(KeyCode::Char('>'));
        app.handle_popup_key(seek_forward).await;
        wait_for_call(&video, "seek").await;
        wait_for_call(&audio, "seek").await;

        let video_target = last_seek(&video);
        assert!(
            (video_target - 8.0).abs() < 1e-6,
            "the seek target must be 3s + 5s, got {video_target}"
        );
        assert_eq!(
            video_target,
            last_seek(&audio),
            "both sessions must receive the same absolute target"
        );
        assert!(
            !video
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(call, _)| *call == "play")
                && !audio
                    .lock()
                    .unwrap()
                    .calls
                    .iter()
                    .any(|(call, _)| *call == "play"),
            "a paused seek must not start playback"
        );

        // A seek made while playing pauses both, seeks both to the same
        // absolute target, then resumes both.
        video.lock().unwrap().calls.clear();
        audio.lock().unwrap().calls.clear();
        app.state.video = Some(state(PlayTrack::VideoFrames, PlayState::Playing));
        app.state.video_audio = Some(state(PlayTrack::VideoAudio, PlayState::Playing));
        app.handle_popup_key(seek_forward).await;
        wait_for_call(&video, "play").await;
        wait_for_call(&audio, "play").await;

        let video_target = last_seek(&video);
        assert_eq!(
            video_target,
            last_seek(&audio),
            "resumed sessions must land on the same target"
        );
        assert!(
            (video_target - 8.0).abs() < 0.5,
            "the playing seek target drifted: {video_target}"
        );
        let calls: Vec<_> = video
            .lock()
            .unwrap()
            .calls
            .iter()
            .map(|(call, _)| *call)
            .collect();
        assert_eq!(calls, ["pause", "seek", "play"]);
    }

    #[tokio::test]
    async fn video_frame_end_pauses_audio_but_audio_failure_does_not_stop_frames() {
        let mut app = test_app().await;
        let (video, audio) = install_recording_video_players(&mut app);
        app.state.create_popup(video_popup());
        let source = seed_video_session(&mut app);
        let audio_source = PlayKey {
            track: PlayTrack::VideoAudio,
            ..source.clone()
        };
        let state = |source: PlayKey, status| PlaybackState {
            source,
            status,
            position: 1.0,
            duration: 10.0,
            updated_at: Instant::now(),
        };
        app.state.video = Some(state(source.clone(), PlayState::Paused));
        app.state.video_audio = Some(state(audio_source.clone(), PlayState::Paused));

        // Audio-only failure: the visible frame session is untouched.
        app.handle_playback_state(state(audio_source.clone(), PlayState::Error));
        assert!(
            video.lock().unwrap().calls.is_empty(),
            "an audio failure must not stop the video frames"
        );
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Paused);

        // A silent container reports `Unavailable`; that is also non-fatal for
        // the visible frame session.
        app.handle_playback_state(state(audio_source.clone(), PlayState::Unavailable));
        assert!(
            video.lock().unwrap().calls.is_empty(),
            "a missing audio track must not stop the video frames"
        );
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Paused);

        // Frame failure: both the visible error and the audio stop are applied.
        app.handle_playback_state(state(source.clone(), PlayState::Error));
        wait_for_call(&audio, "stop").await;
        assert!(
            !video
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(call, _)| *call == "stop"),
            "the failed video session must not be stopped again"
        );
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Error);

        // Video EOF after playback silences audio without destroying the
        // loaded session, so a replay can start both again from zero.
        audio.lock().unwrap().calls.clear();
        app.state.video = Some(state(source.clone(), PlayState::Playing));
        app.handle_playback_state(state(source.clone(), PlayState::Stopped));
        wait_for_call(&audio, "pause").await;
        assert!(
            !audio
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(call, _)| *call == "stop"),
            "EOF must pause, not destroy, the audio session"
        );

        // The `Stopped` report from `open_video_popup`'s reset arrives while
        // the new session is still loading; it must not touch the new audio.
        audio.lock().unwrap().calls.clear();
        app.state.video = Some(state(source.clone(), PlayState::Loading));
        app.handle_playback_state(state(source, PlayState::Stopped));
        assert!(
            audio.lock().unwrap().calls.is_empty(),
            "a reset report during loading must not touch the new audio session"
        );
    }

    #[tokio::test]
    async fn reopening_a_different_video_starts_without_the_previous_sessions() {
        let config = Config::default();
        let keymap = config.keys.parse().unwrap();
        let mock = MockMessenger::new("Telegram");
        let mut app = App::new(
            config,
            keymap,
            vec![MessengerKind::Mock(Provider::Telegram, mock)],
            false,
            ratatui_image::picker::Picker::halfblocks(),
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await;
        let (video, audio) = install_recording_video_players(&mut app);

        let mut first = video_demo_message();
        first.chat_id = ChatId::Telegram(103);
        first.message_id = MessageId::from("video-1");
        app.open_video_popup(first);
        let first_source = app.state.video.as_ref().unwrap().source.clone();
        app.state.video_audio = Some(PlaybackState {
            source: PlayKey {
                track: PlayTrack::VideoAudio,
                ..first_source.clone()
            },
            status: PlayState::Playing,
            position: 4.0,
            duration: 10.0,
            updated_at: Instant::now(),
        });
        video.lock().unwrap().calls.clear();
        audio.lock().unwrap().calls.clear();

        let mut second = video_demo_message();
        second.chat_id = ChatId::Telegram(103);
        second.message_id = MessageId::from("video-2");
        app.open_video_popup(second);

        wait_for_call(&video, "stop").await;
        wait_for_call(&audio, "stop").await;
        assert!(
            app.state.video_audio.is_none(),
            "the previous video's audio session must not survive reopening"
        );
        let current = app.state.video.as_ref().expect("new video seeded");
        assert_eq!(current.source.message_id, MessageId::from("video-2"));
        assert_eq!(current.source.track, PlayTrack::VideoFrames);
        assert_eq!(current.status, PlayState::Loading);

        // A late report from the previous video cannot touch the new session.
        app.handle_playback_state(PlaybackState {
            source: first_source,
            status: PlayState::Playing,
            position: 9.0,
            duration: 10.0,
            updated_at: Instant::now(),
        });
        let current = app.state.video.as_ref().unwrap();
        assert_eq!(current.source.message_id, MessageId::from("video-2"));
        assert_eq!(current.status, PlayState::Loading);
    }

    /// Drain player reports, applying each to `app` and stopping once `done`
    /// accepts the latest one. Every wait is bounded: a report that never
    /// arrives must fail the test rather than hang the suite.
    async fn wait_for_playback(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<UiEvent>,
        mut done: impl FnMut(&PlaybackState) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut latest: Option<PlaybackState> = None;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(event)) = tokio::time::timeout(remaining, rx.recv()).await else {
                panic!(
                    "timed out waiting for a player report; last was {:?}",
                    latest.as_ref().map(|s| s.status)
                );
            };

            let UiEvent::PlaybackState(state) = event else {
                continue;
            };
            app.state.apply_playback_state(state.clone());
            if done(&state) {
                return;
            }
            latest = Some(state);
        }
    }

    fn sample_video_bytes() -> Option<Vec<u8>> {
        use std::process::{Command, Stdio};

        let probe = Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !probe {
            return None;
        }

        let clip = tempfile::Builder::new()
            .prefix("senders-video-test-")
            .suffix(".mp4")
            .tempfile()
            .expect("scratch file for the generated clip");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=25:duration=1",
                "-pix_fmt",
                "yuv420p",
                "-y",
                "-f",
                "mp4",
            ])
            .arg(clip.path())
            .status()
            .expect("ffmpeg generates the test clip");
        assert!(status.success(), "ffmpeg failed to build the test clip");

        Some(std::fs::read(clip.path()).expect("generated clip is readable"))
    }
    #[tokio::test]
    async fn sticker_gif_and_video_note_kinds_reuse_the_right_popup() {
        for (kind, wants_video) in [
            (MediaKind::Image, false),
            (MediaKind::Sticker, false),
            (MediaKind::Video, true),
            (MediaKind::Gif, true),
            (MediaKind::AnimatedSticker, true),
            (MediaKind::VideoNote, true),
        ] {
            let config = Config::default();
            let keymap = config.keys.parse().unwrap();
            let mock = MockMessenger::new("Telegram");
            let mut app = App::new(
                config,
                keymap,
                vec![MessengerKind::Mock(Provider::Telegram, mock.clone())],
                false,
                ratatui_image::picker::Picker::halfblocks(),
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await;

            let mut msg = video_demo_message();
            msg.media = Some(MessageMedia {
                kind: kind.clone(),
                caption: None,
                file_name: None,
            });
            msg.chat_id = ChatId::Telegram(103);
            app.state.chat_state.open_chat = Some(OpenChat {
                chat: audio_chat(),
                history: vec![msg],
                has_more_history: false,
            });
            app.state.chat_state.message_list_state.select(Some(0));
            app.state.focus = Focus::Chat;

            let select = app.state.keymap.select;
            app.handle_main_key(select).await;

            let popup = &app
                .state
                .pop_up
                .as_ref()
                .unwrap_or_else(|| panic!("{kind:?} must open a popup"))
                .popup_type;
            if wants_video {
                assert!(
                    matches!(popup, PopupKind::Video(_)),
                    "{kind:?} must use the video pipeline"
                );
            } else {
                assert!(
                    matches!(popup, PopupKind::Image(_)),
                    "{kind:?} must use the image pipeline"
                );
            }
        }
    }

    #[tokio::test]
    async fn selecting_a_video_message_opens_a_video_popup_and_fetches() {
        // `open_video_popup` clones the messenger to move the fetch into a
        // task, and `MessengerKind::Stub` panics on `clone`, so this one test
        // uses the cloneable `Mock` variant rather than the `Stub` that
        // `test_app` installs.
        let config = Config::default();
        let keymap = config.keys.parse().unwrap();
        let mock = MockMessenger::new("Telegram");
        let mut app = App::new(
            config,
            keymap,
            vec![MessengerKind::Mock(Provider::Telegram, mock.clone())],
            false,
            ratatui_image::picker::Picker::halfblocks(),
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await;

        // A real provider chat: `open_video_popup` resolves the messenger from
        // `msg.chat` and bails out when there is none (as for `ChatId::Myself`).
        let mut msg = video_demo_message();
        msg.chat_id = ChatId::Telegram(103);
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![msg],
            has_more_history: false,
        });
        app.state.chat_state.message_list_state.select(Some(0));
        app.state.focus = Focus::Chat;

        let select = app.state.keymap.select;
        app.handle_main_key(select).await;

        let Some(PopupKind::Video(video)) = app.state.pop_up.as_ref().map(|p| &p.popup_type) else {
            panic!("selecting a video must open a Video popup");
        };
        assert_eq!(video.msg.message_id, MessageId::from("video-1"));
        assert!(video.error_note.is_none());

        // The session is seeded as Loading so early worker reports route to it.
        let session = app.state.video.as_ref().expect("video session seeded");
        assert_eq!(session.status, PlayState::Loading);
        assert_eq!(session.source.message_id, MessageId::from("video-1"));
        assert_eq!(session.source.chat, ChatId::Telegram(103));
    }

    #[tokio::test]
    async fn video_media_fetch_failure_leaves_a_note_and_an_error_status() {
        let mut app = test_app().await;
        app.state.create_popup(video_popup());
        seed_video_session(&mut app);

        // The mock has no video fixture, so the backgrounded fetch yields
        // `Ok(None)` — the "provider has no bytes yet" path.
        app.apply_video_media(ChatId::Myself, MessageId::from("video-1"), Ok(None))
            .await;

        let Some(PopupKind::Video(video)) = app.state.pop_up.as_ref().map(|p| &p.popup_type) else {
            panic!("popup must still be open");
        };
        let note = video
            .error_note
            .as_deref()
            .expect("a failed fetch must explain itself");
        assert!(!note.is_empty(), "error note must not be empty");

        let session = app.state.video.as_ref().expect("video session kept");
        assert_eq!(session.status, PlayState::Error);
    }

    #[tokio::test]
    async fn video_media_result_for_another_message_is_ignored() {
        let mut app = test_app().await;
        app.state.create_popup(video_popup());
        seed_video_session(&mut app);

        app.apply_video_media(
            ChatId::Myself,
            MessageId::from("some-other-message"),
            Ok(None),
        )
        .await;

        let Some(PopupKind::Video(video)) = app.state.pop_up.as_ref().map(|p| &p.popup_type) else {
            panic!("popup must still be open");
        };
        assert!(
            video.error_note.is_none(),
            "a report for a different message must not touch this popup"
        );
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Loading);
    }

    #[tokio::test]
    async fn dismissing_video_popup_is_clean() {
        let mut app = test_app().await;
        let (video, audio) = install_recording_video_players(&mut app);
        app.state.create_popup(video_popup());
        seed_video_session(&mut app);

        app.handle_popup_key(KeyEvent::from(KeyCode::Esc)).await;

        wait_for_call(&video, "stop").await;
        wait_for_call(&audio, "stop").await;
        assert!(app.state.pop_up.is_none());
        assert!(
            app.state.video.is_none(),
            "the video session must not survive dismissal"
        );
        assert!(
            app.state.video_audio.is_none(),
            "the video-audio session must not survive dismissal"
        );
    }

    #[tokio::test]
    async fn shutdown_stops_both_video_players() {
        let mut app = test_app().await;
        let (video, audio) = install_recording_video_players(&mut app);

        app.shutdown().await;

        wait_for_call(&video, "stop").await;
        wait_for_call(&audio, "stop").await;
    }

    #[tokio::test]
    async fn a_frame_failure_explains_itself_without_a_download_error() {
        let mut app = test_app().await;
        app.state.create_popup(video_popup());
        let source = seed_video_session(&mut app);
        let audio_source = PlayKey {
            track: PlayTrack::VideoAudio,
            ..source.clone()
        };
        let state = |source: PlayKey, status| PlaybackState {
            source,
            status,
            position: 1.0,
            duration: 10.0,
            updated_at: Instant::now(),
        };
        app.state.video = Some(state(source.clone(), PlayState::Playing));
        app.state.video_audio = Some(state(audio_source.clone(), PlayState::Paused));

        // An audio-only failure must not invent a video error note.
        app.handle_playback_state(state(audio_source, PlayState::Error));
        let Some(PopupKind::Video(video)) = app.state.pop_up.as_ref().map(|p| &p.popup_type) else {
            panic!("popup must still be open");
        };
        assert!(
            video.error_note.is_none(),
            "an audio failure must stay non-fatal for the frame session"
        );

        // A visible frame failure carries no text through the player protocol,
        // so the popup must point at the log instead of staying on "Loading".
        app.handle_playback_state(state(source, PlayState::Error));
        let Some(PopupKind::Video(video)) = app.state.pop_up.as_ref().map(|p| &p.popup_type) else {
            panic!("popup must still be open");
        };
        let note = video
            .error_note
            .as_deref()
            .expect("a frame failure must explain itself");
        assert!(note.contains("video playback failed"), "note was {note}");
        assert!(note.contains("sender.log"), "note was {note}");
    }

    #[tokio::test]
    async fn video_popup_digit_routes_to_message_action() {
        let mut app = test_app().await;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![video_demo_message()],
            has_more_history: false,
        });
        app.state.create_popup(video_popup());

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        assert!(app.state.pop_up.is_none());
        assert_eq!(app.state.focus, Focus::Write);
        let reply = app
            .state
            .chat_state
            .pending_reply
            .as_ref()
            .expect("reply should be armed");
        assert_eq!(reply.message_id, MessageId::from("video-1"));
    }

    #[tokio::test]
    async fn opening_a_video_does_not_autoplay_and_the_first_space_plays() {
        let Some(bytes) = sample_video_bytes() else {
            eprintln!("skipping: ffmpeg is not installed");
            return;
        };

        let config = Config::default();
        let keymap = config.keys.parse().unwrap();
        let mock = Box::new(MockMessenger::new("Telegram"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            config,
            keymap,
            vec![MessengerKind::Stub(Provider::Telegram, mock)],
            false,
            ratatui_image::picker::Picker::halfblocks(),
            tx,
        )
        .await;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![video_demo_message()],
            has_more_history: false,
        });
        app.state.create_popup(video_popup());
        let source = seed_video_session(&mut app);

        // Feeding the downloaded bytes must load the session only. Playback
        // starts on the first space press, never on open — loading merely
        // leaves one decoded frame on screen.
        app.apply_video_media(ChatId::Myself, MessageId::from("video-1"), Ok(Some(bytes)))
            .await;

        let mut saw_loading = false;
        wait_for_playback(&mut app, &mut rx, |state| {
            if state.source != source {
                return false;
            }
            if state.status == PlayState::Loading {
                saw_loading = true;
                return false;
            }
            assert_eq!(
                state.source, source,
                "a video report must carry the session's source"
            );
            assert_eq!(
                state.status,
                PlayState::Paused,
                "load must leave the video paused, not playing"
            );
            true
        })
        .await;
        assert!(saw_loading);
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Paused);

        // Loading must publish a poster frame while still paused: the frame is
        // on screen *before* the user presses space, not as a side effect of
        // pressing it. Without this the popup sits on "Loading video…" until
        // playback has already started.
        let frame_before_play = app.video_frames.try_lock().is_ok_and(|slot| slot.is_some());
        assert!(
            frame_before_play,
            "load must leave a decoded frame in the slot while paused"
        );

        // The first space press is what starts playback.
        let space = KeyEvent::from(KeyCode::Char(' '));
        assert_eq!(
            app.state.media_controls(&space, &app.state.keymap),
            Some(MediaAction::PlayPause),
            "space must be bound on a video popup"
        );
        app.handle_popup_key(space).await;

        wait_for_playback(&mut app, &mut rx, |state| {
            state.source == source && state.status == PlayState::Playing
        })
        .await;
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Playing);

        // The clip is a second long, so the engine reaches EOF on its own and
        // stops; that must not be mistaken for a failure. This clip has no
        // audio track, so video-audio reports are ignored here.
        wait_for_playback(&mut app, &mut rx, |state| {
            if state.source != source {
                return false;
            }
            if state.status == PlayState::Playing {
                return false;
            }
            assert_ne!(
                state.status,
                PlayState::Error,
                "a 1s clip must play to EOF, not error"
            );
            true
        })
        .await;

        // Replay: the space bar after EOF seeks the frame session back to zero
        // and starts it again instead of doing nothing.
        app.handle_popup_key(KeyEvent::from(KeyCode::Char(' ')))
            .await;
        wait_for_playback(&mut app, &mut rx, |state| {
            state.source == source && state.status == PlayState::Playing
        })
        .await;
        assert_eq!(app.state.video.as_ref().unwrap().status, PlayState::Playing);

        // Dismissal closes the popup and drops both session snapshots.
        app.handle_popup_key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(app.state.pop_up.is_none());
        assert!(app.state.video.is_none());
        assert!(app.state.video_audio.is_none());
    }

    /// Hardware-free mic for push-to-talk dispatch tests; always yields an
    /// empty take so finishing it is a silent drop.
    #[derive(Default)]
    struct FakeMic {
        pcm: Vec<f32>,
    }

    impl crate::audio::MicCapture for FakeMic {
        fn duration(&self) -> std::time::Duration {
            std::time::Duration::from_secs_f64(
                self.pcm.len() as f64 / f64::from(crate::audio::CAPTURE_RATE),
            )
        }
        fn rms(&self) -> f32 {
            0.0
        }
        fn sample_rate(&self) -> u32 {
            crate::audio::CAPTURE_RATE
        }
        fn finish(&mut self) -> Vec<f32> {
            std::mem::take(&mut self.pcm)
        }
    }

    #[tokio::test]
    async fn push_to_talk_ignores_auto_repeat_and_finishes_on_release() {
        let mut app = test_app().await;
        app.state.focus = Focus::Chat;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: Vec::new(),
            has_more_history: false,
        });

        // Simulate a take right after its start press (fresh mic, empty PCM).
        app.state.recording = Some(crate::tui::state::AudioRecording::new(Box::new(
            FakeMic::default(),
        )));
        app.state.record_key_pressed(Instant::now());

        // An auto-repeat press lands milliseconds later: it must not send.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
            .await;
        assert!(
            app.state.recording_active(),
            "in-hold auto-repeat must not finish the take"
        );

        // A key-up finishes and encodes the take.
        app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
        .await;
        assert!(!app.state.recording_active(), "Release must send the take");
    }

    #[tokio::test]
    async fn lock_key_state_is_ignored_for_binding_matching() {
        let mut app = test_app().await;

        // kitty tags non-text keys with the active lock bits (e.g. NUM_LOCK
        // with Num Lock on); the parsed keymap is state-less, so the Esc
        // binding must match anyway. Dismissing from the write box cycles to
        // the chat pane.
        app.state.focus = Focus::Write;
        app.handle_key(KeyEvent::new_with_kind_and_state(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
            KeyEventState::NUM_LOCK,
        ))
        .await;
        assert_eq!(
            app.state.focus,
            Focus::Chat,
            "Num Lock state must not block the Esc dismiss"
        );
    }

    #[tokio::test]
    async fn lock_key_state_does_not_block_popup_dismissal() {
        let mut app = test_app().await;
        app.state.create_popup(PopupKind::Error("test".into()));
        assert!(app.state.pop_up.is_some());

        app.handle_key(KeyEvent::new_with_kind_and_state(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
            KeyEventState::NUM_LOCK,
        ))
        .await;
        assert!(
            app.state.pop_up.is_none(),
            "Num Lock state must not block popup Esc dismissal"
        );
    }

    #[tokio::test]
    async fn single_copy_key_only_arms_the_sequence() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.message_list_state.select(Some(0));

        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;

        assert_eq!(app.key_sequence.len(), 1, "the first y arms the prefix");
        assert!(app.state.pop_up.is_none(), "a lone y must not copy");
    }

    #[tokio::test]
    async fn double_copy_key_copies_the_selected_message() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.message_list_state.select(Some(0));

        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;
        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;

        assert!(
            app.key_sequence.is_empty(),
            "a completed sequence must clear the prefix"
        );
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Info(text)) => assert_eq!(text, "Copied 'first' to clipboard!"),
            // Headless runs expose no clipboard provider; the error popup still
            // proves the copy action ran.
            Some(PopupKind::Error(_)) => {}
            other => panic!("expected copy feedback, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_mismatching_key_aborts_the_sequence_and_runs_normally() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.message_list_state.select(Some(0));

        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;
        app.handle_key(KeyEvent::from(KeyCode::Char('j'))).await;

        assert!(
            app.key_sequence.is_empty(),
            "a mismatch must clear the prefix"
        );
        assert_eq!(
            app.state.chat_state.message_list_state.selected(),
            Some(1),
            "j must still scroll after aborting the sequence"
        );
        assert!(app.state.pop_up.is_none(), "no copy may run");
    }

    #[tokio::test]
    async fn esc_dismisses_an_armed_sequence() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.message_list_state.select(Some(0));

        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;
        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;

        assert!(app.key_sequence.is_empty(), "Esc must dismiss the prefix");
        assert_eq!(
            app.state.focus,
            Focus::Chat,
            "Esc only dismisses the prefix, it must not also cycle focus"
        );
        assert!(app.state.pop_up.is_none(), "no copy may run");
    }

    #[tokio::test]
    async fn copying_a_styled_message_writes_only_plain_text() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.open_chat.as_mut().unwrap().history[0].text =
            crate::backend::Text::from_markup("*bold* and _italic_ and ~gone~");
        app.state.chat_state.message_list_state.select(Some(0));

        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;
        app.handle_key(KeyEvent::from(KeyCode::Char('y'))).await;

        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Info(text)) => {
                assert_eq!(text, "Copied 'bold and italic and gone' to clipboard!");
                let mut clipboard =
                    arboard::Clipboard::new().expect("clipboard provider already worked");
                assert_eq!(
                    clipboard.get_text().expect("read copied message"),
                    "bold and italic and gone"
                );
            }
            // Headless runs expose no clipboard provider; the error popup still
            // proves the copy path ran without leaking markup.
            Some(PopupKind::Error(_)) => {}
            other => panic!("expected copy feedback, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn key_release_does_not_disarm_the_sequence() {
        let mut app = app_with_outgoing_messages().await;
        app.state.chat_state.message_list_state.select(Some(0));

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await;
        app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
        .await;

        assert_eq!(
            app.key_sequence.len(),
            1,
            "the release of the first y must not disarm the prefix"
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await;
        assert!(
            app.state.pop_up.is_some(),
            "the next press must complete the sequence"
        );
    }

    #[tokio::test]
    async fn record_key_over_message_popup_starts_a_voice_reply() {
        let mut app = test_app().await;
        app.state.chat_state.open_chat = Some(OpenChat {
            chat: audio_chat(),
            history: vec![audio_demo_message()],
            has_more_history: false,
        });
        let msg = audio_demo_message();
        app.state.create_popup(PopupKind::Message(msg.clone()));

        app.handle_key(KeyEvent::from(KeyCode::Char('a'))).await;

        let reply = app
            .state
            .chat_state
            .pending_reply
            .as_ref()
            .expect("the voice reply must be armed");
        assert_eq!(reply.message_id, msg.message_id);

        // The message popup is dismissed when the voice reply starts. Opening
        // a real mic may fail in a headless run and surface an error popup
        // instead; either way the popup can never linger as the message one.
        assert!(
            !matches!(
                app.state.pop_up.as_ref().map(|p| &p.popup_type),
                Some(PopupKind::Message(_) | PopupKind::Audio(_))
            ),
            "the message popup must be dismissed when a voice reply starts"
        );
    }

    #[tokio::test]
    async fn record_key_over_popup_without_message_is_inert() {
        let mut app = test_app().await;
        app.state.create_popup(PopupKind::Error("nope".into()));

        app.handle_key(KeyEvent::from(KeyCode::Char('a'))).await;

        assert!(app.state.pop_up.is_some(), "non-message popup stays open");
        assert!(
            app.state.chat_state.pending_reply.is_none(),
            "no reply target without a message popup"
        );
    }

    #[tokio::test]
    async fn o_confirms_downloads_and_opens_media_before_caption_or_link() {
        let media = MessageMedia {
            kind: MediaKind::Image,
            caption: Some("caption https://example.com/caption".into()),
            file_name: Some("sunset.png".into()),
        };
        let msg = open_flow_message("tg-5", "message text https://example.com/text", Some(media));
        let (mut app, dir, opened, _keep_alive, mut rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Question { prompt, action }) => {
                assert_eq!(
                    prompt, "Do you want to open 'sunset.png'?",
                    "media must win over caption/link/text and use the sanitized file name"
                );
                assert!(matches!(
                    action,
                    ConfirmAction::OpenMedia { chat, message_id, .. }
                        if *chat == ChatId::Telegram(103)
                            && *message_id == MessageId::from("tg-5")
                ));
            }
            other => panic!("expected open-media confirmation, got {other:?}"),
        }

        // Cancel first: nothing may be downloaded or opened.
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('2')))
            .await;
        assert!(app.state.pop_up.is_none());
        assert!(!dir.path().join("downloads").exists());
        assert!(opened.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());

        // Confirm: the download runs through the captured action and reports
        // inline progress until its result arrives.
        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;
        assert!(app.state.pop_up.is_none());
        assert!(
            app.state
                .loading
                .as_ref()
                .is_some_and(|loading| loading.area == LoadingArea::Inline
                    && loading.context == "Downloading sunset.png..."),
            "confirming media must claim the inline loading indicator"
        );

        let expected = dir.path().join("downloads").join("sunset.png");
        let event = recv_ui(&mut rx).await;
        let (path, result) = match event {
            UiEvent::MediaDownloaded { path, result } => (path, result),
            _ => panic!("expected a media download result"),
        };
        assert_eq!(path, expected);
        match &result {
            Ok(true) => {}
            Ok(false) => panic!("mock image should download, got no media"),
            Err(error) => panic!("mock image download failed: {error}"),
        }
        let bytes = std::fs::read(&path).expect("downloaded media should exist on disk");
        assert_eq!(bytes.get(..4), Some(&b"\x89PNG"[..]));

        app.apply_media_downloaded(path.clone(), result);
        assert!(
            app.state.loading.is_none(),
            "download completion must release inline loading"
        );
        assert!(app.state.pop_up.is_none(), "opening success is silent");

        let event = recv_ui(&mut rx).await;
        match event {
            UiEvent::OpenFinished { target, result } => {
                assert_eq!(target, path);
                assert!(result.is_ok());
                app.apply_open_finished(target, result);
            }
            _ => panic!("expected an open result"),
        }
        assert_eq!(*opened.lock().unwrap(), vec![path]);
        assert!(app.state.pop_up.is_none());
    }

    #[tokio::test]
    async fn link_label_prompt_and_opener_use_the_text_link_url() {
        let url = "https://example.com/full-target";
        let text = Text::from_spans_and_links(
            "see docs",
            [],
            [crate::backend::TextLink {
                start: 4,
                end: 8,
                url: url.into(),
            }],
        );
        let msg = open_flow_message("msg-link", text, None);
        let (mut app, _dir, opened, _keep_alive, mut rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Question { prompt, action }) => {
                assert_eq!(prompt, &format!("Do you want to open '{url}'?"));
                assert!(matches!(
                    action,
                    ConfirmAction::OpenTarget(target) if target == url
                ));
            }
            other => panic!("expected open-target confirmation, got {other:?}"),
        }

        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;
        assert!(app.state.pop_up.is_none());
        assert!(app.state.loading.is_none(), "links do not need a download");

        let event = recv_ui(&mut rx).await;
        match event {
            UiEvent::OpenFinished { target, result } => {
                assert_eq!(target, PathBuf::from(url));
                assert!(result.is_ok());
                app.apply_open_finished(target, result);
            }
            _ => panic!("expected an open result"),
        }
        assert_eq!(*opened.lock().unwrap(), vec![PathBuf::from(url)]);
        assert!(app.state.pop_up.is_none(), "opening success is silent");
    }

    #[tokio::test]
    async fn auto_detected_plain_url_opens_the_link_target_not_the_plain_sentence() {
        let msg = open_flow_message("msg-url", "see https://example.com/docs.", None);
        let (mut app, _dir, _opened, _keep_alive, _rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;

        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Question { prompt, action }) => {
                assert_eq!(prompt, "Do you want to open 'https://example.com/docs'?");
                assert!(matches!(
                    action,
                    ConfirmAction::OpenTarget(target) if target == "https://example.com/docs"
                ));
            }
            other => panic!("expected open-target confirmation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_text_fallback_trims_whitespace_before_opening() {
        let msg = open_flow_message("msg-plain", "  /tmp/report.txt \n", None);
        let (mut app, _dir, opened, _keep_alive, _rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Question { prompt, action }) => {
                assert_eq!(prompt, "Do you want to open '/tmp/report.txt'?");
                assert!(matches!(
                    action,
                    ConfirmAction::OpenTarget(target) if target == "/tmp/report.txt"
                ));
            }
            other => panic!("expected open-target confirmation, got {other:?}"),
        }

        app.handle_popup_key(KeyEvent::from(KeyCode::Esc)).await;
        assert!(app.state.pop_up.is_none());
        assert!(opened.lock().unwrap().is_empty(), "Esc must not open");
    }

    #[tokio::test]
    async fn message_with_nothing_openable_shows_a_verbose_error() {
        let msg = open_flow_message("msg-empty", " \n\t ", None);
        let (mut app, _dir, opened, _keep_alive, _rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;

        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Error(error)) => {
                assert!(error.contains("Nothing to open"), "got {error}");
                assert!(error.contains("msg-empty"), "got {error}");
                assert!(error.contains("Alice"), "got {error}");
            }
            other => panic!("expected an error popup, got {other:?}"),
        }
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_media_confirmation_does_not_download_or_open() {
        let media = MessageMedia {
            kind: MediaKind::Image,
            caption: None,
            file_name: Some("sunset.png".into()),
        };
        let msg = open_flow_message("tg-5", "", Some(media));
        let (mut app, dir, opened, _keep_alive, mut rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('2')))
            .await;

        assert!(app.state.pop_up.is_none());
        assert!(app.state.loading.is_none());
        assert!(opened.lock().unwrap().is_empty());
        assert!(
            !dir.path().join("downloads").exists(),
            "declining must not create the download directory"
        );
        assert!(rx.try_recv().is_err(), "declining must not spawn a task");
    }

    #[tokio::test]
    async fn missing_media_download_result_shows_an_error_and_clears_loading() {
        // The mock's video message has no fixture bytes, so download_media
        // reports Ok(false).
        let media = MessageMedia {
            kind: MediaKind::Video,
            caption: None,
            file_name: Some("clip.mp4".into()),
        };
        let msg = open_flow_message("tg-7", "", Some(media));
        let (mut app, dir, opened, _keep_alive, mut rx) = app_for_open_flow(msg).await;

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;
        assert!(
            app.state
                .loading
                .as_ref()
                .is_some_and(|loading| loading.area == LoadingArea::Inline)
        );

        let event = recv_ui(&mut rx).await;
        let (path, result) = match event {
            UiEvent::MediaDownloaded { path, result } => (path, result),
            _ => panic!("expected a media download result"),
        };
        assert!(matches!(result, Ok(false)));
        assert_eq!(path, dir.path().join("downloads").join("clip.mp4"));
        assert!(!path.exists());

        app.apply_media_downloaded(path.clone(), result);
        assert!(app.state.loading.is_none());
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Error(error)) => {
                assert!(error.contains("no downloadable media"), "got {error}");
                assert!(error.contains("clip.mp4"), "got {error}");
            }
            other => panic!("expected an error popup, got {other:?}"),
        }
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn media_download_backend_error_is_shown_verbosely_and_clears_loading() {
        let msg = open_flow_message("tg-5", "", None);
        let (mut app, dir, opened, _keep_alive, _rx) = app_for_open_flow(msg).await;
        let path = dir.path().join("downloads").join("sunset.png");

        app.state
            .start_loading(LoadingArea::Inline, "Downloading sunset.png...");
        app.apply_media_downloaded(
            path.clone(),
            Err(BackendError::Other("network offline".into())),
        );

        assert!(app.state.loading.is_none());
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Error(error)) => {
                assert!(error.contains("Failed to download media"), "got {error}");
                assert!(error.contains("sunset.png"), "got {error}");
                assert!(error.contains("network offline"), "got {error}");
            }
            other => panic!("expected an error popup, got {other:?}"),
        }
        assert!(opened.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn media_download_directory_failure_does_not_start_a_download() {
        let media = MessageMedia {
            kind: MediaKind::Image,
            caption: None,
            file_name: Some("sunset.png".into()),
        };
        let msg = open_flow_message("tg-5", "", Some(media));
        let (mut app, dir, opened, _keep_alive, mut rx) = app_for_open_flow(msg).await;
        let blocked = dir.path().join("downloads");
        std::fs::write(&blocked, b"not a directory").unwrap();

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;

        assert!(app.state.loading.is_none());
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Error(error)) => {
                assert!(
                    error.contains("Failed to create download directory"),
                    "got {error}"
                );
                assert!(error.contains("downloads"), "got {error}");
            }
            other => panic!("expected an error popup, got {other:?}"),
        }
        assert!(opened.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn opener_failure_shows_a_verbose_error_popup() {
        let msg = open_flow_message("msg-open", "openme", None);
        let (mut app, _dir, _old_opened, _keep_alive, mut rx) = app_for_open_flow(msg).await;
        let attempted = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&attempted);
        app.open_target = Arc::new(move |target: &Path| -> std::io::Result<()> {
            recorded.lock().unwrap().push(target.to_path_buf());
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no handler for test target",
            ))
        });

        app.handle_key(KeyEvent::from(KeyCode::Char('o'))).await;
        app.handle_popup_key(KeyEvent::from(KeyCode::Char('1')))
            .await;
        assert!(app.state.pop_up.is_none());

        let event = recv_ui(&mut rx).await;
        match event {
            UiEvent::OpenFinished { target, result } => {
                assert_eq!(target, PathBuf::from("openme"));
                assert!(result.is_err());
                app.apply_open_finished(target, result);
            }
            _ => panic!("expected an open result"),
        }
        assert_eq!(*attempted.lock().unwrap(), vec![PathBuf::from("openme")]);
        match app.state.pop_up.as_ref().map(|p| &p.popup_type) {
            Some(PopupKind::Error(error)) => {
                assert_eq!(error, "Failed to open 'openme': no handler for test target");
            }
            other => panic!("expected an error popup, got {other:?}"),
        }
        assert!(app.state.loading.is_none());
    }
}
