use std::time::SystemTime;

use qrcode::{QrCode, render::unicode::Dense1x2};
use ratatui::{layout::Flex, prelude::*};

use crate::backend::{MessageAction, Text, TextSpan, TextStyle};

/// Relative "x ago" label for an epoch-seconds timestamp. Accepts any integer
/// unix-time type (`i32`, `i64`, …) so both backends share one implementation.
pub fn relative(ts: impl Into<i64>) -> String {
    let ts = ts.into();
    let delta = now().saturating_sub(ts).max(0);
    match delta {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", delta / 60),
        3600..=86399 => format!("{}h ago", delta / 3600),
        _ => format!("{}d ago", delta / 86400),
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock before unix epoch")
        .as_secs() as i64
}

pub fn available_message_actions(message: &crate::backend::Message) -> Vec<MessageAction> {
    // An optimistic upload can be cancelled while in flight and retried after
    // it fails. It has no server-side actions yet.
    if message.pending {
        return vec![MessageAction::Delete];
    }
    if message.failed {
        return vec![MessageAction::Retry, MessageAction::Delete];
    }

    let mut actions = Vec::with_capacity(4);
    actions.push(MessageAction::Reply);
    actions.push(MessageAction::Copy);

    if message.from_me {
        actions.extend([MessageAction::Edit, MessageAction::Delete]);
    }

    actions
}

/// helper function to create a centered rect using up certain percentage of the available rect `r`
pub fn popup_area(area: Rect, width: u16, height: u16) -> Rect {
    let vertical = Layout::vertical([Constraint::Length(height)]).flex(Flex::Center);

    let horizontal = Layout::horizontal([Constraint::Length(width)]).flex(Flex::Center);

    let [area] = vertical.areas(area);
    let [area] = horizontal.areas(area);
    area
}

pub fn calc_height(msg: &str, width: u16, area: Rect, footer: bool) -> u16 {
    let available_width = width.saturating_sub(4) as usize; // Account for borders and padding
    let mut total_lines = 0;

    for line in msg.lines() {
        if line.is_empty() {
            total_lines += 1;
        } else {
            // Calculate wrapped lines for this text line
            let chars = line.chars().count();
            let wrapped_lines = (chars / available_width).max(1);
            total_lines += wrapped_lines;
        }
    }

    // Add lines for footer message
    if footer {
        total_lines += 2; // "Press ESC to clear error" + empty line
    }

    // Add padding for borders
    (total_lines as u16)
        .saturating_add(4)
        .min(area.height.saturating_sub(4))
}

/// Render a QR code payload as a monospace string suitable for a terminal.
///
/// Uses the crate's [`qrcode::render::unicode::Dense1x2`] renderer, which packs
/// two vertical modules into each half-block glyph. This halves the line count
/// (e.g. a 45×45 module QR becomes 45 cols × ~23 lines) while keeping the code
/// square on screen, so it fits on short terminals and remains scannable.
///
/// Falls back to the raw payload (or a notice) when the payload cannot be
/// encoded as a QR code, so pairing output is never dropped silently.
pub fn render_qr(payload: &str) -> String {
    if payload.trim().is_empty() {
        return String::from("Waiting for a QR code...");
    }

    match QrCode::new(payload) {
        Ok(code) => code.render::<Dense1x2>().quiet_zone(true).build(),
        Err(_) => format!("QR encoding failed; scan this pairing payload:\n{payload}"),
    }
}

/// A contiguous run of characters sharing one provider-neutral text style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledRun {
    pub text: String,
    pub style: TextStyle,
}

/// One wrapped visual line, preserving styles and whether a word was truncated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedChunk {
    pub spans: Vec<StyledRun>,
    pub truncated: bool,
}

/// Word-wraps a text line into chunks that fit within `max_width` characters.
/// Words exceeding the limit are truncated and get `…` appended.
pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    wrap_styled(&Text::new(text), max_width)
        .into_iter()
        .map(|chunk| chunk.spans.into_iter().map(|run| run.text).collect())
        .collect()
}

/// Word-wrap a single styled line, preserving each character's style across
/// wraps, collapsed whitespace, and truncated long words.
pub fn wrap_styled(text: &Text, max_width: usize) -> Vec<WrappedChunk> {
    let chars = styled_chars(text);
    if max_width == 0 {
        return vec![WrappedChunk {
            spans: runs_from_chars(&chars),
            truncated: false,
        }];
    }

    let mut words: Vec<Vec<(char, TextStyle)>> = Vec::new();
    let mut separators: Vec<TextStyle> = Vec::new();
    let mut word: Vec<(char, TextStyle)> = Vec::new();
    let mut whitespace_style: Option<TextStyle> = None;

    for &(ch, style) in &chars {
        if ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
                whitespace_style = None;
            }
            if whitespace_style.is_none() {
                whitespace_style = Some(style);
            }
        } else {
            if word.is_empty() && !words.is_empty() {
                separators.push(whitespace_style.unwrap_or_default());
                whitespace_style = None;
            }
            word.push((ch, style));
        }
    }
    if !word.is_empty() {
        words.push(word);
    }

    if words.is_empty() {
        return vec![WrappedChunk {
            spans: runs_from_chars(&chars),
            truncated: false,
        }];
    }

    let mut chunks: Vec<WrappedChunk> = Vec::new();
    let mut current: Vec<(char, TextStyle)> = Vec::new();

    for (word_idx, word) in words.into_iter().enumerate() {
        let word_width = word.len();
        let fits = !current.is_empty() && current.len() + 1 + word_width <= max_width;
        if current.is_empty() {
            if word_width > max_width {
                chunks.push(truncate_word(&word, max_width));
            } else {
                current = word;
            }
        } else if fits {
            let separator = separators
                .get(word_idx.saturating_sub(1))
                .copied()
                .unwrap_or_default();
            current.push((' ', separator));
            current.extend(word);
        } else {
            chunks.push(WrappedChunk {
                spans: runs_from_chars(&current),
                truncated: false,
            });
            current.clear();
            if word_width > max_width {
                chunks.push(truncate_word(&word, max_width));
            } else {
                current = word;
            }
        }
    }
    if !current.is_empty() {
        chunks.push(WrappedChunk {
            spans: runs_from_chars(&current),
            truncated: false,
        });
    }
    if chunks.is_empty() {
        chunks.push(WrappedChunk {
            spans: runs_from_chars(&chars),
            truncated: false,
        });
    }
    chunks
}

fn truncate_word(word: &[(char, TextStyle)], max_width: usize) -> WrappedChunk {
    let kept = max_width.saturating_sub(1);
    let mut truncated: Vec<(char, TextStyle)> = word.iter().take(kept).copied().collect();
    let ellipsis_style = truncated
        .last()
        .or_else(|| word.first())
        .map(|(_, style)| *style)
        .unwrap_or_default();
    truncated.push(('…', ellipsis_style));
    WrappedChunk {
        spans: runs_from_chars(&truncated),
        truncated: true,
    }
}

fn styled_chars(text: &Text) -> Vec<(char, TextStyle)> {
    let mut chars: Vec<(char, TextStyle)> = text
        .plain()
        .chars()
        .map(|ch| (ch, TextStyle::default()))
        .collect();
    for span in text.spans() {
        let start = span.start.min(chars.len());
        let end = span.end.min(chars.len());
        for slot in &mut chars[start..end] {
            slot.1 = slot.1 | span.style;
        }
    }
    chars
}

fn runs_from_chars(chars: &[(char, TextStyle)]) -> Vec<StyledRun> {
    let mut runs: Vec<StyledRun> = Vec::new();
    for &(ch, style) in chars {
        match runs.last_mut() {
            Some(run) if run.style == style => run.text.push(ch),
            _ => runs.push(StyledRun {
                text: ch.to_string(),
                style,
            }),
        }
    }
    runs
}

fn chars_to_text(chars: &[(char, TextStyle)]) -> Text {
    let mut plain = String::with_capacity(chars.len());
    let mut spans: Vec<TextSpan> = Vec::new();
    for (idx, &(ch, style)) in chars.iter().enumerate() {
        plain.push(ch);
        if style == TextStyle::default() {
            continue;
        }
        if let Some(last) = spans.last_mut()
            && last.end == idx
            && last.style == style
        {
            last.end = idx + 1;
        } else {
            spans.push(TextSpan {
                start: idx,
                end: idx + 1,
                style,
            });
        }
    }
    Text::from_spans(plain, spans)
}

/// Split styled text into lines using the same line-ending rules as `str::lines`,
/// preserving style runs relative to each line.
pub fn styled_lines(text: &Text) -> Vec<Text> {
    let chars = styled_chars(text);
    let mut lines = Vec::new();
    let mut current: Vec<(char, TextStyle)> = Vec::new();
    for &(ch, style) in &chars {
        if ch == '\n' {
            if current.last().is_some_and(|(c, _)| *c == '\r') {
                current.pop();
            }
            lines.push(chars_to_text(&current));
            current.clear();
        } else {
            current.push((ch, style));
        }
    }
    if !current.is_empty() {
        lines.push(chars_to_text(&current));
    }
    lines
}

/// Trim leading and trailing whitespace from styled text while preserving styles.
pub fn trim_styled(text: &Text) -> Text {
    let chars = styled_chars(text);
    let start = chars
        .iter()
        .position(|(ch, _)| !ch.is_whitespace())
        .unwrap_or(chars.len());
    let end = chars
        .iter()
        .rposition(|(ch, _)| !ch.is_whitespace())
        .map(|idx| idx + 1)
        .unwrap_or(0);
    if start >= end {
        return Text::new(String::new());
    }
    chars_to_text(&chars[start..end])
}

/// Map provider-neutral text formatting onto a ratatui style, preserving the
/// caller's base tone and adding formatting modifiers/colors on top.
pub fn apply_text_style(base: Style, style: TextStyle) -> Style {
    let mut out = base;
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.italic {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if style.underline {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if style.strikethrough {
        out = out.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.code || style.code_block {
        out = out.fg(Color::Cyan);
    }
    if style.blockquote {
        out = out
            .add_modifier(Modifier::DIM)
            .add_modifier(Modifier::ITALIC);
    }
    if style.spoiler {
        out = out.add_modifier(Modifier::DIM);
    }
    if style.link {
        out = out.fg(Color::LightBlue).add_modifier(Modifier::UNDERLINED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{ChatId, Message, MessageId};

    fn sample_message(from_me: bool, pending: bool, failed: bool) -> Message {
        Message {
            message_id: MessageId::from("msg-1"),
            chat_id: ChatId::Myself,
            sender: if from_me { "You".into() } else { "Them".into() },
            author_id: None,
            text: "hello".into(),
            timestamp: 0,
            from_me,
            msg_actions: Vec::new(),
            media: None,
            reply_to_id: None,
            reply_ctx: None,
            pending,
            failed,
        }
    }

    fn span(start: usize, end: usize, style: TextStyle) -> TextSpan {
        TextSpan { start, end, style }
    }

    fn bold() -> TextStyle {
        TextStyle {
            bold: true,
            ..TextStyle::default()
        }
    }

    fn italic() -> TextStyle {
        TextStyle {
            italic: true,
            ..TextStyle::default()
        }
    }

    #[test]
    fn wrap_text_preserves_plain_behavior() {
        assert_eq!(wrap_text("hello world", 11), vec!["hello world"]);
        assert_eq!(wrap_text("hello world", 5), vec!["hello", "world"]);
        assert_eq!(wrap_text("abcdefgh", 5), vec!["abcd…"]);
        assert_eq!(wrap_text("", 5), vec![""]);
        assert_eq!(wrap_text("   ", 5), vec!["   "]);
        assert_eq!(wrap_text("hello", 0), vec!["hello"]);
    }

    #[test]
    fn wrap_styled_preserves_styles_across_wrap_and_style_boundaries() {
        let text = Text::from_spans("hello world", [span(0, 5, bold()), span(6, 11, italic())]);
        let chunks = wrap_styled(&text, 5);
        assert_eq!(chunks.len(), 2);
        assert!(!chunks[0].truncated);
        assert!(!chunks[1].truncated);
        assert_eq!(
            chunks[0].spans,
            vec![StyledRun {
                text: "hello".into(),
                style: bold(),
            }]
        );
        assert_eq!(
            chunks[1].spans,
            vec![StyledRun {
                text: "world".into(),
                style: italic(),
            }]
        );

        let one_line = wrap_styled(&text, 11);
        assert_eq!(one_line.len(), 1);
        assert_eq!(
            one_line[0].spans,
            vec![
                StyledRun {
                    text: "hello".into(),
                    style: bold(),
                },
                StyledRun {
                    text: " ".into(),
                    style: TextStyle::default(),
                },
                StyledRun {
                    text: "world".into(),
                    style: italic(),
                },
            ]
        );

        let all_bold = Text::from_spans("hello world", [span(0, 11, bold())]);
        let joined = wrap_styled(&all_bold, 11);
        assert_eq!(
            joined[0].spans,
            vec![StyledRun {
                text: "hello world".into(),
                style: bold(),
            }]
        );
    }

    #[test]
    fn wrap_styled_preserves_style_transitions_within_a_word() {
        let text = Text::from_spans("hello", [span(0, 2, bold()), span(2, 5, italic())]);
        let chunks = wrap_styled(&text, 5);
        assert_eq!(chunks.len(), 1);
        assert!(!chunks[0].truncated);
        assert_eq!(
            chunks[0].spans,
            vec![
                StyledRun {
                    text: "he".into(),
                    style: bold(),
                },
                StyledRun {
                    text: "llo".into(),
                    style: italic(),
                },
            ]
        );
    }

    #[test]
    fn wrap_styled_ellipsis_inherits_the_last_kept_style() {
        let text = Text::from_spans("abcdef", [span(0, 2, bold()), span(2, 6, italic())]);
        let chunks = wrap_styled(&text, 4);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].truncated);
        assert_eq!(
            chunks[0].spans,
            vec![
                StyledRun {
                    text: "ab".into(),
                    style: bold(),
                },
                StyledRun {
                    text: "c…".into(),
                    style: italic(),
                },
            ]
        );
    }

    #[test]
    fn wrap_styled_marks_truncated_words_and_keeps_styles() {
        let text = Text::from_spans("abcdefgh", [span(0, 8, bold())]);
        let chunks = wrap_styled(&text, 5);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].truncated);
        assert_eq!(
            chunks[0].spans,
            vec![StyledRun {
                text: "abcd…".into(),
                style: bold(),
            }]
        );
    }

    #[test]
    fn styled_lines_and_trim_preserve_styles() {
        let text = Text::from_spans("  ab\r\ncd  ", [span(2, 4, bold()), span(6, 8, italic())]);
        let lines = styled_lines(&text);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].plain(), "  ab");
        assert_eq!(lines[0].spans(), &[span(2, 4, bold())]);
        assert_eq!(lines[1].plain(), "cd  ");
        assert_eq!(lines[1].spans(), &[span(0, 2, italic())]);

        let trimmed = trim_styled(&text);
        assert_eq!(trimmed.plain(), "ab\r\ncd");
        assert_eq!(trimmed.spans(), &[span(0, 2, bold()), span(4, 6, italic())]);
        assert!(trim_styled(&Text::new("   ")).is_empty());
        assert!(styled_lines(&Text::new("")).is_empty());
    }

    #[test]
    fn apply_text_style_maps_each_flag_and_preserves_base_tone() {
        let base = Style::default().fg(Color::DarkGray);

        for (style, modifier) in [
            (
                TextStyle {
                    bold: true,
                    ..TextStyle::default()
                },
                Modifier::BOLD,
            ),
            (
                TextStyle {
                    italic: true,
                    ..TextStyle::default()
                },
                Modifier::ITALIC,
            ),
            (
                TextStyle {
                    underline: true,
                    ..TextStyle::default()
                },
                Modifier::UNDERLINED,
            ),
            (
                TextStyle {
                    strikethrough: true,
                    ..TextStyle::default()
                },
                Modifier::CROSSED_OUT,
            ),
        ] {
            let mapped = apply_text_style(base, style);
            assert_eq!(mapped.fg, Some(Color::DarkGray));
            assert!(
                mapped.add_modifier.contains(modifier),
                "missing {modifier:?}"
            );
        }

        let code = apply_text_style(
            base,
            TextStyle {
                code: true,
                ..TextStyle::default()
            },
        );
        assert_eq!(code.fg, Some(Color::Cyan));
        let code_block = apply_text_style(
            base,
            TextStyle {
                code_block: true,
                ..TextStyle::default()
            },
        );
        assert_eq!(code_block.fg, Some(Color::Cyan));

        let quote = apply_text_style(
            base,
            TextStyle {
                blockquote: true,
                ..TextStyle::default()
            },
        );
        assert!(
            quote.add_modifier.contains(Modifier::DIM)
                && quote.add_modifier.contains(Modifier::ITALIC)
        );

        let spoiler = apply_text_style(
            base,
            TextStyle {
                spoiler: true,
                ..TextStyle::default()
            },
        );
        assert!(spoiler.add_modifier.contains(Modifier::DIM));

        let link = apply_text_style(
            base,
            TextStyle {
                link: true,
                ..TextStyle::default()
            },
        );
        assert_eq!(link.fg, Some(Color::LightBlue));
        assert!(link.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn apply_text_style_combines_all_formatting_flags() {
        let base = Style::default().fg(Color::DarkGray);
        let all = apply_text_style(
            base,
            TextStyle {
                bold: true,
                italic: true,
                underline: true,
                strikethrough: true,
                code: true,
                code_block: true,
                blockquote: true,
                spoiler: true,
                link: true,
            },
        );
        assert_eq!(all.fg, Some(Color::LightBlue));
        for modifier in [
            Modifier::BOLD,
            Modifier::ITALIC,
            Modifier::UNDERLINED,
            Modifier::CROSSED_OUT,
            Modifier::DIM,
        ] {
            assert!(all.add_modifier.contains(modifier), "missing {modifier:?}");
        }
    }

    #[test]
    fn incoming_messages_only_offer_reply() {
        let message = sample_message(false, false, false);
        let actions = available_message_actions(&message);
        assert_eq!(actions, vec![MessageAction::Reply, MessageAction::Copy]);
    }

    #[test]
    fn outgoing_messages_offer_edit_and_delete() {
        let message = sample_message(true, false, false);
        let actions = available_message_actions(&message);
        assert_eq!(
            actions,
            vec![
                MessageAction::Reply,
                MessageAction::Copy,
                MessageAction::Edit,
                MessageAction::Delete
            ]
        );
    }

    #[test]
    fn pending_and_failed_uploads_offer_cancel_and_retry() {
        let pending = sample_message(true, true, false);
        let failed = sample_message(false, false, true);
        assert_eq!(
            available_message_actions(&pending),
            vec![MessageAction::Delete]
        );
        assert_eq!(
            available_message_actions(&failed),
            vec![MessageAction::Retry, MessageAction::Delete]
        );
    }

    #[test]
    fn relative_buckets_are_deterministic_across_the_clock() {
        // Offsets are large enough that the bucket never straddles a boundary,
        // so these hold regardless of when the test runs.
        let anchor = super::now();
        assert_eq!(super::relative(anchor + 60), "just now");
        assert_eq!(super::relative(anchor - 35), "just now");
        assert_eq!(super::relative(anchor - 300), "5m ago");
        assert_eq!(super::relative(anchor - 7200), "2h ago");
        assert_eq!(super::relative(anchor - 90000), "1d ago");
    }

    #[test]
    fn relative_accepts_narrower_integer_time_types() {
        let anchor = super::now();
        assert_eq!(super::relative(anchor), super::relative(anchor as i32));
    }

    #[test]
    fn render_qr_produces_a_block_qr_for_a_valid_payload() {
        let art = super::render_qr("wa.me/some-pairing-payload");
        assert!(!art.is_empty(), "QR should render to a non-empty string");
        // A rendered QR contains the dark block glyph and newlines.
        assert!(art.contains('█'), "QR should use the dark block character");
        assert!(art.contains('\n'), "QR should be multi-line");
        // Quiet zone means a leading blank line of spaces.
        let first = art.lines().next().unwrap_or_default();
        assert!(
            first.chars().all(|c| c == ' '),
            "quiet zone should be blank"
        );

        // Dense1x2 packs two vertical modules per line, so the result is compact
        // (~half as many rows as columns). This keeps the QR square on screen
        // while fitting short terminals, and is the property login.rs relies on
        // to size the QR area.
        let width = art.lines().map(|l| l.chars().count()).max().unwrap_or(0);
        let height = art.lines().count();
        assert!(
            height < width,
            "QR should be packed vertically (height {height} < width {width})"
        );
    }

    #[test]
    fn render_qr_fits_a_small_terminal() {
        // A realistic WhatsApp pairing payload must render compactly enough to
        // fit a roughly 50-col x 30-row login box (borders/rows included).
        let art =
            super::render_qr("2@uc_GT9B2wFQ6s8dVçY7tXm4pRjLnH3cKaZbNeMfDhOgPiAkJwE0xS1yT5uVzC9qWo");
        let width = art.lines().map(|l| l.chars().count()).max().unwrap_or(0);
        let height = art.lines().count();
        assert!(
            width <= 50 && height <= 30,
            "QR should fit a small terminal, got {width}x{height}"
        );
    }

    #[test]
    fn render_qr_falls_back_for_empty_payload() {
        let art = super::render_qr("");
        assert!(
            art.contains("Waiting for a QR code..."),
            "empty payload should show a waiting notice, got: {art:?}"
        );
    }
}
