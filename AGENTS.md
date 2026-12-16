# AGENTS.md

Sender is a ratatui TUI that unifies WhatsApp and Telegram in one interface. A
single binary (`senders`, Rust edition 2024, Tokio, async-trait) exposes both
providers behind one `Messenger` trait; the UI never touches provider-specific
types.

## Commands

- `cargo fmt --all -- --check` — formatting gate.
- `cargo test --locked --all-targets` — all tests are inline `#[cfg(test)]`
  modules; run fully offline. There are no integration/network tests. Must pass
  before finishing.
- `cargo clippy --locked --all-targets --all-features -- -D warnings` — required
  clippy gate (the exact command CI runs).
- `cargo publish --dry-run --locked` — publishability gate; packages the crate
  and builds it from the packaged sources (run from a clean tree, like CI).
- `cargo build --locked --release --bin send-rs` — release binary.
- `cargo run` — requires Telegram `api_id`/`api_hash`
  (`~/.config/senders/config.toml`) or it will skip Telegram. Logs append to
  `~/.local/share/sender/sender.log` (`tracing`, level controlled by
  `RUST_LOG`).

## Release / publishing

- `Cargo.toml` `[package] version` must match the release tag `vX.Y.Z`; after a
  version bump run `cargo check` so the root `send-rs` entry in `Cargo.lock`
  follows. `.githooks/pre-push` rejects a tag that disagrees with `Cargo.toml`.
- Pushing a `v*.*.*` tag runs `.github/workflows/release.yml`: CI (including the
  package dry-run), multi-OS release builds, `publish-crate` to crates.io via
  OIDC using the GitHub environment `release`, then the GitHub release. The
  publish steps are guarded at step level and skip when the version already
  exists; keep `release.yml` and the `release` environment name aligned with
  crates.io Trusted Publishing, and do not add a token secret for the OIDC path.
- crates.io builds the source locally on install. Keep the documented build
  prerequisites accurate when dependencies change: Linux
  `libasound2-dev`/`libsqlite3-dev`/`pkg-config`, macOS system SQLite/pkg-config
  when `libsqlite3-sys` needs it, Windows vcpkg `sqlite3:x64-windows-static`
  with `VCPKGRS_TRIPLET=x64-windows-static`; `ffmpeg`/`ffprobe` are runtime-only
  for video.
- Keep the `Cargo.toml` publish metadata and `exclude` list intact so
  development files (`.github/`, `.githooks/`, `AGENTS.md`, `*-plan.md`,
  `justfile`) stay out of the published crate.

## Concepts

- Messenger/Provider - The messaging service this apps integrates with
  (Telegram/WhatsApp)
- chat - The page/widget that displays the conversation itself
- chat list - The list of chats returned by the Messenger
- message - Messages from the providers: a group of messages are rendered in a
  chat

## Project layout

- `src/backend/mod.rs` — `Messenger` trait,
  `Chat`/`Message`/`BackendEvent`/`BackendError`, `MessageId`/`ChatId` (provider
  routing), the `MessengerKind` delegation enum/macro.
- `src/backend/text.rs` — provider-neutral styled `Text` (`TextStyle`,
  `TextSpan`, `TextLink`) and its serde (including legacy plain-string cache
  compatibility).
- `src/backend/markup.rs` — canonical markup parser/serializer shared by
  WhatsApp's wire format and the TUI compose/edit box.
- `src/backend/telegram.rs` — grammers implementation (reference backend).
- `src/backend/whatsapp/` — whatsapp-rust implementation: `messenger.rs`
  (lifecycle + `Messenger` impl), `events.rs`, `state.rs`, `ids.rs`,
  `convert.rs`, `sync.rs`, `transport.rs`, `media.rs`.
- `src/backend/mock.rs` — `MockMessenger` used by startup mode and tests.
- `src/config.rs` — keymap parsing, provider config, save/load.
- `src/main.rs` — logging, config load, provider construction.
- `src/notify.rs` — `Notice` (what a new message is reduced to: chat name, body,
  provider), the suppression rules (redelivery dedup, per-messenger cooldown)
  and the two sinks they dispatch to: cue bytes for the player, and `OsNotifier`
  for the desktop.
- `src/tui/mod.rs` — event loop, key dispatch, rendering.
- `src/tui/state.rs` — `AppState`: focus, selection, drafts, login flow, backend
  events.
- `src/tui/chat/mod.rs` — `ChatState`, `OpenChat { chat, history }`, per-chat
  scroll/drafts.
- `src/tui/chat/chat_list.rs` — Chat list (displayed at the side)
- `chat_widget.rs` — Chat view.

## Backend provider model (core invariants)

- Every provider implements `Messenger` (`#[async_trait]`). `MessengerKind`
  wraps the concrete types and delegates via the `delegate!` macro; add new
  trait methods to BOTH the macro list and every impl.
- Providers must be provider-neutral at the boundary: map all errors to
  `BackendError` (`From<grammers_client::InvocationError>` and
  `From<whatsapp_rust::ClientError>` exist), and emit `BackendEvent`s over a
  `broadcast` channel (`subscribe()`).
- `ChatId` routes to a provider via `to_provider()`; never pass a chat to the
  wrong backend. `MessageId` is an opaque string — Telegram code converts via
  `to_i32()`.
- `Chat` carries `last_message_ts` (recency) and `pinned`; the chat list is
  merged across providers and sorted pinned-first, then by recency. Chat list
  work in progress — keep the `chat_list`/`ChatState` invariants intact.
- Event flow: provider → `BackendEvent` → `AppState::handle_backend_event` →
  `ChatState`. Push updates are authoritative where available; polling
  (`chat_poll_interval_secs`, `chat_list_sync_secs`) is the fallback.
- Formatted text stays provider-neutral: `Message.text`, media captions, reply
  previews, outbound payloads, and cached state carry `Text`. Each provider
  converts its native formatting at the boundary (Telegram message entities with
  UTF-16 offsets; WhatsApp inline markup through `src/backend/markup.rs`), and
  flat consumers (notifications, clipboard, search, titles) use plain text.
  Never add provider-specific formatting types to shared structs.
- Notifications hang off `BackendEvent::MessageReceived` **only**. `to_notice`
  rejects visible messages, your own messages and the `Myself` conversation. A
  new provider therefore gets notifications by emitting that one event — it must
  not add notification code, and must not notify from a poll or history load.
- A message counts as _visible_ (hence never announced) only when its chat is
  open **and** the terminal window has focus — `AppState::focused`, fed by
  crossterm `FocusGained`/`FocusLost` via `UiEvent::WindowFocused`. The unread
  badge keys on `is_open` alone; that divergence is deliberate (an unfocused
  open chat is announced but not badged, since the message is already in the
  open chat's history). Don't "fix" either gate to match the other.

## Backend integration docs — read before editing providers

### Telegram (grammers). Crate source is read-only reference:

`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/grammers-client-0.10.0/`

- `src/client/net.rs` — `Client::new`, SenderPool runner spawn, `disconnect`
- `src/client/auth.rs` — `is_authorized`, `request_login_code`, `sign_in`,
  `bot_sign_in`, `check_password`, `sign_out`
- `src/client/messages.rs` — `send_message`, `edit_message`, `delete_messages`,
  `iter_messages`
- `src/client/dialogs.rs` — `iter_dialogs` (server returns pinned-first, then
  last-activity desc)
- `src/client/updates.rs` — `stream_updates` / `UpdatesConfiguration`
- `src/peer/dialog.rs`, `src/message/message.rs` — `Dialog`/`Message` (`date()`,
  `edit`, `delete`)
- `grammers-session-0.10.0/src/storages/sqlite.rs` — `SqliteSession`
- `examples/echo.rs`, `examples/dialogs.rs` — canonical lifecycle (connect is
  lazy; spawn the runner)
- Online: <https://docs.rs/grammers-client>,
  <https://codeberg.org/Lonami/grammers>

### WhatsApp (whatsapp-rust). Consult the official upstream source/docs:

- Repo (source): <https://github.com/oxidezap/whatsapp-rust> — key files:
  `src/bot.rs` (Bot builder/lifecycle,
  `MessageContext::edit_message`/`revoke_message`), `src/client/messaging.rs`
  (`edit_message` + variants, send APIs), `src/send/actions.rs` +
  `src/send/mod.rs` (`revoke_message`, `RevokeType`, pins),
  `src/features/events.rs` + `src/features/message_edit.rs` (inbound event
  model), `src/features/newsletter.rs` (channel edit/revoke),
  `storages/sqlite-storage/` (`SqliteStore`), `wacore/src/store/traits.rs`
  (`Backend` trait).
- Protocol ground truth: <https://github.com/oxidezap/whatspec> (structured
  WhatsApp Web IR).

Both deps are version-pinned (`grammers-client 0.10`, `whatsapp-rust 0.8.0`). Do
not suggest APIs from older/newer versions without checking the pinned source
above.

## Conventions

- Follow existing patterns (delegation macro, error mapping, event flow). Match
  the surrounding code's style; do not reformat unrelated code.
- Async/await everywhere; `async-trait` for trait impls; `tracing::*` for
  logging (never `println!`/`eprintln!`).
- New errors map to `BackendError`; keep provider names in the `Other(String)`
  payload for clarity.
- Add tests for behavior changes: backend tests use `MockMessenger`; `AppState`
  tests use `StubMessenger` (see `src/tui/state.rs` tests). Keep tests offline
  and deterministic.
- Ask before creating new structs/one-use-functions
- Do not create single use or 1 line functions.
- Always try to reuse already existing functions.
- Do not add provider-specific code to shared data. Shared structs (e.g.
  `Message`, `Chat`, the `Messenger` trait, `BackendEvent`) must stay
  provider-neutral. Example: Telegram does not know what a JID is.
- If a provider needs extra state, keep it in that provider's own module/state
  (always remember to check for single-use/already-existing methods).
- If you must put something in a shared struct, first confirm it is genuinely
  needed by the trait boundary, then make it modular/generic (opaque,
  provider-neutral naming and types) so any provider can implement it.
- Don't create methods that would be only used for tests. If a helper must be
  created for a test, insert it into the test mod

## Boundaries / do not touch

- Cargo registry crate sources (grammers) — read-only reference.
- Generated/session artifacts: `*.sqlite`, `wa.db`, `config.toml` are user data;
  do not commit or hard-code values (never commit `api_hash` or credentials).
- `Cargo.toml` pins `whatsapp-rust` with `default-features = false` +
  `sqlite-storage` (no bundled SQLite) to avoid duplicate `sqlite3` symbols
  against grammers-session's `libsql-ffi` — never enable
  `sqlite-storage-bundled`, and read the Cargo.toml comment before changing the
  dependency features.

## Security

- `api_id`/`api_hash`/session keys are user secrets. Never log them or print to
  terminal.
- Do not copy-paste rules or code from online sources verbatim without review.
- Do not, when creating tests, use real user data (such as phone numbers,
  passwords or names). This includes private ids/JIDs (`@lid`,
  `@s.whatsapp.net`, `@g.us` user parts), group ids, push names, or any value
  copied from the logs — those are the user's private data. Use clearly fake
  placeholders; the existing tests use the `1555000000X@s.whatsapp.net`,
  `NNN...@lid` and `NNN@g.us` conventions. - The data gathered from the logs is
  probably private, so, for testing, create mock
