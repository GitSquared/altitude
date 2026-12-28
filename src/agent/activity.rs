#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    Speech,
    Thinking,
    Remote,
    // The machine's own news: it started, it is waiting on something, the sandbox
    // moved, a run stopped. It is the one kind marked with the mountain, so a reader
    // can tell what altitude did from what the agent said.
    Altitude,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activity {
    pub text: String,
    pub kind: ActivityKind,
}

impl Activity {
    pub fn remote(text: String) -> Self {
        Self {
            text,
            kind: ActivityKind::Remote,
        }
    }

    pub fn altitude(text: String) -> Self {
        Self {
            text,
            kind: ActivityKind::Altitude,
        }
    }
}

pub(super) fn narration(text: &str) -> Option<Activity> {
    speaking(text).map(|said| Activity {
        text: said,
        kind: ActivityKind::Speech,
    })
}

pub(super) fn thinking(text: &str) -> Option<Activity> {
    speaking(text).map(|thought| Activity {
        text: thought,
        kind: ActivityKind::Thinking,
    })
}

fn speaking(text: &str) -> Option<String> {
    let said = text.trim();
    (!said.is_empty()).then(|| said.to_owned())
}
