use ratatui::prelude::*;
use ratatui::widgets::{
    Block, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    StatefulWidget, Widget,
};
use ratatui_textarea::TextArea;

use crate::backend::{Message, TextStyle};
use crate::helpers::{
    LinkedLine, StyledRun, apply_line_links, apply_text_style, line_links_from_runs, styled_lines,
    trim_styled, wrap_styled, wrap_text,
};
use crate::tui::chat::ChatState;
use crate::tui::loading::{LoadingArea, LoadingState, spinner_symbol};
use crate::tui::state::Focus;

pub struct ChatWidget<'a> {
    focus: Focus,
    /// Whether the terminal window has the OS focus. Dims the pane when false,
    /// without disturbing which pane `focus` points at.
    focused: bool,
    // BUG: i can't seem to use kitty's unicode_input anymore
    // map --allow-fallback=shifted,ascii ctrl+. kitten unicode_input --tab=name
    // this was working...
    write: &'a mut TextArea<'static>,
    max_write_lines: usize,
    /// Precomputed bottom-title search bar (empty when no search is active).
    search_bar: Line<'static>,
    /// Active message-search query text used to highlight matches.
    message_needle: Option<String>,
    /// Active loading indication, if any. Rendered as a title spinner
    /// ([`LoadingArea::Inline`]) or, when no chat is open yet, as a centered
    /// spinner ([`LoadingArea::Chat`]).
    loading: Option<&'a LoadingState>,
    /// Live push-to-talk indicator: `(whole seconds, RMS level)`, `None` while
    /// no take is in flight.
    recording: Option<(u64, f32)>,
    /// Shared animation frame from `AppState`, used by the pending-upload label
    /// when no loading indication is active.
    animation_frame: u8,
}

impl<'a> ChatWidget<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        focus: Focus,
        focused: bool,
        write: &'a mut TextArea<'static>,
        max_write_lines: usize,
        search_bar: Line<'static>,
        message_needle: Option<String>,
        loading: Option<&'a LoadingState>,
        recording: Option<(u64, f32)>,
        animation_frame: u8,
    ) -> Self {
        Self {
            focus,
            focused,
            write,
            max_write_lines: max_write_lines.max(1),
            search_bar,
            message_needle,
            loading,
            recording,
            animation_frame,
        }
    }

    /// Current animation frame: the active loading state wins, otherwise the
    /// shared frame keeps pending-upload labels spinning.
    fn frame(&self) -> u8 {
        self.loading
            .map(|l| l.spinner.frame())
            .unwrap_or(self.animation_frame)
    }
}

impl StatefulWidget for ChatWidget<'_> {
    type State = ChatState;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        let tag = state
            .selected_chat()
            .map(|chat| chat.id.tag())
            .unwrap_or_else(|| "ME");

        // Provider accent, used to outline the pane that owns the keyboard. The
        // write box only earns it while the write box itself is focused: having
        // the chat focused must not light up the compose box as well.
        let accent = match tag {
            "TG" => Style::default().fg(Color::LightBlue),
            "WA" => Style::default().fg(Color::Green),
            _ => Style::default(),
        };
        let blurred = Style::default().fg(Color::DarkGray).dim();

        let border = if !self.focused {
            blurred
        } else if matches!(self.focus, Focus::Chat | Focus::Write) {
            accent
        } else {
            Style::default()
        };
        let write_border = if !self.focused {
            blurred
        } else if self.focus == Focus::Write {
            accent
        } else {
            Style::default()
        };

        let title: Line<'_> = state
            .selected_chat()
            .map(|chat| {
                let verified = if chat.verified { "✓ " } else { "" };
                let name = chat.contact_name.trim();
                let status = chat.status_label().unwrap_or("");

                let label = if name.is_empty() {
                    "Unnamed chat".to_string()
                } else {
                    format!("{verified}{name}")
                };

                let bullet = match status {
                    "online" => Span::from("•").style(Style::new().fg(Color::Green)),
                    "" => Span::from(""),
                    _ => Span::from("•").style(Style::new().fg(Color::DarkGray)),
                };

                let mut spans = vec![
                    Span::raw(format!(" {} ", label)),
                    bullet,
                    Span::styled(
                        format!(" {status} "),
                        Style::new()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ];

                if self.loading.is_some_and(|l| l.area == LoadingArea::Inline) {
                    spans.push(Span::styled(
                        format!(" {} ", spinner_symbol(self.frame())),
                        Style::default().fg(Color::DarkGray),
                    ));
                }

                Line::from(spans)
            })
            .unwrap_or_else(|| " No chat selected ".into());

        let block = Block::bordered()
            .title(title)
            .title_bottom(self.search_bar.clone())
            .border_style(border);

        let content_width = area.width.saturating_sub(2);
        let write_height = write_box_height(
            write_visual_rows(self.write.lines(), content_width),
            self.max_write_lines,
            area.height,
        );

        // A foreground recording claims the footer row between the messages and
        // the write box for the live ● mm:ss + RMS meter.
        let recording = self.recording;
        let split = if recording.is_some() {
            Layout::vertical([
                Constraint::Fill(1),
                Constraint::Length(1),
                Constraint::Length(write_height),
            ])
        } else {
            Layout::vertical([Constraint::Fill(1), Constraint::Length(write_height)])
        }
        .split(area);
        let msgs_area = split[0];
        let indicator_area = recording.is_some().then(|| split[1]);
        let write_area = split[usize::from(recording.is_some()) + 1];

        let opened = state.selected_chat().and_then(|chat| {
            state
                .open_chat
                .as_ref()
                .filter(|open| open.chat.id == chat.id)
                .map(|open| open.history.as_slice())
        });

        if let Some(history) = opened {
            let inner = msgs_area.inner(Margin {
                vertical: 1,
                horizontal: 1,
            });

            let columns = Layout::horizontal([
                Constraint::Fill(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(inner);

            let content = columns[0];
            let scrollbar_col = columns[2];

            let max_lines = Some(5);

            let needle = self.message_needle.as_deref();

            // BUG: this does not appear to work:
            // filtered list breaks message selection logic
            let filtered: Vec<Message> = if state.message_search.is_filtered() {
                state
                    .message_search
                    .indices()
                    .iter()
                    .filter_map(|&idx| history.get(idx))
                    .cloned()
                    .collect()
            } else {
                history.to_vec()
            };

            // Render each message once; the ListItem line count IS the item
            // height, so the scrollbar and the list always agree.
            let visible = inner.height as usize;
            state.visible_page = visible;

            let mut item_heights: Vec<usize> = Vec::with_capacity(filtered.len());
            let mut total_lines = 0usize;
            let mut rendered_lines: Vec<Vec<LinkedLine>> = Vec::with_capacity(filtered.len());

            let items: Vec<ListItem> = filtered
                .iter()
                .map(|msg| {
                    let lines = message_lines(msg, content.width, max_lines, needle, self.frame());
                    item_heights.push(lines.len());
                    total_lines += lines.len();
                    let widgets: Vec<Line> = lines.iter().map(|line| line.line.clone()).collect();
                    rendered_lines.push(lines);
                    ListItem::new(widgets)
                })
                .collect();

            // A blurred window dims the whole list uniformly, so the selection
            // band is dropped: its colored background would fight the dim.
            let highlight = if !self.focused {
                Style::default()
            } else if self.focus == Focus::Chat {
                match tag {
                    "TG" => Style::default()
                        .bg(Color::LightBlue)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                    "WA" => Style::default()
                        .bg(Color::Green)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                    _ => Style::default()
                        .bg(Color::Yellow)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                }
            } else {
                Style::default().add_modifier(Modifier::REVERSED)
            };

            let list = List::new(items)
                .highlight_style(highlight)
                .highlight_symbol("> ");

            block.render(msgs_area, buf);
            StatefulWidget::render(list, content, buf, &mut state.message_list_state);

            let symbol_width = if state.message_list_state.selected().is_some() {
                2
            } else {
                0
            };
            let max_height = content.height as usize;
            let mut y = content.y;
            let mut drawn_rows = 0usize;

            for lines in rendered_lines
                .iter()
                .skip(state.message_list_state.offset())
            {
                if drawn_rows + lines.len() > max_height {
                    break;
                }
                for line in lines {
                    apply_line_links(line, buf, content, content.x + symbol_width, y);
                    y += 1;
                }
                drawn_rows += lines.len();
            }

            if total_lines > visible {
                let first_visible_item = state.message_list_state.offset();
                let scrollbar_position: usize = item_heights[..first_visible_item].iter().sum();
                let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight);
                let mut scrollbar_state = ScrollbarState::new(total_lines.saturating_sub(visible))
                    .position(scrollbar_position)
                    .viewport_content_length(visible);
                StatefulWidget::render(scrollbar, scrollbar_col, buf, &mut scrollbar_state);
            }
        } else if let Some(loading) = self.loading.filter(|l| l.area == LoadingArea::Chat) {
            let line = Line::from(vec![
                Span::styled(
                    spinner_symbol(self.frame()).to_string(),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!(" Loading {}... ", loading.context),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            let paragraph = Paragraph::new(line)
                .block(block)
                .alignment(Alignment::Center);
            paragraph.render(msgs_area, buf);
        } else {
            let hint = if state.selected_chat().is_some() {
                "Press Enter to open this chat"
            } else {
                "No chat selected. Use move keys + select key to open a chat. ? to open the keymap menu"
            };
            let paragraph = Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(Color::DarkGray),
            )))
            .block(block)
            .alignment(Alignment::Center);
            paragraph.render(msgs_area, buf);
        }

        // Every message span carries its own color (provider accent, sender
        // gray, search highlight), so the blur is applied as one patch over the
        // finished message area instead of per-span.
        if !self.focused {
            buf.set_style(msgs_area, blurred);
        }

        let compose_context = state
            .pending_edit
            .as_ref()
            .or(state.pending_reply.as_ref())
            .or_else(|| state.selected_message());

        let write_title = match compose_context {
            Some(msg) if state.pending_edit.is_some() => {
                format!(" Write - Editing {} ", msg.text.plain())
            }
            Some(msg) if state.pending_reply.is_some() => {
                format!(
                    " Write - Replying to '{}': {} ",
                    msg.sender,
                    msg.text.plain()
                )
            }
            _ => " Write ".to_string(),
        };

        self.write.set_block(
            Block::bordered()
                .title(write_title)
                .border_style(write_border),
        );

        if let (Some(row), Some((seconds, rms))) = (indicator_area, recording) {
            Paragraph::new(recording_line(seconds, rms, row.width))
                .alignment(Alignment::Right)
                .render(row, buf);
        }

        Widget::render(&*self.write, write_area, buf);
    }
}

/// One-row push-to-talk footer: a red ●, the elapsed time and a short level
/// bar whose fill tracks the recording's RMS, right-aligned to the tool row.
fn recording_line(seconds: u64, rms: f32, width: u16) -> Line<'static> {
    let label = format!(
        "Press the dismiss key to cancel; ● Rec {:02}:{:02} ",
        seconds / 60,
        seconds % 60
    );
    let bar_width = (width.saturating_sub(label.len() as u16)).clamp(1, 16) as usize;
    let filled = (rms.clamp(0.0, 1.0) * bar_width as f32).round() as usize;
    let bar = "█".repeat(filled);
    let bar = format!("{bar}{}", "░".repeat(bar_width - filled));

    Line::from(vec![
        Span::styled(
            label,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Span::styled(bar, Style::default().fg(Color::Red)),
    ])
}

/// Renders one message as one or more physical lines, word-wrapped to fit `width` columns.
/// If `max_lines` is set, output is capped and a "Press Enter for full message…" hint is added.
/// A reply indicator ("X replied") is rendered as a line above the message, and outgoing
/// messages that are still pending (or failed) are shown grayed out.
fn message_lines(
    message: &Message,
    width: u16,
    max_lines: Option<usize>,
    needle: Option<&str>,
    animation_frame: u8,
) -> Vec<LinkedLine> {
    let tag = message.chat_id.tag();
    let sender = if message.from_me {
        "You".to_string()
    } else {
        message.sender.clone()
    };

    let style = match sender.as_str() {
        "You" => match tag {
            "TG" => Style::default().fg(Color::Blue),
            "WA" => Style::default().fg(Color::Green),
            _ => Style::default().fg(Color::Yellow),
        },
        _ => Style::default().fg(Color::DarkGray),
    };

    let mut result: Vec<LinkedLine> = Vec::new();

    // Gray out messages that haven't been confirmed on the server yet.
    let pending_style = message.pending || message.failed;

    let normal_text = {
        if pending_style {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        }
    };

    if message.reply_to_id.is_some() {
        let who = if message.from_me {
            "You".to_string()
        } else {
            message.sender.clone()
        };

        result.push(
            Line::from(Span::styled(
                format!("  {who} replied"),
                style
                    .add_modifier(Modifier::ITALIC)
                    .add_modifier(Modifier::BOLD)
                    .add_modifier(Modifier::DIM),
            ))
            .into(),
        );
    }

    let status_suffix = if message.failed {
        if message.media.is_some() {
            String::from(" ⚠ upload failed")
        } else {
            String::from(" ⚠ failed")
        }
    } else if message.pending {
        if message.media.is_some() {
            format!(" … uploading {}", spinner_symbol(animation_frame))
        } else {
            String::from(" …")
        }
    } else {
        String::new()
    };

    let head = format!(
        "{sender} {}{status_suffix}",
        format_timestamp(message.timestamp)
    );

    let header_width = head.len();

    // A chunk is only "truncated" when word-wrapping had to cut a word short
    // and append `…`. Merely soft-wrapping a multi-word line is not truncation:
    // the full text is still in the list, so no hint line is warranted.
    let mut any_truncated = false;
    let available = width.saturating_sub(2) as usize;
    // The first body chunk shares the header line, so it wraps one `header`
    // width shorter than the continuation lines.
    let text_avail = available.saturating_sub(header_width + 2);

    // Physical body lines without the header. Media messages lead with the
    // media-type label ("Image:") on its own line; the caption follows below.
    // Plain text messages render the body text directly.
    let body_lines: Vec<LinkedLine> = match &message.media {
        Some(media) => {
            let caption = media
                .caption
                .as_ref()
                .map(trim_styled)
                .filter(|caption| !caption.is_empty());

            match caption.as_ref() {
                Some(caption) => {
                    // Media message: the media-type label leads on its own
                    // line ("Image:"); the caption follows below, wrapped to
                    // the full body width.
                    let mut lines: Vec<LinkedLine> = Vec::new();
                    lines.push(
                        Line::from(Span::styled(
                            format!("{}:", media.kind.label()),
                            normal_text
                                .fg(Color::Gray)
                                .add_modifier(Modifier::DIM)
                                .add_modifier(Modifier::BOLD)
                                .add_modifier(Modifier::ITALIC),
                        ))
                        .into(),
                    );

                    for text_line in styled_lines(caption) {
                        for chunk in wrap_styled(&text_line, available.max(1)) {
                            any_truncated |= chunk.truncated;
                            lines.push(body_spans(&chunk.spans, needle, normal_text));
                        }
                    }

                    lines
                }
                None => vec![
                    Line::from(vec![Span::styled(
                        match (message.pending, media.file_name.as_deref()) {
                            (true, Some(name)) => format!("{}: {name}", media.kind.label()),
                            _ => format!("{}, click to show", media.kind.label()),
                        },
                        style.add_modifier(Modifier::ITALIC),
                    )])
                    .into(),
                ],
            }
        }
        None => {
            let mut lines: Vec<LinkedLine> = Vec::new();
            let text_lines = styled_lines(&message.text);
            let mut text_lines = text_lines.iter();

            if let Some(first) = text_lines.next() {
                let first_chunks = if text_avail > 0 {
                    wrap_styled(first, text_avail)
                } else {
                    wrap_styled(first, available.max(1))
                };
                any_truncated |= first_chunks.iter().any(|chunk| chunk.truncated);
                for chunk in first_chunks {
                    lines.push(body_spans(&chunk.spans, needle, normal_text));
                }
            }

            for line in text_lines {
                for chunk in wrap_styled(line, available) {
                    any_truncated |= chunk.truncated;
                    lines.push(body_spans(&chunk.spans, needle, normal_text));
                }
            }
            lines
        }
    };

    let mut body_lines = body_lines.into_iter();
    if let Some(mut first) = body_lines.next() {
        let prefix_chars = head.chars().count() + 2;
        
        for link in &mut first.links {
            link.start += prefix_chars;
            link.end += prefix_chars;
        }

        let mut spans = vec![Span::styled(head, style), Span::raw("  ")];
        spans.extend(first.line.spans);
        result.push(LinkedLine {
            line: Line::from(spans),
            links: first.links,
        });

        result.extend(body_lines);
    } else {
        result.push(Line::from(vec![Span::styled(head, style), Span::raw("  ")]).into());
    }

    // Check if we need to truncate due to max_lines
    let hint_line = Line::from(Span::styled(
        "  Press Enter for full message…",
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
    ))
    .into();

    if let Some(max) = max_lines
        && result.len() > max
    {
        result.truncate(max);
        result.push(hint_line);
        return result;
    }

    if any_truncated {
        result.push(hint_line);
    }

    result
    // TODO:  make this better, 'right align' was not looking good
    //
    // if message.from_me {
    //     result
    //         // .into_iter()
    //         // .map(|line| line.alignment(Alignment::Right))
    //         // .collect()
    // } else {
    //     result
    // }
}

/// Convert styled runs into ratatui spans, overlaying the search highlight on
/// every case-insensitive occurrence of `needle`.
fn body_spans(runs: &[StyledRun], needle: Option<&str>, base: Style) -> LinkedLine {
    let links = line_links_from_runs(runs, 0);
    let chars: Vec<(char, TextStyle)> = runs
        .iter()
        .flat_map(|run| {
            let style = if run.link.is_some() {
                run.style
                    | TextStyle {
                        link: true,
                        ..TextStyle::default()
                    }
            } else {
                run.style
            };
            run.text.chars().map(move |ch| (ch, style))
        })
        .collect();

    let needle = needle.map(str::to_lowercase);
    let needle = needle.as_deref().filter(|n| !n.is_empty());
    let len = needle.map(|n| n.chars().count()).unwrap_or(0);
    let highlight = Style::default()
        .fg(Color::Black)
        .bg(Color::Yellow)
        .add_modifier(Modifier::BOLD);

    let mut styled_chars: Vec<(char, Style)> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let is_match = needle.is_some_and(|needle| {
            len > 0
                && i + len <= chars.len()
                && chars[i..i + len]
                    .iter()
                    .map(|(ch, _)| *ch)
                    .collect::<String>()
                    .to_lowercase()
                    == needle
        });
        if is_match {
            for &(ch, style) in &chars[i..i + len] {
                styled_chars.push((ch, apply_text_style(base, style).patch(highlight)));
            }
            i += len;
        } else {
            let (ch, style) = chars[i];
            styled_chars.push((ch, apply_text_style(base, style)));
            i += 1;
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current = String::new();
    let mut current_style: Option<Style> = None;
    for (ch, style) in styled_chars {
        if current_style == Some(style) {
            current.push(ch);
        } else {
            if let Some(previous) = current_style.replace(style) {
                spans.push(Span::styled(std::mem::take(&mut current), previous));
            }
            current.push(ch);
        }
    }
    if let Some(style) = current_style {
        spans.push(Span::styled(current, style));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    LinkedLine {
        line: Line::from(spans),
        links,
    }
}

/// Number of visual rows the Write box needs for the given text at `width` columns, counting
/// soft-wrapped lines with word-boundary wrapping.
fn write_visual_rows(lines: &[String], width: u16) -> usize {
    let wrap_width = width.saturating_sub(2) as usize;
    let mut count = 0;
    for line in lines {
        let chunks = wrap_text(line, wrap_width);
        count += chunks.len().max(1);
    }
    count.max(1)
}

/// Height of the Write box in rows: two border rows plus up to `max_lines` content rows, never
/// exceeding `area_height`.
fn write_box_height(content_rows: usize, max_lines: usize, area_height: u16) -> u16 {
    let rows = content_rows.clamp(1, max_lines.max(1));
    ((rows + 2) as u16).min(area_height)
}

pub(crate) fn format_timestamp(secs: i64) -> String {
    let Some(datetime) = chrono::DateTime::from_timestamp(secs, 0) else {
        return String::new();
    };
    datetime
        .with_timezone(&chrono::Local)
        .format("%d/%m/%Y %H:%M")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Chat, ChatId, MediaKind, MessageMedia, Text, TextLink, TextSpan};
    use crate::tui::chat::OpenChat;
    use ratatui::buffer::Cell;
    use ratatui::widgets::ListState;

    const PANE: Rect = Rect::new(0, 0, 40, 12);
    /// The message area spans every row but the three-row write box, inset by
    /// the chat block border.
    const MESSAGES: Rect = Rect::new(1, 1, 38, 8);
    /// Top-left corner cell of the write box border.
    const WRITE_BORDER: (u16, u16) = (0, 9);

    fn message(text: &str) -> Message {
        Message {
            message_id: "m".into(),
            chat_id: ChatId::Telegram(1),
            sender: "Alice".into(),
            author_id: None,
            text: text.into(),
            timestamp: 0,
            from_me: false,
            msg_actions: Vec::new(),
            media: None,
            reply_to_id: None,
            reply_ctx: None,
            pending: false,
            failed: false,
        }
    }

    fn media_message(kind: MediaKind, caption: Option<&str>) -> Message {
        let mut msg = message("ignored by the media render path");
        msg.media = Some(MessageMedia {
            kind,
            caption: caption.map(Into::into),
            file_name: None,
        });
        msg
    }

    fn plain_runs(text: &str) -> Vec<StyledRun> {
        vec![StyledRun {
            text: text.to_string(),
            style: TextStyle::default(),
            link: None,
        }]
    }

    fn styled_text(parts: &[(&str, TextStyle)]) -> Text {
        let mut plain = String::new();
        let mut spans = Vec::new();
        for &(part, style) in parts {
            let start = plain.chars().count();
            plain.push_str(part);
            let end = plain.chars().count();
            if style != TextStyle::default() {
                spans.push(TextSpan { start, end, style });
            }
        }
        Text::from_spans(plain, spans)
    }

    fn styled_message(parts: &[(&str, TextStyle)]) -> Message {
        let mut msg = message("");
        msg.text = styled_text(parts);
        msg
    }

    fn span_text<'a>(line: &'a Line<'static>, needle: &str) -> &'a Span<'static> {
        line.spans
            .iter()
            .find(|span| span.to_string().contains(needle))
            .unwrap_or_else(|| panic!("no span containing {needle:?} in {line:?}"))
    }

    /// One Telegram chat, selected and open, holding a single message.
    fn open_chat_state() -> ChatState {
        let chat = Chat {
            id: ChatId::Telegram(1),
            contact_name: "Alice".into(),
            last_message_ts: Some(0),
            status: None,
            fixed: false,
            scroll: 0,
            unread: false,
            unread_count: 0,
            verified: false,
        };

        ChatState {
            chat_list_state: ListState::default().with_selected(Some(0)),
            chats: vec![chat.clone()],
            open_chat: Some(OpenChat {
                chat,
                history: vec![message("hello there")],
                has_more_history: false,
            }),
            ..Default::default()
        }
    }

    /// Render the pane with an open chat and return the resulting buffer.
    fn render_pane(focus: Focus, focused: bool) -> Buffer {
        let mut state = open_chat_state();
        let mut write = TextArea::default();
        let mut buf = Buffer::empty(PANE);

        ChatWidget::new(
            focus,
            focused,
            &mut write,
            5,
            Line::default(),
            None,
            None,
            None,
            0,
        )
        .render(PANE, &mut buf, &mut state);

        buf
    }

    /// Every written cell of the message area, in row-major order.
    fn message_cells(buf: &Buffer) -> Vec<&Cell> {
        MESSAGES
            .positions()
            .map(|pos| &buf[pos])
            .filter(|cell| cell.symbol() != " ")
            .collect()
    }

    #[test]
    fn blurred_window_dims_every_message() {
        let buf = render_pane(Focus::Chat, false);
        let cells = message_cells(&buf);
        assert!(!cells.is_empty(), "the chat must have rendered messages");
        for cell in &cells {
            assert_eq!(cell.fg, Color::DarkGray, "cell {:?}", cell.symbol());
            assert!(cell.modifier.contains(Modifier::DIM), "cell not dim");
        }
    }

    #[test]
    fn focused_window_leaves_messages_alone() {
        let buf = render_pane(Focus::Chat, true);
        assert!(
            message_cells(&buf)
                .iter()
                .any(|cell| cell.fg != Color::DarkGray && !cell.modifier.contains(Modifier::DIM))
        );
    }

    #[test]
    fn write_box_is_only_styled_while_it_is_the_focused_pane() {
        let chat_focused = render_pane(Focus::Chat, true);
        assert_eq!(
            chat_focused[WRITE_BORDER].fg,
            Color::Reset,
            "focusing the chat must leave the write box unstyled"
        );
        assert!(
            chat_focused[(0, 0)].fg == Color::LightBlue,
            "the chat pane takes the provider accent instead"
        );

        let write_focused = render_pane(Focus::Write, true);
        assert_eq!(write_focused[WRITE_BORDER].fg, Color::LightBlue);
    }

    #[test]
    fn blurred_window_dims_the_write_box_border() {
        let buf = render_pane(Focus::Write, false);
        assert_eq!(buf[WRITE_BORDER].fg, Color::DarkGray);
        assert!(buf[WRITE_BORDER].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn message_lines_splits_on_newlines() {
        let lines = message_lines(&message("first\nsecond\nthird"), 80, None, None, 0);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].to_string().contains("Alice"));
        assert!(lines[0].to_string().contains("first"));
        assert_eq!(lines[1].to_string(), "second");
        assert_eq!(lines[2].to_string(), "third");
    }

    #[test]
    fn message_lines_empty_text_keeps_header() {
        let lines = message_lines(&message(""), 80, None, None, 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].to_string().contains("Alice"));
    }

    #[test]
    fn message_lines_media_with_caption_puts_label_on_its_own_line() {
        let msg = media_message(MediaKind::Image, Some("sunset over the lake"));
        let lines = message_lines(&msg, 80, None, None, 0);
        assert_eq!(lines.len(), 2, "media label line + caption line");
        let label_line = lines[0].to_string();
        assert!(
            label_line.contains(&format!("Alice {}  Image:", format_timestamp(0))),
            "the media-type label leads the first line, got: {label_line}"
        );
        assert!(
            !label_line.contains("sunset"),
            "the caption must not share the media label line, got: {label_line}"
        );
        let caption_line = lines[1].to_string();
        assert!(
            !caption_line.contains("ignored by the media render path"),
            "chat view renders `media`, not `message.text`, got: {caption_line}"
        );

        let italic: Vec<String> = lines[0]
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::ITALIC))
            .map(|s| s.to_string())
            .collect();
        assert_eq!(italic, ["Image:"], "colon stays attached to the label");

        let caption_span = lines[1]
            .spans
            .iter()
            .find(|s| s.to_string().contains("sunset"))
            .unwrap();
        assert!(
            !caption_span.style.add_modifier.contains(Modifier::ITALIC),
            "caption keeps the plain body style"
        );
    }

    #[test]
    fn pending_media_message_shows_the_filename_and_an_animated_uploading_label() {
        let mut msg = media_message(MediaKind::Image, None);
        msg.pending = true;
        msg.media.as_mut().unwrap().file_name = Some("photo.png".into());

        let lines = message_lines(&msg, 80, None, None, 1);

        let first = lines[0].to_string();
        assert!(
            first.contains("uploading") && first.contains(spinner_symbol(1)),
            "pending uploads get an animated label, got: {first}"
        );
        assert!(
            first.contains("Image: photo.png"),
            "the pending body names the file instead of saying click to show, got: {first}"
        );
    }

    #[test]
    fn message_lines_media_caption_wraps_beneath_the_label() {
        let msg = media_message(
            MediaKind::Image,
            Some("a long caption that wraps across several lines at this narrow width"),
        );
        let lines = message_lines(&msg, 20, None, None, 0);
        assert!(
            lines.len() >= 3,
            "label line + wrapped caption lines, got {}",
            lines.len()
        );
        assert!(lines[0].to_string().contains("Image:"));
        assert!(
            lines[1..].iter().all(|l| !l.to_string().contains("Image:")),
            "caption lines must not repeat the media label"
        );
    }

    #[test]
    fn message_lines_media_without_caption_shows_italic_fallback() {
        let msg = media_message(MediaKind::Image, None);
        let lines = message_lines(&msg, 80, None, None, 0);
        assert_eq!(lines.len(), 1);
        let body = lines[0].spans.last().unwrap();
        assert_eq!(body.to_string(), "Image, click to show");
        assert_eq!(body.style.fg, Some(Color::DarkGray));
        assert!(body.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn message_lines_plain_text_is_unaffected_by_media_path() {
        let msg = message("hello, nothing special");
        let lines = message_lines(&msg, 80, None, None, 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].to_string().contains("hello, nothing special"));
        assert!(lines[0].spans.last().unwrap().style.add_modifier.is_empty());
    }

    #[test]
    fn message_lines_word_wraps_long_text() {
        let msg = message("hello world this is a long line");
        let lines = message_lines(&msg, 20, None, None, 0);
        // Header "Alice 01-01 00:00" = 17 chars, text_avail = 20-2-17-2 = -1 → fallback
        // Should produce multiple lines
        assert!(lines.len() > 1);
    }

    #[test]
    fn message_lines_adds_hint_when_truncated() {
        let msg = message("abcdefghijklmnopqrstuvwxyz0123456789");
        let lines = message_lines(&msg, 10, None, None, 0);
        let last = lines.last().unwrap().to_string();
        assert!(last.contains("Press Enter"));
    }

    #[test]
    fn message_height_matches_line_count_for_height_mapping() {
        // The scrollbar height is the exact Line count from message_lines; the
        // two must never disagree.
        let msg = message("hello");
        assert_eq!(message_lines(&msg, 80, None, None, 0).len(), 1);
    }

    #[test]
    fn message_height_counts_reply_indicator_and_wrapped_lines() {
        let mut msg = message("some words that get soft-wrapped at this narrow width");
        msg.reply_to_id = Some("x".into());
        let count = message_lines(&msg, 20, None, None, 0).len();
        let plain = message_lines(
            &message("some words that get soft-wrapped at this narrow width"),
            20,
            None,
            None,
            0,
        )
        .len();
        assert_eq!(count, plain + 1, "reply indicator adds exactly one line");
    }

    #[test]
    fn message_height_caps_at_max_lines_with_hint() {
        let msg = message("a\nb\nc\nd\ne\nf");
        let lines = message_lines(&msg, 80, Some(5), None, 0);
        assert_eq!(lines.len(), 6, "5 content lines + the hint line");
        assert!(lines.last().unwrap().to_string().contains("Press Enter"));
    }

    #[test]
    fn write_box_height_single_line_is_three_rows() {
        assert_eq!(write_box_height(0, 5, 40), 3);
        assert_eq!(write_box_height(1, 5, 40), 3);
    }

    #[test]
    fn write_box_height_grows_with_lines() {
        assert_eq!(write_box_height(2, 5, 40), 4);
        assert_eq!(write_box_height(5, 5, 40), 7);
    }

    #[test]
    fn write_box_height_is_capped_by_max_lines() {
        assert_eq!(write_box_height(9, 5, 40), 7);
        assert_eq!(write_box_height(4, 2, 40), 4);
    }

    #[test]
    fn write_box_height_never_exceeds_area() {
        assert_eq!(write_box_height(5, 5, 4), 4);
        assert_eq!(write_box_height(5, 5, 2), 2);
    }

    #[test]
    fn write_visual_rows_counts_wrapped_lines() {
        assert_eq!(write_visual_rows(&["hello".into()], 10), 1);
        assert_eq!(write_visual_rows(&["hello world".into()], 5), 2);
        assert_eq!(write_visual_rows(&["hello".into(), "world".into()], 100), 2);
        assert_eq!(write_visual_rows(&["".into()], 10), 1);
    }

    #[test]
    fn body_spans_highlights_case_insensitive_matches() {
        let style = Style::default().fg(Color::Gray);
        let spans = body_spans(
            &plain_runs("say Hello then hello again"),
            Some("hello"),
            style,
        );
        assert_eq!(
            spans
                .line
                .spans
                .iter()
                .map(|s| s.to_string())
                .collect::<String>(),
            "say Hello then hello again"
        );
        let highlighted = spans
            .line
            .spans
            .iter()
            .filter(|s| s.style.bg == Some(Color::Yellow))
            .count();
        assert_eq!(highlighted, 2);
    }

    #[test]
    fn body_spans_without_needle_is_a_single_span() {
        let style = Style::default().fg(Color::Gray);
        let spans = body_spans(&plain_runs("plain text"), None, style);
        assert_eq!(spans.line.spans.len(), 1);
        assert_eq!(spans.line.spans[0].to_string(), "plain text");
        assert_eq!(spans.line.spans[0].style, style);
    }

    #[test]
    fn body_spans_ignores_empty_needle() {
        let style = Style::default().fg(Color::Gray);
        let spans = body_spans(&plain_runs("plain text"), Some(""), style);
        assert_eq!(spans.line.spans.len(), 1);
        assert_eq!(spans.line.spans[0].to_string(), "plain text");
    }

    #[test]
    fn message_lines_highlights_needle_occurrences_in_body() {
        let lines = message_lines(&message("say hello there"), 80, None, Some("hello"), 0);
        let highlighted = lines[0]
            .spans
            .iter()
            .filter(|s| s.style.bg == Some(Color::Yellow))
            .count();
        assert_eq!(highlighted, 1);
        assert!(lines[0].to_string().contains("hello"));
    }

    #[test]
    fn message_lines_renders_each_text_style() {
        let msg = styled_message(&[
            (
                "bold",
                TextStyle {
                    bold: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "italic",
                TextStyle {
                    italic: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "under",
                TextStyle {
                    underline: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "strike",
                TextStyle {
                    strikethrough: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "code",
                TextStyle {
                    code: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "link",
                TextStyle {
                    link: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "quote",
                TextStyle {
                    blockquote: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "spoiler",
                TextStyle {
                    spoiler: true,
                    ..Default::default()
                },
            ),
        ]);

        let lines = message_lines(&msg, 120, None, None, 0);
        assert_eq!(lines.len(), 1);

        let bold = span_text(&lines[0], "bold");
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let italic = span_text(&lines[0], "italic");
        assert!(italic.style.add_modifier.contains(Modifier::ITALIC));
        let under = span_text(&lines[0], "under");
        assert!(under.style.add_modifier.contains(Modifier::UNDERLINED));
        let strike = span_text(&lines[0], "strike");
        assert!(strike.style.add_modifier.contains(Modifier::CROSSED_OUT));
        let code = span_text(&lines[0], "code");
        assert_eq!(code.style.fg, Some(Color::Cyan));
        let link = span_text(&lines[0], "link");
        assert_eq!(link.style.fg, Some(Color::LightBlue));
        assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
        let quote = span_text(&lines[0], "quote");
        assert!(quote.style.add_modifier.contains(Modifier::DIM));
        assert!(quote.style.add_modifier.contains(Modifier::ITALIC));
        let spoiler = span_text(&lines[0], "spoiler");
        assert!(spoiler.style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn message_lines_preserves_styles_across_style_boundaries_and_wraps() {
        let split = styled_message(&[
            (
                "bold",
                TextStyle {
                    bold: true,
                    ..Default::default()
                },
            ),
            (
                "tail",
                TextStyle {
                    italic: true,
                    ..Default::default()
                },
            ),
        ]);
        let lines = message_lines(&split, 80, None, None, 0);
        assert!(
            span_text(&lines[0], "bold")
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        let tail = span_text(&lines[0], "tail");
        assert_eq!(tail.to_string(), "tail");
        assert!(tail.style.add_modifier.contains(Modifier::ITALIC));

        let wrapped = styled_message(&[
            (
                "alpha beta",
                TextStyle {
                    bold: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "gamma delta",
                TextStyle {
                    italic: true,
                    ..Default::default()
                },
            ),
        ]);
        let head_width = format!("Alice {}", format_timestamp(0)).len();
        // text_avail = width - 2 - (head_width + 2) = 18
        let width = (18 + head_width + 4) as u16;
        let lines = message_lines(&wrapped, width, None, None, 0);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].to_string().ends_with("alpha beta gamma"));
        let bold = span_text(&lines[0], "alpha beta");
        assert_eq!(bold.to_string(), "alpha beta");
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let gamma = span_text(&lines[0], "gamma");
        assert_eq!(gamma.to_string(), "gamma");
        assert!(gamma.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(lines[1].to_string(), "delta");
        assert!(
            lines[1]
                .spans
                .iter()
                .all(|span| span.style.add_modifier.contains(Modifier::ITALIC))
        );
    }

    #[test]
    fn message_lines_long_styled_word_truncates_with_a_styled_ellipsis_and_hint() {
        let msg = styled_message(&[(
            "abcdefghij",
            TextStyle {
                bold: true,
                ..Default::default()
            },
        )]);
        let lines = message_lines(&msg, 10, None, None, 0);
        assert_eq!(lines.len(), 2, "body line + truncation hint");
        assert!(lines[0].to_string().contains("abcdefg…"));
        let ellipsis = span_text(&lines[0], "…");
        assert_eq!(ellipsis.to_string(), "abcdefg…");
        assert!(ellipsis.style.add_modifier.contains(Modifier::BOLD));
        assert!(lines[1].to_string().contains("Press Enter"));
    }

    #[test]
    fn message_lines_retains_full_link_target_when_rendered_url_is_truncated() {
        let full_url = "https://example.com/some/very/long/path?query=value";
        let mut msg = message("");
        msg.text = Text::from_spans_and_links(
            full_url,
            [],
            [TextLink {
                start: 0,
                end: full_url.chars().count(),
                url: full_url.into(),
            }],
        );
        let lines = message_lines(&msg, 12, None, None, 0);
        assert_eq!(lines.len(), 2, "truncated body line + truncation hint");
        assert!(lines[0].to_string().contains('…'));
        assert!(!lines[0].to_string().contains(full_url));
        assert_eq!(lines[0].links.len(), 1);
        assert_eq!(lines[0].links[0].url, full_url);
        assert_eq!(lines[0].links[0].end - lines[0].links[0].start, 10);
        let link_span = span_text(&lines[0], "…");
        assert_eq!(link_span.style.fg, Some(Color::LightBlue));
        assert!(link_span.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn rendered_chat_cells_carry_full_osc8_link_target() {
        let full_url = "https://example.com/some/very/long/path?query=value";
        let mut state = open_chat_state();
        let mut msg = message("");
        msg.text = Text::from_spans_and_links(
            full_url,
            [],
            [TextLink {
                start: 0,
                end: full_url.chars().count(),
                url: full_url.into(),
            }],
        );
        state.open_chat.as_mut().unwrap().history = vec![msg];
        state.message_list_state.select(Some(0));

        let mut write = TextArea::default();
        let mut buf = Buffer::empty(PANE);
        ChatWidget::new(
            Focus::Chat,
            true,
            &mut write,
            5,
            Line::default(),
            None,
            None,
            None,
            0,
        )
        .render(PANE, &mut buf, &mut state);

        let symbols: Vec<&str> = MESSAGES.positions().map(|pos| buf[pos].symbol()).collect();
        let open = format!("\x1b]8;;{full_url}\x1b\\");
        assert!(
            symbols.iter().any(|symbol| symbol.contains(&open)),
            "rendered link cells should carry the full OSC 8 target"
        );
        assert!(
            symbols.iter().any(|symbol| symbol.contains('…')),
            "the visible label should still be truncated"
        );
    }

    #[test]
    fn message_lines_literal_ellipsis_does_not_add_a_truncation_hint() {
        let lines = message_lines(&message("hello…"), 80, None, None, 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].to_string().contains("hello…"));
    }

    #[test]
    fn message_lines_search_highlight_overlays_formatted_text() {
        let msg = styled_message(&[
            (
                "hello",
                TextStyle {
                    bold: true,
                    italic: true,
                    ..Default::default()
                },
            ),
            (" ", TextStyle::default()),
            (
                "world",
                TextStyle {
                    underline: true,
                    ..Default::default()
                },
            ),
        ]);
        let lines = message_lines(&msg, 80, None, Some("HELLO"), 0);
        let highlighted = span_text(&lines[0], "hello");
        assert_eq!(highlighted.to_string(), "hello");
        assert_eq!(highlighted.style.fg, Some(Color::Black));
        assert_eq!(highlighted.style.bg, Some(Color::Yellow));
        assert!(highlighted.style.add_modifier.contains(Modifier::BOLD));
        assert!(highlighted.style.add_modifier.contains(Modifier::ITALIC));

        let world = span_text(&lines[0], "world");
        assert_eq!(world.to_string(), "world");
        assert!(world.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(world.style.bg, None);
    }

    #[test]
    fn message_lines_renders_styled_multiline_text_per_line() {
        let msg = styled_message(&[
            (
                "first",
                TextStyle {
                    bold: true,
                    ..Default::default()
                },
            ),
            ("\n", TextStyle::default()),
            (
                "second",
                TextStyle {
                    italic: true,
                    ..Default::default()
                },
            ),
        ]);
        let lines = message_lines(&msg, 80, None, None, 0);
        assert_eq!(lines.len(), 2);
        let first = span_text(&lines[0], "first");
        assert!(first.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(lines[1].to_string(), "second");
        let second = span_text(&lines[1], "second");
        assert!(second.style.add_modifier.contains(Modifier::ITALIC));
        assert!(!second.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn message_lines_renders_wrapped_styled_media_caption() {
        let mut msg = media_message(MediaKind::Image, None);
        msg.media.as_mut().unwrap().caption = Some(styled_text(&[
            ("  ", TextStyle::default()),
            (
                "alpha beta",
                TextStyle {
                    bold: true,
                    ..Default::default()
                },
            ),
            (
                " gamma delta",
                TextStyle {
                    italic: true,
                    ..Default::default()
                },
            ),
        ]));

        let lines = message_lines(&msg, 14, None, None, 0);
        assert_eq!(lines.len(), 3, "media label + two wrapped caption lines");
        assert!(lines[0].to_string().contains("Image:"));
        assert_eq!(lines[1].to_string(), "alpha beta");
        assert!(
            lines[1]
                .spans
                .iter()
                .all(|span| span.style.add_modifier.contains(Modifier::BOLD))
        );
        assert_eq!(lines[2].to_string(), "gamma delta");
        assert!(
            lines[2]
                .spans
                .iter()
                .all(|span| span.style.add_modifier.contains(Modifier::ITALIC))
        );
    }

    #[test]
    fn scrollbar_thumb_reaches_bottom_when_scrolled_to_bottom() {
        let visible = 5u16;
        let content_height = 20usize;
        let max_scroll = content_height - visible as usize;
        let mut buf = Buffer::empty(Rect::new(0, 0, 1, visible));
        let mut state = ScrollbarState::new(max_scroll)
            .position(max_scroll)
            .viewport_content_length(visible as usize);
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .render(buf.area, &mut buf, &mut state);
        let symbols: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
        assert_eq!(symbols.last().copied(), Some("█"));
        assert_eq!(*symbols.first().unwrap(), "║");
    }

    #[test]
    fn scrollbar_thumb_starts_at_top_when_scrolled_to_top() {
        let visible = 5u16;
        let content_height = 20usize;
        let max_scroll = content_height - visible as usize;
        let mut buf = Buffer::empty(Rect::new(0, 0, 1, visible));
        let mut state = ScrollbarState::new(max_scroll)
            .position(0)
            .viewport_content_length(visible as usize);
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .render(buf.area, &mut buf, &mut state);
        let symbols: Vec<&str> = buf.content().iter().map(|c| c.symbol()).collect();
        assert_eq!(*symbols.first().unwrap(), "█");
    }
}
