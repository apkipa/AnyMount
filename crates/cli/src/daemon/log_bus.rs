use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

const MAX_LOG_ENTRIES: usize = 1000;
const LOG_BROADCAST_CAP: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub seq: u64,
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

pub struct LogBus {
    seq: AtomicU64,
    ring: Mutex<VecDeque<LogEntry>>,
    tx: broadcast::Sender<LogEntry>,
    log_file: Mutex<Option<std::fs::File>>,
}

impl fmt::Debug for LogBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogBus")
            .field("buffered", &self.ring.lock().len())
            .finish()
    }
}

impl LogBus {
    pub fn new(file_path: Option<PathBuf>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(LOG_BROADCAST_CAP);
        let file = file_path.and_then(|p| {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        });
        Arc::new(Self {
            seq: AtomicU64::new(1),
            ring: Mutex::new(VecDeque::with_capacity(MAX_LOG_ENTRIES)),
            tx,
            log_file: Mutex::new(file),
        })
    }

    pub fn push(&self, level: &str, target: &str, message: String) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let entry = LogEntry {
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            ts_ms,
            level: level.to_string(),
            target: target.to_string(),
            message,
        };
        if let Some(ref mut f) = *self.log_file.lock() {
            let _ = writeln!(
                f,
                "[{}] {:<5} {}: {}",
                entry.ts_ms, entry.level, entry.target, entry.message
            );
        }
        {
            let mut ring = self.ring.lock();
            if ring.len() >= MAX_LOG_ENTRIES {
                ring.pop_front();
            }
            ring.push_back(entry.clone());
        }
        let _ = self.tx.send(entry);
    }

    pub fn recent(&self, limit: usize) -> Vec<LogEntry> {
        let ring = self.ring.lock();
        let take = limit.min(ring.len());
        ring.iter().skip(ring.len() - take).cloned().collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<LogEntry> {
        self.tx.subscribe()
    }
}

/// `tracing_subscriber::Layer` feeding daemon events into [`LogBus`] for SSE & `anymount logs`.
#[derive(Debug, Clone)]
pub struct LogBusLayer {
    bus: Arc<LogBus>,
}

impl LogBusLayer {
    pub fn new(bus: Arc<LogBus>) -> Self {
        Self { bus }
    }
}

#[derive(Default)]
struct FieldCollector {
    message: Option<String>,
    fields: Vec<String>,
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(rendered);
        } else {
            self.fields.push(format!("{}={}", field.name(), rendered));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields.push(format!("{}={}", field.name(), value));
        }
    }
}

impl<S: Subscriber> Layer<S> for LogBusLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
        let mut msg = collector.message.unwrap_or_default();
        if !collector.fields.is_empty() {
            if !msg.is_empty() {
                msg.push(' ');
            }
            msg.push_str(&collector.fields.join(" "));
        }
        self.bus
            .push(meta.level().as_str(), meta.target(), msg);
    }
}
