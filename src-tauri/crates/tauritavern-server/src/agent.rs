//! Browser transports for Agent callbacks and live projections. Run state stays in the runtime.
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::{Stream, StreamExt, stream};
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tt_application::dto::agent_dto::AgentOpenRunLiveProjectionDto;
use tt_application::services::agent_extension_tools::AgentExtensionTools;
use tt_application::services::agent_runtime_service::{AgentRunLivePresenter, AgentRuntimeService};
use tt_contracts::extension_tools::{
    ExtensionToolDefinition, ExtensionToolEvent, SetExtensionToolEnabledDto,
};
use tt_domain::errors::DomainError;

use crate::{
    auth::StreamGrant, browser_resources::RequestOwner, error::ServerError, http::Shutdown,
    state::SharedState,
};

#[derive(Default)]
pub struct BrowserPages(Mutex<HashMap<String, Page>>);

struct Page {
    // Active runs retain their own page's bridge across transport reconnects.
    tools: Weak<AgentExtensionTools>,
    connection: Option<(u64, mpsc::Sender<ExtensionToolEvent>, CancellationToken)>,
}

impl BrowserPages {
    fn page<'a>(
        pages: &'a mut HashMap<String, Page>,
        owner: &str,
    ) -> Result<(&'a mut Page, Arc<AgentExtensionTools>), ServerError> {
        if owner.ends_with(":legacy") || owner.ends_with(':') {
            return Err(ServerError::BadRequest(
                "Agent requests require a browser client id".into(),
            ));
        }
        if let Some(tools) = pages.get(owner).and_then(|page| page.tools.upgrade()) {
            return Ok((pages.get_mut(owner).expect("live page"), tools));
        }
        pages.retain(|_, page| page.tools.strong_count() != 0);
        let tools = Arc::new(AgentExtensionTools::default());
        let page = pages.entry(owner.into()).or_insert_with(|| Page {
            tools: Arc::downgrade(&tools),
            connection: None,
        });
        Ok((page, tools))
    }

    pub fn tools(&self, owner: &str) -> Result<Arc<AgentExtensionTools>, ServerError> {
        Ok(Self::page(&mut self.0.lock(), owner)?.1)
    }

    pub fn runtime(
        &self,
        owner: &str,
        runtime: &AgentRuntimeService,
    ) -> Result<Arc<AgentRuntimeService>, ServerError> {
        Ok(Arc::new(runtime.with_extension_tools(self.tools(owner)?)))
    }

    fn connect(self: &Arc<Self>, owner: String) -> Result<ToolConnection, ServerError> {
        let mut pages = self.0.lock();
        let (page, tools) = Self::page(&mut pages, &owner)?;
        let generation = rand::random();
        let (sender, events) = mpsc::channel(64);
        tools.clear_page(&owner);
        let superseded = CancellationToken::new();
        if let Some((_, _, previous)) =
            page.connection
                .replace((generation, sender, superseded.clone()))
        {
            previous.cancel();
        }
        Ok(ToolConnection {
            pages: self.clone(),
            owner,
            generation,
            superseded,
            tools,
            events,
        })
    }

    fn with_connection<T>(
        &self,
        owner: &str,
        id: Option<&str>,
        apply: impl FnOnce(
            &AgentExtensionTools,
            &mpsc::Sender<ExtensionToolEvent>,
        ) -> Result<T, DomainError>,
    ) -> Result<T, ServerError> {
        let pages = self.0.lock();
        let page = pages.get(owner).ok_or(ServerError::ToolConnectionLost)?;
        let (generation, sender, _) = page
            .connection
            .as_ref()
            .ok_or(ServerError::ToolConnectionLost)?;
        if id.and_then(|id| id.parse().ok()) != Some(*generation) {
            return Err(ServerError::ToolConnectionLost);
        }
        let tools = page
            .tools
            .upgrade()
            .ok_or(ServerError::ToolConnectionLost)?;
        Ok(apply(&tools, sender)?)
    }

    pub fn register(
        &self,
        owner: &str,
        connection_id: Option<&str>,
        definition: ExtensionToolDefinition,
    ) -> Result<(), ServerError> {
        self.with_connection(owner, connection_id, |tools, sender| {
            let sender = sender.clone();
            tools.register(owner, definition, true, move |event| {
                sender.try_send(event).map_err(|e| e.to_string())
            })?;
            Ok(())
        })
    }

    pub fn set_enabled(
        &self,
        owner: &str,
        connection_id: Option<&str>,
        revision: u64,
        dto: SetExtensionToolEnabledDto,
    ) -> Result<(), ServerError> {
        self.with_connection(owner, connection_id, |tools, _| {
            tools.set_enabled(owner, &dto.tool_id, dto.enabled, Some(revision))
        })
    }
}

struct ToolConnection {
    pages: Arc<BrowserPages>,
    owner: String,
    generation: u64,
    superseded: CancellationToken,
    tools: Arc<AgentExtensionTools>,
    events: mpsc::Receiver<ExtensionToolEvent>,
}

impl Drop for ToolConnection {
    fn drop(&mut self) {
        let mut pages = self.pages.0.lock();
        if let Some(page) = pages.get_mut(&self.owner)
            && page
                .connection
                .as_ref()
                .is_some_and(|(id, _, _)| *id == self.generation)
        {
            page.connection = None;
            self.tools.clear_page(&self.owner);
        }
    }
}

fn append_line(bytes: &mut Vec<u8>, event: impl serde::Serialize) -> Result<(), ServerError> {
    serde_json::to_writer(&mut *bytes, &event)?;
    bytes.push(b'\n');
    Ok(())
}

fn same_origin(headers: &HeaderMap) -> bool {
    // This host serves plain HTTP. TLS terminators must preserve Host and set the external scheme.
    let scheme = match headers.get("x-forwarded-proto").map(|h| h.as_bytes()) {
        None | Some(b"http") => "http://",
        Some(b"https") => "https://",
        _ => return false,
    };
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let authority = origins
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix(scheme));
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    origins.next().is_none()
        && matches!((authority, host), (Some(a), Some(h)) if !h.is_empty() && a.eq_ignore_ascii_case(h))
}

pub async fn tool_events(
    State(state): State<SharedState>,
    Extension(owner): Extension<RequestOwner>,
    Extension(mut shutdown): Extension<Shutdown>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Client frames carry only a page ID; arguments and receipts do not come in over this socket.
    ws.max_frame_size(1024)
        .max_message_size(1024)
        .on_upgrade(move |mut socket| async move {
            let code = tokio::select! {
                biased;
                _ = shutdown.requested() => Some(close_code::AWAY),
                code = serve_tools(&mut socket, &state, &owner) => code,
            };
            if let Some(code) = code {
                let close = Message::Close(Some(CloseFrame {
                    code,
                    reason: "".into(),
                }));
                let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(close)).await;
            }
        })
}

async fn serve_tools(
    socket: &mut WebSocket,
    state: &SharedState,
    handshake: &RequestOwner,
) -> Option<u16> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Hello<'a> {
        client_id: &'a str,
    }

    let hello = async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Text(text))) => return Ok(text),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Binary(_))) => return Err(Some(close_code::POLICY)),
                _ => return Err(None),
            }
        }
    };
    let first = match tokio::time::timeout(Duration::from_secs(10), hello).await {
        Ok(Ok(text)) => text,
        Ok(Err(close)) => return close,
        Err(_) => return Some(close_code::AGAIN),
    };
    let Ok(hello) = serde_json::from_str::<Hello>(&first) else {
        return Some(close_code::POLICY);
    };
    let Ok(owner) = RequestOwner::new(handshake.session(), hello.client_id) else {
        return Some(close_code::POLICY);
    };
    let Some(grant) = state.auth.stream_grant(&owner) else {
        return Some(close_code::POLICY);
    };
    let Ok(mut connection) = state.services.agent_pages.connect(owner.0) else {
        return Some(close_code::POLICY);
    };
    tokio::select! {
        biased;
        _ = grant.revoked() => Some(close_code::POLICY),
        _ = connection.superseded.cancelled() => Some(close_code::POLICY),
        code = async {
            let ready = format!(r#"{{"type":"ready","connectionId":"{}"}}"#, connection.generation);
            socket.send(Message::Text(ready.into())).await.ok()?;
            loop {
                let message = tokio::select! {
                    frame = socket.recv() => match frame {
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        Some(Ok(Message::Text(_) | Message::Binary(_))) => return Some(close_code::POLICY),
                        _ => return None,
                    },
                    event = connection.events.recv() => {
                        let Some(event) = event else { return Some(close_code::ERROR); };
                        let Ok(json) = serde_json::to_string(&event) else { return Some(close_code::ERROR); };
                        Message::Text(json.into())
                    },
                    _ = tokio::time::sleep(Duration::from_secs(15)) => Message::Ping(Bytes::new()),
                };
                socket.send(message).await.ok()?;
            }
        } => code,
    }
}

#[derive(Deserialize)]
pub struct LiveRequest {
    dto: AgentOpenRunLiveProjectionDto,
}

pub async fn live_projection(
    State(state): State<SharedState>,
    Extension(owner): Extension<RequestOwner>,
    Extension(shutdown): Extension<Shutdown>,
    Json(request): Json<LiveRequest>,
) -> Result<Response, ServerError> {
    let grant = state
        .auth
        .stream_grant(&owner)
        .ok_or_else(|| ServerError::Unauthorized("Not signed in".into()))?;
    let mut receiver = state
        .services
        .agent_runtime_service
        .subscribe_live_projection(&request.dto.run_id)
        .await?;
    let mut presenter = AgentRunLivePresenter::default();
    let snapshot = match &mut receiver {
        Some(rx) => presenter.snapshot(&rx.borrow_and_update()),
        None => presenter.snapshot(&Default::default()),
    };
    let mut bytes = Vec::new();
    append_line(&mut bytes, snapshot)?;
    let updates = stream::try_unfold(
        (receiver, presenter),
        |(mut receiver, mut presenter)| async move {
            let Some(rx) = &mut receiver else {
                return Ok(None);
            };
            loop {
                if rx.changed().await.is_err() {
                    return Ok(None);
                }
                let mut bytes = Vec::new();
                for update in presenter.updates(&rx.borrow_and_update())? {
                    append_line(&mut bytes, update)?;
                }
                if !bytes.is_empty() {
                    return Ok(Some((Bytes::from(bytes), (receiver, presenter))));
                }
            }
        },
    );
    Ok(ndjson(
        grant,
        shutdown,
        stream::once(async move { Ok(bytes.into()) }).chain(updates),
    ))
}

fn ndjson(
    grant: StreamGrant,
    mut shutdown: Shutdown,
    events: impl Stream<Item = Result<Bytes, ServerError>> + Send + 'static,
) -> Response {
    let body = stream::unfold(Box::pin(events), |mut events| async move {
        let item = tokio::select! {
            item = events.next() => item?,
            _ = tokio::time::sleep(Duration::from_secs(15)) => Ok(Bytes::from_static(b"\n")),
        };
        Some((item, events))
    })
    .take_until(grant.revoked())
    .take_until(async move { shutdown.requested().await });
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::watch;
    use tt_contracts::extension_tools::{
        ExtensionToolCall, ExtensionToolReply, ExtensionToolTarget,
    };
    use tt_ports::extension_tools::ExtensionTools;

    #[tokio::test]
    async fn pending_live_projections_end_on_page_logout_or_shutdown() {
        let auth = crate::auth::Auth::new(None);
        let (shutdown, signal) = watch::channel(false);
        let owner = RequestOwner::new("open", "one").unwrap();
        let other = RequestOwner::new("open", "two").unwrap();
        let mut bodies = [&owner, &other].map(|page| {
            let (tx, rx) = mpsc::channel(1);
            let body = ndjson(
                auth.stream_grant(page).unwrap(),
                Shutdown(signal.clone()),
                tokio_stream::wrappers::ReceiverStream::new(rx),
            )
            .into_body()
            .into_data_stream();
            (tx, body)
        });
        auth.logout(&owner).unwrap();
        assert!(bodies[0].1.next().await.is_none());
        bodies[1]
            .0
            .send(Ok(Bytes::from_static(b"{}\n")))
            .await
            .unwrap();
        assert_eq!(bodies[1].1.next().await.unwrap().unwrap(), "{}\n");
        shutdown.send_replace(true);
        assert!(bodies[1].1.next().await.is_none());
    }

    #[tokio::test]
    async fn same_tool_in_two_tabs_never_dispatches_or_resolves_across_pages() {
        let pages = Arc::new(BrowserPages::default());
        let first = pages.connect("session:one".into()).unwrap();
        let mut second = pages.connect("session:two".into()).unwrap();
        let definition: ExtensionToolDefinition = serde_json::from_value(json!({"extensionId":"test", "name":"inspect", "description":"Inspect this page", "contexts":["session"], "inputSchema":{"type":"object"}})).unwrap();
        for connection in [&first, &second] {
            pages
                .register(
                    &connection.owner,
                    Some(&connection.generation.to_string()),
                    definition.clone(),
                )
                .unwrap();
        }
        let tool_id = second.tools.list().unwrap().pop().unwrap().descriptor.id;
        let task = tokio::spawn({
            let tools = second.tools.clone();
            async move {
                let (_keep, cancel) = watch::channel(false);
                tools
                    .call(
                        ExtensionToolCall {
                            tool_id,
                            run_id: "run".into(),
                            invocation_id: "inv".into(),
                            call_id: "call".into(),
                            target: ExtensionToolTarget::Session {
                                session_id: "session".into(),
                            },
                            arguments: Default::default(),
                        },
                        cancel,
                    )
                    .await
            }
        });
        let Some(ExtensionToolEvent::Call { request_id, .. }) = second.events.recv().await else {
            panic!("expected call")
        };
        // Lost receipts are retried on this generation without changing the callback,
        // rolling back newer enable changes or disconnecting its pending call.
        let generation = second.generation.to_string();
        let change = |revision, enabled| {
            pages
                .set_enabled(
                    &second.owner,
                    Some(&generation),
                    revision,
                    SetExtensionToolEnabledDto {
                        tool_id: second.tools.list().unwrap()[0].descriptor.id.clone(),
                        enabled,
                    },
                )
                .unwrap();
        };
        change(1, true);
        change(2, false);
        change(1, true);
        pages
            .register(&second.owner, Some(&generation), definition.clone())
            .unwrap();
        assert!(!second.tools.list().unwrap()[0].enabled);
        assert!(matches!(
            pages.register(
                &second.owner,
                Some(&generation),
                ExtensionToolDefinition {
                    description: "different".into(),
                    ..definition.clone()
                },
            ),
            Err(ServerError::Conflict(_))
        ));
        let reply = ExtensionToolReply::Value {
            value: json!("tab two"),
            images: vec![],
        };
        assert!(
            !first
                .tools
                .resolve(&first.owner, &request_id, reply.clone())
        );
        assert!(second.tools.resolve(&second.owner, &request_id, reply));
        assert!(
            matches!(task.await.unwrap().unwrap(), ExtensionToolReply::Value { value, .. } if value == "tab two")
        );

        // Delayed registrations and teardown from an old socket cannot affect the replacement.
        let replacement = pages.connect(second.owner.clone()).unwrap();
        assert!(matches!(
            pages.register(
                &second.owner,
                Some(&second.generation.to_string()),
                definition.clone()
            ),
            Err(ServerError::ToolConnectionLost)
        ));
        pages
            .register(
                &replacement.owner,
                Some(&replacement.generation.to_string()),
                definition,
            )
            .unwrap();
        drop(second);
        assert_eq!(replacement.tools.list().unwrap().len(), 1);
        let run_tools = replacement.tools.clone();
        drop(replacement);
        assert!(run_tools.list().unwrap().is_empty());
    }
}
