use crate::tracker::{IssueReference, TrackerFuture};

pub trait ThreadSurface: Send + Sync {
    // `marker` is the discussion's identity, stable across retries, so opening the
    // same ask twice is one discussion rather than two.
    fn open_thread<'a>(
        &'a self,
        issue: &'a IssueReference,
        marker: &'a str,
        body: &'a str,
    ) -> TrackerFuture<'a, ()>;

    // The agent's answer goes where the ask was put. `reply_marker` is the reply's
    // own stable identity, for the same reason.
    fn answer_thread<'a>(
        &'a self,
        issue: &'a IssueReference,
        marker: &'a str,
        reply_marker: &'a str,
        body: &'a str,
    ) -> TrackerFuture<'a, ()>;

    fn close_thread<'a>(
        &'a self,
        _marker: &'a str,
        _closed: bool,
        _resolving: Option<&'a str>,
    ) -> TrackerFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn has_thread<'a>(&'a self, marker: &'a str) -> TrackerFuture<'a, bool>;
}

pub fn thread_marker(task_id: &str, thread_id: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(task_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(thread_id.as_bytes());
    let hash = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    // Linear requires a v4 UUID for a comment id; providers that treat the marker
    // as text keep the same shape rather than growing a second convention.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}
