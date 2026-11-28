//! Clipboard acquisition for the paste-to-send-media key.
//!
//! [`read_clipboard`] is blocking (X11 selection transfer can wait on the
//! clipboard owner), so callers must run it inside `spawn_blocking`. The rest
//! of the module is pure and unit-tested without touching a real clipboard.

use crate::backend::{ChatId, MediaKind, OutboundMessage};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::debug;

/// One paste request, whatever produced it: the terminal's bracketed-paste
/// event or the explicit paste-media key's background clipboard probe.
pub(crate) enum PasteInput {
    /// Text delivered by the terminal. It is produced and applied on the UI
    /// thread, so it carries no staleness tag.
    Terminal(String),
    /// Result of a clipboard probe. `generation` and `chat` let the handler
    /// discard a result that arrives after the user changed chat, left the
    /// Write box, or opened a popup.
    Clipboard {
        chat: ChatId,
        generation: u64,
        content: ClipboardContent,
    },
}

/// What one clipboard probe found.
pub(crate) enum ClipboardContent {
    /// A single image or file, ready to be confirmed and sent.
    Media(OutboundMessage),
    /// Plain text; insert it into the Write box as usual.
    Text(String),
    /// The clipboard held something usable but unsendable (several files, a
    /// directory, an undecodable image). The message is informational.
    Rejected(String),
    /// A real clipboard or file-system failure. The message is an error.
    Failed(String),
    /// Nothing usable on the clipboard.
    Empty,
}

/// Read the clipboard once, preferring a copied file list, then a raw image,
/// then plain text.
///
/// Blocking: call from a blocking worker.
pub(crate) fn read_clipboard() -> ClipboardContent {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(error) => return ClipboardContent::Failed(format!("Clipboard unavailable: {error}")),
    };

    // 1. A file copied from a file manager. Accept exactly one regular file.
    match clipboard.get().file_list() {
        Ok(paths) if !paths.is_empty() => return classify_file_list(paths),
        Ok(_) => {}
        Err(arboard::Error::ContentNotAvailable) => {}
        Err(error) => return ClipboardContent::Failed(format!("Clipboard read failed: {error}")),
    }

    // 2. A raw image (screenshot, copied picture). Encode it to PNG.
    match clipboard.get_image() {
        Ok(image) => {
            return match encode_rgba_png(image.width, image.height, &image.bytes) {
                Ok(data) => ClipboardContent::Media(OutboundMessage::Media {
                    kind: MediaKind::Image,
                    data: Arc::from(data),
                    file_name: "clipboard-image.png".into(),
                    caption: None,
                }),
                // A malformed clipboard image is bad input, not an IO failure.
                Err(reason) => ClipboardContent::Rejected(reason),
            };
        }
        Err(arboard::Error::ContentNotAvailable) => {}
        Err(error) => {
            return ClipboardContent::Failed(format!("Clipboard image read failed: {error}"));
        }
    }

    // 3. Plain text: fall back to the normal paste behavior.
    match clipboard.get_text() {
        Ok(text) if !text.is_empty() => ClipboardContent::Text(text),
        Ok(_) => ClipboardContent::Empty,
        Err(arboard::Error::ContentNotAvailable) => ClipboardContent::Empty,
        Err(error) => ClipboardContent::Failed(format!("Clipboard text read failed: {error}")),
    }
}

/// If `text` is exactly one existing regular file path (surrounding whitespace
/// ignored), build its outbound media. Multi-line text and paths that do not
/// resolve to a regular file are not media.
pub(crate) fn path_paste_media(text: &str) -> Option<OutboundMessage> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }

    match classify_file_list(vec![PathBuf::from(trimmed)]) {
        ClipboardContent::Media(outgoing) => Some(outgoing),
        _ => None,
    }
}

/// Turn a copied file list into outbound media. Multiple entries or a
/// non-regular file are rejected instead of silently picking one.
fn classify_file_list(paths: Vec<PathBuf>) -> ClipboardContent {
    // Clipboard file lists can carry trailing CR/LF (a `text/uri-list` paste,
    // for example). Trim before touching the filesystem, exactly like the
    // terminal path-text path does. Non-UTF-8 paths are used unchanged.
    let paths: Vec<PathBuf> = paths.into_iter().map(trimmed_path).collect();

    if paths.len() != 1 {
        return ClipboardContent::Rejected(format!(
            "Clipboard has {} files; paste exactly one.",
            paths.len()
        ));
    }

    let path = &paths[0];
    debug!("Reading {}", path.display());

    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return ClipboardContent::Rejected(format!(
                "{} is not a regular file.",
                path.display()
            ));
        }
        Err(error) => {
            debug!("Cannot read {}: {}", path.display(), error);
            return ClipboardContent::Failed(format!("Cannot read {}: {error}", path.display()));
        }
    }

    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) => {
            return ClipboardContent::Failed(format!("Cannot read {}: {error}", path.display()));
        }
    };

    ClipboardContent::Media(OutboundMessage::Media {
        kind: classify_file_kind(path),
        data: Arc::from(data),
        file_name: file_name_or_default(path),
        caption: None,
    })
}

/// Trim CR/LF and other surrounding whitespace from a clipboard file-list
/// entry. Non-UTF-8 paths cannot be trimmed safely and are used unchanged.
fn trimmed_path(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(text.trim()),
        None => path,
    }
}

/// Only the three formats both providers can send as a photo; everything else
/// (GIF, WebP, PDF, archives, ...) goes as a document.
fn classify_file_kind(path: &Path) -> MediaKind {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);

    match extension.as_deref() {
        Some("png" | "jpg" | "jpeg") => MediaKind::Image,
        _ => MediaKind::Document,
    }
}

/// The file's own name, or a safe placeholder when the path has no final
/// component (e.g. a root path).
fn file_name_or_default(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("clipboard-file")
        .to_string()
}

/// Encode raw RGBA8 pixels as a PNG. Rejects zero dimensions, a buffer that
/// does not match them, and dimensions that do not fit the image crate.
fn encode_rgba_png(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err(String::from("Clipboard image has zero dimensions."));
    }

    let expected_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected_len != Some(rgba.len()) {
        return Err(String::from(
            "Clipboard image has invalid dimensions or pixel data.",
        ));
    }

    let width = u32::try_from(width).map_err(|_| String::from("Clipboard image is too large."))?;
    let height =
        u32::try_from(height).map_err(|_| String::from("Clipboard image is too large."))?;

    let buffer = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| String::from("Clipboard image buffer does not match its dimensions."))?;

    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| format!("Failed to encode clipboard image: {error}"))?;

    Ok(png.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_encodes_to_a_png_with_the_same_pixels() {
        // Two pixels: red, then green.
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255];

        let png = encode_rgba_png(2, 1, &rgba).expect("encode");
        let decoded = image::load_from_memory(&png).expect("decode").to_rgba8();

        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.as_raw(), &rgba);
    }

    #[test]
    fn zero_dimensions_are_rejected() {
        assert!(encode_rgba_png(0, 1, &[]).is_err());
        assert!(encode_rgba_png(1, 0, &[]).is_err());
    }

    #[test]
    fn mismatched_pixel_data_is_rejected() {
        // 2x1 needs 8 bytes; give it 4.
        assert!(encode_rgba_png(2, 1, &[0, 0, 0, 255]).is_err());
    }

    #[test]
    fn image_extensions_are_images_and_everything_else_is_a_document() {
        for name in ["a.png", "a.PNG", "a.jpg", "a.JPEG", "a.jpeg"] {
            assert_eq!(
                classify_file_kind(Path::new(name)),
                MediaKind::Image,
                "{name} should be an image"
            );
        }

        for name in ["a.gif", "a.webp", "a.pdf", "a.tar.gz", "no-extension"] {
            assert_eq!(
                classify_file_kind(Path::new(name)),
                MediaKind::Document,
                "{name} should be a document"
            );
        }
    }

    #[test]
    fn file_name_falls_back_when_the_path_has_no_final_component() {
        assert_eq!(file_name_or_default(Path::new("/")), "clipboard-file");
        assert_eq!(file_name_or_default(Path::new(".")), "clipboard-file");
        assert_eq!(
            file_name_or_default(Path::new("/tmp/photo.png")),
            "photo.png"
        );
    }

    #[test]
    fn multiple_files_are_rejected() {
        let content = classify_file_list(vec![
            PathBuf::from("/tmp/one.png"),
            PathBuf::from("/tmp/two.png"),
        ]);

        assert!(matches!(content, ClipboardContent::Rejected(_)));
    }

    #[test]
    fn a_directory_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");

        let content = classify_file_list(vec![dir.path().to_path_buf()]);

        assert!(matches!(content, ClipboardContent::Rejected(_)));
    }

    #[test]
    fn a_single_regular_file_is_read_and_classified() {
        let mut file = tempfile::Builder::new()
            .suffix(".png")
            .tempfile()
            .expect("temp file");
        std::io::Write::write_all(&mut file, b"fake png bytes").expect("write");

        let content = classify_file_list(vec![file.path().to_path_buf()]);

        match content {
            ClipboardContent::Media(OutboundMessage::Media {
                kind,
                data,
                file_name,
                caption,
            }) => {
                assert_eq!(kind, MediaKind::Image);
                assert_eq!(&*data, b"fake png bytes");
                assert!(file_name.ends_with(".png"), "got {file_name}");
                assert_eq!(caption, None);
            }
            _ => panic!("expected media"),
        }
    }

    #[test]
    fn a_single_non_image_file_becomes_a_document() {
        let mut file = tempfile::Builder::new()
            .suffix(".txt")
            .tempfile()
            .expect("temp file");
        std::io::Write::write_all(&mut file, b"hello").expect("write");

        let content = classify_file_list(vec![file.path().to_path_buf()]);

        match content {
            ClipboardContent::Media(OutboundMessage::Media { kind, .. }) => {
                assert_eq!(kind, MediaKind::Document);
            }
            _ => panic!("expected media"),
        }
    }

    #[test]
    fn a_file_list_path_with_trailing_crlf_is_trimmed() {
        let mut file = tempfile::Builder::new()
            .suffix(".txt")
            .tempfile()
            .expect("temp file");
        std::io::Write::write_all(&mut file, b"hello").expect("write");

        // This is the shape that used to fail: the clipboard entry carried the
        // line ending, so `metadata` looked for a file name ending in CR/LF.
        let padded = PathBuf::from(format!("  {}\r\n", file.path().display()));
        let content = classify_file_list(vec![padded]);

        match content {
            ClipboardContent::Media(OutboundMessage::Media { file_name, .. }) => {
                assert!(file_name.ends_with(".txt"), "got {file_name}");
            }
            _ => panic!("expected the trimmed path to resolve to media"),
        }
    }

    #[test]
    fn a_path_text_paste_is_media_only_for_one_existing_file() {
        let mut file = tempfile::Builder::new()
            .suffix(".png")
            .tempfile()
            .expect("temp file");
        std::io::Write::write_all(&mut file, b"fake png bytes").expect("write");
        let path = file.path().to_str().expect("utf-8 path");

        // Surrounding whitespace (including CRLF) is ignored; the file is read
        // and classified.
        let padded = format!("  {path}\r\n");
        match path_paste_media(&padded) {
            Some(OutboundMessage::Media {
                kind,
                data,
                file_name,
                caption,
            }) => {
                assert_eq!(kind, MediaKind::Image);
                assert_eq!(&*data, b"fake png bytes");
                assert!(file_name.ends_with(".png"), "got {file_name}");
                assert_eq!(caption, None);
            }
            _ => panic!("expected the path to be treated as media"),
        }
    }

    #[test]
    fn multi_line_missing_and_directory_paths_are_not_media() {
        let dir = tempfile::tempdir().expect("temp dir");

        assert!(path_paste_media("").is_none());
        assert!(path_paste_media("   ").is_none());
        assert!(path_paste_media("/definitely/not/a/real/file.png").is_none());
        assert!(path_paste_media(dir.path().to_str().unwrap()).is_none());

        let first = tempfile::NamedTempFile::new().expect("temp file");
        let two_lines = format!("{}\n{}", first.path().display(), first.path().display());
        assert!(path_paste_media(&two_lines).is_none());
    }
}
