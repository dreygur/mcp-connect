//! IDE requests waiting for the remote's reply.
//!
//! A request leaves this table exactly once: by its reply, a timeout, a
//! cancel, or shutdown. Whatever comes after that is dropped, so the IDE never
//! sees two answers for one id.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

struct Entry {
    id: Value,
    progress_token: Option<String>,
    touched: Arc<Notify>,
}

#[derive(Default)]
pub struct Pending {
    entries: Mutex<HashMap<String, Entry>>,
}

fn key(id: &Value) -> String {
    id.to_string()
}

impl Pending {
    /// Starts tracking `id`; the returned notify fires on each matching progress.
    pub fn insert(&self, id: &Value, progress_token: Option<&Value>) -> Arc<Notify> {
        let touched = Arc::new(Notify::new());
        let entry = Entry {
            id: id.clone(),
            progress_token: progress_token.map(key),
            touched: Arc::clone(&touched),
        };
        self.entries.lock().unwrap().insert(key(id), entry);
        touched
    }

    /// Stops tracking `id`; true if it was still waiting.
    pub fn take(&self, id: &Value) -> bool {
        self.entries.lock().unwrap().remove(&key(id)).is_some()
    }

    /// Restarts the timer of the request that owns `token`.
    pub fn touch(&self, token: &Value) {
        let token = key(token);
        let entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.values().find(|e| e.progress_token.as_deref() == Some(token.as_str())) {
            entry.touched.notify_one();
        }
    }

    /// Every id still waiting, emptying the table.
    pub fn drain(&self) -> Vec<Value> {
        self.entries.lock().unwrap().drain().map(|(_, e)| e.id).collect()
    }
}
