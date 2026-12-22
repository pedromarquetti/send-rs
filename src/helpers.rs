use std::{num::NonZeroU16, ops::Deref, time::SystemTime};

use qrcode::{QrCode, render::unicode::Dense1x2};
use ratatui::{
    buffer::{Cell, CellDiffOption},
    layout::Flex,
    prelude::*,
};

use crate::backend::{MessageAction, Text, TextLink, TextSpan, TextStyle};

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

    let mut actions = Vec::with_capacity(5);
    actions.push(MessageAction::Reply);
    actions.push(MessageAction::Copy);
    actions.push(MessageAction::Open);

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

/// A contiguous run of characters sharing one provider-neutral text style and link target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledRun {
    pub text: String,
    pub style: TextStyle,
    pub link: Option<String>,
}

/// One wrapped visual line, preserving styles and whether a word was truncated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedChunk {
    pub spans: Vec<StyledRun>,
    pub truncated: bool,
}

/// A clickable link range within one rendered line (character indices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineLink {
    pub start: usize,
    pub end: usize,
    pub url: String,
}

/// A rendered line plus the link targets its visible characters should carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedLine {
    pub line: Line<'static>,
    pub links: Vec<LineLink>,
}

impl Deref for LinkedLine {
    type Target = Line<'static>;

    fn deref(&self) -> &Self::Target {
        &self.line
    }
}

impl From<Line<'static>> for LinkedLine {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            links: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StyledChar {
    ch: char,
    style: TextStyle,
    link: Option<String>,
}

/// Word-wraps a text line into chunks that fit within `max_width` characters.
/// Words exceeding the limit are truncated and get `…` appended.
pub fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    wrap_styled(&Text::new(text), max_width)
        .into_iter()
        .map(|chunk| chunk.spans.into_iter().map(|run| run.text).collect())
        .collect()
}

/// Word-wrap a single styled line, preserving each character's style and link
/// target across wraps, collapsed whitespace, and truncated long words.
pub fn wrap_styled(text: &Text, max_width: usize) -> Vec<WrappedChunk> {
    let chars = styled_chars(text);
    if max_width == 0 {
        return vec![WrappedChunk {
            spans: runs_from_chars(&chars),
            truncated: false,
        }];
    }

    let mut words: Vec<Vec<StyledChar>> = Vec::new();
    let mut separators: Vec<StyledChar> = Vec::new();
    let mut word: Vec<StyledChar> = Vec::new();
    let mut whitespace_style: Option<(TextStyle, Option<String>)> = None;

    for ch in &chars {
        if ch.ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
                whitespace_style = None;
            }
            if whitespace_style.is_none() {
                whitespace_style = Some((ch.style, ch.link.clone()));
            }
        } else {
            if word.is_empty() && !words.is_empty() {
                let (style, link) = whitespace_style.take().unwrap_or_default();
                separators.push(StyledChar {
                    ch: ' ',
                    style,
                    link,
                });
            }
            word.push(ch.clone());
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
    let mut current: Vec<StyledChar> = Vec::new();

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
                .cloned()
                .unwrap_or(StyledChar {
                    ch: ' ',
                    style: TextStyle::default(),
                    link: None,
                });
            current.push(separator);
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

fn truncate_word(word: &[StyledChar], max_width: usize) -> WrappedChunk {
    let kept = max_width.saturating_sub(1);
    let mut truncated: Vec<StyledChar> = word.iter().take(kept).cloned().collect();
    let (ellipsis_style, ellipsis_link) = truncated
        .last()
        .or_else(|| word.first())
        .map(|ch| (ch.style, ch.link.clone()))
        .unwrap_or_default();
    truncated.push(StyledChar {
        ch: '…',
        style: ellipsis_style,
        link: ellipsis_link,
    });
    WrappedChunk {
        spans: runs_from_chars(&truncated),
        truncated: true,
    }
}

fn styled_chars(text: &Text) -> Vec<StyledChar> {
    let mut chars: Vec<StyledChar> = text
        .plain()
        .chars()
        .map(|ch| StyledChar {
            ch,
            style: TextStyle::default(),
            link: None,
        })
        .collect();
    for span in text.spans() {
        let start = span.start.min(chars.len());
        let end = span.end.min(chars.len());
        for slot in &mut chars[start..end] {
            slot.style = slot.style | span.style;
        }
    }
    for link in text.links() {
        let start = link.start.min(chars.len());
        let end = link.end.min(chars.len());
        for slot in &mut chars[start..end] {
            if slot.link.is_none() {
                slot.link = Some(link.url.clone());
            }
        }
    }
    chars
}

fn runs_from_chars(chars: &[StyledChar]) -> Vec<StyledRun> {
    let mut runs: Vec<StyledRun> = Vec::new();
    for ch in chars {
        match runs.last_mut() {
            Some(run) if run.style == ch.style && run.link == ch.link => run.text.push(ch.ch),
            _ => runs.push(StyledRun {
                text: ch.ch.to_string(),
                style: ch.style,
                link: ch.link.clone(),
            }),
        }
    }
    runs
}

fn chars_to_text(chars: &[StyledChar]) -> Text {
    let mut plain = String::with_capacity(chars.len());
    let mut spans: Vec<TextSpan> = Vec::new();
    let mut links: Vec<TextLink> = Vec::new();
    for (idx, ch) in chars.iter().enumerate() {
        plain.push(ch.ch);
        if ch.style != TextStyle::default() {
            if let Some(last) = spans.last_mut()
                && last.end == idx
                && last.style == ch.style
            {
                last.end = idx + 1;
            } else {
                spans.push(TextSpan {
                    start: idx,
                    end: idx + 1,
                    style: ch.style,
                });
            }
        }
        if let Some(url) = &ch.link {
            if let Some(last) = links.last_mut()
                && last.end == idx
                && last.url == *url
            {
                last.end = idx + 1;
            } else {
                links.push(TextLink {
                    start: idx,
                    end: idx + 1,
                    url: url.clone(),
                });
            }
        }
    }
    Text::from_spans_and_links(plain, spans, links)
}

/// Split styled text into lines using the same line-ending rules as `str::lines`,
/// preserving style runs relative to each line.
pub fn styled_lines(text: &Text) -> Vec<Text> {
    let chars = styled_chars(text);
    let mut lines = Vec::new();
    let mut current: Vec<StyledChar> = Vec::new();
    for ch in &chars {
        if ch.ch == '\n' {
            if current.last().is_some_and(|last| last.ch == '\r') {
                current.pop();
            }
            lines.push(chars_to_text(&current));
            current.clear();
        } else {
            current.push(ch.clone());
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
        .position(|ch| !ch.ch.is_whitespace())
        .unwrap_or(chars.len());
    let end = chars
        .iter()
        .rposition(|ch| !ch.ch.is_whitespace())
        .map(|idx| idx + 1)
        .unwrap_or(0);
    if start >= end {
        return Text::new(String::new());
    }
    chars_to_text(&chars[start..end])
}

/// Collect contiguous link ranges for a line built from wrapped styled runs.
pub fn line_links_from_runs(runs: &[StyledRun], offset: usize) -> Vec<LineLink> {
    let mut links: Vec<LineLink> = Vec::new();
    let mut idx = offset;
    for run in runs {
        let len = run.text.chars().count();
        if len == 0 {
            continue;
        }
        if let Some(url) = run.link.as_deref().filter(|url| !url.is_empty()) {
            if let Some(last) = links.last_mut()
                && last.end == idx
                && last.url == url
            {
                last.end = idx + len;
            } else {
                links.push(LineLink {
                    start: idx,
                    end: idx + len,
                    url: url.to_string(),
                });
            }
        }
        idx += len;
    }
    links
}

/// Wrap the visible cells of one rendered line with OSC 8 hyperlink sequences.
///
/// Each cell carries its own opening and closing sequence so partial buffer
/// redraws keep the hyperlink regardless of which cell changed. The cell's
/// forced width keeps ratatui's diffing aligned with the visible glyph.
pub fn apply_line_links(line: &LinkedLine, buf: &mut Buffer, area: Rect, x: u16, y: u16) {
    if line.links.is_empty() || y < area.y || y >= area.bottom() {
        return;
    }

    let mut char_idx = 0usize;
    let mut col = 0u16;
    for span in &line.line.spans {
        for grapheme in span.styled_graphemes(span.style) {
            let glyph_chars = grapheme.symbol.chars().count();
            let glyph_end = char_idx + glyph_chars;
            let width = Span::raw(grapheme.symbol).width();
            if width > 0
                && let Some(link) = line
                    .links
                    .iter()
                    .find(|link| link.start < glyph_end && link.end > char_idx)
            {
                let cell_x = x.saturating_add(col);
                if cell_x >= area.left()
                    && cell_x < area.right()
                    && let Some(cell) = buf.cell_mut((cell_x, y))
                {
                    wrap_cell_with_link(cell, &link.url, width as u16);
                }
            }
            char_idx = glyph_end;
            col = col.saturating_add(width as u16);
        }
    }
}

/// Apply OSC 8 links to lines rendered by a `Paragraph` at the given viewport
/// and vertical scroll offset.
pub fn apply_linked_lines(lines: &[LinkedLine], buf: &mut Buffer, area: Rect, scroll: usize) {
    for (idx, line) in lines.iter().enumerate().skip(scroll) {
        let Ok(row) = u16::try_from(idx - scroll) else {
            break;
        };
        let Some(y) = area.y.checked_add(row) else {
            break;
        };
        if y >= area.bottom() {
            break;
        }
        apply_line_links(line, buf, area, area.x, y);
    }
}

fn wrap_cell_with_link(cell: &mut Cell, url: &str, width: u16) {
    let url: String = url.chars().filter(|ch| !ch.is_control()).collect();
    if url.is_empty() {
        return;
    }
    let symbol = cell.symbol().to_string();
    if symbol.starts_with("\x1b]8;;") {
        return;
    }
    let wrapped = format!("\x1b]8;;{url}\x1b\\{symbol}\x1b]8;;\x1b\\");
    cell.set_symbol(&wrapped);
    if let Some(width) = NonZeroU16::new(width.max(1)) {
        cell.set_diff_option(CellDiffOption::ForcedWidth(width));
    }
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
    use crate::backend::{ChatId, Message, MessageId, TextLink};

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

    fn link(start: usize, end: usize, url: &str) -> TextLink {
        TextLink {
            start,
            end,
            url: url.into(),
        }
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
                link: None,
            }]
        );
        assert_eq!(
            chunks[1].spans,
            vec![StyledRun {
                text: "world".into(),
                style: italic(),
                link: None,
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
                    link: None,
                },
                StyledRun {
                    text: " ".into(),
                    style: TextStyle::default(),
                    link: None,
                },
                StyledRun {
                    text: "world".into(),
                    style: italic(),
                    link: None,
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
                link: None,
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
                    link: None,
                },
                StyledRun {
                    text: "llo".into(),
                    style: italic(),
                    link: None,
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
                    link: None,
                },
                StyledRun {
                    text: "c…".into(),
                    style: italic(),
                    link: None,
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
                link: None,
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
    fn incoming_messages_offer_reply_copy_and_open() {
        let message = sample_message(false, false, false);
        let actions = available_message_actions(&message);
        assert_eq!(
            actions,
            vec![
                MessageAction::Reply,
                MessageAction::Copy,
                MessageAction::Open
            ]
        );
    }

    #[test]
    fn outgoing_messages_offer_open_before_edit_and_delete() {
        let message = sample_message(true, false, false);
        let actions = available_message_actions(&message);
        assert_eq!(
            actions,
            vec![
                MessageAction::Reply,
                MessageAction::Copy,
                MessageAction::Open,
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

    #[test]
    fn wrap_styled_truncated_link_keeps_full_target() {
        let url = "https://example.com/very/long/target";
        let text = Text::from_spans_and_links("abcdefghij", [], [link(0, 10, url)]);
        let chunks = wrap_styled(&text, 5);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].truncated);
        assert_eq!(
            chunks[0].spans,
            vec![StyledRun {
                text: "abcd…".into(),
                style: TextStyle::default(),
                link: Some(url.into()),
            }]
        );
    }

    #[test]
    fn wrap_styled_preserves_links_across_wrapped_words_and_lines() {
        let url = "https://example.com/shared";
        let text = Text::from_spans_and_links(
            "alpha beta\ngamma delta",
            [],
            [link(6, 10, url), link(11, 16, url)],
        );
        let lines = styled_lines(&text);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].links(), &[link(6, 10, url)]);
        assert_eq!(lines[1].links(), &[link(0, 5, url)]);

        let first = wrap_styled(&lines[0], 5);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].spans[0].link, None);
        assert_eq!(first[1].spans[0].link.as_deref(), Some(url));

        let second = wrap_styled(&lines[1], 5);
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].spans[0].link.as_deref(), Some(url));
        assert_eq!(second[1].spans[0].link, None);
    }

    #[test]
    fn styled_lines_and_trim_preserve_links() {
        let url = "https://example.com/cd";
        let text = Text::from_spans_and_links("  ab\ncd  ", [], [link(5, 7, url)]);
        let lines = styled_lines(&text);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].links().is_empty());
        assert_eq!(lines[1].links(), &[link(0, 2, url)]);

        let trimmed = trim_styled(&text);
        assert_eq!(trimmed.plain(), "ab\ncd");
        assert_eq!(trimmed.links(), &[link(3, 5, url)]);
    }

    #[test]
    fn line_links_from_runs_tracks_offsets_and_merges_adjacent_same_target() {
        let url = "https://example.com/target";
        let runs = vec![
            StyledRun {
                text: "  ".into(),
                style: TextStyle::default(),
                link: None,
            },
            StyledRun {
                text: "abc".into(),
                style: bold(),
                link: Some(url.into()),
            },
            StyledRun {
                text: "de".into(),
                style: italic(),
                link: Some(url.into()),
            },
            StyledRun {
                text: "x".into(),
                style: TextStyle::default(),
                link: None,
            },
        ];
        assert_eq!(
            line_links_from_runs(&runs, 3),
            vec![LineLink {
                start: 5,
                end: 10,
                url: url.into(),
            }]
        );
    }

    #[test]
    fn apply_line_links_wraps_visible_cells_with_full_target() {
        let url = "https://example.com/full-target";
        let line = LinkedLine {
            line: Line::from(vec![Span::raw("xab…")]),
            links: vec![LineLink {
                start: 1,
                end: 3,
                url: url.into(),
            }],
        };
        let area = Rect::new(0, 0, 5, 1);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "xab…", Style::default());
        apply_line_links(&line, &mut buf, area, 0, 0);

        assert_eq!(buf[(0, 0)].symbol(), "x");
        assert_eq!(
            buf[(1, 0)].symbol(),
            format!("\x1b]8;;{url}\x1b\\a\x1b]8;;\x1b\\")
        );
        assert_eq!(
            buf[(2, 0)].symbol(),
            format!("\x1b]8;;{url}\x1b\\b\x1b]8;;\x1b\\")
        );
        assert_eq!(buf[(3, 0)].symbol(), "…");
        let forced = CellDiffOption::ForcedWidth(NonZeroU16::new(1).unwrap());
        assert_eq!(buf[(1, 0)].diff_option, forced);
        assert_eq!(buf[(2, 0)].diff_option, forced);
        assert_eq!(buf[(0, 0)].diff_option, CellDiffOption::None);
    }

    #[test]
    fn apply_linked_lines_respects_scroll_offset() {
        let first_url = "https://example.com/first";
        let second_url = "https://example.com/second";
        let lines = vec![
            LinkedLine {
                line: Line::from(vec![Span::raw("one")]),
                links: vec![LineLink {
                    start: 0,
                    end: 3,
                    url: first_url.into(),
                }],
            },
            LinkedLine {
                line: Line::from(vec![Span::raw("two")]),
                links: vec![LineLink {
                    start: 0,
                    end: 3,
                    url: second_url.into(),
                }],
            },
        ];
        let area = Rect::new(0, 0, 5, 2);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "one", Style::default());
        buf.set_string(0, 1, "two", Style::default());
        apply_linked_lines(&lines, &mut buf, area, 1);
        assert!(
            buf[(0, 0)]
                .symbol()
                .contains(&format!("\x1b]8;;{second_url}\x1b\\"))
        );
        assert!(buf[(0, 0)].symbol().contains('t'));
        assert_eq!(buf[(0, 1)].symbol(), "t");
        assert!(!buf[(0, 1)].symbol().contains("\x1b]8;;"));
    }
}
