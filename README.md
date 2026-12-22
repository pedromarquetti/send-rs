# Welcome to Sender!

<!--toc:start-->

- [Welcome to Sender!](#welcome-to-sender)
  - [System requirements](#system-requirements)
    - [Requirements for **audio recording**](#requirements-for-audio-recording)
      - [Linux](#linux)
      - [macOS](#macos)
      - [Windows](#windows)
    - [Requirements for **video playback**](#requirements-for-video-playback)
    - [Requirements for OS Notifications](#requirements-for-os-notifications)
      - [Linux](#linux-1)
      - [macOS — the presenting application is identified by the **bundle](#macos-the-presenting-application-is-identified-by-the-bundle)
      - [Windows](#windows-1)
  - [Installation](#installation)
    - [Crates.io](#cratesio)
    - [Releases](#releases)
  - [Features](#features)
  - [Configuration](#configuration)
    - [Example `config.toml`:](#example-configtoml)
      - [Top-level options](#top-level-options)
      - [Notifications](#notifications)
      - [Providers](#providers)
    - [Telegram Setup](#telegram-setup)
    - [WhatsApp Setup](#whatsapp-setup)
      - [Session and cache files](#session-and-cache-files)
      - [Manual cold-start smoke test](#manual-cold-start-smoke-test)
  - [Controls / Key Bindings](#controls-key-bindings)
    - [Text formatting](#text-formatting)
  - [Limitations](#limitations)
    - [Sending pasted media](#sending-pasted-media)
    - [Video playback](#video-playback)
    - [Telegram (grammers / Telegram protocol)](#telegram-grammers-telegram-protocol)
    - [WhatsApp (whatsapp-rust / WhatsApp Web protocol)](#whatsapp-whatsapp-rust-whatsapp-web-protocol)
  - [Development](#development)
  - [Built with](#built-with)
  - [Demo](#demo)
  - [Known bugs/TODO list](#known-bugstodo-list)
  - [Inspirations](#inspirations)

<!--toc:end-->

Sender is an TUI app for interacting with Whatsapp AND telegram (maybe more in
the future?) in one TUI app!

> [!CAUTION]
> This is an unofficial client! Your account might be banned by the service
> provider! Use at your own risk

## System requirements

Building needs only the Rust toolchain plus the system audio libraries used for
**recording**. Audio playback needs no extra Rust libraries — opus-pure decodes
Opus in pure Rust. Video playback uses external FFmpeg, described below.

### Requirements for **audio recording**

#### Linux

1. ALSA dev libraries

- Package names: `alsa-lib` (Arch/Manjaro), `libasound2-dev` (Debian/Ubuntu),
  `alsa-lib-devel` (Fedora/RHEL).

2. `pkg-config` (cpal uses ALSA for input).

#### macOS

- Xcode Command Line Tools — CoreAudio is linked automatically.

#### Windows

None — WASAPI is linked automatically.

At runtime, a working microphone/input device is required to use voice-note
recording.

### Requirements for **video playback**

Video is decoded by external FFmpeg tools; no decoder is linked into the binary.

- Both `ffmpeg` and `ffprobe` must be available on `PATH` at runtime.
- Install the complete FFmpeg package: `ffmpeg` on Arch, Debian/Ubuntu and
  Fedora, `brew install ffmpeg` on macOS, or an official Windows build that
  contains both executables.
- `ffprobe` reads duration, display rotation, coded geometry and whether an
  audio stream exists. `ffmpeg` decodes the frames and the container's first
  audio stream.
- If either executable is missing, opening a video shows a playback error note
  in the popup's bottom border and writes the diagnostic to `sender.log`. The
  rest of the app — audio popups, voice notes, images and notifications — keeps
  working.

### Requirements for OS Notifications

The **OS notification** goes through each platform's own mechanism, and on every
platform something outside `senders` has to be there to present it:

#### Linux

A D-Bus **session bus** plus a notification daemon that owns
`org.freedesktop.Notifications` (GNOME, KDE Plasma...). Sendrs uses
[notify-rust](https://docs.rs/crate/notify-rust/latest) as a notification sender
crate, check their docs for details. With no session bus, it fails immediately,
and `senders` logs it in `sender.log` and carries on. Sound cues are unaffected.

#### macOS — the presenting application is identified by the **bundle

identifier of the running process**, so `senders` has to be shipped inside an
`.app` bundle to be identified correctly. `appname("sender")` is ignored on
macOS, and an unbundled binary has no bundle identifier, so the notification
backend falls back to `com.apple.Finder` and a banner is attributed to the wrong
application. Sound cues are unaffected.

#### Windows

Toasts are attributed to an **AppUserModelID**. `senders` sets none, so the
notification backend falls back to PowerShell's ID: the toast still appears, but
grouped under and attributed to PowerShell. A real AUMID means registering a
Start-menu shortcut, which is an install-time step rather than something the app
can do for itself.

## Installation

### Crates.io

This project is available in crates.io, run `cargo install send-rs --locked` to
install the latest version

### Releases

The latest pre-built release can be found
[here](https://github.com/pedromarquetti/send-rs/releases/latest)! Choose your
platform to download the executable.

## Features

- [x] _**One-Executable-app**_ - no co dependencies, one binary to rule them
      all.
- [x] Configurable
- [x] Draft / Myself conversation - using wp/tg integrated self chat
- [x] **Formatted text** - Telegram entities and WhatsApp inline markup are
      rendered in the chat view, popups, replies, and media captions, and
      preserved across sends, edits, retries, and cache round-trips
- [x] **Voice Call** - Implement Voice call for whatsapp
- [x] Help menu Popup to show keymaps
- [x] crates.io build - Make the binary available in `cargo install`
- [ ] View contact/group info
- [ ] Delete chat
- [x] Open media, links/URLs, and text in the default OS program (after confirming; media downloads first)
- [x] Descriptive error handling
- [x] WhatsApp integration - Core WhatsApp integration
- [x] Message actions (reply, edit, delete) for whatsapp
- [x] Copy messages' text to clipboard
- [x] Telegram integration
- [x] Message actions (reply, edit, delete) for telegram
- [x] **Telegram** - Support for endless chat scroll.
- [x] **WhatsApp** - Support for endless chat scroll.
- [x] Image rendering
- [x] Audio playback
- [x] Video playback - frames and the first audio stream are decoded through
      FFmpeg
- [x] Send images / video / files - paste a copied file path or an image with
      `ctrl+v (default)`, confirm, and the upload runs in the background with a
      pending message you can cancel or retry
- [x] Send audio
- [x] Support for notifications
- [x] Ordered chat list - All chats, ordered by pinned/most recent.
- [ ] Dedicated chatlist for each provider
- [x] Chat List/Message search.
- [ ] Chat rename

## Configuration

The app reads and writes `config.toml` in your OS config directory:
`~/.config/senders/` on Linux (`$XDG_CONFIG_HOME`),
`~/Library/Application Support/senders/` on macOS, `%APPDATA%\senders\` on
Windows.

On first boot the app opens the settings screen (`s` in normal mode) so you can
enable Telegram and/or WhatsApp.

### Example `config.toml`:

```toml
max_write_lines = 5
chat_poll_interval_secs = 10
sync_update_state_secs = 60
chat_list_sync_secs = 10

[keys]
search_text = "/"
scroll_up = "k"
scroll_down = "j"
select = "enter"
pane_prev = "shift+tab"
pane_next = "tab"
dismiss = "esc"
quit = "ctrl+c"
open_settings = "s"
open = "o"
focus_write = "i"
scroll_to_top = "g"
scroll_to_bottom = "G"
send = "enter"
newline = "shift+enter"
retry_connection = "r"
record_voice = "a"
play_pause = "space"
seek_back = "<"
seek_forward = ">"
paste_media = "ctrl+v"
copy = "yy"
help = "?"
change = "cc"
delete = "dd"

[providers.telegram]
enabled = true
api_id = 12345678
api_hash = "your_api_hash_here"

[providers]
whatsapp = false

[notifications]
os = true
sound = true
debounce_ms = 1500

[notifications.sounds]
telegram = "/home/you/sounds/tg.wav"
# A blank value mutes that messenger only, and deleting the key does the same.
whatsapp = ""
```

> [!NOTE]
> Key values are written as `key` or `modifier+key` (`ctrl+c`, `alt+enter`,
> `shift+tab`, `pgup`, `f1`, ...). Omitted keys fall back to the defaults above.

#### Top-level options

| Key                       | Default | Description                                                                                                                                                                                                                                                                                                                                      |
| ------------------------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `max_write_lines`         | `5`     | How many text lines the Write box can grow to. The input wraps long lines and scrolls once it exceeds that.                                                                                                                                                                                                                                      |
| `chat_poll_interval_secs` | `10`    | Fallback interval (in seconds) for reconciling messages in the **currently open** chat (any provider) when push updates are unavailable. Lower values feel more responsive but use more resources.                                                                                                                                               |
| `sync_update_state_secs`  | `120`   | Telegram-only. How often (in seconds) the Telegram client persists its internal update-state (pts/qts/seq) to the session file. This does **not** call any Telegram API — it only saves local state so that `catch_up` on restart is faster. I recommend setting a high value, because it does consume Disk IO                                   |
| `chat_list_sync_secs`     | `10`    | How often (in seconds) the TUI fetches the full chat list from the enabled providers (Telegram and WhatsApp) to detect **unread-count changes across all chats**. This is the mechanism that updates unread indicators on chats you are not currently viewing. Increase this if you notice high CPU usage; decrease it for snappier unread dots. |

#### Notifications

New messages in chats you are **not** currently viewing or if the app is not on
focus can raise a sound cue and/or your OS's own notification. Both are off by
default, and every key is optional — a config file without a `[notifications]`
table stays silent.

| Key                         | Default | Description                                                                                                                                                                                                                                  |
| --------------------------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `notifications.os`          | `false` | Global on/off switch for the **OS** notification (D-Bus toast / banner). Off means no desktop notification is ever requested, on any platform.                                                                                               |
| `notifications.sound`       | `false` | Global on/off switch for the **sound cue**. The two switches are independent, so you can run sound-only (no session bus needed) or notifications-only.                                                                                       |
| `notifications.debounce_ms` | `1500`  | How long one messenger coalesces a burst of new messages into a single notification. A group that drops 20 messages at once produces one sound _and_ one desktop notification. Use `0` to notify on **every** message.                       |
| `notifications.sounds`      | `{}`    | Per-messenger sound file, keyed by messenger name (`telegram`, `whatsapp`). **A messenger with no entry plays no sound** — this is how you silence one messenger only. A blank value (`""`) counts as no sound, same as leaving the key out. |

> [!NOTE]
> A cue never interrupts audio: while a voice note is loaded — **including while
> it is only paused, not playing** — or playing, a cue is **dropped, not
> queued**, and the voice note keeps its position and stays replayable. A cue
> dropped this way is not played afterwards, so a busy audio session costs you
> notifications rather than playback. There is no per-chat mute and no per-chat
> sound yet.

> [!NOTE]
> Sound files go through the same decoder as the audio popup, so any format that
> plays in the popup plays here too (`wav`, `mp3`, `flac`, `m4a`, `ogg`;
> Opus-in-Ogg is decoded natively). Paths may be absolute or relative to the
> directory you run `senders` from. A path that cannot be read is reported in
> `sender.log` at startup and that messenger is then silent — it is not retried
> per message.

#### Providers

Telegram credentials are stored under `[providers.telegram]`. You can toggle
`enabled` from the settings screen, but `api_id` / `api_hash` must be set in the
config file first (see [Telegram Setup](#telegram-setup)).

### Telegram Setup

You need to get API credentials from my.telegram.org:

1. Go to https://my.telegram.org
2. Log in with your Telegram phone number (you'll get a confirmation code)
3. Go to "API development tools"
4. Fill in the form (App title, Short name, etc. — can be anything)
5. You'll receive an App api_id (number) and App api_hash (string)

Add them to your `config.toml`:

```toml
[providers.telegram]
enabled = true # This can also be enabled in-app
api_id = 12345678
api_hash = "your_api_hash_here"
```

On first launch the app will prompt you for your Telegram phone number and a
verification code. After a successful login the session is stored locally so you
won't need to log in again.

### WhatsApp Setup

WhatsApp has no credentials — pairing happens through a QR code:

1. Turn WhatsApp on in the settings screen (inside the app: **Settings > enable
   WhatsApp**), or set `whatsapp = true` in the config file:

   ```toml
   [providers]
   whatsapp = true
   ```

2. A QR code appears in the login screen. On your phone open **WhatsApp >
   Settings > Linked devices > Link a device** and scan it.

3. Once linked, the session is stored under `wa.db` in the same directory as the
   config file, so the next launch is already paired (no QR needed).

#### Session and cache files

All state lives in the config directory (see [Configuration](#configuration)):

- `wa.db` (with its `-wal` / `-shm` companions) — the WhatsApp session: your
  linked-device keys.
- `wp_cache.json` — the WhatsApp account cache: chat list, message history, push
  names and media references.
- `chats.json` — the chat-list rows shared by both providers.
- `tg_session.sqlite` — the Telegram session.

WhatsApp's `wa.db` and `wp_cache.json` (like `config.toml` and `chats.json`) are
written owner-only (`0600`) and repaired to that mode whenever they are opened;
`tg_session.sqlite` is created by SQLite under your process umask. Logs go to
`sender.log` in the OS data directory (`~/.local/share/sender/` on Linux). Treat
these files as secrets — they are never committed to the repository, and
credentials and session keys are never written to the log.

> [!NOTE]
> Closing Senders gracefully disconnects but **never logs your device out of
> WhatsApp** — your linked device stays active. To remove it, unlink it from the
> phone (WhatsApp > Linked devices) instead.

> [!NOTE]
> WhatsApp scroll-to-top (PageUp / `k` at the first message) requests older
> messages from your primary phone via an on-demand history sync. The phone must
> be online and reachable; if it ignores the request, Senders times out after 10
> seconds and keeps whatever is currently cached (scroll up again later to
> retry).

#### Manual cold-start smoke test

WhatsApp only starts its transport once the TUI has registered every backend
event receiver, and only when the provider is enabled; a disabled provider stays
dormant (no connection, no QR). To exercise the offline-recovery path:

1. Pair a dedicated account.
2. Close Senders.
3. Send messages from another account, including one group message with media.
4. Restart Senders with WhatsApp enabled.
5. Verify the messages are recovered exactly once — no duplicates — including
   the group message and its media.
6. Repeat the steps, interrupting the sync before it finishes, and verify
   recovery still completes on the next start.

## Controls / Key Bindings

| Keys        | Pane / Mode      | Action                                                                                                                                                                           |
| ----------- | ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `?`         | -                | Show help menu                                                                                                                                                                   |
| `j/k`       | -                | go up (k) or down (j)                                                                                                                                                            |
| `Enter`     | Chat list        | select chat                                                                                                                                                                      |
| `Tab`       | -                | Change pane focus (Chat list → Chat → Write)                                                                                                                                     |
| `Esc`       | -                | Remove focus from 'write message' or dismiss error/info dialog                                                                                                                   |
| `Ctrl+c`    | -                | Quit app                                                                                                                                                                         |
| `s`         | Normal mode      | open settings                                                                                                                                                                    |
| `i`         | Chat             | Focus on 'write message'                                                                                                                                                         |
| `yy`        | Chat             | Copy the selected message's text to the clipboard. The first `y` waits for the second; `Esc` cancels the sequence.                                                               |
| `o`         | Chat             | Open the selected message's media, first link, or text in the default OS program. Prompts with `1` to confirm or `2`/`Esc` to cancel; media is downloaded first. Popups also offer `Open` as a numbered action. |
| `cc`        | Chat             | Edit the selected message (or chat, in the future). First `c` waits for the second; `Esc` cancels the sequence.                                                                  |
| `dd`        | Chat             | Delete the selected message (or chat, in the future). The first `d` waits for the second; `Esc` cancels the sequence.                                                            |
| `PgUp/PgDn` | Chat             | Page up / down on chat history (fixed, not configurable)                                                                                                                         |
| `Enter`     | Write message    | Send message (configurable)                                                                                                                                                      |
| `Alt+Enter` | Write message    | Insert newline. `Shift+Enter` also works but only on terminals that report modifier keys on Enter (kitty, foot, WezTerm, Alacritty; not GNOME Terminal or a plain TTY).          |
| `Enter`     | Settings         | Select items (use j/k for scrolling)                                                                                                                                             |
| `R`         | Normal mode      | Force a reconnect when a provider is stuck in the "connection lost" state (e.g. after consecutive Telegram-stream failures)                                                      |
| `/`         | Chat / Chat List | Search for Messages in Chat or Chats in Chat List                                                                                                                                |
| `g`         | Chat / Chat List | Go to the top of the list                                                                                                                                                        |
| `a`         | Chat / Pop Up    | Press and hold to start audio recording -> release to send. Chat: send audio to chat. Select message: reply to message with audio                                                |
| `Ctrl+V`    | Write message    | Probe the clipboard for an image or one copied file and offer to send it (`1` send, `2` cancel); plain text pastes normally. Rebind `paste_media` if the terminal intercepts it. |
| `Space`     | Pop Up           | Play/pause media playback in Popup                                                                                                                                               |
| `<`         | Pop Up           | Seek back                                                                                                                                                                        |
| `>`         | Pop Up           | Seek forward                                                                                                                                                                     |

> All keys except `PgUp/PgDn` are configurable in the config file.

### Text formatting

Telegram formatting is converted from its message entities, and WhatsApp
messages and captions are parsed from WhatsApp's inline markup, into a shared
provider-neutral styled text value (read `./src/backend/text.rs`).

The Write box uses the same compact markup for both providers: `*bold*`,
`_italic_`, `~strikethrough~`, `` `code` ``, `` ```code block``` ``, and `>`
blockquote lines. Telegram sends that formatting as message entities, while
WhatsApp serializes it back to inline markup. Italic, underline, strikethrough,
and hyperlinks depend on the terminal's font and escape-sequence support;
formatting still works as plain text when a terminal cannot display it.

## Limitations

Only limitations imposed by the underlying libraries and their protocols —
things senders cannot implement regardless of effort. Features that the
libraries already support but senders has not wired up yet are not listed here.

### Sending pasted media

- Paste only with the Write box focused, and only one file at a time. The
  sibling paths work with `ctrl+shift+v` (the terminal's bracketed paste) and
  `ctrl+v` (the clipboard probe) alike; surrounding whitespace and a trailing
  line ending on a copied path are ignored.
- A pasted file has no caption; it is sent exactly as read. Images are sent as
  photos, everything else as a document.
- Many terminals intercept `ctrl+v` themselves. If nothing attaches, rebind
  `paste_media` to a key the terminal forwards.
- On Linux the clipboard is read through `arboard`'s X11/XWayland backend.
  Native Wayland sessions need the `wayland-data-control` feature, which is not
  enabled.
- The upload runs in the background: the message appears immediately as
  `… uploading`, and you can keep using the app. Selecting it and choosing
  Delete cancels the upload. Cancellation is best-effort: neither grammers nor
  whatsapp-rust exposes a cancel call, so the pending send future is dropped
  (the in-flight request is cancelled and the message is not submitted). A send
  that already reached the provider's `send_message` step may still be
  delivered.
- If the chat is reloaded while an upload is in flight, the optimistic message
  is replaced by provider history and can no longer be cancelled from the list;
  the upload still completes.
- A failed upload stays in the chat as `⚠ failed` with `[1] Retry [2] Delete`.
  Retrying is manual: there is no automatic retry. The retry payload lives in
  memory, so restarting the app drops it.
- Pasted media never triggers a notification; notifications only come from
  incoming provider messages.

### Video playback

- Video messages open in a two-column popup: the video/description pane stays on
  the left and the caption stays on the right.
- Container display rotation is honored. A portrait clip stored as landscape
  plus 90°/270° metadata is shown upright, without changing the popup split.
- The container's first audio stream (`0:a:0`) is decoded by the installed
  `ffmpeg`. A video with no audio track plays silently and shows a non-fatal
  `no audio track` note. If the installed build cannot decode the audio codec,
  or no audio output device is available, the frames keep playing and the popup
  reports `audio unavailable — video only`.
- Video and audio codec support depends on the installed FFmpeg build. Anything
  it cannot demux or decode is reported as a video playback error; FFmpeg's
  diagnostics go to `sender.log`.
- Media bytes come from the same on-demand provider fetch as other media. On
  WhatsApp, a video whose bytes have not arrived yet cannot play until the
  linked phone delivers them during a history sync.

### Telegram (grammers / Telegram protocol)

- **Chat list has no push updates.** The protocol delivers no update for a chat
  being added, removed, pinned or reordered; new chats appear only implicitly
  when they send a message. grammers' friendly update stream keeps these as raw,
  undocumented TL updates, so keeping the list in sync means re-listing dialogs
  (`iter_dialogs`), which senders does on a timer.
- **No account creation.** grammers' sign-in reports `SignUpRequired`: Telegram
  accounts can only be registered from official Telegram apps, never from a
  third-party client.
- **Rate limits and slow mode are server-enforced.** Flood-wait and slow-mode
  durations are fixed by Telegram; grammers only auto-sleeps short bounded
  flood-waits, so longer waits surface as errors the client can only wait out.

### WhatsApp (whatsapp-rust / WhatsApp Web protocol)

- **No server-side history for chats and groups.** Past messages arrive only as
  history-sync blobs uploaded by the linked phone; requesting older messages
  asks the phone and returns nothing while it is offline. Only newsletters are
  served history from the server.
- **Offline recovery is phone-dependent and bounded.** Messages that arrive
  while Senders is closed come back only when the linked phone is online and
  delivers its history/offline sync — there is no server-side replay. The
  automatic full sync requests at most the last 365 days of history, and an
  interrupted sync resumes on the next start. The
  [manual cold-start smoke test](#manual-cold-start-smoke-test) verifies this
  path end to end.
- **No server "list chats" API.** There is no endpoint that returns the chat
  list; it must be reconstructed locally from history-sync blobs and push
  events.
- **No account creation.** Pairing can only link an already-existing WhatsApp
  account (QR code, pair code or passkey).
- **Queued offline sending is not possible.** Outbound messages require a live
  WebSocket connection.

## Development

- **Testing:** `cargo test` is fully offline and deterministic: no credentials,
  no network, fake JIDs — the WhatsApp suite drives real provider events through
  the real dispatch (adapter → messenger → TUI boundary) and CI runs it
  unchanged. Anything that needs a real account — QR pairing, reconnect,
  cold-start recovery — is covered only by the
  [manual smoke test](#manual-cold-start-smoke-test) and must never run in CI:
  no credentials, QR captures, `wa.db` or `wp_cache.json` belong in the
  repository.
- **Dependency pinning:** `whatsapp-rust` is pinned to `0.8.0` in `Cargo.toml`.
  It builds with `default-features = false` + `sqlite-storage` (system
  `libsqlite3`); `sqlite-storage-bundled` must stay off — it is part of the
  crate's default features, and the bundled library would export a second set of
  `sqlite3` symbols next to grammers-session's `libsql-ffi` and break linking.
  CI rejects that feature combination explicitly.

## Built with

1. [grammers - Telegram/Rust integration](https://codeberg.org/Lonami/grammers)
1. [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust)
1. [ratatui](https://ratatui.rs/)

## Demo

<details>
  <summary>Screenshots of the app in Mock mode</summary>
<img width="50%" alt="Message Popup" src="https://github.com/user-attachments/assets/536c518c-0819-4969-bb8f-bfc293e27942" />
<img width="50%" alt="Replying to message" src="https://github.com/user-attachments/assets/7f4387c3-9fbd-4172-bd58-f34a49c9147a" />
<img width="50%" alt="Editing Message" src="https://github.com/user-attachments/assets/c59dcaa5-b2a8-4296-9e2a-d8bdcf947f12" />
<img width="50%"  alt="Recording Audio" src="https://github.com/user-attachments/assets/e1407344-cb0e-4365-a495-6646632d025d" />
<img width="50%"  alt="Playing recorded audio" src="https://github.com/user-attachments/assets/5a07d0c1-db52-4be9-9994-50ad31a0382d" />

</details>

## Known bugs/TODO list

> [!NOTE]
> Since this app is a TUI integration with WhatsApp/Telegram, to fix a todo,
> check our code first. Only check upstream (Grammers/whatsapp-rust) if our
> logic is correct.

- [x] **WhatsApp** - Phone-created groups are not getting the proper name, the
      name displayed in Senders is the name of the person who added/invited you.
      TODO: check wether this is our or upstream issue
- [ ] **WhatsApp** - Check group message mention/reply logic: iPhone users are
      reporting false positive notifications (they are getting notified if i
      reply to other user). This does not seem to affect Android users?

## Inspirations

- [tgt](https://github.com/federicobruzzone/tgt)
- [WhatsGo](https://github.com/WinterSunset95/WhatsGo)
- [waha-tui](https://github.com/muhammedaksam/waha-tui)
