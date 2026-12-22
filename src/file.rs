//! Shared filesystem helpers for send-rs' persistent files.
//!
//! `config.rs` owns the TOML/keymap logic but delegates the actual disk IO
//! here, and providers call the same helpers directly for their own artifacts
//! (WhatsApp's `wp_cache.json`, `wa.db`, …). Centralizing IO keeps two policies
//! in one place: parent-directory creation, and owner-only permissions for
//! files that hold session keys or message history.

use anyhow::{Result, anyhow};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tracing::warn;

use crate::backend::{Chat, MediaKind, MessageId, MessageMedia};

/// Unix owner read/write, nothing for group or world.
#[cfg(unix)]
const OWNER_ONLY: u32 = 0o600;

/// Create `path` and any missing parents.
pub(crate) fn create_dir_all(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)
}

/// Read a file as UTF-8, tightening it to owner-only as it is opened.
///
/// Repair is best-effort: a file we cannot `chmod` (e.g. one we do not own) is
/// still readable, so a failed repair only warns. Missing files propagate the
/// usual `NotFound` error to the caller.
pub(crate) fn read_to_string(path: &Path) -> io::Result<String> {
    if let Err(e) = repair_owner_only(path) {
        warn!("Could not tighten {} permissions: {e}", path.display());
    }

    std::fs::read_to_string(path)
}

/// Write `contents` to `path`, creating missing parents and the file
/// owner-only.
///
/// The mode is applied by `OpenOptions` at creation, so it does not depend on
/// the process umask. A pre-existing file keeps its old mode, so it is
/// tightened afterwards too.
pub(crate) fn write_owner_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_all(parent)?;
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(OWNER_ONLY);
    }

    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.flush()?;
    drop(file);

    repair_owner_only(path)
}

/// Scratch sibling for an in-progress download: `<dest>.part`.
///
/// Downloads write this file first and rename it into place with
/// [`commit_download`] on success, so `dest` never holds partial bytes and an
/// existing `dest` is always a complete download.
pub(crate) fn download_part_path(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_os_string();
    part.push(".part");
    PathBuf::from(part)
}

/// Move a completed scratch download into `dest`. Removes the scratch file if
/// the rename fails so a failed attempt cannot leave a stale `.part` behind.
pub(crate) fn commit_download(part: &Path, dest: &Path) -> io::Result<()> {
    if let Err(e) = std::fs::rename(part, dest) {
        if let Err(err) = std::fs::remove_file(part) {
            return Err(err);
        }
        return Err(e);
    }
    Ok(())
}

/// Tighten `path` to owner-only, removing any group/world bits.
///
/// Missing files are ignored: there is nothing to protect until the artifact
/// exists. Owner permission bits are preserved so a read-only file stays
/// read-only. On non-Unix platforms this is a no-op.
pub(crate) fn repair_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };

        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            let mut permissions = metadata.permissions();
            permissions.set_mode(mode & !0o077);
            std::fs::set_permissions(path, permissions)?;
        }
    }

    #[cfg(not(unix))]
    let _ = path;

    Ok(())
}

/// Root data directory shared by `sender.log` and downloaded media.
pub(crate) fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("sender")
}

/// Folder where opened message media is downloaded.
pub(crate) fn download_dir() -> PathBuf {
    data_dir().join("downloads")
}

/// Longest file name (in bytes) we keep from a provider-supplied name. The
/// extension is preserved when truncating, so the OS can still pick an app.
const MAX_DOWNLOAD_NAME_BYTES: usize = 120;

/// The name shown in the open-confirmation prompt. Media always wins over a
/// caption or URL, so this is only called for messages that carry media.
pub(crate) fn download_display_name(media: &MessageMedia, message_id: &MessageId) -> String {
    media
        .file_name
        .as_deref()
        .and_then(sanitize_download_name)
        .unwrap_or_else(|| fallback_download_name(media, message_id))
}

/// Pick a path in `dir` for a fresh download. Existing destinations and
/// in-progress `.part` files are avoided by appending ` (1)`, ` (2)`, … before
/// the extension, preserving the OS file association.
#[allow(dead_code, reason = "wired by the TUI open flow in the next phase")]
pub(crate) fn unique_download_path(
    dir: &Path,
    media: &MessageMedia,
    message_id: &MessageId,
) -> PathBuf {
    let name = download_display_name(media, message_id);
    let mut candidate = dir.join(&name);
    let mut suffix = 1u32;

    while candidate.exists() || download_part_path(&candidate).exists() {
        candidate = dir.join(suffixed_download_name(&name, suffix));
        suffix += 1;
    }

    candidate
}

/// Build the fallback `<kind-label>-<message-id>` name, with a kind-appropriate
/// extension when the provider did not supply a usable file name.
fn fallback_download_name(media: &MessageMedia, message_id: &MessageId) -> String {
    let id = sanitize_download_name(&message_id.0).unwrap_or_else(|| "message".to_string());
    let kind = media.kind.label().to_ascii_lowercase().replace(' ', "-");
    let extension = media_extension(&media.kind).unwrap_or_default();
    truncate_download_name(&format!("{kind}-{id}{extension}"))
}

/// Only the leaf of a provider-supplied path is used. Characters that are
/// illegal or unsafe on at least one supported OS become `_`; control chars
/// (including NUL) are removed the same way. Empty/`.`/`..` names are rejected
/// so the caller falls back to the generated name.
fn sanitize_download_name(raw: &str) -> Option<String> {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);

    let mut cleaned = String::with_capacity(leaf.len());
    for ch in leaf.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Trailing spaces and dots are invalid on Windows and can hide the
    // extension, so they are trimmed as part of sanitizing.
    let cleaned = cleaned.trim().trim_end_matches([' ', '.']);
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }

    Some(truncate_download_name(cleaned))
}

/// Cap a name at [`MAX_DOWNLOAD_NAME_BYTES`], keeping its extension intact so
/// the downloaded file still opens with the right application.
fn truncate_download_name(name: &str) -> String {
    if name.len() <= MAX_DOWNLOAD_NAME_BYTES {
        return name.to_string();
    }

    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty())
        .map(|extension| format!(".{extension}"))
        .filter(|extension| extension.len() < MAX_DOWNLOAD_NAME_BYTES);
    let stem = extension
        .as_deref()
        .and_then(|extension| name.strip_suffix(extension))
        .unwrap_or(name);
    let max_stem = MAX_DOWNLOAD_NAME_BYTES - extension.as_ref().map_or(0, String::len);

    let mut truncated = String::with_capacity(MAX_DOWNLOAD_NAME_BYTES);
    for ch in stem.chars() {
        if truncated.len() + ch.len_utf8() > max_stem {
            break;
        }
        truncated.push(ch);
    }
    if let Some(extension) = extension {
        truncated.push_str(&extension);
    }
    truncated
}

/// Insert ` (<suffix>)` before the final extension: `report.pdf` becomes
/// `report (1).pdf`.
fn suffixed_download_name(name: &str, suffix: u32) -> String {
    let path = Path::new(name);
    match (
        path.file_stem().and_then(|stem| stem.to_str()),
        path.extension().and_then(|extension| extension.to_str()),
    ) {
        (Some(stem), Some(extension)) => format!("{stem} ({suffix}).{extension}"),
        (Some(stem), None) => format!("{stem} ({suffix})"),
        _ => format!("{name} ({suffix})"),
    }
}

fn media_extension(kind: &MediaKind) -> Option<&'static str> {
    match kind {
        MediaKind::Image => Some(".jpg"),
        MediaKind::Sticker => Some(".webp"),
        MediaKind::AnimatedSticker => Some(".webm"),
        MediaKind::Audio { .. } => Some(".ogg"),
        MediaKind::Video | MediaKind::Gif | MediaKind::VideoNote => Some(".mp4"),
        MediaKind::Document | MediaKind::Unsupported => None,
    }
}

/// Path to the TUI's chat-list cache (`chats.json`).
fn chats_path() -> Result<PathBuf> {
    Ok(crate::config::Config::user_config_dir()?.join("chats.json"))
}

/// Persist the TUI's chat-list cache for faster boots.
pub(crate) fn write_chats(chats: &[Chat]) -> Result<()> {
    // Unit tests run from a clean slate: never write into a real user's config
    // dir, which would leak into other tests' `AppState::new`.
    if cfg!(test) {
        return Ok(());
    }

    let raw = serde_json::to_string_pretty(chats)?;
    write_owner_only(&chats_path()?, raw.as_bytes())?;
    Ok(())
}

/// Load the TUI's chat-list cache. Tests always see an empty list (see
/// [`write_chats`]).
pub(crate) fn read_chats() -> Result<Vec<Chat>> {
    if cfg!(test) {
        return Ok(vec![]);
    }

    let path = chats_path()?;
    if !path.exists() {
        return Err(anyhow!("Path does not exist"));
    }

    Ok(serde_json::from_str(&read_to_string(&path)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_part_path_is_a_sibling_of_the_destination() {
        let dest = Path::new("/tmp/downloads/report.pdf");
        let part = download_part_path(dest);
        assert_eq!(part, Path::new("/tmp/downloads/report.pdf.part"));
        assert_eq!(part.parent(), dest.parent());
    }

    #[test]
    fn commit_download_renames_the_scratch_file_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("report.pdf");
        let part = download_part_path(&dest);
        std::fs::write(&part, b"complete").unwrap();

        commit_download(&part, &dest).unwrap();

        assert!(!part.exists(), "the scratch file must be gone");
        assert_eq!(std::fs::read(&dest).unwrap(), b"complete");
    }

    #[test]
    fn commit_download_removes_the_scratch_file_when_the_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        // A directory occupying the destination path makes the rename fail,
        // while the sibling scratch file can still be created.
        let dest = dir.path().join("report.pdf");
        std::fs::create_dir(&dest).unwrap();
        let part = download_part_path(&dest);
        std::fs::write(&part, b"partial").unwrap();

        assert!(commit_download(&part, &dest).is_err());
        assert!(
            !part.exists(),
            "a failed rename must clean up the scratch file"
        );
    }

    #[test]
    fn download_dir_is_a_downloads_folder_under_the_sender_data_dir() {
        let data = data_dir();
        assert_eq!(data.file_name(), Some(std::ffi::OsStr::new("sender")));
        assert_eq!(download_dir(), data.join("downloads"));
    }

    fn message_media(kind: MediaKind, file_name: Option<&str>) -> MessageMedia {
        MessageMedia {
            kind,
            caption: None,
            file_name: file_name.map(str::to_string),
        }
    }

    #[test]
    fn download_names_keep_only_the_leaf_and_remove_unsafe_characters() {
        let doc = message_media(MediaKind::Document, Some("../../etc/pass:wd?<name>.pdf"));
        assert_eq!(
            download_display_name(&doc, &MessageId::from("m-1")),
            "pass_wd__name_.pdf"
        );

        let windows_path = message_media(MediaKind::Document, Some(r"C:\Users\me\report.pdf"));
        assert_eq!(
            download_display_name(&windows_path, &MessageId::from("m-1")),
            "report.pdf"
        );

        let control = message_media(MediaKind::Document, Some("bad\u{7}name.txt"));
        assert_eq!(
            download_display_name(&control, &MessageId::from("m-1")),
            "bad_name.txt"
        );
    }

    #[test]
    fn download_names_fall_back_when_the_provided_name_has_no_usable_leaf() {
        let fallback = "document-m-1";
        for raw in ["", ".", "..", "/", "../../", "   ", "a/b/"] {
            let doc = message_media(MediaKind::Document, Some(raw));
            assert_eq!(
                download_display_name(&doc, &MessageId::from("m-1")),
                fallback,
                "raw name {raw:?} must fall back"
            );
        }
    }

    #[test]
    fn download_names_fall_back_to_a_kind_specific_extension() {
        let id = MessageId::from("tg-5");
        let cases = [
            (MediaKind::Image, "image-tg-5.jpg"),
            (MediaKind::Sticker, "sticker-tg-5.webp"),
            (MediaKind::AnimatedSticker, "sticker-tg-5.webm"),
            (
                MediaKind::Audio {
                    duration_secs: None,
                    is_voice: false,
                    waveform: None,
                },
                "audio-tg-5.ogg",
            ),
            (MediaKind::Video, "video-tg-5.mp4"),
            (MediaKind::Gif, "gif-tg-5.mp4"),
            (MediaKind::VideoNote, "video-note-tg-5.mp4"),
            (MediaKind::Document, "document-tg-5"),
            (MediaKind::Unsupported, "media-tg-5"),
        ];

        for (kind, expected) in cases {
            let media = message_media(kind, None);
            assert_eq!(download_display_name(&media, &id), expected);
        }
    }

    #[test]
    fn download_names_keep_an_explicit_file_name_and_extension() {
        let image = message_media(MediaKind::Image, Some("holiday.png"));
        assert_eq!(
            download_display_name(&image, &MessageId::from("tg-5")),
            "holiday.png",
            "the provider's extension wins over the kind fallback"
        );

        let no_extension = message_media(MediaKind::Image, Some("photo"));
        assert_eq!(
            download_display_name(&no_extension, &MessageId::from("tg-5")),
            "photo"
        );
    }

    #[test]
    fn download_names_are_capped_while_preserving_the_extension() {
        let long = format!("{}.pdf", "a".repeat(300));
        let doc = message_media(MediaKind::Document, Some(&long));

        let name = download_display_name(&doc, &MessageId::from("m-1"));

        assert!(name.len() <= MAX_DOWNLOAD_NAME_BYTES);
        assert!(name.ends_with(".pdf"), "got {name}");
    }

    #[test]
    fn colliding_download_names_get_a_numbered_suffix_before_the_extension() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.pdf"), b"old").unwrap();
        std::fs::write(dir.path().join("report (1).pdf"), b"older").unwrap();
        let doc = message_media(MediaKind::Document, Some("report.pdf"));

        let path = unique_download_path(dir.path(), &doc, &MessageId::from("m-1"));

        assert_eq!(path, dir.path().join("report (2).pdf"));
    }

    #[test]
    fn unique_download_path_avoids_an_in_progress_part_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("report.pdf.part"), b"partial").unwrap();
        let doc = message_media(MediaKind::Document, Some("report.pdf"));

        let path = unique_download_path(dir.path(), &doc, &MessageId::from("m-1"));

        assert_eq!(path, dir.path().join("report (1).pdf"));
    }

    #[test]
    fn unique_download_path_uses_the_display_name_when_free() {
        let dir = tempfile::tempdir().unwrap();
        let image = message_media(MediaKind::Image, Some("holiday.png"));

        assert_eq!(
            unique_download_path(dir.path(), &image, &MessageId::from("tg-5")),
            dir.path().join("holiday.png")
        );
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A freshly written artifact is owner-only (and its parents exist)
    /// regardless of the umask the process happens to run under.
    #[test]
    fn write_owner_only_creates_owner_only_file_and_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("wp_cache.json");

        write_owner_only(&path, b"{}").unwrap();

        #[cfg(unix)]
        assert_eq!(mode_of(&path), 0o600, "artifact must stay owner-only");

        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
    }

    /// A file that predates the policy (or was created by SQLite with the
    /// default mode) is repaired on the next read.
    #[test]
    fn read_tightens_broad_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wa.db");
        std::fs::write(&path, b"sqlite").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

            assert_eq!(read_to_string(&path).unwrap(), "sqlite");
            assert_eq!(mode_of(&path), 0o600);
        }
    }

    /// Repairing a file that does not exist yet is a no-op, not an error: the
    /// artifact may be created later by a provider that never starts.
    #[test]
    fn repair_missing_file_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        repair_owner_only(&dir.path().join("absent.db")).unwrap();
    }

    /// Owner-only files must not be made more permissive, and existing owner
    /// bits (e.g. a read-only cache) are preserved. Repair is idempotent.
    #[test]
    fn repair_is_idempotent_and_keeps_owner_bits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wa.db");
        std::fs::write(&path, b"x").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

            repair_owner_only(&path).unwrap();
            repair_owner_only(&path).unwrap();

            assert_eq!(mode_of(&path), 0o400, "owner read-only must be preserved");
        }
    }
}
