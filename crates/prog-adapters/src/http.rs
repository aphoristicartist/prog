use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use prog_core::{
    AuthRef, CoreError, RedactionPolicy, Result, SourceStateKind, SourceStateToken,
    invocation_scope, redact_sensitive_text, validate_http_validator,
};
use reqwest::{
    Method,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    template::{Part, mark_withheld, parts, placeholder_names, recordable_args, scalar_text},
    text::{normalize_text, parse_structured},
};

const DEFAULT_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// Default maximum response body size retained by HTTP sources.
///
/// This is public so profile producers can use the same value as direct
/// `HttpSource` deserialization instead of silently applying a second policy.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HttpSource {
    pub id: String,
    pub base_url: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: usize,
    #[serde(default)]
    pub default_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub response_header_allowlist: Vec<String>,
    #[serde(default)]
    pub auth: Vec<AuthRef>,
    #[serde(default)]
    pub operations: Vec<HttpOperation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HttpOperation {
    pub id: String,
    #[serde(default = "default_method")]
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub json_body: Option<Value>,
    /// Cookie name to value template, sent as one `Cookie` header.
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
    /// Like `json_body`, but the resulting object is sent as
    /// `application/x-www-form-urlencoded`.
    #[serde(default)]
    pub form_body: Option<Value>,
    /// How a query parameter whose template is exactly `{name}` encodes an
    /// array or object argument. Unlisted parameters repeat the key.
    #[serde(default)]
    pub query_styles: BTreeMap<String, QueryStyle>,
    /// Placeholders the caller may leave out. The query parameter, header,
    /// cookie, or body field that uses one is then not sent at all. Path
    /// placeholders are always required.
    #[serde(default)]
    pub optional_args: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_response_bytes: Option<usize>,
    #[serde(default)]
    pub sensitive_args: Vec<String>,
}

/// Serialization of a non-scalar query argument.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryStyle {
    /// `ids=1&ids=2`
    #[default]
    Repeat,
    /// `ids=1,2`
    Comma,
    /// `ids=1 2`
    Space,
    /// `ids=1|2`
    Pipe,
    /// Tab-separated, from Swagger 2.0 `tsv`.
    Tab,
    /// `filter[status]=open&filter[owner]=me`
    DeepObject,
}

impl Default for HttpOperation {
    fn default() -> Self {
        Self {
            id: String::new(),
            method: default_method(),
            path: String::new(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            json_body: None,
            cookies: BTreeMap::new(),
            form_body: None,
            query_styles: BTreeMap::new(),
            optional_args: Vec::new(),
            timeout_ms: None,
            max_response_bytes: None,
            sensitive_args: Vec::new(),
        }
    }
}

impl HttpOperation {
    /// Every argument name the request templates refer to.
    pub fn placeholders(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for template in std::iter::once(&self.path)
            .chain(self.query.values())
            .chain(self.headers.values())
            .chain(self.cookies.values())
        {
            collect_placeholders(template, &mut names);
        }
        for body in self.json_body.iter().chain(&self.form_body) {
            collect_json_placeholders(body, &mut names);
        }
        names
    }

    fn accepts_omission(&self, name: &str) -> bool {
        self.optional_args.iter().any(|optional| optional == name)
            && !placeholder_names(&self.path, is_placeholder_name).any(|used| used == name)
    }
}

pub use prog_core::importers::is_template_argument_name as is_placeholder_name;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HttpCallResult {
    pub data: Value,
    pub provenance: HttpProvenance,
    pub received_error: bool,
    #[serde(default)]
    pub not_modified: bool,
    #[serde(default)]
    pub pagination: Option<Value>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HttpProvenance {
    pub source_id: String,
    pub operation: String,
    pub method: String,
    pub final_url: String,
    pub status: u16,
    #[serde(default)]
    pub selected_headers: BTreeMap<String, String>,
    pub duration_ms: u64,
    pub response_bytes: usize,
    pub truncated: bool,
    #[serde(default)]
    pub args: Value,
}

impl HttpSource {
    pub async fn execute(&self, operation_id: &str, args: &Value) -> Result<HttpCallResult> {
        self.execute_with_env(operation_id, args, &|name| std::env::var(name).ok())
            .await
    }

    pub async fn execute_with_env(
        &self,
        operation_id: &str,
        args: &Value,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<HttpCallResult> {
        self.execute_with_env_conditional(operation_id, args, env, None)
            .await
    }

    /// Perform a conditional read using a previously captured, scoped source
    /// validator. Callers must supply the exact operation arguments; a token
    /// from another subject, operation, or source fails closed before I/O.
    pub async fn execute_with_env_conditional(
        &self,
        operation_id: &str,
        args: &Value,
        env: &dyn Fn(&str) -> Option<String>,
        source_state: Option<&SourceStateToken>,
    ) -> Result<HttpCallResult> {
        let operation = self
            .operations
            .iter()
            .find(|operation| operation.id == operation_id)
            .ok_or_else(|| CoreError::UnknownOperation {
                source_id: self.id.clone(),
                operation: operation_id.to_string(),
            })?;
        let args = args_object(operation, args)?;
        validate_args(self, operation, args)?;

        let url = build_url(self, operation, args)?;
        let method = Method::from_bytes(operation.method.as_bytes()).map_err(|error| {
            CoreError::BadArgs {
                operation: operation.id.clone(),
                reason: format!("invalid http method: {error}"),
            }
        })?;
        let body = request_body(operation, args)?;
        let conditional = conditional_header(self, operation, args, source_state)?;
        let shown = recordable_args(args, &operation.sensitive_args);
        // A replaced value may not fit its style; the URL is then hidden whole.
        let recorded_url = build_url(self, operation, &shown).ok();
        self.exchange(
            operation,
            args,
            env,
            Exchange {
                method,
                origin: url.clone(),
                url,
                recorded_url,
                body,
                conditional,
            },
        )
        .await
    }

    /// Send one prepared request and normalize the response. One deadline
    /// covers connecting, headers, redirects, and the body.
    async fn exchange(
        &self,
        operation: &HttpOperation,
        args: &Map<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
        exchange: Exchange,
    ) -> Result<HttpCallResult> {
        let timeout_ms = operation.timeout_ms.unwrap_or(self.timeout_ms);
        let max_response_bytes = operation
            .max_response_bytes
            .unwrap_or(self.max_response_bytes);
        let client = http_client(&operation.id, &exchange.origin, Redirects::Any)?;
        let is_conditional = exchange.conditional.is_some();
        let requested_url = without_userinfo(&exchange.url);
        let (mut headers, mut warnings) = self.request_headers(operation, args, env)?;
        if let Some((name, value)) = exchange.conditional {
            headers.insert(name, header_value(operation, name, &value)?);
        }
        let mut request = client
            .request(exchange.method.clone(), exchange.url)
            .headers(headers);
        match exchange.body {
            Some(RequestBody::Json(body)) => request = request.json(&body),
            Some(RequestBody::Form(fields)) => request = request.form(&fields),
            None => {}
        }

        let started = Instant::now();
        let deadline = Duration::from_millis(timeout_ms);
        let (response, bytes, truncated) = tokio::time::timeout(deadline, async {
            let mut response = request
                .send()
                .await
                .map_err(|error| http_transport_error(&operation.id, error))?;
            let (bytes, truncated) =
                read_bounded_body(&mut response, max_response_bytes, &operation.id).await?;
            Ok::<_, CoreError>((response, bytes, truncated))
        })
        .await
        .map_err(|_| CoreError::HttpTimeout {
            operation: operation.id.clone(),
            timeout_ms,
        })??;
        let duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);

        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let data = normalize_body(&bytes, content_type, truncated);
        // Pagination-shape detection lives in core (`extract_pagination_hints`)
        // so it is unit-testable independent of any transport. The adapter adds
        // only what core cannot know: the URL that relative targets refer to.
        let mut pagination =
            prog_core::extract_pagination_hints(&data, link_header(response.headers()).as_deref());
        if let Some(hints) = &mut pagination {
            absolutize_next_links(hints, response.url());
        }
        if truncated {
            warnings.push(format!(
                "response exceeded max_response_bytes ({max_response_bytes}); body was truncated"
            ));
        }

        // Only a request that sent a validator can be answered by one.
        let not_modified = is_conditional && status == reqwest::StatusCode::NOT_MODIFIED;
        let received_error = !status.is_success() && !not_modified;
        if received_error {
            warnings.push(format!(
                "upstream returned HTTP status {}; response captured as error evidence",
                status.as_u16()
            ));
        }

        Ok(HttpCallResult {
            data,
            provenance: HttpProvenance {
                source_id: self.id.clone(),
                operation: operation.id.clone(),
                method: exchange.method.as_str().to_uppercase(),
                final_url: recordable_url(
                    operation,
                    args,
                    &without_userinfo(response.url()),
                    exchange
                        .recorded_url
                        .filter(|_| without_userinfo(response.url()) == requested_url),
                ),
                status: status.as_u16(),
                selected_headers: selected_headers(response.headers(), self),
                duration_ms,
                response_bytes: bytes.len(),
                truncated,
                args: redacted_args(args, &operation.sensitive_args),
            },
            received_error,
            not_modified,
            pagination,
            warnings,
        })
    }

    /// Resolve every request header. Later layers replace earlier ones:
    /// source defaults, then the operation, then configured credentials.
    fn request_headers(
        &self,
        operation: &HttpOperation,
        args: &Map<String, Value>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(HeaderMap, Vec<String>)> {
        let mut headers = HeaderMap::new();
        for (name, template) in self.default_headers.iter().chain(&operation.headers) {
            if let Some(value) = render(operation, template, args, Rendering::List)? {
                headers.insert(
                    header_name(operation, name)?,
                    header_value(operation, name, &value)?,
                );
            }
        }
        let mut cookies = Vec::new();
        for (name, template) in &operation.cookies {
            if let Some(value) = render(operation, template, args, Rendering::Text)? {
                cookies.push(format!("{name}={}", encode_cookie(&value)));
            }
        }
        if !cookies.is_empty() {
            if let Some(existing) = headers
                .get(reqwest::header::COOKIE)
                .and_then(|value| value.to_str().ok())
            {
                cookies.insert(0, existing.to_string());
            }
            headers.insert(
                reqwest::header::COOKIE,
                header_value(operation, "cookie", &cookies.join("; "))?,
            );
        }
        let warnings = apply_auth(&self.auth, &operation.id, env, &mut headers)?;
        Ok((headers, warnings))
    }

    /// Follow a literal next-page URL (RFC 5988 `Link: rel="next"` or a URL
    /// field) reusing the base operation's auth headers, timeout,
    /// `max_response_bytes`, and reqwest client, but forcing method `GET`.
    ///
    /// SSRF guard (I11): the target URL's scheme + host + port MUST match the
    /// source's `base_url`. An attacker-controlled `Link: rel="next"` header
    /// cannot redirect page chasing to an internal or third-party host. The URL
    /// must be absolute: relative targets are resolved against the answered URL
    /// when the pagination hints are built, where that URL is known. Every
    /// redirect in the chain is independently constrained to that same
    /// origin, so neither the supplied continuation nor a later 3xx response
    /// can move the authenticated request to another host.
    pub async fn execute_url(
        &self,
        base_operation_id: &str,
        url: &str,
        args: &Value,
    ) -> Result<HttpCallResult> {
        let operation = self
            .operations
            .iter()
            .find(|operation| operation.id == base_operation_id)
            .ok_or_else(|| CoreError::UnknownOperation {
                source_id: self.id.clone(),
                operation: base_operation_id.to_string(),
            })?;

        let args = match args {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        let base = parse_base_url(self, operation)?;
        let target = reqwest::Url::parse(url).map_err(|error| CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: format!("invalid pagination url: {error}"),
        })?;
        // Same-origin guard: scheme + host + port must all match the base.
        if !same_origin(&target, &base) {
            return Err(CoreError::BadArgs {
                operation: operation.id.clone(),
                reason:
                    "cross-host pagination continuation refused: Link rel=\"next\" target must match the source base scheme+host"
                        .to_string(),
            });
        }

        self.exchange(
            operation,
            &args,
            &|name| std::env::var(name).ok(),
            Exchange {
                // Forced GET: URL continuation never carries the base
                // operation's request body, even if that operation was POST.
                method: Method::GET,
                origin: base,
                url: target,
                recorded_url: None,
                body: None,
                conditional: None,
            },
        )
        .await
    }
}

struct Exchange {
    method: Method,
    url: reqwest::Url,
    /// The only origin that redirects may reach.
    origin: reqwest::Url,
    /// `url` rendered without secret arguments, when it came from a template.
    recorded_url: Option<reqwest::Url>,
    body: Option<RequestBody>,
    conditional: Option<(&'static str, String)>,
}

enum RequestBody {
    Json(Value),
    Form(Vec<(String, String)>),
}

/// Add configured credentials. Each header carries at most one credential, and
/// a request that goes out without a configured one says so.
pub(crate) fn apply_auth(
    auth: &[AuthRef],
    operation: &str,
    env: &dyn Fn(&str) -> Option<String>,
    headers: &mut HeaderMap,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let mut by_header: BTreeMap<String, Vec<&AuthRef>> = BTreeMap::new();
    for auth in auth {
        match &auth.header {
            Some(header) => by_header
                .entry(header.to_ascii_lowercase())
                .or_default()
                .push(auth),
            None => warnings.push(format!(
                "auth '{}' names no header, so its credential was not sent",
                auth.name
            )),
        }
    }
    for candidates in by_header.into_values() {
        let mut available = candidates
            .iter()
            .filter_map(|auth| Some((*auth, env(&auth.env).filter(|value| !value.is_empty())?)));
        let Some((auth, secret)) = available.next() else {
            let names = candidates
                .iter()
                .map(|auth| auth.env.as_str())
                .collect::<Vec<_>>();
            // Worded so that the stored copy survives text redaction, which
            // hides whatever follows a credential header name.
            warnings.push(format!(
                "environment variable {} is not set; the request was sent without the credential header {}",
                names.join(" or "),
                candidates[0].header.as_deref().unwrap_or_default()
            ));
            continue;
        };
        for (unused, _) in available {
            warnings.push(format!(
                "auth '{}' was not used: '{}' already supplies the same header",
                unused.name, auth.name
            ));
        }
        let header = auth.header.as_deref().unwrap_or_default();
        let bad_auth = |reason: String| CoreError::BadArgs {
            operation: operation.to_string(),
            reason,
        };
        let name = HeaderName::from_bytes(header.as_bytes())
            .map_err(|_| bad_auth(format!("auth '{}' has an invalid header name", auth.name)))?;
        // The error must not echo the credential.
        let mut value = HeaderValue::from_str(
            &auth
                .format
                .as_deref()
                .unwrap_or("{value}")
                .replace("{value}", &secret),
        )
        .map_err(|_| {
            bad_auth(format!(
                "environment variable '{}' does not hold a valid header value",
                auth.env
            ))
        })?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(warnings)
}

fn header_name(operation: &HttpOperation, name: &str) -> Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|_| CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: format!("invalid header name '{name}'"),
    })
}

fn header_value(operation: &HttpOperation, name: &str, value: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value).map_err(|_| CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: format!("header '{name}' has a value that cannot be sent"),
    })
}

/// All `Link` headers as one list; servers may send several.
fn link_header(headers: &HeaderMap) -> Option<String> {
    let values = headers
        .get_all(reqwest::header::LINK)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>();
    (!values.is_empty()).then(|| values.join(", "))
}

/// Resolve relative next-page targets against the URL that was answered.
/// Origin is checked when the target is followed, not here.
fn absolutize_next_links(hints: &mut Value, request_url: &reqwest::Url) {
    let is_absolute = |target: &str| reqwest::Url::parse(target).is_ok();
    if let Some(target) = hints
        .get("link_rel_next")
        .and_then(Value::as_str)
        .and_then(prog_core::parse_link_rel_next)
        && !is_absolute(&target)
        && let Ok(resolved) = request_url.join(&target)
    {
        hints["link_rel_next"] = Value::String(format!("<{resolved}>; rel=\"next\""));
    }
    if let Some(target) = hints.get("next_url").and_then(Value::as_str)
        && !is_absolute(target)
        && let Ok(resolved) = request_url.join(target)
    {
        hints["next_url"] = Value::String(resolved.to_string());
    }
}

fn parse_base_url(source: &HttpSource, operation: &HttpOperation) -> Result<reqwest::Url> {
    reqwest::Url::parse(&source.base_url)
        .map_err(|error| error.to_string())
        .and_then(|url| match url.scheme() {
            "http" | "https" => Ok(url),
            other => Err(format!("scheme '{other}' is not http or https")),
        })
        .map_err(|error| CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: format!("invalid base_url: {error}"),
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Redirects {
    /// Follow like a browser: 301, 302, and 303 turn a POST into a GET.
    Any,
    /// Follow only 307 and 308, which repeat the same request.
    SameMethod,
}

pub(crate) fn http_client(
    operation: &str,
    origin: &reqwest::Url,
    redirects: Redirects,
) -> Result<reqwest::Client> {
    let origin = origin.clone();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if !same_origin(&origin, attempt.url()) {
            attempt.error("cross-origin redirect refused")
        } else if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else if redirects == Redirects::SameMethod
            && !matches!(attempt.status().as_u16(), 307 | 308)
        {
            attempt.error("redirect refused: it would replace the request with a GET")
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .user_agent(DEFAULT_USER_AGENT)
        .redirect(policy)
        .build()
        .map_err(|error| http_transport_error(operation, error))
}

fn http_transport_error(operation: &str, error: reqwest::Error) -> CoreError {
    // The text scan is a second boundary for secret-like fragments emitted by
    // lower transport layers.
    let (message, _) = redact_sensitive_text(&describe(error));
    CoreError::HttpTransport {
        operation: operation.to_string(),
        message,
    }
}

/// A transport error with its causes. The URL may hold templated values, so it
/// is left out: reqwest attaches the request or redirect URL.
pub(crate) fn describe(error: reqwest::Error) -> String {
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

pub(crate) fn same_origin(left: &reqwest::Url, right: &reqwest::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn args_object<'a>(operation: &HttpOperation, args: &'a Value) -> Result<&'a Map<String, Value>> {
    args.as_object().ok_or_else(|| CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: "args must be a JSON object".to_string(),
    })
}

fn validate_args(
    source: &HttpSource,
    operation: &HttpOperation,
    args: &Map<String, Value>,
) -> Result<()> {
    let mut referenced = operation.placeholders();
    for template in source.default_headers.values() {
        collect_placeholders(template, &mut referenced);
    }
    let missing: Vec<&String> = referenced
        .iter()
        .filter(|name| !args.contains_key(*name) && !operation.accepts_omission(name))
        .collect();
    let unknown: Vec<&String> = args
        .keys()
        .filter(|name| !referenced.contains(*name))
        .collect();

    if missing.is_empty() && unknown.is_empty() {
        return Ok(());
    }

    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!(
            "missing parameters: {}",
            missing
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !unknown.is_empty() {
        parts.push(format!(
            "unknown parameters: {}",
            unknown
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    Err(CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: parts.join("; "),
    })
}

fn collect_json_placeholders(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::String(value) => collect_placeholders(value, names),
        Value::Array(values) => {
            for value in values {
                collect_json_placeholders(value, names);
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                collect_json_placeholders(value, names);
            }
        }
        _ => {}
    }
}

fn collect_placeholders(template: &str, names: &mut BTreeSet<String>) {
    names.extend(placeholder_names(template, is_placeholder_name).map(str::to_string));
}

fn build_url(
    source: &HttpSource,
    operation: &HttpOperation,
    args: &Map<String, Value>,
) -> Result<reqwest::Url> {
    let mut url = parse_base_url(source, operation)?;
    let path = render_path(operation, args)?;
    let base_path = url.path().trim_end_matches('/');
    let operation_path = path.trim_start_matches('/');
    let full_path = if base_path.is_empty() || base_path == "/" {
        format!("/{operation_path}")
    } else if operation_path.is_empty() {
        base_path.to_string()
    } else {
        format!("{base_path}/{operation_path}")
    };
    url.set_path(&full_path);

    let mut pairs = Vec::new();
    for (name, template) in &operation.query {
        query_pairs(operation, name, template, args, &mut pairs)?;
    }
    // Touching the serializer without pairs would still append a bare `?`.
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    Ok(url)
}

/// Substitute path arguments. A value may not leave its own segment: `.` and
/// `..` would be normalized into a different resource, and an empty value would
/// address the parent collection.
fn render_path(operation: &HttpOperation, args: &Map<String, Value>) -> Result<String> {
    let mut segments = Vec::new();
    for template in operation.path.split('/') {
        let mut names = placeholder_names(template, is_placeholder_name).peekable();
        let Some(first) = names.peek().map(|name| (*name).to_string()) else {
            segments.push(template.to_string());
            continue;
        };
        let segment = render(operation, template, args, Rendering::PathSegment)?
            .ok_or_else(|| missing_parameter(operation, &first))?;
        if segment.is_empty()
            || matches!(
                segment.to_ascii_uppercase().replace("%2E", ".").as_str(),
                "." | ".."
            )
        {
            return Err(CoreError::BadArgs {
                operation: operation.id.clone(),
                reason: format!(
                    "path parameter '{first}' would address a different resource: '{segment}' is not a usable path segment"
                ),
            });
        }
        segments.push(segment);
    }
    Ok(segments.join("/"))
}

fn query_pairs(
    operation: &HttpOperation,
    name: &str,
    template: &str,
    args: &Map<String, Value>,
    pairs: &mut Vec<(String, String)>,
) -> Result<()> {
    let style = operation
        .query_styles
        .get(name)
        .copied()
        .unwrap_or_default();
    let argument = exact_placeholder(template).and_then(|placeholder| args.get(placeholder));
    let not_scalar = || CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: format!("query parameter '{name}' must contain only scalar values"),
    };
    match argument {
        Some(Value::Array(items)) => {
            let items = items
                .iter()
                .map(|item| scalar_text(item).ok_or_else(not_scalar))
                .collect::<Result<Vec<_>>>()?;
            let separator = match style {
                QueryStyle::Repeat | QueryStyle::DeepObject => {
                    pairs.extend(items.into_iter().map(|item| (name.to_string(), item)));
                    return Ok(());
                }
                QueryStyle::Comma => ",",
                QueryStyle::Space => " ",
                QueryStyle::Pipe => "|",
                QueryStyle::Tab => "\t",
            };
            if !items.is_empty() {
                pairs.push((name.to_string(), items.join(separator)));
            }
        }
        Some(Value::Object(fields)) if style == QueryStyle::DeepObject => {
            for (key, value) in fields {
                pairs.push((
                    format!("{name}[{key}]"),
                    scalar_text(value).ok_or_else(not_scalar)?,
                ));
            }
        }
        _ => {
            if let Some(value) = render(operation, template, args, Rendering::Text)? {
                pairs.push((name.to_string(), value));
            }
        }
    }
    Ok(())
}

fn request_body(
    operation: &HttpOperation,
    args: &Map<String, Value>,
) -> Result<Option<RequestBody>> {
    let bad_body = |reason: &str| CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: reason.to_string(),
    };
    if operation.json_body.is_some() && operation.form_body.is_some() {
        return Err(bad_body(
            "an operation cannot send both json_body and form_body",
        ));
    }
    if let Some(template) = &operation.json_body {
        return Ok(substitute_json(operation, template, args)?.map(RequestBody::Json));
    }
    let Some(template) = &operation.form_body else {
        return Ok(None);
    };
    let Some(body) = substitute_json(operation, template, args)? else {
        return Ok(None);
    };
    let fields = body
        .as_object()
        .ok_or_else(|| bad_body("form body must be an object"))?;
    let mut pairs = Vec::new();
    for (name, value) in fields {
        let values = match value {
            Value::Array(items) => items.iter().collect(),
            value => vec![value],
        };
        for value in values {
            let value = scalar_text(value).ok_or_else(|| {
                bad_body(&format!(
                    "form field '{name}' must be a scalar or an array of scalars"
                ))
            })?;
            pairs.push((name.clone(), value));
        }
    }
    Ok(Some(RequestBody::Form(pairs)))
}

/// Substitute a JSON template. `None` means the whole value is an omitted
/// optional argument, so the enclosing field or body is left out.
fn substitute_json(
    operation: &HttpOperation,
    value: &Value,
    args: &Map<String, Value>,
) -> Result<Option<Value>> {
    Ok(Some(match value {
        Value::String(template) => {
            if let Some(name) = exact_placeholder(template) {
                return match args.get(name) {
                    Some(value) => Ok(Some(value.clone())),
                    None if operation.accepts_omission(name) => Ok(None),
                    None => Err(missing_parameter(operation, name)),
                };
            }
            match render(operation, template, args, Rendering::Text)? {
                Some(text) => Value::String(text),
                None => return Ok(None),
            }
        }
        Value::Array(values) => {
            let mut output = Vec::new();
            for value in values {
                output.extend(substitute_json(operation, value, args)?);
            }
            Value::Array(output)
        }
        Value::Object(map) => {
            let mut output = Map::new();
            for (key, value) in map {
                if let Some(value) = substitute_json(operation, value, args)? {
                    output.insert(key.clone(), value);
                }
            }
            Value::Object(output)
        }
        scalar => scalar.clone(),
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rendering {
    /// Scalars only.
    Text,
    /// Scalars, or an array joined with commas.
    List,
    /// `List` with every value percent-encoded.
    PathSegment,
}

/// Render a text template, or `None` when it uses an omitted optional
/// argument.
fn render(
    operation: &HttpOperation,
    template: &str,
    args: &Map<String, Value>,
    rendering: Rendering,
) -> Result<Option<String>> {
    let mut output = String::new();
    for part in parts(template, is_placeholder_name) {
        let name = match part {
            Part::Literal(text) => {
                output.push_str(text);
                continue;
            }
            Part::Placeholder(name) => name,
        };
        let Some(value) = args.get(name) else {
            if operation.accepts_omission(name) {
                return Ok(None);
            }
            return Err(missing_parameter(operation, name));
        };
        let encode = |text: String| match rendering {
            Rendering::PathSegment => percent_encode(&text),
            Rendering::Text | Rendering::List => text,
        };
        match value {
            Value::Array(items) if rendering != Rendering::Text => {
                let items = items
                    .iter()
                    .map(|item| arg_to_string(name, item).map(encode))
                    .collect::<Result<Vec<_>>>()?;
                output.push_str(&items.join(","));
            }
            value => output.push_str(&encode(arg_to_string(name, value)?)),
        }
    }
    Ok(Some(output))
}

fn missing_parameter(operation: &HttpOperation, name: &str) -> CoreError {
    CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: format!("missing parameter '{name}'"),
    }
}

fn exact_placeholder(template: &str) -> Option<&str> {
    match parts(template, is_placeholder_name).as_slice() {
        [Part::Placeholder(name)] => Some(name),
        _ => None,
    }
}

fn arg_to_string(name: &str, value: &Value) -> Result<String> {
    scalar_text(value).ok_or_else(|| CoreError::BadArgs {
        operation: "http template".to_string(),
        reason: if value.is_null() {
            format!("parameter '{name}' cannot be null")
        } else {
            format!("parameter '{name}' must be scalar")
        },
    })
}

pub(crate) async fn read_bounded_body(
    response: &mut reqwest::Response,
    max_response_bytes: usize,
    operation: &str,
) -> Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| http_transport_error(operation, error))?
    {
        let take = chunk
            .len()
            .min(max_response_bytes.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            return Ok((bytes, true));
        }
    }
    Ok((bytes, false))
}

fn normalize_body(bytes: &[u8], content_type: Option<&str>, truncated: bool) -> Value {
    let is_json_content_type =
        content_type.is_some_and(|value| value.to_ascii_lowercase().contains("json"));
    let sniffed_json = bytes
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| matches!(byte, b'{' | b'['));
    if (is_json_content_type || sniffed_json)
        && let Some(value) = parse_structured(bytes, truncated)
    {
        return value;
    }
    normalize_text(bytes, bytes.len(), truncated)
}

fn selected_headers(
    headers: &reqwest::header::HeaderMap,
    source: &HttpSource,
) -> BTreeMap<String, String> {
    let allowlist: BTreeSet<String> = if source.response_header_allowlist.is_empty() {
        [
            "content-type",
            "etag",
            "last-modified",
            "x-ratelimit-remaining",
            "x-ratelimit-reset",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    } else {
        source
            .response_header_allowlist
            .iter()
            .map(|header| header.to_ascii_lowercase())
            .collect()
    };

    let mut selected = BTreeMap::new();
    for (name, value) in headers {
        let name = name.as_str().to_ascii_lowercase();
        if !allowlist.contains(&name) || is_sensitive_header(&name) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            selected.insert(name, value.to_string());
        }
    }
    selected
}

fn conditional_header(
    source: &HttpSource,
    operation: &HttpOperation,
    args: &Map<String, Value>,
    source_state: Option<&SourceStateToken>,
) -> Result<Option<(&'static str, String)>> {
    let Some(source_state) = source_state else {
        return Ok(None);
    };
    if source_state.source_id != source.id || source_state.operation != operation.id {
        return Err(CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "conditional source-state token does not match source or operation".to_string(),
        });
    }
    if !matches!(
        source_state.validity,
        prog_core::SourceValidity::Unknown | prog_core::SourceValidity::ConfirmedUnchanged
    ) || source_state
        .expires_at
        .as_deref()
        .is_some_and(|expires_at| {
            chrono::DateTime::parse_from_rfc3339(expires_at)
                .map(|expiry| expiry <= chrono::Utc::now())
                .unwrap_or(true)
        })
    {
        return Err(CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "conditional source-state token is expired or invalid".to_string(),
        });
    }
    let scope = invocation_scope(&Value::Object(args.clone()))?;
    if source_state.subject_scope.as_deref() != Some(scope.as_str()) {
        return Err(CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "conditional source-state token does not match call arguments".to_string(),
        });
    }
    match source_state.kind {
        SourceStateKind::HttpEtag => {
            validate_http_validator("etag", &source_state.value)?;
            Ok(Some(("if-none-match", source_state.value.clone())))
        }
        SourceStateKind::HttpLastModified => {
            // Shared validation rejects control bytes and bounds the value;
            // parsing was performed when the source-state token was created.
            validate_http_validator("last-modified", &source_state.value)?;
            Ok(Some(("if-modified-since", source_state.value.clone())))
        }
        SourceStateKind::ChangeToken | SourceStateKind::McpModification => {
            Err(CoreError::BadArgs {
                operation: operation.id.clone(),
                reason: "source-state token is not an HTTP conditional validator".to_string(),
            })
        }
    }
}

fn redacted_args(args: &Map<String, Value>, sensitive: &[String]) -> Value {
    let (redacted, _) = RedactionPolicy::with_extra_persistence_names(sensitive)
        .apply_persistence(&Value::Object(args.clone()));
    redacted
}

/// The answered URL without any secret argument. `rendered` is the request URL
/// built without them. A URL written by the server, in a link or a redirect,
/// may repeat a secret in any place and encoding, so then only the origin is
/// kept.
fn recordable_url(
    operation: &HttpOperation,
    args: &Map<String, Value>,
    answered: &reqwest::Url,
    rendered: Option<reqwest::Url>,
) -> String {
    let shown = recordable_args(args, &operation.sensitive_args);
    let mut names = BTreeSet::new();
    for template in std::iter::once(&operation.path).chain(operation.query.values()) {
        collect_placeholders(template, &mut names);
    }
    let holds_secret = names.iter().any(|name| args.get(name) != shown.get(name));
    let url = match rendered {
        Some(rendered) if holds_secret => mark_withheld(without_userinfo(&rendered).as_str()),
        None if holds_secret => format!("{}/[REDACTED]", answered.origin().ascii_serialization()),
        _ => answered.to_string(),
    };
    redact_sensitive_text(&url).0
}

fn without_userinfo(url: &reqwest::Url) -> reqwest::Url {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name,
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key"
    )
}

pub(crate) fn percent_encode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(byte as char);
            }
            _ => output.push_str(&percent_encode_byte(byte)),
        }
    }
    output
}

/// Keep a cookie value inside its own pair: `;` would start another cookie.
/// Everything the cookie grammar allows, including `%`, is sent as given.
fn encode_cookie(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        if matches!(byte, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E) {
            output.push(byte as char);
        } else {
            output.push_str(&percent_encode_byte(byte));
        }
    }
    output
}

fn percent_encode_byte(byte: u8) -> String {
    format!("%{byte:02X}")
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_max_response_bytes() -> usize {
    DEFAULT_MAX_RESPONSE_BYTES
}

fn default_method() -> String {
    "GET".to_string()
}
