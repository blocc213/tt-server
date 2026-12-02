//! In-memory development logs behind `/backendlog` and `/llmlog`.
//!
//! Subscribers wake on writes and read retained entries after their last delivered id.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fmt;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value};
use tokio::sync::broadcast;
use tracing::Subscriber;
use tracing_subscriber::layer::{Context, Layer};
use tt_adapter_provider_http::llm_exchange_view::{
    merge_stream_events, project_response_view, request_view,
};
use tt_application::dto::dev_observability_dto::{
    BackendLogEntryDto, ExchangeViewDto, LlmApiLogIndexEntryDto, LlmApiLogPreviewDto,
    LlmApiLogRawDto, LlmApiLogViewDto, LlmApiRawKindDto, RequestKindDto,
};

const BACKEND_LOG_BUFFER_LIMIT: usize = 800;
const BACKEND_LOG_MAX_MESSAGE_BYTES: usize = 3072;

/// Process-wide like the tracing subscriber that feeds it.
pub static BACKEND_LOGS: LazyLock<BackendLogStore> = LazyLock::new(|| BackendLogStore {
    next_id: AtomicU64::new(1),
    entries: Mutex::new(VecDeque::new()),
    changes: broadcast::Sender::new(1),
});

pub struct BackendLogStore {
    next_id: AtomicU64,
    entries: Mutex<VecDeque<BackendLogEntryDto>>,
    changes: broadcast::Sender<()>,
}

impl BackendLogStore {
    pub fn tail(&self, limit: usize) -> Vec<BackendLogEntryDto> {
        self.tail_after(0, limit)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn tail_after(&self, after: u64, limit: usize) -> Vec<BackendLogEntryDto> {
        let entries = self.entries.lock();
        let start = entries.partition_point(|entry| entry.id <= after);
        entries
            .range(start.max(entries.len().saturating_sub(limit))..)
            .cloned()
            .collect()
    }

    fn push(&self, level: String, target: String, mut message: String) {
        truncate_utf8(&mut message, BACKEND_LOG_MAX_MESSAGE_BYTES);
        let mut entries = self.entries.lock();
        // Allocate ids under the lock so a cursor never skips a concurrent write.
        entries.push_back(BackendLogEntryDto {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            level,
            target,
            message,
        });
        if entries.len() > BACKEND_LOG_BUFFER_LIMIT {
            entries.pop_front();
        }
        let _ = self.changes.send(());
    }
}

fn truncate_utf8(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes - 1;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.push('…');
}

pub struct BackendLogLayer;

impl<S: Subscriber> Layer<S> for BackendLogLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        // Forwarded browser logs belong to the frontend viewer.
        if metadata.target() == "frontend" {
            return;
        }
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        BACKEND_LOGS.push(
            metadata.level().to_string(),
            metadata.target().to_string(),
            visitor.into_message(),
        );
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl MessageVisitor {
    fn into_message(self) -> String {
        let fields = self.fields.join(" ");
        match (self.message, fields.is_empty()) {
            (Some(message), true) => message,
            (Some(message), false) => format!("{message} ({fields})"),
            (None, _) => fields,
        }
    }
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

pub struct LlmApiLogEntry {
    pub preview: LlmApiLogPreviewDto,
    pub raw: LlmApiLogRawDto,
}

/// Last `keep` LLM API exchanges (the user's `dev.llm_api_keep` setting).
// ponytail: memory-only, lost on restart; the desktop host persists to its log dir.
pub struct LlmApiLogStore {
    next_id: AtomicU64,
    keep: AtomicU64,
    entries: Mutex<VecDeque<LlmApiLogEntry>>,
    changes: broadcast::Sender<()>,
}

impl LlmApiLogStore {
    pub fn new(keep: u32) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            keep: AtomicU64::new(u64::from(keep)),
            entries: Mutex::new(VecDeque::new()),
            changes: broadcast::Sender::new(1),
        }
    }

    pub fn set_keep(&self, keep: u32) {
        self.keep.store(u64::from(keep), Ordering::Relaxed);
        self.enforce_keep(&mut self.entries.lock());
    }

    fn enforce_keep(&self, entries: &mut VecDeque<LlmApiLogEntry>) {
        let keep = self.keep.load(Ordering::Relaxed) as usize;
        while entries.len() > keep {
            entries.pop_front();
        }
    }

    /// Assigns the id under the lock so stored entries stay ordered by id.
    pub fn record(&self, mut entry: LlmApiLogEntry) {
        let mut entries = self.entries.lock();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        entry.preview.id = id;
        entry.raw.id = id;
        entries.push_back(entry);
        self.enforce_keep(&mut entries);
        if !entries.is_empty() {
            let _ = self.changes.send(());
        }
    }

    pub fn index(&self, limit: usize) -> Vec<LlmApiLogIndexEntryDto> {
        self.index_after(0, limit)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn index_after(&self, after: u64, limit: usize) -> Vec<LlmApiLogIndexEntryDto> {
        let entries = self.entries.lock();
        let start = entries.partition_point(|entry| entry.preview.id <= after);
        entries
            .range(start.max(entries.len().saturating_sub(limit))..)
            .map(|entry| {
                let p = &entry.preview;
                LlmApiLogIndexEntryDto {
                    id: p.id,
                    timestamp_ms: p.timestamp_ms,
                    level: p.level.clone(),
                    ok: p.ok,
                    source: p.source.clone(),
                    model: p.model.clone(),
                    endpoint: p.endpoint.clone(),
                    duration_ms: p.duration_ms,
                    stream: p.stream,
                }
            })
            .collect()
    }

    pub fn preview(&self, id: u64) -> Option<LlmApiLogPreviewDto> {
        self.find(id, |entry| entry.preview.clone())
    }

    pub fn raw(&self, id: u64) -> Option<LlmApiLogRawDto> {
        self.find(id, |entry| entry.raw.clone())
    }

    /// The structured view the request inspector shows, projected the way the
    /// desktop log store projects its persisted entries.
    pub fn view(&self, id: u64) -> Option<LlmApiLogViewDto> {
        self.find(id, |entry| {
            let preview = &entry.preview;
            // Server logs record Chat Completion only.
            let kind = RequestKindDto::Chat;
            let request_value =
                serde_json::from_str::<Value>(&entry.raw.request_raw).unwrap_or(Value::Null);
            let mut response = match entry.raw.response_raw_kind {
                Some(LlmApiRawKindDto::Json) => {
                    serde_json::from_str::<Value>(&entry.raw.response_raw)
                        .ok()
                        .map(|value| project_response_view(kind, &value, Some("")))
                }
                Some(LlmApiRawKindDto::Sse) => {
                    let events =
                        entry.raw.response_raw.lines().filter_map(|line| {
                            serde_json::from_str::<Map<String, Value>>(line).ok()
                        });
                    Some(project_response_view(
                        kind,
                        &merge_stream_events(kind, events),
                        None,
                    ))
                }
                None => None,
            };
            if let Some(error) = &preview.error_message {
                response.get_or_insert_default().error = Some(error.clone());
            }
            LlmApiLogViewDto {
                id: preview.id,
                timestamp_ms: preview.timestamp_ms,
                level: preview.level.clone(),
                ok: preview.ok,
                source: preview.source.clone(),
                model: preview.model.clone(),
                endpoint: preview.endpoint.clone(),
                duration_ms: preview.duration_ms,
                stream: preview.stream,
                response_raw_kind: preview.response_raw_kind,
                view: ExchangeViewDto {
                    request: request_view(kind, &request_value, None),
                    response,
                },
            }
        })
    }

    fn find<T>(&self, id: u64, map: impl FnOnce(&LlmApiLogEntry) -> T) -> Option<T> {
        self.entries
            .lock()
            .iter()
            .find(|entry| entry.preview.id == id)
            .map(map)
    }
}
