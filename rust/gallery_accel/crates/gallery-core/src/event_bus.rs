//! In-process broadcast event bus backing `/api/events/stream` SSE updates.
//!
//! Uses a bounded `tokio::sync::broadcast` channel (capacity 256) with lag
//! accounting so slow SSE consumers never back-pressure background workers or
//! HTTP mutation handlers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

/// Default bounded capacity for the process-wide broadcast channel.
pub const EVENT_BUS_CAPACITY: usize = 256;

/// SSE event type name for background task state / progress updates.
pub const EVENT_TASK: &str = "task";
/// SSE event type name for system notification dispatches.
pub const EVENT_NOTIFICATION: &str = "notification";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GalleryEvent {
    pub id: u64,
    pub event_type: String,
    pub timestamp: f64,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventBusStats {
    pub published_total: u64,
    pub lagged_total: u64,
    pub subscribers: usize,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<GalleryEvent>,
    next_id: Arc<AtomicU64>,
    published_total: Arc<AtomicU64>,
    lagged_total: Arc<AtomicU64>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self::with_capacity(EVENT_BUS_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Self {
            tx,
            next_id: Arc::new(AtomicU64::new(1)),
            published_total: Arc::new(AtomicU64::new(0)),
            lagged_total: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Publish an event to all current subscribers. Succeeds even when zero
    /// subscribers are listening and returns the monotonic event ID.
    pub fn publish(&self, event_type: impl Into<String>, payload: Value) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.published_total.fetch_add(1, Ordering::Relaxed);
        let event = GalleryEvent {
            id,
            event_type: event_type.into(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            payload,
        };
        let _ = self.tx.send(event);
        id
    }

    pub fn publish_task(&self, payload: Value) -> u64 {
        self.publish(EVENT_TASK, payload)
    }

    pub fn publish_notification(&self, payload: Value) -> u64 {
        self.publish(EVENT_NOTIFICATION, payload)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<GalleryEvent> {
        self.tx.subscribe()
    }

    /// Record events skipped by a lagging receiver so `/metrics` can surface
    /// back-pressure without dropping the stream.
    pub fn record_lagged(&self, skipped: u64) {
        if skipped > 0 {
            self.lagged_total.fetch_add(skipped, Ordering::Relaxed);
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn stats(&self) -> EventBusStats {
        EventBusStats {
            published_total: self.published_total.load(Ordering::Relaxed),
            lagged_total: self.lagged_total.load(Ordering::Relaxed),
            subscribers: self.tx.receiver_count(),
        }
    }
}
