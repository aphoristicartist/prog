//! MCP over Streamable HTTP, under the same rules as HTTP sources: credentials
//! only from environment references, redirects only on the same origin, and
//! bounds on time and size.
//!
//! rmcp owns the protocol and the session. This module owns every byte that
//! crosses the network.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::{StreamExt, stream::BoxStream};
use prog_core::{CoreError, Result, is_sensitive_name, redact_sensitive_text};
use reqwest::{
    RequestBuilder, Response, StatusCode, Url,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use rmcp::{
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    transport::streamable_http_client::{
        SseError, StreamableHttpClient, StreamableHttpClientTransport,
        StreamableHttpClientTransportConfig, StreamableHttpError, StreamableHttpPostResponse,
    },
};
use serde_json::Value;
use sse_stream::{Sse, SseStream};

use super::{
    McpSource,
    tasks::{mentions_task, rename_task_fields},
};
use crate::http::{Redirects, apply_auth, http_client, read_bounded_body};

const SESSION_ID: &str = "mcp-session-id";
const LAST_EVENT_ID: &str = "last-event-id";
const JSON: &str = "application/json";
const EVENT_STREAM: &str = "text/event-stream";
/// Bytes of an unusable response body quoted in an error.
const ERROR_EXCERPT_BYTES: usize = 512;

pub(super) type FailureSlot = Arc<Mutex<Option<String>>>;
type HttpError = StreamableHttpError<Failure>;

/// Already redacted and free of URLs.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub(super) struct Failure(String);

#[derive(Clone)]
pub(super) struct HttpClient {
    client: reqwest::Client,
    headers: HeaderMap,
    max_message_bytes: usize,
    /// The first cause of a broken connection. rmcp may report only that the
    /// transport closed.
    failure: FailureSlot,
}

pub(super) struct HttpConnection {
    pub(super) transport: StreamableHttpClientTransport<HttpClient>,
    pub(super) failure: FailureSlot,
    pub(super) warnings: Vec<String>,
}

/// The server URL without anything that could hold a credential.
pub(super) fn display_url(url: &str) -> String {
    Url::parse(url).map_or_else(
        |_| "<invalid url>".to_string(),
        |mut url| {
            url.set_query(None);
            url.set_fragment(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.to_string()
        },
    )
}

pub(super) fn parse_server_url(operation: &str, url: &str) -> Result<Url> {
    let refuse = |reason: String| CoreError::BadArgs {
        operation: operation.to_string(),
        reason,
    };
    let url = Url::parse(url).map_err(|error| refuse(format!("invalid MCP url: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(refuse(format!(
            "MCP url scheme '{}' is not http or https",
            url.scheme()
        )));
    }
    let credential = if !url.username().is_empty() || url.password().is_some() {
        Some("user information".to_string())
    } else {
        url.query_pairs()
            .find(|(name, _)| is_sensitive_name(name))
            .map(|(name, _)| format!("query parameter '{name}'"))
    };
    match credential {
        Some(credential) => Err(refuse(format!(
            "MCP url carries a credential in its {credential}; name an environment variable under 'auth' instead"
        ))),
        None => Ok(url),
    }
}

pub(super) fn connect(source: &McpSource, url: &str, operation: &str) -> Result<HttpConnection> {
    let url = parse_server_url(operation, url)?;
    let mut headers = HeaderMap::new();
    for (name, value) in &source.default_headers {
        let refuse = |reason: &str| CoreError::BadArgs {
            operation: operation.to_string(),
            reason: format!("default_headers '{name}' {reason}"),
        };
        if is_sensitive_name(name) {
            return Err(refuse(
                "would store a credential; name an environment variable under 'auth' instead",
            ));
        }
        headers.insert(
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| refuse("is not a valid header name"))?,
            HeaderValue::from_str(value).map_err(|_| refuse("has an invalid value"))?,
        );
    }
    let warnings = apply_auth(
        &source.auth,
        operation,
        &|name| std::env::var(name).ok(),
        &mut headers,
    )?;
    let failure = FailureSlot::default();
    let client = HttpClient {
        client: http_client(operation, &url, Redirects::SameMethod)?,
        headers,
        max_message_bytes: source.max_message_bytes.max(1),
        failure: Arc::clone(&failure),
    };
    let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
    // A replay on a new session is a second request. Report the expired session
    // and let the caller decide.
    config.reinit_on_expired_session = false;
    Ok(HttpConnection {
        transport: StreamableHttpClientTransport::with_client(client, config),
        failure,
        warnings,
    })
}

impl HttpClient {
    fn fail(&self, message: String) -> HttpError {
        StreamableHttpError::Client(self.record(message))
    }

    fn record(&self, message: String) -> Failure {
        let (message, _) = redact_sensitive_text(&message);
        self.failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(|| message.clone());
        Failure(message)
    }

    async fn send(
        &self,
        request: RequestBuilder,
        session: Option<&str>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<Response, HttpError> {
        let mut request = request.headers(self.headers.clone());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(session) = session {
            request = request.header(SESSION_ID, session);
        }
        request
            .send()
            .await
            .map_err(|error| self.fail(describe(error)))
    }

    /// Read a whole JSON body, or fail: a cut message is not a message.
    async fn read_message(
        &self,
        response: &mut Response,
    ) -> std::result::Result<Vec<u8>, HttpError> {
        let (body, truncated) = read_bounded_body(response, self.max_message_bytes, "mcp")
            .await
            .map_err(|error| self.fail(error.to_string()))?;
        if truncated {
            return Err(self.fail(self.too_large()));
        }
        Ok(body)
    }

    fn too_large(&self) -> String {
        format!(
            "MCP server response exceeded max_message_bytes ({})",
            self.max_message_bytes
        )
    }

    fn refused(&self, status: StatusCode, body: &[u8]) -> HttpError {
        let advice = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                "; check the credential the source's 'auth' entries name"
            }
            _ => "",
        };
        let excerpt = String::from_utf8_lossy(&body[..body.len().min(ERROR_EXCERPT_BYTES)]);
        let excerpt = excerpt.trim();
        let separator = if excerpt.is_empty() { "" } else { ": " };
        self.fail(format!(
            "MCP server answered HTTP {}{advice}{separator}{excerpt}",
            status.as_u16()
        ))
    }

    /// Events of one response. The size limit covers the whole stream.
    fn events(&self, response: Response) -> BoxStream<'static, std::result::Result<Sse, SseError>> {
        let client = self.clone();
        let chunks = futures::stream::unfold(Some((response, 0usize)), move |state| {
            let client = client.clone();
            async move {
                let (mut response, seen) = state?;
                match response.chunk().await {
                    Ok(Some(chunk)) if seen + chunk.len() > client.max_message_bytes => {
                        Some((Err(client.record(client.too_large())), None))
                    }
                    Ok(Some(chunk)) => {
                        let seen = seen + chunk.len();
                        Some((Ok(chunk), Some((response, seen))))
                    }
                    Ok(None) => None,
                    // A dropped stream may still be resumed, so this is not
                    // recorded as the cause of a failure.
                    Err(error) => Some((Err(Failure(describe(error))), None)),
                }
            }
        });
        SseStream::from_bytes_stream(Box::pin(chunks))
            .map(|event| {
                event.map(|mut event| {
                    if let Some(data) = &mut event.data
                        && mentions_task(data.as_bytes())
                        && let Ok(mut message) = serde_json::from_str::<Value>(data)
                        && rename_task_fields(&mut message)
                    {
                        *data = message.to_string();
                    }
                    event
                })
            })
            .boxed()
    }
}

impl StreamableHttpClient for HttpClient {
    type Error = Failure;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<StreamableHttpPostResponse, HttpError> {
        let awaits_reply = matches!(message, ClientJsonRpcMessage::Request(_));
        let request = self
            .client
            .post(uri.as_ref())
            .header(ACCEPT, format!("{JSON}, {EVENT_STREAM}"))
            .json(&message);
        let mut response = self
            .send(request, session_id.as_deref(), custom_headers)
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND && session_id.is_some() {
            self.record("MCP server no longer knows this session (HTTP 404)".to_string());
            return Err(StreamableHttpError::SessionExpired);
        }
        let new_session = response
            .headers()
            .get(SESSION_ID)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if status.is_success() && !awaits_reply {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status.is_success() && has_media_type(response.headers(), EVENT_STREAM) {
            return Ok(StreamableHttpPostResponse::Sse(
                self.events(response),
                new_session,
            ));
        }
        let is_json = has_media_type(response.headers(), JSON);
        if !is_json && status.is_success() {
            return Err(self.fail(format!(
                "MCP server answered HTTP {} without JSON or an event stream",
                status.as_u16()
            )));
        }
        let body = if is_json {
            self.read_message(&mut response).await?
        } else {
            read_bounded_body(&mut response, ERROR_EXCERPT_BYTES, "mcp")
                .await
                .map(|(body, _)| body)
                .unwrap_or_default()
        };
        // A failed status may still carry the JSON-RPC error that explains it.
        // Authentication failures keep their status, which says more.
        let is_auth_failure = matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
        match decode_message(&body) {
            Ok(message)
                if status.is_success()
                    || !is_auth_failure && matches!(message, ServerJsonRpcMessage::Error(_)) =>
            {
                Ok(StreamableHttpPostResponse::Json(message, new_session))
            }
            Err(error) if status.is_success() => Err(self.fail(format!(
                "MCP server response is not a JSON-RPC message: {error}"
            ))),
            _ => Err(self.refused(status, &body)),
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<(), HttpError> {
        // Best effort: servers may keep sessions, and nothing depends on it.
        self.send(
            self.client.delete(uri.as_ref()),
            Some(&session_id),
            custom_headers,
        )
        .await
        .map(|_| ())
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        _auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> std::result::Result<BoxStream<'static, std::result::Result<Sse, SseError>>, HttpError>
    {
        // prog listens only for the answer to a request it sent. Without an
        // event to resume from, a stream would carry unrelated server messages.
        let Some(last_event_id) = last_event_id else {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        };
        let request = self
            .client
            .get(uri.as_ref())
            .header(ACCEPT, EVENT_STREAM)
            .header(LAST_EVENT_ID, last_event_id);
        let response = self
            .send(request, session_id.as_deref(), custom_headers)
            .await?;
        match response.status() {
            StatusCode::METHOD_NOT_ALLOWED => Err(StreamableHttpError::ServerDoesNotSupportSse),
            StatusCode::NOT_FOUND => Err(StreamableHttpError::SessionExpired),
            status if status.is_success() && has_media_type(response.headers(), EVENT_STREAM) => {
                Ok(self.events(response))
            }
            status => Err(self.refused(status, &[])),
        }
    }
}

fn decode_message(body: &[u8]) -> serde_json::Result<ServerJsonRpcMessage> {
    let mut message = serde_json::from_slice::<Value>(body)?;
    rename_task_fields(&mut message);
    serde_json::from_value(message)
}

fn has_media_type(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
}

/// A transport error with its causes. The URL may hold templated values, so it
/// is left out.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}
