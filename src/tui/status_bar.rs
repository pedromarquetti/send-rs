use ratatui::prelude::*;
use ratatui::widgets::{Paragraph, Widget};


pub struct StatusBarWidget {
    curr_chat: Option<String>,
    status: Option<String>,
    keymap_hint: Option<String>,
}

impl StatusBarWidget {
    pub fn new(
        curr_chat: Option<String>,
        status: Option<String>,
        keymap_hint: Option<String>,
    ) -> Self {
        StatusBarWidget {
            curr_chat,
            status,
            keymap_hint,
        }
    }
}

impl Widget for StatusBarWidget {
    fn render(self, area: Rect, buf: &mut Buffer)
    where
        Self: Sized,
    {
        let hint = if let Some(hint) = self.keymap_hint {
            hint
        } else {
            String::from("")
        };

        let mut spans: Vec<Span<'_>> = Vec::new();
        if let Some(chat) = &self.curr_chat {
            spans.push(Span::styled(
                format!("[{chat}] "),
                Style::default().fg(Color::Cyan).bold(),
            ));
        }
        if let Some(status) = self.status {
            spans.push(Span::styled(status, Style::default().fg(Color::Yellow)));
        } else {
            spans.push(Span::styled(hint, Style::default().fg(Color::DarkGray)));
        }

        Paragraph::new(Line::from(spans)).render(area, buf);
    }
}
