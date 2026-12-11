//! HTTP transports for the two native Agent IPC channels. Run state stays in the runtime.
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures_util::{Stream, StreamExt, stream};
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};
use tt_application::dto::agent_dto::AgentOpenRunLiveProjectionDto;
use tt_application::services::agent_extension_tools::AgentExtensionTools;
use tt_application::services::agent_runtime_service::{AgentRunLivePresenter, AgentRuntimeService};
use tt_contracts::extension_tools::{ExtensionToolDefinition, ExtensionToolEvent};

use crate::{browser_resources::RequestOwner, error::ServerError, state::SharedState};

#[derive(Default)]
pub struct BrowserPages(Mutex<HashMap<String, Page>>);

struct Page {
    // Active runs retain their own page's bridge across transport reconnects.
    tools: Weak<AgentExtensionTools>,
    connection: Option<(u64, mpsc::Sender<ExtensionToolEvent>)>,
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
        page.connection = Some((generation, sender));
        Ok(ToolConnection {
            pages: self.clone(),
            owner,
            generation,
            tools,
            events,
        })
    }

    pub fn register(
        &self,
        owner: &str,
        definition: ExtensionToolDefinition,
    ) -> Result<(), ServerError> {
        let pages = self.0.lock();
        let (sender, tools) = pages
            .get(owner)
            .and_then(|page| Some((&page.connection.as_ref()?.1, page.tools.upgrade()?)))
            .ok_or_else(|| {
                ServerError::Conflict(
                    "Open the browser tool stream before registering tools".into(),
                )
            })?;
        let sender = sender.clone();
        tools.register(owner, definition, move |event| {
            sender.try_send(event).map_err(|e| e.to_string())
        })?;
        Ok(())
    }
}

struct ToolConnection {
    pages: Arc<BrowserPages>,
    owner: String,
    generation: u64,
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
                .is_some_and(|(id, _)| *id == self.generation)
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

pub async fn tool_events(
    State(state): State<SharedState>,
    Extension(owner): Extension<RequestOwner>,
    Extension(logouts): Extension<watch::Sender<()>>,
) -> Result<Response, ServerError> {
    let connection = state.services.agent_pages.connect(owner.0.clone())?;
    let events = stream::try_unfold(connection, |mut connection| async move {
        let Some(event) = connection.events.recv().await else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        append_line(&mut bytes, event)?;
        Ok(Some((Bytes::from(bytes), connection)))
    });
    Ok(ndjson(state, owner, logouts.subscribe(), events))
}

#[derive(Deserialize)]
pub struct LiveRequest {
    dto: AgentOpenRunLiveProjectionDto,
}

pub async fn live_projection(
    State(state): State<SharedState>,
    Extension(owner): Extension<RequestOwner>,
    Extension(logouts): Extension<watch::Sender<()>>,
    Json(request): Json<LiveRequest>,
) -> Result<Response, ServerError> {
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
        state,
        owner,
        logouts.subscribe(),
        stream::once(async move { Ok(bytes.into()) }).chain(updates),
    ))
}

fn ndjson(
    state: SharedState,
    owner: RequestOwner,
    logouts: watch::Receiver<()>,
    events: impl Stream<Item = Result<Bytes, ServerError>> + Send + 'static,
) -> Response {
    let token = owner
        .0
        .split_once(':')
        .expect("request owner includes session")
        .0
        .to_owned();
    let initial = (
        Box::pin(events),
        logouts,
        tokio::time::interval(Duration::from_secs(15)),
        state,
        token,
    );
    let body = stream::unfold(
        initial,
        |(mut events, mut logouts, mut heartbeat, state, token)| {
            async move {
                // The first interval tick flushes headers even when no event is pending.
                let item = tokio::select! {
                    biased;
                    changed = logouts.changed() => {
                        if changed.is_err() || state.auth.is_open() { return None; }
                        Ok(Bytes::from_static(b"\n"))
                    },
                    _ = heartbeat.tick() => Ok(Bytes::from_static(b"\n")),
                    item = events.next() => item?,
                };
                state
                    .auth
                    .is_valid_session(&token)
                    .then_some((item, (events, logouts, heartbeat, state, token)))
            }
        },
    );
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
    use tt_contracts::extension_tools::{
        ExtensionToolCall, ExtensionToolReply, ExtensionToolTarget,
    };
    use tt_ports::extension_tools::ExtensionTools;

    #[tokio::test]
    async fn same_tool_in_two_tabs_never_dispatches_or_resolves_across_pages() {
        let pages = Arc::new(BrowserPages::default());
        let first = pages.connect("session:one".into()).unwrap();
        let mut second = pages.connect("session:two".into()).unwrap();
        let definition: ExtensionToolDefinition = serde_json::from_value(json!({"extensionId":"test", "name":"inspect", "description":"Inspect this page", "contexts":["session"], "inputSchema":{"type":"object"}})).unwrap();
        for connection in [&first, &second] {
            pages
                .register(&connection.owner, definition.clone())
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

        // Dropping a superseded response body cannot unregister the replacement.
        let replacement = pages.connect(second.owner.clone()).unwrap();
        pages.register(&replacement.owner, definition).unwrap();
        drop(second);
        assert_eq!(replacement.tools.list().unwrap().len(), 1);
        let run_tools = replacement.tools.clone();
        drop(replacement);
        assert!(run_tools.list().unwrap().is_empty());
    }
}
