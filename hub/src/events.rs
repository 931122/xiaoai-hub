use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Local;
use serde::Serialize;
use tokio::sync::Mutex;

const MAX_EVENTS: usize = 120;

#[derive(Debug, Clone, Serialize)]
pub struct ActivityEvent {
    pub id: u64,
    pub ts: String,
    pub speaker: String,
    pub kind: String,
    pub text: String,
}

pub struct EventLog {
    next_id: AtomicU64,
    items: Mutex<VecDeque<ActivityEvent>>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            items: Mutex::new(VecDeque::with_capacity(MAX_EVENTS)),
        }
    }

    pub async fn push(&self, speaker: impl Into<String>, kind: impl Into<String>, text: impl Into<String>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ev = ActivityEvent {
            id,
            ts: Local::now().format("%H:%M:%S").to_string(),
            speaker: speaker.into(),
            kind: kind.into(),
            text: text.into(),
        };
        let mut guard = self.items.lock().await;
        if guard.len() >= MAX_EVENTS {
            guard.pop_front();
        }
        guard.push_back(ev);
    }

    pub async fn list_since(&self, since_id: u64) -> Vec<ActivityEvent> {
        let guard = self.items.lock().await;
        guard
            .iter()
            .filter(|e| e.id > since_id)
            .cloned()
            .collect()
    }
}
