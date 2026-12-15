//! Provider-neutral styled text.
//!
//! A [`Text`] keeps the plain string together with sorted, non-overlapping
//! style runs. Run ranges are character indices (`[start, end)`) into the plain
//! string, so slicing can never split a UTF-8 code point or surrogate pair.

// The shared type is wired into message/outbound payload fields in phase 2.

use std::{
    fmt::{self, Display},
    ops::{self, Deref},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};

fn is_false(value: &bool) -> bool {
    !*value
}

/// Provider-neutral formatting flags for a run of text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextStyle {
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strikethrough: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub code: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub code_block: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub blockquote: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub spoiler: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub link: bool,
}

impl ops::BitOr for TextStyle {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self {
            bold: self.bold || rhs.bold,
            italic: self.italic || rhs.italic,
            underline: self.underline || rhs.underline,
            strikethrough: self.strikethrough || rhs.strikethrough,
            code: self.code || rhs.code,
            code_block: self.code_block || rhs.code_block,
            blockquote: self.blockquote || rhs.blockquote,
            spoiler: self.spoiler || rhs.spoiler,
            link: self.link || rhs.link,
        }
    }
}

/// A normalized style run covering characters `[start, end)` of a [`Text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextSpan {
    pub start: usize,
    pub end: usize,
    #[serde(default)]
    pub style: TextStyle,
}

/// Text with optional provider-neutral formatting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Text {
    plain: String,
    spans: Vec<TextSpan>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TextRepr {
    Plain(String),
    Styled(StyledTextRepr),
}

#[derive(Deserialize)]
struct StyledTextRepr {
    text: String,
    #[serde(default)]
    spans: Vec<SpanRepr>,
}

#[derive(Deserialize)]
struct SpanRepr {
    start: i64,
    end: i64,
    #[serde(default)]
    style: TextStyle,
}

impl Text {
    /// Construct plain, unstyled text.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            plain: text.into(),
            spans: Vec::new(),
        }
    }

    /// Construct text from possibly overlapping or out-of-range runs.
    ///
    /// Zero-length, default-styled and out-of-range runs are dropped while
    /// partially out-of-range runs are clamped to the text length. Overlapping
    /// runs are split at every boundary and their styles OR-ed together;
    /// adjacent runs with the same style are merged.
    pub fn from_spans(text: impl Into<String>, spans: impl IntoIterator<Item = TextSpan>) -> Self {
        let plain = text.into();
        let char_len = plain.chars().count();
        let clipped: Vec<TextSpan> = spans
            .into_iter()
            .filter_map(|span| {
                if span.style == TextStyle::default() {
                    return None;
                }
                let end = span.end.min(char_len);
                (span.start < end).then_some(TextSpan {
                    start: span.start,
                    end,
                    style: span.style,
                })
            })
            .collect();

        if clipped.is_empty() {
            return Self {
                plain,
                spans: Vec::new(),
            };
        }

        let mut boundaries = Vec::with_capacity(clipped.len() * 2);
        for span in &clipped {
            boundaries.push(span.start);
            boundaries.push(span.end);
        }
        boundaries.sort_unstable();
        boundaries.dedup();

        let mut spans: Vec<TextSpan> = Vec::new();
        for bounds in boundaries.windows(2) {
            let start = bounds[0];
            let end = bounds[1];
            if start == end {
                continue;
            }
            let mut style = TextStyle::default();
            for span in &clipped {
                if span.start < end && span.end > start {
                    style = style | span.style;
                }
            }
            if style == TextStyle::default() {
                continue;
            }
            if let Some(last) = spans.last_mut()
                && last.end == start
                && last.style == style
            {
                last.end = end;
                continue;
            }
            spans.push(TextSpan { start, end, style });
        }

        Self { plain, spans }
    }

    /// The plain text without any formatting.
    pub fn plain(&self) -> &str {
        &self.plain
    }

    /// The plain text without any formatting.
    pub fn as_str(&self) -> &str {
        &self.plain
    }

    pub fn is_empty(&self) -> bool {
        self.plain.is_empty()
    }

    /// The normalized, sorted, non-overlapping style runs.
    pub fn spans(&self) -> &[TextSpan] {
        &self.spans
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.plain
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        &self.plain
    }
}

impl Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.plain)
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.plain == *other
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.plain == other
    }
}

impl PartialEq<String> for Text {
    fn eq(&self, other: &String) -> bool {
        self.plain == *other
    }
}

impl Serialize for Text {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.spans.is_empty() {
            return serializer.serialize_str(&self.plain);
        }

        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("text", &self.plain)?;
        map.serialize_entry("spans", &self.spans)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match TextRepr::deserialize(deserializer)? {
            TextRepr::Plain(text) => Ok(Text::new(text)),
            TextRepr::Styled(styled) => {
                let spans = styled.spans.into_iter().filter_map(|span| {
                    let start = usize::try_from(span.start).ok()?;
                    let end = usize::try_from(span.end).ok()?;
                    Some(TextSpan {
                        start,
                        end,
                        style: span.style,
                    })
                });
                Ok(Text::from_spans(styled.text, spans))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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

    fn span(start: usize, end: usize, style: TextStyle) -> TextSpan {
        TextSpan { start, end, style }
    }

    #[test]
    fn plain_text_round_trips_as_a_json_string() {
        let text = Text::from("hello world");
        let encoded = serde_json::to_string(&text).unwrap();
        assert_eq!(encoded, r#""hello world""#);

        let restored: Text = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, text);
        assert_eq!(restored, "hello world");
        assert!(restored.spans().is_empty());
    }

    #[test]
    fn legacy_plain_string_deserializes() {
        let restored: Text = serde_json::from_str(r#""legacy message""#).unwrap();
        assert_eq!(restored.plain(), "legacy message");
        assert!(restored.spans().is_empty());

        let option: Option<Text> = serde_json::from_str(r#""cached caption""#).unwrap();
        assert_eq!(option, Some(Text::from("cached caption")));
    }

    #[test]
    fn styled_text_round_trips_as_an_object() {
        let text = Text::from_spans("hello world", [span(0, 5, bold()), span(6, 11, italic())]);
        let value = serde_json::to_value(&text).unwrap();
        assert_eq!(
            value,
            json!({
                "text": "hello world",
                "spans": [
                    {"start": 0, "end": 5, "style": {"bold": true}},
                    {"start": 6, "end": 11, "style": {"italic": true}},
                ]
            })
        );

        let restored: Text = serde_json::from_value(value).unwrap();
        assert_eq!(restored, text);
    }

    #[test]
    fn ergonomic_plain_access_and_equality() {
        let text = Text::from(String::from("hello"));
        assert_eq!(text.plain(), "hello");
        assert_eq!(text.as_str(), "hello");
        assert_eq!(text.to_string(), "hello");
        assert_eq!(text.len(), 5);
        assert!(!text.is_empty());
        assert_eq!(text, "hello");
        assert_eq!(text, String::from("hello"));
        assert_eq!(&*text, "hello");
    }

    #[test]
    fn zero_length_default_and_out_of_range_spans_are_sanitized() {
        let text = Text::from_spans(
            "hello",
            [
                span(2, 2, bold()),
                span(4, 2, bold()),
                span(0, 2, TextStyle::default()),
                span(3, 100, italic()),
                span(99, 100, bold()),
            ],
        );

        assert_eq!(text.plain(), "hello");
        assert_eq!(text.spans(), &[span(3, 5, italic())]);
    }

    #[test]
    fn overlapping_spans_are_flattened_and_adjacent_identical_runs_merge() {
        let text = Text::from_spans("hello world", [span(0, 4, bold()), span(2, 5, italic())]);
        assert_eq!(
            text.spans(),
            &[
                span(0, 2, bold()),
                span(2, 4, bold() | italic()),
                span(4, 5, italic()),
            ]
        );

        let merged = Text::from_spans(
            "abcdef",
            [span(0, 2, bold()), span(2, 4, bold()), span(4, 6, italic())],
        );
        assert_eq!(merged.spans(), &[span(0, 4, bold()), span(4, 6, italic())]);
    }

    #[test]
    fn nested_styles_split_at_each_boundary() {
        let text = Text::from_spans("hello", [span(0, 5, bold()), span(1, 4, italic())]);
        assert_eq!(
            text.spans(),
            &[
                span(0, 1, bold()),
                span(1, 4, bold() | italic()),
                span(4, 5, bold()),
            ]
        );
    }

    #[test]
    fn unicode_spans_use_character_indices() {
        let text = Text::from_spans("a😀b", [span(1, 2, bold())]);
        assert_eq!(text.plain(), "a😀b");
        assert_eq!(text.spans(), &[span(1, 2, bold())]);

        let encoded = serde_json::to_string(&text).unwrap();
        let restored: Text = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, text);

        let clamped = Text::from_spans("a😀b", [span(1, 99, italic())]);
        assert_eq!(clamped.spans(), &[span(1, 3, italic())]);
    }

    #[test]
    fn invalid_deserialized_spans_are_clamped_or_dropped() {
        let restored: Text = serde_json::from_value(json!({
            "text": "a😀b",
            "spans": [
                {"start": -1, "end": 2, "style": {"bold": true}},
                {"start": 3, "end": 1, "style": {"bold": true}},
                {"start": 2, "end": 99, "style": {"italic": true}},
                {"start": 0, "end": 0, "style": {"underline": true}}
            ]
        }))
        .unwrap();

        assert_eq!(restored.plain(), "a😀b");
        assert_eq!(restored.spans(), &[span(2, 3, italic())]);
    }
}
