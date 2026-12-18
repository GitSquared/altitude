use std::time::{SystemTime, UNIX_EPOCH};

// A sign-in with less than this left is worth renewing now rather than mid-task.
pub const RENEW_WITHIN_MS: i64 = 15 * 60 * 1000;

// Where a sign-in stands, as the two facts its own provider read out of its own files:
// when it stops working, and whether using it can extend that. Nothing here classifies a
// sign-in into a named state — every question asked of it is a comparison, so a provider
// that reports different facts gets sensible answers without this layer learning about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expiry {
    pub expires_at_ms: i64,
}

impl Expiry {
    pub fn new(expires_at_ms: i64) -> Self {
        Self { expires_at_ms }
    }

    // Whether acting now is worth it: spent, or close enough that a task starting would
    // be the thing that spends it.
    pub fn is_due(self) -> bool {
        self.expires_at_ms <= now_ms() + RENEW_WITHIN_MS
    }

    // Whether this copy will outlast another, which is the whole of the rule for deciding
    // which of two copies of one credential to keep.
    pub fn outlasts(self, other: Self) -> bool {
        self.expires_at_ms > other.expires_at_ms
    }

    // Said in the terms the reader needs. Whether a spent sign-in can come back is the
    // provider's answer, not this one's: `renewable` and the last moment renewing works
    // are passed in by whoever asked it.
    pub fn describe(self, renewable: bool, renewable_until_ms: Option<i64>) -> String {
        let now = now_ms();
        let left = self.expires_at_ms - now;
        let access = match (left >= 0, renewable) {
            (true, _) => format!("expires in {}", span(left)),
            (false, true) => format!(
                "spent {} ago; renews when a sandbox next uses it",
                span(-left)
            ),
            (false, false) => format!("expired {} ago and cannot renew itself", span(-left)),
        };
        match renewable_until_ms {
            Some(until) if until > now => {
                format!("{access}; needs a new sign-in in {}", span(until - now))
            }
            // A harness that failed to refresh may write a deadline of its own, so the
            // end the reader can act on is the later of the two.
            Some(until) if left < 0 => format!(
                "ended {} ago; sign in again",
                span(now - until.max(self.expires_at_ms))
            ),
            Some(_) => format!("{access} and cannot renew; sign in again before then"),
            None => access,
        }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or_default()
}

fn span(millis: i64) -> String {
    let minutes = millis / 60_000;
    match minutes {
        m if m < 1 => "less than a minute".to_owned(),
        m if m < 60 => format!("{m}m"),
        m if m < 60 * 48 => format!("{}h", m / 60),
        m => format!("{}d", m / (60 * 24)),
    }
}
