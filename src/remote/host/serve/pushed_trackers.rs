use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use crate::{
    config::Config,
    credentials::Service,
    task::TrackerHost,
    tracker::{self, TrackerProvider},
};

pub(super) struct PushedTrackers {
    config: Config,
    opened: Mutex<HashMap<(String, String), Opened>>,
}

struct Opened {
    tracker: Arc<dyn TrackerProvider>,
    signed_in_at: Option<SystemTime>,
}

impl PushedTrackers {
    pub(super) fn new(config: Config) -> Self {
        Self {
            config,
            opened: Mutex::new(HashMap::new()),
        }
    }
}

impl TrackerHost for PushedTrackers {
    fn connectable(&self, operator: &str, credential: &str) -> Option<Arc<dyn TrackerProvider>> {
        let Service::Tracker(kind) = Service::from_id(credential)? else {
            return None;
        };
        let directory = self
            .config
            .for_operator(operator)
            .ok()?
            .profile_dir(credential);
        tracker::provider(kind, &directory)
    }

    fn for_credential(&self, operator: &str, credential: &str) -> Option<Arc<dyn TrackerProvider>> {
        let Service::Tracker(kind) = Service::from_id(credential)? else {
            return None;
        };
        let key = (operator.to_owned(), credential.to_owned());
        if let Some(opened) = self.opened.lock().ok()?.get(&key)
            && opened.signed_in_at == opened.tracker.sign_in_changed_at()
        {
            return Some(Arc::clone(&opened.tracker));
        }
        let directory = self
            .config
            .for_operator(operator)
            .ok()?
            .profile_dir(credential);
        let tracker = tracker::provider(kind, &directory)?;
        // A peer that pushed a tracker profile without signing in has nothing to
        // report through, and is not an error worth warning about every pass.
        if !tracker.is_signed_in() {
            return None;
        }
        let signed_in_at = tracker.sign_in_changed_at();
        self.opened.lock().ok()?.insert(
            key,
            Opened {
                tracker: Arc::clone(&tracker),
                signed_in_at,
            },
        );
        Some(tracker)
    }
}
