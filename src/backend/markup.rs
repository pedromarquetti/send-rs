//! Canonical markdown-like markup for [`Text`].
//!
//! The same small syntax is used for WhatsApp's wire text and for the TUI
//! compose/edit box: `*bold*`, `_italic_`, `~strikethrough~`, `` `code` ``,
//! ```` ```code block``` ```` and `> ` blockquote line prefixes. Unmatched or
//! invalid markers stay literal.

use super::{Text, TextSpan, TextStyle};

impl Text {
    /// Parse canonical markdown-like markup into styled text.
    pub fn from_markup(markup: &str) -> Self {
        parse_markup(markup)
    }

    /// Serialize styled text into the canonical markdown-like markup.
    // Each backend still sends plain text until the outbound phase; the TUI
    // edit loader will use this serializer then.
    #[allow(dead_code)]
    pub fn to_markup(&self) -> String {
        serialize_markup(self)
    }
}

/// Parse canonical markdown-like markup into styled text.
///
/// This method converts &str to [`Text`] 
pub fn parse_markup(input: &str) -> Text {
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0;
    let mut line_quote = false;
    let mut out: Vec<(char, TextStyle)> = Vec::with_capacity(chars.len());
    parse_seq(
        &chars,
        &mut pos,
        TextStyle::default(),
        None,
        &mut line_quote,
        &mut out,
    );
    styled_chars_to_text(out)
}

/// Serialize styled text into canonical markdown-like markup.
#[allow(dead_code)]
pub fn serialize_markup(text: &Text) -> String {
    let chars: Vec<char> = text.plain().chars().collect();
    let mut styles = vec![TextStyle::default(); chars.len()];

    for span in text.spans() {
        let start = span.start.min(chars.len());
        let end = span.end.min(chars.len());
        for slot in &mut styles[start..end] {
            *slot = *slot | span.style;
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut active = (false, false, false, 0u8);

    for (idx, ch) in chars.iter().copied().enumerate() {
        let style = styles[idx];
        let at_line_start = idx == 0 || chars[idx - 1] == '\n';
        if at_line_start && ch != '\n' && style.blockquote {
            out.push_str("> ");
        }

        let code_kind = if style.code_block {
            2
        } else if style.code {
            1
        } else {
            0
        };
        let next = (style.bold, style.italic, style.strikethrough, code_kind);
        if next != active {
            close_markers(&mut out, active);
            open_markers(&mut out, next);
            active = next;
        }
        out.push(ch);
    }

    close_markers(&mut out, active);
    out
}

fn open_markers(out: &mut String, (bold, italic, strike, code): (bool, bool, bool, u8)) {
    if bold {
        out.push('*');
    }
    if italic {
        out.push('_');
    }
    if strike {
        out.push('~');
    }
    match code {
        1 => out.push('`'),
        2 => out.push_str("```"),
        _ => {}
    }
}

fn close_markers(out: &mut String, (bold, italic, strike, code): (bool, bool, bool, u8)) {
    match code {
        1 => out.push('`'),
        2 => out.push_str("```"),
        _ => {}
    }
    if strike {
        out.push('~');
    }
    if italic {
        out.push('_');
    }
    if bold {
        out.push('*');
    }
}

/// Function that parses the sequence of chars. Used to determine boundaries
fn parse_seq(
    chars: &[char],
    pos: &mut usize,
    style: TextStyle,
    closing: Option<char>,
    line_quote: &mut bool,
    out: &mut Vec<(char, TextStyle)>,
) -> bool {
    let content_start = out.len();

    while *pos < chars.len() {
        if (*pos == 0 || chars[*pos - 1] == '\n')
            && chars[*pos] == '>'
            && chars.get(*pos + 1) == Some(&' ')
        {
            *pos += 2;
            *line_quote = true;
            continue;
        }

        let ch = chars[*pos];

        if Some(ch) == closing {
            let preceded_non_ws =
                out.len() > content_start && out.last().is_some_and(|(c, _)| !c.is_whitespace());
            if preceded_non_ws {
                *pos += 1;
                return true;
            }
            push_char(out, ch, style, line_quote);
            *pos += 1;
            continue;
        }

        if ch == '`' && chars.get(*pos + 1) == Some(&'`') && chars.get(*pos + 2) == Some(&'`') {
            let mut close = None;
            let mut j = *pos + 3;
            while j + 2 < chars.len() {
                if chars[j] == '`' && chars[j + 1] == '`' && chars[j + 2] == '`' {
                    close = Some(j);
                    break;
                }
                j += 1;
            }

            if let Some(close) = close
                && close > *pos + 3
            {
                let block_style = style
                    | TextStyle {
                        code_block: true,
                        ..TextStyle::default()
                    };
                *pos += 3;
                while *pos < close {
                    let c = chars[*pos];
                    push_char(out, c, block_style, line_quote);
                    *pos += 1;
                }
                *pos = close + 3;
                continue;
            }

            for _ in 0..3 {
                let c = chars[*pos];
                push_char(out, c, style, line_quote);
                *pos += 1;
            }
            continue;
        }

        if ch == '`' {
            let can_open = chars
                .get(*pos + 1)
                .is_some_and(|next| !next.is_whitespace());
            if can_open {
                let mut close = *pos + 2;
                while close < chars.len() && chars[close] != '`' {
                    close += 1;
                }
                if close < chars.len() && !chars[close - 1].is_whitespace() {
                    let code_style = style
                        | TextStyle {
                            code: true,
                            ..TextStyle::default()
                        };
                    *pos += 1;
                    while *pos < close {
                        let c = chars[*pos];
                        push_char(out, c, code_style, line_quote);
                        *pos += 1;
                    }
                    *pos = close + 1;
                    continue;
                }
            }

            push_char(out, ch, style, line_quote);
            *pos += 1;
            continue;
        }

        let marker_style = match ch {
            '*' => Some(TextStyle {
                bold: true,
                ..TextStyle::default()
            }),
            '_' => Some(TextStyle {
                italic: true,
                ..TextStyle::default()
            }),
            '~' => Some(TextStyle {
                strikethrough: true,
                ..TextStyle::default()
            }),
            _ => None,
        };

        if let Some(marker_style) = marker_style {
            let already_active = match ch {
                '*' => style.bold,
                '_' => style.italic,
                '~' => style.strikethrough,
                _ => false,
            };
            let can_open = !already_active
                && chars
                    .get(*pos + 1)
                    .is_some_and(|next| !next.is_whitespace());
            if can_open {
                let saved_pos = *pos;
                let saved_len = out.len();
                let saved_quote = *line_quote;
                *pos += 1;
                if parse_seq(chars, pos, style | marker_style, Some(ch), line_quote, out) {
                    continue;
                }
                *pos = saved_pos;
                out.truncate(saved_len);
                *line_quote = saved_quote;
            }
            push_char(out, ch, style, line_quote);
            *pos += 1;
            continue;
        }

        push_char(out, ch, style, line_quote);
        *pos += 1;
    }

    closing.is_none()
}

fn push_char(out: &mut Vec<(char, TextStyle)>, ch: char, style: TextStyle, line_quote: &mut bool) {
    let char_style = if *line_quote && ch != '\n' {
        style
            | TextStyle {
                blockquote: true,
                ..TextStyle::default()
            }
    } else {
        style
    };
    out.push((ch, char_style));
    if ch == '\n' {
        *line_quote = false;
    }
}

fn styled_chars_to_text(out: Vec<(char, TextStyle)>) -> Text {
    let mut plain = String::with_capacity(out.len());
    let mut spans: Vec<TextSpan> = Vec::new();

    for (idx, (ch, style)) in out.into_iter().enumerate() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: usize, end: usize, style: TextStyle) -> TextSpan {
        TextSpan { start, end, style }
    }

    fn bold() -> TextStyle {
        TextStyle {
            bold: true,
            ..TextStyle::default()
        }
    }

    fn text(plain: &str, spans: &[TextSpan]) -> Text {
        Text::from_spans(plain, spans.to_vec())
    }

    #[test]
    fn parses_basic_inline_markers() {
        let parsed = Text::from_markup("*bold* _italic_ ~strike~ `code`");
        assert_eq!(parsed.plain(), "bold italic strike code");
        assert_eq!(
            parsed.spans(),
            &[
                span(0, 4, bold()),
                span(
                    5,
                    11,
                    TextStyle {
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    12,
                    18,
                    TextStyle {
                        strikethrough: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    19,
                    23,
                    TextStyle {
                        code: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn parses_code_blocks_and_multiline_content() {
        let parsed = Text::from_markup("before ```line1\n*not bold* line2``` after");
        assert_eq!(parsed.plain(), "before line1\n*not bold* line2 after");
        assert_eq!(
            parsed.spans(),
            &[span(
                7,
                29,
                TextStyle {
                    code_block: true,
                    ..TextStyle::default()
                }
            )]
        );
    }

    #[test]
    fn parses_blockquote_lines_and_nested_styles() {
        let parsed = Text::from_markup("> *bold* and _italic_\nplain\n> ~strike~");
        assert_eq!(parsed.plain(), "bold and italic\nplain\nstrike");
        assert_eq!(
            parsed.spans(),
            &[
                span(
                    0,
                    4,
                    TextStyle {
                        bold: true,
                        blockquote: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    4,
                    9,
                    TextStyle {
                        blockquote: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    9,
                    15,
                    TextStyle {
                        italic: true,
                        blockquote: true,
                        ..TextStyle::default()
                    }
                ),
                span(
                    22,
                    28,
                    TextStyle {
                        strikethrough: true,
                        blockquote: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn nested_different_styles_use_union_and_split() {
        let parsed = Text::from_markup("*bold _both_ bold*");
        assert_eq!(parsed.plain(), "bold both bold");
        assert_eq!(
            parsed.spans(),
            &[
                span(0, 5, bold()),
                span(
                    5,
                    9,
                    TextStyle {
                        bold: true,
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
                span(9, 14, bold()),
            ]
        );
    }

    #[test]
    fn unmatched_and_invalid_markers_stay_literal() {
        let parsed = Text::from_markup("a *b c _d ~e `f ```g");
        assert_eq!(parsed.plain(), "a *b c _d ~e `f ```g");
        assert!(parsed.spans().is_empty());

        let whitespace = Text::from_markup("* bold * _italic _ ~strike ~ `code `");
        assert_eq!(whitespace.plain(), "* bold * _italic _ ~strike ~ `code `");
        assert!(whitespace.spans().is_empty());
    }

    #[test]
    fn code_content_does_not_parse_markers_or_quotes() {
        let inline = Text::from_markup("`*bold* _italic_ > quote`");
        assert_eq!(inline.plain(), "*bold* _italic_ > quote");
        assert_eq!(
            inline.spans(),
            &[span(
                0,
                23,
                TextStyle {
                    code: true,
                    ..TextStyle::default()
                }
            )]
        );

        let block = Text::from_markup("```\n> *bold*\n```");
        assert_eq!(block.plain(), "\n> *bold*\n");
        assert_eq!(
            block.spans(),
            &[span(
                0,
                10,
                TextStyle {
                    code_block: true,
                    ..TextStyle::default()
                }
            )]
        );
    }

    #[test]
    fn unicode_markers_use_character_offsets() {
        let parsed = Text::from_markup("😀 *café* _日本語_");
        assert_eq!(parsed.plain(), "😀 café 日本語");
        assert_eq!(
            parsed.spans(),
            &[
                span(2, 6, bold()),
                span(
                    7,
                    10,
                    TextStyle {
                        italic: true,
                        ..TextStyle::default()
                    }
                ),
            ]
        );
    }

    #[test]
    fn serializer_round_trips_supported_styles() {
        let original = text(
            "plain bold italic strike code\nquote",
            &[
                span(6, 10, bold()),
                span(
                    11,
                    17,
                    TextStyle {
                        italic: true,
                        ..TextStyle::default()
                    },
                ),
                span(
                    18,
                    24,
                    TextStyle {
                        strikethrough: true,
                        ..TextStyle::default()
                    },
                ),
                span(
                    25,
                    29,
                    TextStyle {
                        code: true,
                        ..TextStyle::default()
                    },
                ),
                span(
                    30,
                    35,
                    TextStyle {
                        blockquote: true,
                        ..TextStyle::default()
                    },
                ),
            ],
        );
        let markup = original.to_markup();
        assert_eq!(markup, "plain *bold* _italic_ ~strike~ `code`\n> quote");
        assert_eq!(Text::from_markup(&markup), original);
    }

    #[test]
    fn serializer_uses_deterministic_nesting_and_handles_blocks() {
        let nested = text(
            "both",
            &[span(
                0,
                4,
                TextStyle {
                    bold: true,
                    italic: true,
                    ..TextStyle::default()
                },
            )],
        );
        assert_eq!(nested.to_markup(), "*_both_*");
        assert_eq!(Text::from_markup(&nested.to_markup()), nested);

        let block = text(
            "code\nblock",
            &[span(
                0,
                10,
                TextStyle {
                    code_block: true,
                    ..TextStyle::default()
                },
            )],
        );
        assert_eq!(block.to_markup(), "```code\nblock```");
        assert_eq!(Text::from_markup(&block.to_markup()), block);

        let transition = text(
            "ab",
            &[
                span(
                    0,
                    1,
                    TextStyle {
                        bold: true,
                        italic: true,
                        ..TextStyle::default()
                    },
                ),
                span(
                    1,
                    2,
                    TextStyle {
                        italic: true,
                        ..TextStyle::default()
                    },
                ),
            ],
        );
        assert_eq!(transition.to_markup(), "*_a_*_b_");
        assert_eq!(Text::from_markup(&transition.to_markup()), transition);
    }
}
