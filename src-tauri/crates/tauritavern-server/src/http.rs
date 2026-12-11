//! HTTP routing and the authentication gate.

use std::time::Duration;

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tower_http::decompression::RequestDecompressionLayer;

use crate::auth::{SESSION_COOKIE, session_token_from_cookies};
use crate::browser_resources::RequestOwner;
use crate::error::ServerError;
use crate::state::SharedState;

/// Upper bound for a single request body.
///
/// Sized for the largest thing the browser legitimately sends in one request:
/// a character card PNG staged through `/rpc-raw/stage_upload_chunk`, or a
/// chat JSONL chunk. Large enough to stop rejecting real content, small enough
/// that an unauthenticated body cannot exhaust memory before the session gate
/// runs.
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound for `/rpc/upload_user_file` only.
///
/// The payload is a whole file base64-encoded in JSON (~4/3 inflation), and
/// LittleWhiteBox vector backups of long chats exceed 64 MiB once encoded.
/// The route sits behind the session gate, so only authenticated clients can
/// send a body this large; every other route keeps `MAX_REQUEST_BODY_BYTES`.
const MAX_USER_FILE_UPLOAD_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone)]
pub struct Shutdown(pub watch::Receiver<bool>);

impl Shutdown {
    pub async fn requested(&mut self) {
        let _ = self.0.wait_for(|stopping| *stopping).await;
    }
}

pub fn router(state: SharedState, shutdown: Shutdown) -> Router {
    let protected = Router::new()
        .route("/csrf-token", get(csrf_token))
        .route("/api/bootstrap", post(bootstrap))
        .route("/api/tauritavern/events", get(log_events))
        .route(
            "/rpc/stream_agent_extension_tool_events",
            get(crate::agent::tool_events),
        )
        .route(
            "/rpc/stream_agent_run_live_projection",
            post(crate::agent::live_projection),
        )
        .route("/api/chats/get", post(crate::chat::get_chat))
        .route("/api/chats/save", post(crate::chat::save_chat))
        .route("/api/users/backup", post(crate::archive::user_backup))
        .route(
            "/api/tauritavern/data-migration/export/download",
            get(crate::archive::export_download),
        )
        .route(
            "/api/tauritavern/group-chats/get",
            post(crate::chat::get_group_chat),
        )
        .route(
            "/api/tauritavern/group-chats/save",
            post(crate::chat::save_group_chat),
        )
        .route(
            "/api/backends/chat-completions/status",
            post(crate::generate::status),
        )
        .route(
            "/api/backends/chat-completions/generate",
            post(crate::generate::generate),
        )
        .route(
            "/api/backends/chat-completions/cancel",
            post(crate::generate::cancel_stream),
        )
        .route(
            "/api/backends/chat-completions/cancel-generation",
            post(crate::generate::cancel_generation),
        )
        .route(
            "/api/backends/chat-completions/resume",
            post(crate::generate::resume),
        )
        // Static segments win over `{command}`, so this route alone gets the
        // larger ceiling while every other command keeps the global one.
        .route(
            "/rpc/upload_user_file",
            post(upload_user_file).layer(DefaultBodyLimit::max(MAX_USER_FILE_UPLOAD_BYTES)),
        )
        .route("/rpc/{command}", post(rpc))
        .route("/rpc-raw/{command}", post(rpc_raw))
        .route("/api/logout", post(logout))
        .fallback(crate::resource::serve)
        .layer(Extension(shutdown))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ));

    Router::new()
        .route("/api/login", post(login))
        .route("/api/auth/status", get(auth_status))
        .merge(protected)
        // axum defaults to 2 MiB, which the Tauri host never had: IPC carried
        // whole character cards and chat payloads with no transport ceiling.
        // Character card PNGs routinely exceed 2 MiB, and the frontend emits
        // chat JSONL in 4 MiB chunks (src/scripts/tauri/chat/jsonl.js).
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        // Upstream enables gzip request bodies through the bootstrap settings;
        // chat and settings saves must accept the same Content-Encoding.
        .layer(RequestDecompressionLayer::new().gzip(true))
        .with_state(state)
}

#[derive(Debug, Deserialize)]
struct LoginRequest {
    password: String,
}

async fn auth_status(State(state): State<SharedState>) -> Json<Value> {
    Json(json!({ "requiresPassword": !state.auth.is_open() }))
}

async fn login(
    State(state): State<SharedState>,
    Json(request): Json<LoginRequest>,
) -> Result<Response, ServerError> {
    if state.auth.is_open() {
        return Ok(Json(json!({ "ok": true })).into_response());
    }

    let Some(token) = state.auth.login(&request.password) else {
        // Deliberately vague: a single shared password has no user to enumerate.
        return Err(ServerError::Unauthorized("Incorrect password".into()));
    };

    let cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        30 * 24 * 60 * 60
    );
    let mut response = Json(json!({ "ok": true })).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|error| ServerError::Internal(format!("Invalid session cookie: {error}")))?,
    );
    Ok(response)
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(session_token_from_cookies)
}

async fn logout(
    State(state): State<SharedState>,
    Extension(owner): Extension<RequestOwner>,
) -> Result<Response, ServerError> {
    state.auth.logout(&owner)?;
    if state.auth.is_open() {
        state.browser_resources.close_owner(&owner.0);
    } else {
        state.browser_resources.close_session(owner.session());
    }

    let mut response = Json(json!({ "ok": true })).into_response();
    if let Ok(cookie) = HeaderValue::from_str(&format!("{SESSION_COOKIE}=; Path=/; Max-Age=0")) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    Ok(response)
}

async fn require_session(
    State(state): State<SharedState>,
    mut request: Request,
    next: Next,
) -> Response {
    let session = if state.auth.is_open() {
        Some("open")
    } else {
        session_token(request.headers()).filter(|token| state.auth.is_valid_session(token))
    };
    if let Some(session) = session {
        let client = request
            .headers()
            .get("x-tauritavern-client-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("legacy");
        let owner = match RequestOwner::new(session, client) {
            Ok(owner) => owner,
            Err(error) => return error.into_response(),
        };
        request.extensions_mut().insert(owner);
        return next.run(request).await;
    }

    // The frontend is a single-page app, so an unauthenticated document request
    // gets the login page rather than a JSON error.
    let wants_document = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"));

    if wants_document {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(LOGIN_PAGE))
            .unwrap_or_else(|_| StatusCode::UNAUTHORIZED.into_response());
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Not signed in" })),
    )
        .into_response()
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum LogTopic {
    BackendLogs,
    LlmApiLogs,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogQuery {
    topic: LogTopic,
    #[serde(default)]
    after_id: u64,
}

fn log_batch<T: Serialize>(
    entries: &[T],
    cursor: &mut u64,
    id: impl FnOnce(&T) -> u64,
) -> Result<Event, axum::Error> {
    if let Some(last) = entries.last() {
        *cursor = id(last);
        Event::default().json_data(entries)
    } else {
        Ok(Event::default().comment("keepalive"))
    }
}

async fn log_events(
    State(state): State<SharedState>,
    Extension(owner): Extension<RequestOwner>,
    Extension(mut shutdown): Extension<Shutdown>,
    Query(LogQuery { topic, after_id }): Query<LogQuery>,
) -> Response {
    let Some(grant) = state.auth.stream_grant(&owner) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // Subscribe before replay; a coalesced or lagged notification still reads the entire delta.
    let changes = match topic {
        LogTopic::BackendLogs => crate::dev_logs::BACKEND_LOGS.subscribe(),
        LogTopic::LlmApiLogs => state.services.llm_api_logs.subscribe(),
    };
    let initial = (state, changes, after_id, true);
    let events = stream::try_unfold(
        initial,
        move |(state, mut changes, mut cursor, first)| async move {
            let read_delta = if first {
                true
            } else {
                tokio::select! {
                    result = changes.recv() => match result {
                        Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Err(broadcast::error::RecvError::Closed) => return Ok(None),
                    },
                    _ = tokio::time::sleep(Duration::from_secs(15)) => false,
                }
            };
            let event = if read_delta {
                match topic {
                    LogTopic::BackendLogs => log_batch(
                        &crate::dev_logs::BACKEND_LOGS.tail_after(cursor, usize::MAX),
                        &mut cursor,
                        |entry| entry.id,
                    )?,
                    LogTopic::LlmApiLogs => log_batch(
                        &state.services.llm_api_logs.index_after(cursor, usize::MAX),
                        &mut cursor,
                        |entry| entry.id,
                    )?,
                }
            } else {
                Event::default().comment("keepalive")
            };
            let next = (state, changes, cursor, false);
            Ok::<_, axum::Error>(Some((event, next)))
        },
    );
    Sse::new(
        events
            .take_until(grant.revoked())
            .take_until(async move { shutdown.requested().await }),
    )
    .into_response()
}

async fn csrf_token(State(state): State<SharedState>) -> Json<Value> {
    Json(json!({ "token": state.csrf_token }))
}

async fn bootstrap(State(state): State<SharedState>) -> Result<Json<Value>, ServerError> {
    let value = crate::rpc::dispatch(&state, "get_bootstrap_metadata", Value::Null)
        .await
        .ok_or_else(|| ServerError::Internal("Bootstrap command is not registered".into()))??;
    Ok(Json(value))
}

async fn rpc_raw(
    State(state): State<SharedState>,
    axum::Extension(owner): axum::Extension<crate::browser_resources::RequestOwner>,
    axum::extract::Path(command): axum::extract::Path<String>,
    headers: http::HeaderMap,
    body: Bytes,
) -> Result<Response, ServerError> {
    crate::rpc_bytes::raw(&state, &owner.0, &command, &headers, &body).await
}

async fn rpc(
    State(state): State<SharedState>,
    axum::extract::Path(command): axum::extract::Path<String>,
    axum::Extension(owner): axum::Extension<crate::browser_resources::RequestOwner>,
    body: Option<Json<Value>>,
) -> Result<Response, ServerError> {
    let args = body.map(|Json(value)| value).unwrap_or(Value::Null);
    if let Some(result) = crate::rpc_bytes::dispatch(&state, &owner.0, &command, &args).await {
        return result;
    }
    if let Some(result) =
        crate::rpc_services::dispatch(&state, &owner.0, &command, args.clone()).await
    {
        return result.map(|value| Json(value).into_response());
    }

    match crate::rpc::dispatch(&state, &command, args).await {
        Some(result) => Ok(Json(result?).into_response()),
        None => Err(ServerError::NotFound(format!(
            "Command `{command}` is not available in server mode"
        ))),
    }
}

async fn upload_user_file(
    State(state): State<SharedState>,
    axum::Extension(owner): axum::Extension<crate::browser_resources::RequestOwner>,
    body: Option<Json<Value>>,
) -> Result<Response, ServerError> {
    rpc(
        State(state),
        axum::extract::Path("upload_user_file".to_string()),
        axum::Extension(owner),
        body,
    )
    .await
}

const LOGIN_PAGE: &str = include_str!("login.html");

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    use crate::auth::Auth;
    use crate::state::AppState;

    #[test]
    fn open_auth_accepts_requests_without_a_cookie() {
        assert!(Auth::new(None).is_valid_session(""));
    }

    /// axum's 2 MiB default rejected real content with a bare 413: character
    /// card PNGs and the frontend's 4 MiB chat JSONL chunks both exceed it.
    /// The Tauri host had no transport ceiling at all, so nothing upstream
    /// keeps these payloads small.
    #[test]
    fn body_limit_admits_character_cards_and_chat_chunks() {
        const CHAT_JSONL_CHUNK_BYTES: usize = 4 * 1024 * 1024;

        const {
            assert!(
                super::MAX_REQUEST_BODY_BYTES > CHAT_JSONL_CHUNK_BYTES,
                "a single chat JSONL chunk must fit in one request"
            );
            assert!(
                super::MAX_REQUEST_BODY_BYTES >= 64 * 1024 * 1024,
                "character card PNGs reach tens of megabytes"
            );
        }
    }

    /// Sends `len` bytes of JSON-ish body and returns the HTTP status code.
    ///
    /// Raw socket so the test exercises the real router and its per-route
    /// body limits, not just the constants.
    async fn post_status(addr: std::net::SocketAddr, path: &str, len: usize) -> u16 {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.expect("head");
        // A body that is valid-length but not valid JSON: under the limit the
        // extractor answers 400, over it the body limit answers 413.
        let chunk = vec![b' '; 1024 * 1024];
        let mut sent = 0;
        while sent < len {
            let n = chunk.len().min(len - sent);
            if stream.write_all(&chunk[..n]).await.is_err() {
                break; // server may close early after rejecting
            }
            sent += n;
        }
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
        let text = String::from_utf8_lossy(&response);
        text.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }

    async fn test_state(root: &std::path::Path, password: Option<String>) -> Arc<AppState> {
        let services = crate::composition::build(
            root,
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."),
            Default::default(),
            crate::product::USER_AGENT,
        )
        .await
        .expect("build isolated server services");
        Arc::new(AppState {
            services,
            auth: Auth::new(password),
            frontend_dir: root.join("frontend"),
            csrf_token: "test".into(),
            upload_staging: Arc::new(crate::upload::UploadStaging::new(root)),
            browser_resources: Default::default(),
            templates: Default::default(),
        })
    }

    async fn serve(
        state: Arc<AppState>,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (shutdown, signal) = tokio::sync::watch::channel(false);
        let mut stop = super::Shutdown(signal.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, super::router(state, super::Shutdown(signal)))
                .with_graceful_shutdown(async move { stop.requested().await })
                .await
                .expect("serve");
        });
        (addr, shutdown, server)
    }

    #[tokio::test]
    async fn only_user_file_upload_gets_the_larger_body_limit() {
        let root = tempfile::tempdir().unwrap();
        let (addr, _shutdown, server) = serve(test_state(root.path(), None).await).await;

        const MIB: usize = 1024 * 1024;
        // The real failing backup was 82,829,791 bytes.
        assert_eq!(
            post_status(addr, "/rpc/upload_user_file", 80 * MIB).await,
            400,
            "80 MiB upload must pass the body limit"
        );
        assert_eq!(
            post_status(addr, "/rpc/upload_user_file", 129 * MIB).await,
            413,
            "upload keeps a ceiling"
        );
        assert_eq!(
            post_status(addr, "/rpc/verify_user_files", 70 * MIB).await,
            413,
            "other commands keep 64 MiB"
        );
        assert_eq!(
            post_status(addr, "/api/login", 70 * MIB).await,
            413,
            "unauthenticated routes keep 64 MiB"
        );

        server.abort();
    }

    #[tokio::test]
    async fn shutdown_drains_active_generation_responses_and_closes_upstream() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::{TcpListener, TcpStream};
        use tt_application::services::user_grants::UserGrants;

        async fn post(
            addr: std::net::SocketAddr,
            action: &str,
            body: serde_json::Value,
        ) -> BufReader<TcpStream> {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let body = body.to_string();
            let request = format!(
                "POST /api/backends/chat-completions/{action} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            client.write_all(request.as_bytes()).await.unwrap();
            BufReader::new(client)
        }

        let root = tempfile::tempdir().unwrap();
        let state = test_state(root.path(), None).await;
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", provider.local_addr().unwrap());
        state
            .services
            .user_endpoint_access_service
            .grant(&endpoint)
            .await;
        let (addr, shutdown, server) = serve(state).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut clients = Vec::new();
            let mut upstreams = Vec::new();
            for (id, background, stream) in [
                ("fg-stream", false, true),
                ("bg-stream", true, true),
                ("fg-json", false, false),
                ("bg-json", true, false),
            ] {
                let body = serde_json::json!({
                    "stream_id": id, "background": background, "stream": stream,
                    "chat_completion_source": "custom", "custom_url": endpoint, "model": "test",
                    "messages": [{"role":"user", "content":"test"}],
                });
                clients.push((stream, post(addr, "generate", body).await));
                // No provider reply ever completes. One SSE frame makes all attachments observable.
                let (mut upstream, _) = provider.accept().await.unwrap();
                if stream {
                    upstream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"started\"}}]}\n\n").await.unwrap();
                }
                upstreams.push(upstream);
            }
            clients.push((
                true,
                post(addr, "resume", serde_json::json!({"stream_id":"bg-stream"})).await,
            ));
            for (stream, client) in &mut clients {
                if *stream {
                    let mut status = String::new();
                    client.read_line(&mut status).await.unwrap();
                    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
                    let mut line = String::new();
                    while !line.contains("started") {
                        line.clear();
                        assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
                    }
                }
            }

            shutdown.send_replace(true);
            for (stream, mut client) in clients {
                let mut response = String::new();
                client.read_to_string(&mut response).await.unwrap();
                assert!(response.contains("Server shutting down"), "{response}");
                if stream {
                    assert!(response.contains("data: [DONE]"), "{response}");
                }
            }
            server.await.unwrap();
            shutdown.closed().await;
            for mut upstream in upstreams {
                upstream.read_to_end(&mut Vec::new()).await.unwrap();
            }
        })
        .await
        .expect("the server and all readers must drain without provider cooperation");
    }

    #[tokio::test]
    async fn tool_sockets_require_same_origin_and_revoke_only_the_matching_grant() {
        for password in [None, Some("secret")] {
            let root = tempfile::tempdir().unwrap();
            let state = test_state(root.path(), password.map(str::to_owned)).await;
            let (addr, shutdown, server) = serve(state.clone()).await;
            let endpoint = format!("ws://{addr}/rpc/stream_agent_extension_tool_events");
            let origin = format!("http://{addr}");
            let request = |origin: &str, token: Option<&str>| {
                let mut req = endpoint.as_str().into_client_request().unwrap();
                req.headers_mut().insert("origin", origin.parse().unwrap());
                if let Some(token) = token {
                    req.headers_mut()
                        .insert("cookie", format!("tt_session={token}").parse().unwrap());
                }
                req
            };
            let first_token = password.and_then(|p| state.auth.login(p));
            let second_token = password.and_then(|p| state.auth.login(p));
            let mut denied = vec![(request("http://elsewhere", first_token.as_deref()), 403)];
            if password.is_some() {
                denied.push((request(&origin, None), 401));
            }
            for (req, expected) in denied {
                let Err(tokio_tungstenite::tungstenite::Error::Http(response)) =
                    tokio_tungstenite::connect_async(req).await
                else {
                    panic!("expected rejected WebSocket handshake");
                };
                assert_eq!(response.status().as_u16(), expected);
            }
            let mut sockets = Vec::new();
            for (page, token) in [("one", &first_token), ("two", &second_token)] {
                let (mut socket, _) =
                    tokio_tungstenite::connect_async(request(&origin, token.as_deref()))
                        .await
                        .unwrap();
                let hello = serde_json::json!({"clientId":page}).to_string();
                socket.send(Message::Text(hello.into())).await.unwrap();
                let ready = socket.next().await.unwrap().unwrap().into_text().unwrap();
                let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
                assert_eq!(ready["type"], "ready");
                assert!(ready["connectionId"].is_string());
                sockets.push(socket);
            }

            // Upgrade before logout, but do not identify the reconnecting document until after.
            let (mut reconnect, _) =
                tokio_tungstenite::connect_async(request(&origin, first_token.as_deref()))
                    .await
                    .unwrap();
            let mut logout = tokio::net::TcpStream::connect(addr).await.unwrap();
            let cookie = first_token
                .map(|t| format!("Cookie: tt_session={t}\r\n"))
                .unwrap_or_default();
            let head = format!(
                "POST /api/logout HTTP/1.1\r\nHost: {addr}\r\n{cookie}x-tauritavern-client-id: one\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
            );
            logout.write_all(head.as_bytes()).await.unwrap();
            let mut response = String::new();
            logout.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200"));
            let [mut first, mut second]: [_; 2] = sockets.try_into().unwrap();
            let closed = tokio::time::timeout(Duration::from_secs(2), first.next())
                .await
                .unwrap();
            assert!(
                matches!(closed, Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 1008)
            );
            reconnect
                .send(Message::Text(r#"{"clientId":"one"}"#.into()))
                .await
                .unwrap();
            assert!(
                matches!(reconnect.next().await, Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 1008)
            );
            second
                .send(Message::Ping(Default::default()))
                .await
                .unwrap();
            assert!(matches!(second.next().await, Some(Ok(Message::Pong(_)))));

            shutdown.send_replace(true);
            let closed = tokio::time::timeout(Duration::from_secs(2), second.next())
                .await
                .unwrap();
            assert!(
                matches!(closed, Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == 1001)
            );
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn tool_socket_hello_timeout_is_retryable_but_invalid_identity_is_terminal() {
        let root = tempfile::tempdir().unwrap();
        let (addr, shutdown, server) = serve(test_state(root.path(), None).await).await;
        let endpoint = format!("ws://{addr}/rpc/stream_agent_extension_tool_events");
        for (hello, expected) in [(None, 1013), (Some(r#"{"clientId":""}"#), 1008)] {
            let mut req = endpoint.as_str().into_client_request().unwrap();
            req.headers_mut()
                .insert("origin", format!("http://{addr}").parse().unwrap());
            let (mut socket, _) = tokio_tungstenite::connect_async(req).await.unwrap();
            if let Some(hello) = hello {
                socket.send(Message::Text(hello.into())).await.unwrap();
            } else {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(10)).await;
            }
            assert!(
                matches!(socket.next().await, Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == expected)
            );
            if hello.is_none() {
                tokio::time::resume();
            }
        }
        shutdown.send_replace(true);
        server.await.unwrap();
    }
}
