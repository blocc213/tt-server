//! Readable views of LLM API exchanges as providers put them on the wire: the
//! request inspector, the request preview and the LLM API log viewer all project
//! through here, so every host shows a request the same way.

mod projection;
mod reasoning;
mod render;
mod stream;
#[cfg(test)]
mod tests;
mod text_completion;
mod wire;

pub use projection::{project_request_view, project_response_view};
pub use render::{render_request_readable, render_response_readable};
pub use stream::merge_stream_events;
pub use wire::{extract_model, format_endpoint, format_request_url, pretty_json, wire_log_payload};

use std::borrow::Cow;

use serde_json::Value;
use tt_contracts::observability::{
    ChatCompletionRequestPreviewDto, ExchangeViewDto, RequestDescriptionDto, RequestKindDto,
    RequestViewDto,
};
use tt_ports::repositories::chat_completion_repository::ChatCompletionSource;

/// What a log keeps of a request. Recording and the request preview both start
/// here, so a previewed request reads exactly like the logged one.
pub struct LoggedRequest<'a> {
    pub source: String,
    pub endpoint: String,
    pub model: Option<String>,
    pub body: Cow<'a, Value>,
    /// Absent when request construction fails.
    pub http: Option<RequestDescriptionDto>,
}

impl<'a> LoggedRequest<'a> {
    pub fn new(
        source: String,
        base_url: &str,
        endpoint_path: &str,
        payload: &Value,
        body: Cow<'a, Value>,
        http: Option<RequestDescriptionDto>,
    ) -> Self {
        let endpoint = http
            .as_ref()
            .map(|http| format_request_url(&http.url))
            .unwrap_or_else(|| format_endpoint(base_url, endpoint_path));
        Self {
            source,
            endpoint,
            model: extract_model(payload),
            body: wire_log_payload(body),
            http,
        }
    }

    pub fn raw(&self) -> String {
        pretty_json(&self.body)
    }
}

pub fn request_view(
    kind: RequestKindDto,
    payload: &Value,
    http: Option<RequestDescriptionDto>,
) -> RequestViewDto {
    RequestViewDto {
        http,
        ..project_request_view(kind, payload)
    }
}

pub fn preview_chat_completion_request(
    source: ChatCompletionSource,
    base_url: &str,
    endpoint_path: &str,
    payload: &Value,
    body: &Value,
    http: RequestDescriptionDto,
) -> ChatCompletionRequestPreviewDto {
    let request = LoggedRequest::new(
        source.key().to_string(),
        base_url,
        endpoint_path,
        payload,
        Cow::Borrowed(body),
        Some(http),
    );
    let request_raw = request.raw();
    let view = request_view(RequestKindDto::Chat, &request.body, request.http);
    ChatCompletionRequestPreviewDto {
        source: request.source,
        model: request.model,
        endpoint: request.endpoint,
        request_raw,
        request_readable: render_request_readable(&view),
        view: ExchangeViewDto {
            request: view,
            response: None,
        },
    }
}
