use ratatui::style::Style;

use super::palette;
use crate::task::ThreadKind;

pub struct ThreadView {
    pub label: &'static str,
    pub task_label: &'static str,
    pub symbol: char,
    pub tone: Style,
}

pub fn view(kind: ThreadKind) -> ThreadView {
    match kind {
        ThreadKind::ReadyForReview => ThreadView {
            label: "Ready to review",
            task_label: "Ready to review",
            symbol: '◆',
            tone: palette::good(),
        },
        ThreadKind::BlockingQuestion => ThreadView {
            label: "Blocked",
            task_label: "Needs you",
            symbol: '?',
            tone: palette::attention(),
        },
    }
}
