use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    time::{Duration, Instant},
};

use prog_core::{
    AuthRef, CachePolicy, CoreError, EffectSet, EvidenceGrade, Extra, OperationProfile,
    PreviewPolicy, Result, SOURCE_PROFILE_SCHEMA, SourceKind, SourceProfile, TrustSettings,
    mcp_read_effects, mcp_tool_annotation_effects, project, redact_sensitive_text,
    stamp_evidence_grade,
};
use rmcp::{
    RoleClient, ServiceError,
    model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
        GetPromptRequestParams, GetPromptResult, Implementation, Prompt, ReadResourceRequestParams,
        ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ServerPeerInfo, Tool,
        ToolAnnotations,
    },
    serve_client,
    service::{ClientInitializeError, RunningService},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    execution_context::ExecutionContext,
    template::{mark_withheld, recordable_args},
    text::{normalize_text, parse_structured},
};

mod http;
mod stderr;
mod stdio;
mod tasks;
mod uri_template;

use http::FailureSlot;
use stderr::{StderrStopReason, normalize_text_capture};
use stdio::ServerProcess;
use tasks::TaskAction;
use uri_template::UriTemplate;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpSource {
    pub id: String,
    /// Executable of a stdio server. Exactly one of `command` and `url` is set.
    #[serde(default)]
    pub command: String,
    /// Endpoint of a Streamable HTTP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Credentials for `url`, each named by an environment variable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<AuthRef>,
    /// Non-secret headers sent to `url` with every request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_content_bytes")]
    pub max_content_bytes: usize,
    #[serde(default = "default_max_stderr_bytes")]
    pub max_stderr_bytes: usize,
    #[serde(default = "default_max_schema_depth")]
    pub max_schema_depth: usize,
    /// Largest single protocol message accepted from the server. A longer one
    /// fails the request; it is never cut.
    #[serde(default = "default_max_message_bytes")]
    pub max_message_bytes: usize,
}

impl Default for McpSource {
    fn default() -> Self {
        Self {
            id: String::new(),
            command: String::new(),
            url: None,
            auth: Vec::new(),
            default_headers: BTreeMap::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: default_timeout_ms(),
            max_content_bytes: default_max_content_bytes(),
            max_stderr_bytes: default_max_stderr_bytes(),
            max_schema_depth: default_max_schema_depth(),
            max_message_bytes: default_max_message_bytes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpDiscoveryResult {
    pub profile: SourceProfile,
    pub provenance: McpProvenance,
    pub diagnostics: McpDiagnostics,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpCallResult {
    pub data: Value,
    pub provenance: McpProvenance,
    pub diagnostics: McpDiagnostics,
    pub received_error: bool,
    /// `Some(false)` means a received `structuredContent` contradicted the
    /// tool's declared output schema; the payload remains captured evidence.
    #[serde(default)]
    pub output_schema_valid: Option<bool>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// A task lifecycle snapshot returned by an MCP server. The identifier stays
/// external task lineage, rather than becoming a cross-source subject key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpTask {
    pub task_id: String,
    pub status: McpTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    pub created_at: String,
    pub last_updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTaskStatus {
    Working,
    InputRequired,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpTaskResult {
    pub task: McpTask,
    pub provenance: McpProvenance,
    pub diagnostics: McpDiagnostics,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpProvenance {
    pub source_id: String,
    pub operation: String,
    /// The executable, then one placeholder per configured argument. Empty for
    /// a server reached by URL.
    pub server_command: Vec<String>,
    /// The endpoint without query or user information.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default)]
    pub protocol_version: Option<String>,
    pub duration_ms: u64,
    pub response_bytes: usize,
    pub truncated: bool,
    pub structured_content: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct McpDiagnostics {
    pub stderr: Value,
}

impl McpSource {
    pub async fn discover(&self) -> Result<McpDiscoveryResult> {
        let session = self.connect("discover", None).await?;
        let server_info = session.server_info();
        let mut warnings = Vec::new();
        let listed = self
            .list_operations(&session, server_info.as_ref(), &mut warnings)
            .await;
        let (operations, closed) = session.finish(listed).await?;
        warnings.extend(closed.warnings);

        let mut extra = Extra::new();
        extra.insert(
            "seed".to_string(),
            match &self.url {
                Some(url) => json!({"kind": "mcp", "url": url}),
                None => json!({
                    "kind": "mcp",
                    "command": self.command,
                    "args": self.args,
                    "env": self.env.keys().cloned().collect::<Vec<_>>()
                }),
            },
        );
        if let Some(info) = &server_info {
            extra.insert(
                "mcp_server".to_string(),
                json!({
                    "name": info.server_info.as_ref().map(|server| &server.name),
                    "version": info.server_info.as_ref().map(|server| &server.version),
                    "protocol_version": info.protocol_version.as_str()
                }),
            );
        }

        Ok(McpDiscoveryResult {
            profile: SourceProfile {
                schema: SOURCE_PROFILE_SCHEMA.to_string(),
                id: self.id.clone(),
                kind: SourceKind::Mcp,
                revision: 1,
                description: server_info
                    .as_ref()
                    .and_then(|info| info.instructions.clone())
                    .or_else(|| {
                        Some(match &self.url {
                            Some(url) => format!("MCP HTTP source: {}", http::display_url(url)),
                            None => format!("MCP stdio source: {}", self.command),
                        })
                    }),
                operations,
                auth: self.auth.clone(),
                cache: CachePolicy::default(),
                trust: TrustSettings {
                    // Naming the server is what trusts it, as for HTTP sources.
                    allow_network: self.url.is_some(),
                    ..TrustSettings::default()
                },
                effect_defaults: EffectSet::default(),
                redaction: prog_core::RedactionConfig::default(),
                disclosure_budget: None,
                extra,
            },
            provenance: self.provenance("discover", &closed.connection, 0, false, false),
            diagnostics: closed.diagnostics,
            warnings,
        })
    }

    async fn list_operations(
        &self,
        session: &McpSession,
        server: Option<&ServerPeerInfo>,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<OperationProfile>> {
        let peer = session.client.peer();
        let offers = |capability: fn(&ServerPeerInfo) -> bool| server.is_none_or(capability);
        let mut operations = Vec::new();
        if offers(|info| info.capabilities.tools.is_some()) {
            let tools = self.request("tools/list", peer.list_all_tools()).await?;
            for tool in tools {
                operations.push(self.tool_operation(tool, warnings));
            }
        }
        if offers(|info| info.capabilities.resources.is_some()) {
            let resources = self
                .request("resources/list", peer.list_all_resources())
                .await?;
            operations.extend(distinct_ids(resources.into_iter().map(|resource| {
                let uri = resource.uri.clone();
                (resource_operation(resource), format!("resource:{uri}"))
            })));
            // Older servers offer resources without this method.
            match self
                .request(
                    "resources/templates/list",
                    peer.list_all_resource_templates(),
                )
                .await
            {
                Ok(templates) => {
                    operations.extend(distinct_ids(templates.into_iter().map(|template| {
                        let uri = template.uri_template.clone();
                        (
                            resource_template_operation(template, warnings),
                            format!("resource-template:{uri}"),
                        )
                    })));
                }
                Err(CoreError::McpProtocol { message, .. }) => {
                    warnings.push(format!("resource templates were not listed: {message}"));
                }
                Err(error) => return Err(error),
            }
        }
        if offers(|info| info.capabilities.prompts.is_some()) {
            let prompts = self
                .request("prompts/list", peer.list_all_prompts())
                .await?;
            operations.extend(prompts.into_iter().map(prompt_operation));
        }
        let mut seen = BTreeSet::new();
        operations.retain(|operation| {
            let first = seen.insert(operation.id.clone());
            if !first {
                warnings.push(format!(
                    "server listed '{}' more than once; only the first is callable",
                    operation.id
                ));
            }
            first
        });
        if self.url.is_some() {
            for operation in &mut operations {
                operation.effects.network = true;
            }
        }
        Ok(operations)
    }

    pub async fn call_tool(&self, tool_name: &str, args: &Value) -> Result<McpCallResult> {
        self.call_tool_with_schema(tool_name, args, None).await
    }

    pub async fn call_tool_with_schema(
        &self,
        tool_name: &str,
        args: &Value,
        declared_output_schema: Option<&Value>,
    ) -> Result<McpCallResult> {
        self.call_tool_in_context(tool_name, args, declared_output_schema, None)
            .await
    }

    /// Call a tool with the same transient stdio context used for cache
    /// identity. `None` inherits the current one; a URL server needs none.
    pub async fn call_tool_in_context(
        &self,
        tool_name: &str,
        args: &Value,
        declared_output_schema: Option<&Value>,
        context: Option<&ExecutionContext>,
    ) -> Result<McpCallResult> {
        let args = object_args(tool_name, args)?;
        let operation = format!("tools/call:{tool_name}");
        let session = self.connect(&operation, context).await?;
        let result = self
            .request(
                &operation,
                session.client.peer().call_tool(
                    CallToolRequestParams::new(tool_name.to_string()).with_arguments(args.clone()),
                ),
            )
            .await;
        let (result, closed) = session.finish(result).await?;
        let mut normalized = self.normalize_tool_result(tool_name, result)?;
        let output_schema_valid = normalized.structured_value.as_ref().and_then(|value| {
            declared_output_schema.map(|schema| validate_declared_output(schema, value))
        });
        if let Some(Err(issue)) = output_schema_valid.as_ref() {
            normalized.warnings.push(format!(
                "MCP tool '{tool_name}' structuredContent does not match its declared output schema: {issue}"
            ));
        }
        Ok(McpCallResult {
            output_schema_valid: output_schema_valid.map(|result| result.is_ok()),
            ..self.call_result(&operation, normalized, closed)
        })
    }

    /// Explicitly ask a task-capable server to run one tool asynchronously.
    /// This method never polls, retries, or cancels: subsequent lifecycle
    /// actions must be selected by the caller.
    pub async fn call_tool_as_task(
        &self,
        tool_name: &str,
        args: &Value,
        ttl_ms: Option<u64>,
    ) -> Result<McpTaskResult> {
        let args = object_args(tool_name, args)?;
        let mut started = self
            .task_exchange(
                &format!("tools/call-task:{tool_name}"),
                TaskAction::CallTool,
                tasks::start_request(tool_name, args, ttl_ms),
            )
            .await?;
        if self.url.is_none() {
            started.warnings.push(
                "this connection's server process has ended; the task can be read again only if the server keeps tasks outside that process"
                    .to_string(),
            );
        }
        Ok(started)
    }

    /// Fetch exactly one task status snapshot. Callers own polling cadence and
    /// must honor the server-provided `poll_interval_ms` and `ttl_ms` fields.
    pub async fn get_task(&self, task_id: &str) -> Result<McpTaskResult> {
        self.task_exchange(
            "tasks/get",
            TaskAction::Get,
            tasks::task_request("tasks/get", task_id),
        )
        .await
    }

    /// Explicitly request cancellation once. No retry or follow-up poll is
    /// performed, so the returned snapshot is the only claimed transition.
    pub async fn cancel_task(&self, task_id: &str) -> Result<McpTaskResult> {
        self.task_exchange(
            "tasks/cancel",
            TaskAction::Cancel,
            tasks::task_request("tasks/cancel", task_id),
        )
        .await
    }

    async fn task_exchange(
        &self,
        operation: &str,
        action: TaskAction,
        request: rmcp::model::ClientRequest,
    ) -> Result<McpTaskResult> {
        let session = self.connect(operation, None).await?;
        let task = async {
            tasks::require_capability(session.server_info().as_ref(), operation, action)?;
            let result = self
                .request(operation, session.client.peer().send_request(request))
                .await?;
            tasks::decode_task(operation, &result)
        }
        .await;
        let (task, closed) = session.finish(task).await?;
        Ok(McpTaskResult {
            task,
            provenance: self.provenance(operation, &closed.connection, 0, false, false),
            diagnostics: closed.diagnostics,
            warnings: closed.warnings,
        })
    }

    /// Explicitly fetch the terminal payload of a task created through
    /// `call_tool_as_task`. A non-terminal status is rejected so intermediate
    /// lifecycle data can never masquerade as a completed tool observation.
    pub async fn get_task_result(&self, task_id: &str) -> Result<McpCallResult> {
        let operation = "tasks/result";
        let session = self.connect(operation, None).await?;
        let result = async {
            tasks::require_capability(session.server_info().as_ref(), operation, TaskAction::Get)?;
            let request = tasks::task_request(operation, task_id);
            let result = self
                .request(operation, session.client.peer().send_request(request))
                .await?;
            tasks::decode_tool_result(operation, result)
        }
        .await;
        let (result, closed) = session.finish(result).await?;
        let normalized = self.normalize_tool_result("task result", result)?;
        Ok(self.call_result(operation, normalized, closed))
    }

    pub async fn read_resource(&self, uri: &str) -> Result<McpCallResult> {
        self.read_resource_in_context(uri, None).await
    }

    /// Read a resource with a previously resolved stdio execution context.
    pub async fn read_resource_in_context(
        &self,
        uri: &str,
        context: Option<&ExecutionContext>,
    ) -> Result<McpCallResult> {
        self.read_uri(uri, uri, context).await
    }

    /// Read `uri`, and name it `recorded_uri` in everything that is reported.
    async fn read_uri(
        &self,
        uri: &str,
        recorded_uri: &str,
        context: Option<&ExecutionContext>,
    ) -> Result<McpCallResult> {
        let operation = format!("resources/read:{recorded_uri}");
        let session = self.connect(&operation, context).await?;
        let result = self
            .request(
                &operation,
                session
                    .client
                    .peer()
                    .read_resource(ReadResourceRequestParams::new(uri.to_string())),
            )
            .await;
        let (mut result, closed) = session.finish(result).await?;
        for content in &mut result.contents {
            if let ResourceContents::TextResourceContents { uri: named, .. }
            | ResourceContents::BlobResourceContents { uri: named, .. } = content
                && named == uri
            {
                *named = recorded_uri.to_string();
            }
        }
        let normalized = self.normalize_resource_result(result)?;
        Ok(self.call_result(&operation, normalized, closed))
    }

    /// Expand a resource template with scalar arguments and read the result.
    pub async fn read_resource_template_in_context(
        &self,
        uri_template: &str,
        args: &Value,
        context: Option<&ExecutionContext>,
    ) -> Result<McpCallResult> {
        let bad_args = |reason: String| CoreError::BadArgs {
            operation: format!("resources/read:{uri_template}"),
            reason,
        };
        let args = object_args(uri_template, args)?;
        let template = UriTemplate::parse(uri_template)
            .ok_or_else(|| bad_args("the resource template uses unsupported syntax".to_string()))?;
        let uri = template.expand(args).map_err(bad_args)?;
        let recorded = template
            .expand(&recordable_args(args, &[]))
            .unwrap_or_else(|_| uri_template.to_string());
        self.read_uri(&uri, &mark_withheld(&recorded), context)
            .await
    }

    /// Fetch one prompt, rendered by the server with `args`.
    pub async fn get_prompt_in_context(
        &self,
        name: &str,
        args: &Value,
        context: Option<&ExecutionContext>,
    ) -> Result<McpCallResult> {
        let args = object_args(name, args)?;
        // The protocol defines prompt arguments as strings.
        if let Some((argument, _)) = args.iter().find(|(_, value)| !value.is_string()) {
            return Err(CoreError::BadArgs {
                operation: name.to_string(),
                reason: format!("prompt argument '{argument}' must be a string"),
            });
        }
        let operation = format!("prompts/get:{name}");
        let session = self.connect(&operation, context).await?;
        let mut params = GetPromptRequestParams::new(name.to_string());
        if !args.is_empty() {
            params.arguments = Some(args.clone());
        }
        let result = self
            .request(&operation, session.client.peer().get_prompt(params))
            .await;
        let (result, closed) = session.finish(result).await?;
        let normalized = self.normalize_prompt_result(&result)?;
        Ok(self.call_result(&operation, normalized, closed))
    }

    async fn connect(
        &self,
        operation: &str,
        context: Option<&ExecutionContext>,
    ) -> Result<McpSession> {
        let started = Instant::now();
        let mut capabilities = ClientCapabilities::default();
        capabilities
            .extra
            .insert("tasks".to_string(), tasks::client_capability());
        let client_info = ClientConfig::new(
            capabilities,
            Implementation::new("prog", env!("CARGO_PKG_VERSION")),
        );
        let (client, peer) = match (&self.url, self.command.is_empty()) {
            (Some(url), true) => {
                let connection = http::connect(self, url, operation)?;
                let peer = Peer::Url {
                    failure: connection.failure,
                    warnings: connection.warnings,
                };
                let client = self
                    .handshake(operation, serve_client(client_info, connection.transport))
                    .await;
                (client, peer)
            }
            (None, false) => {
                let inherited;
                let context = match context {
                    Some(context) => context,
                    None => {
                        inherited = ExecutionContext::inherit(None)?;
                        &inherited
                    }
                };
                let (transport, process) = stdio::spawn(self, operation, context)?;
                let client = self
                    .handshake(operation, serve_client(client_info, transport))
                    .await;
                (client, Peer::Process(process))
            }
            _ => {
                return Err(CoreError::BadArgs {
                    operation: operation.to_string(),
                    reason: "an MCP source needs either a server command or a url, not both"
                        .to_string(),
                });
            }
        };
        match client {
            Ok(client) => Ok(McpSession {
                client,
                peer,
                started,
                timeout: Duration::from_millis(self.timeout_ms),
            }),
            Err(error) => Err(peer.explain(error).await),
        }
    }

    async fn handshake(
        &self,
        operation: &str,
        future: impl Future<
            Output = std::result::Result<
                RunningService<RoleClient, ClientConfig>,
                ClientInitializeError,
            >,
        >,
    ) -> Result<RunningService<RoleClient, ClientConfig>> {
        tokio::time::timeout(Duration::from_millis(self.timeout_ms), future)
            .await
            .map_err(|_| self.timed_out(operation))?
            .map_err(|error| match error {
                ClientInitializeError::JsonRpcError(error) => protocol_error(operation, &error),
                ClientInitializeError::ResponseTooLarge { .. } => self.too_large(operation),
                error => transport_error(operation, &error.to_string()),
            })
    }

    async fn request<T, F>(&self, operation: &str, future: F) -> Result<T>
    where
        F: Future<Output = std::result::Result<T, ServiceError>>,
    {
        tokio::time::timeout(Duration::from_millis(self.timeout_ms), future)
            .await
            .map_err(|_| self.timed_out(operation))?
            .map_err(|error| match error {
                ServiceError::McpError(error) => protocol_error(operation, &error),
                ServiceError::Timeout { .. } => self.timed_out(operation),
                ServiceError::ResponseTooLarge { .. } => self.too_large(operation),
                other => transport_error(operation, &other.to_string()),
            })
    }

    fn timed_out(&self, operation: &str) -> CoreError {
        CoreError::McpTimeout {
            operation: operation.to_string(),
            timeout_ms: self.timeout_ms,
        }
    }

    fn too_large(&self, operation: &str) -> CoreError {
        transport_error(
            operation,
            &format!(
                "MCP server response exceeded max_message_bytes ({})",
                self.max_message_bytes
            ),
        )
    }

    fn call_result(
        &self,
        operation: &str,
        normalized: NormalizedMcpData,
        closed: ClosedSession,
    ) -> McpCallResult {
        let mut warnings = normalized.warnings;
        warnings.extend(closed.warnings);
        McpCallResult {
            data: normalized.data,
            provenance: self.provenance(
                operation,
                &closed.connection,
                normalized.response_bytes,
                normalized.truncated,
                normalized.structured_content,
            ),
            diagnostics: closed.diagnostics,
            received_error: normalized.received_error,
            output_schema_valid: None,
            warnings,
        }
    }

    fn tool_operation(&self, tool: Tool, warnings: &mut Vec<String>) -> OperationProfile {
        let mut input_flags = SchemaImportFlags::default();
        let input_schema = import_schema(
            Value::Object(tool.input_schema.as_ref().clone()),
            self.max_schema_depth,
            &mut input_flags,
        );
        push_schema_warnings(tool.name.as_ref(), "inputSchema", &input_flags, warnings);

        let mut output_flags = SchemaImportFlags::default();
        let declared_output_schema = tool.output_schema.as_ref().map(|schema| {
            import_schema(
                Value::Object(schema.as_ref().clone()),
                self.max_schema_depth,
                &mut output_flags,
            )
        });
        push_schema_warnings(tool.name.as_ref(), "outputSchema", &output_flags, warnings);

        let mut extra = Extra::new();
        extra.insert(
            "invocation".to_string(),
            json!({"mcp": {"kind": "tool", "name": tool.name.as_ref()}}),
        );
        if let Some(title) = tool.title {
            extra.insert("title".to_string(), json!(title));
        }

        OperationProfile {
            id: tool.name.to_string(),
            description: tool.description.map(|description| description.to_string()),
            input_schema,
            output_shape: None,
            declared_output_schema,
            effects: tool_effects(tool.annotations.as_ref()),
            cache: CachePolicy::default(),
            pagination: None,
            source_state: None,
            extra,
        }
    }

    fn normalize_tool_result(
        &self,
        tool_name: &str,
        result: CallToolResult,
    ) -> Result<NormalizedMcpData> {
        let received_error = result.is_error.unwrap_or(false);
        let content = self.normalize_content_metadata(&result.content);
        let mut normalized = if let Some(data) = result.structured_content {
            NormalizedMcpData {
                structured_content: true,
                structured_value: Some(data.clone()),
                ..self.bounded_structure(data, "structured_content", "structuredContent")
            }
        } else {
            self.normalize_content_blocks(&result.content)
        };
        if let Some(content) = content {
            normalized.response_bytes = normalized.response_bytes.saturating_add(content.bytes);
            normalized.truncated |= content.truncated;
            if content.truncated {
                normalized.warnings.push(format!(
                    "MCP content blocks exceeded max_content_bytes ({}); metadata was projected",
                    self.max_content_bytes
                ));
            }
            normalized.data = attach_content_metadata(normalized.data, content.value);
        }
        if received_error {
            normalized.warnings.push(format!(
                "MCP tool '{tool_name}' returned isError content; captured as error evidence"
            ));
            normalized.received_error = true;
        }
        Ok(normalized)
    }

    /// Keep a structured value whole, or its bounded projection when it exceeds
    /// `max_content_bytes`.
    fn bounded_structure(&self, data: Value, format: &str, label: &str) -> NormalizedMcpData {
        let response_bytes = serde_json::to_vec(&data).map_or(0, |bytes| bytes.len());
        if response_bytes <= self.max_content_bytes {
            return NormalizedMcpData {
                data,
                response_bytes,
                ..NormalizedMcpData::default()
            };
        }
        let projection = project(
            &data,
            &PreviewPolicy {
                max_envelope_bytes: self.max_content_bytes,
                ..PreviewPolicy::default()
            },
            "",
        );
        NormalizedMcpData {
            data: json!({
                "format": format,
                "preview": projection.preview,
                "omitted": projection.omitted,
                "byte_count": response_bytes,
                "truncated": true
            }),
            response_bytes,
            truncated: true,
            warnings: vec![format!(
                "{label} exceeded max_content_bytes ({}); content was truncated",
                self.max_content_bytes
            )],
            ..NormalizedMcpData::default()
        }
    }

    fn normalize_prompt_result(&self, result: &GetPromptResult) -> Result<NormalizedMcpData> {
        let mut data = sanitize_mcp_metadata(serde_json::to_value(result)?);
        if let Some(data) = data.as_object_mut() {
            data.remove("resultType");
        }
        Ok(self.bounded_structure(data, "prompt", "prompt messages"))
    }

    fn normalize_resource_result(&self, result: ReadResourceResult) -> Result<NormalizedMcpData> {
        let text = resource_text(&result.contents);
        let only_text = result
            .contents
            .iter()
            .all(|content| matches!(content, ResourceContents::TextResourceContents { .. }));
        if only_text && !text.is_empty() {
            return Ok(self.normalize_text(text));
        }
        Ok(self.bounded_structure(
            serde_json::to_value(&result.contents)?,
            "resource",
            "resource contents",
        ))
    }

    fn normalize_content_blocks(&self, content: &[ContentBlock]) -> NormalizedMcpData {
        let text = content_text(content);
        if !text.is_empty() {
            return self.normalize_text(text);
        }
        self.bounded_structure(
            serde_json::to_value(content).unwrap_or_else(|_| json!([])),
            "content_blocks",
            "content blocks",
        )
    }

    fn normalize_content_metadata(&self, content: &[ContentBlock]) -> Option<BoundedContent> {
        if content.is_empty() {
            return None;
        }
        let raw = serde_json::to_value(content).ok()?;
        let safe = sanitize_mcp_metadata(raw);
        let bytes = serde_json::to_vec(&safe).map_or(0, |bytes| bytes.len());
        if bytes <= self.max_content_bytes {
            return Some(BoundedContent {
                value: safe,
                bytes,
                truncated: false,
            });
        }
        let projection = project(
            &safe,
            &PreviewPolicy {
                max_envelope_bytes: self.max_content_bytes,
                ..PreviewPolicy::default()
            },
            "",
        );
        Some(BoundedContent {
            value: json!({
                "format": "content_blocks",
                "preview": projection.preview,
                "omitted": projection.omitted,
                "byte_count": bytes,
                "truncated": true,
            }),
            bytes,
            truncated: true,
        })
    }

    fn normalize_text(&self, text: String) -> NormalizedMcpData {
        let response_bytes = text.len();
        let truncated = response_bytes > self.max_content_bytes;
        let bounded = &text.as_bytes()[..safe_prefix_len(&text, self.max_content_bytes)];
        NormalizedMcpData {
            data: parse_structured(bounded, truncated)
                .unwrap_or_else(|| normalize_text(bounded, response_bytes, truncated)),
            response_bytes,
            truncated,
            warnings: truncated
                .then(|| {
                    format!(
                        "content exceeded max_content_bytes ({}); content was truncated",
                        self.max_content_bytes
                    )
                })
                .into_iter()
                .collect(),
            ..NormalizedMcpData::default()
        }
    }

    fn provenance(
        &self,
        operation: &str,
        connection: &ConnectionFacts,
        response_bytes: usize,
        truncated: bool,
        structured_content: bool,
    ) -> McpProvenance {
        McpProvenance {
            source_id: self.id.clone(),
            operation: operation.to_string(),
            server_command: (!self.command.is_empty())
                .then(|| self.command.clone())
                .into_iter()
                // Source profiles own the exact configured argv. Repeating it
                // in every retained observation creates a second secret
                // channel, so provenance keeps only the executable and arity.
                // This is not payload redaction, so it is not marked as such.
                .chain(self.args.iter().map(|_| WITHHELD_ARG.to_string()))
                .collect(),
            server_url: self.url.as_deref().map(http::display_url),
            protocol_version: connection.protocol_version.clone(),
            duration_ms: connection.duration_ms,
            response_bytes,
            truncated,
            structured_content,
        }
    }
}

const WITHHELD_ARG: &str = "<configured argument>";

fn object_args<'a>(operation: &str, args: &'a Value) -> Result<&'a Map<String, Value>> {
    args.as_object().ok_or_else(|| CoreError::BadArgs {
        operation: operation.to_string(),
        reason: "MCP arguments must be a JSON object".to_string(),
    })
}

struct McpSession {
    client: RunningService<RoleClient, ClientConfig>,
    peer: Peer,
    started: Instant,
    timeout: Duration,
}

/// The server end of a connection, as far as prog can observe it.
enum Peer {
    Process(ServerProcess),
    Url {
        failure: FailureSlot,
        warnings: Vec<String>,
    },
}

struct ConnectionFacts {
    protocol_version: Option<String>,
    duration_ms: u64,
}

struct ClosedSession {
    connection: ConnectionFacts,
    diagnostics: McpDiagnostics,
    warnings: Vec<String>,
}

impl Peer {
    /// Add what the server end shows about a broken connection. Other errors
    /// already say what happened.
    async fn explain(self, error: CoreError) -> CoreError {
        let CoreError::McpTransport { operation, message } = error else {
            return error;
        };
        let message = match self {
            Self::Process(mut process) => process.describe_failure(&message).await,
            Self::Url { failure, warnings } => {
                let cause = failure
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take()
                    .unwrap_or(message);
                std::iter::once(cause)
                    .chain(warnings)
                    .collect::<Vec<_>>()
                    .join("; ")
            }
        };
        CoreError::McpTransport { operation, message }
    }
}

impl McpSession {
    fn server_info(&self) -> Option<ServerPeerInfo> {
        self.client.peer().peer_info().map(|info| (*info).clone())
    }

    /// Close the connection, whatever the request's outcome was. A failed
    /// request is returned with the server's own diagnostics; a successful one
    /// with everything the caller records about the connection.
    async fn finish<T>(mut self, outcome: Result<T>) -> Result<(T, ClosedSession)> {
        let value = match outcome {
            Ok(value) => value,
            Err(error) => return Err(self.peer.explain(error).await),
        };
        let protocol_version = self
            .client
            .peer()
            .peer_info()
            .map(|info| info.protocol_version.as_str().to_string());
        let interrupted = match self.client.close_with_timeout(self.timeout).await {
            Ok(Some(_)) => None,
            Ok(None) => Some(StderrStopReason::ShutdownTimeout),
            Err(_) => Some(StderrStopReason::ShutdownFailed),
        };
        let (stderr, warnings) = match self.peer {
            Peer::Process(mut process) => {
                let mut warnings = Vec::new();
                let capture = process.finish(self.timeout, interrupted).await;
                if interrupted.is_some() {
                    warnings.push(
                        "MCP stdio shutdown did not finish; connection process-group cleanup was requested"
                            .to_string(),
                    );
                }
                if !capture.complete() {
                    warnings.push(format!(
                        "MCP stderr collection is incomplete ({}); its total byte count is unknown",
                        capture.stop_reason.as_str()
                    ));
                }
                (normalize_text_capture(&capture), warnings)
            }
            // A URL server's diagnostics stay on its own machine.
            Peer::Url { warnings, .. } => (Value::Null, warnings),
        };
        Ok((
            value,
            ClosedSession {
                connection: ConnectionFacts {
                    protocol_version,
                    duration_ms: elapsed_ms(self.started),
                },
                diagnostics: McpDiagnostics { stderr },
                warnings,
            },
        ))
    }
}

#[derive(Debug, Default)]
struct NormalizedMcpData {
    data: Value,
    response_bytes: usize,
    truncated: bool,
    structured_content: bool,
    warnings: Vec<String>,
    received_error: bool,
    /// Original structured content, retained only long enough to validate the
    /// declared output schema before bounded projection.
    structured_value: Option<Value>,
}

struct BoundedContent {
    value: Value,
    bytes: usize,
    truncated: bool,
}

const CONTENT_METADATA_KEY: &str = "_prog_mcp_content";

fn attach_content_metadata(data: Value, content: Value) -> Value {
    match data {
        Value::Object(mut object) if !object.contains_key(CONTENT_METADATA_KEY) => {
            object.insert(CONTENT_METADATA_KEY.to_string(), content);
            Value::Object(object)
        }
        data => json!({
            "structured_content": data,
            CONTENT_METADATA_KEY: content,
        }),
    }
}

/// Retain only protocol-defined display annotations. Arbitrary `_meta` is
/// server-controlled extension data and cannot become persisted trusted state.
/// This allowlist is deliberately empty until an extension earns a dedicated
/// contract; the fact of removal is not hidden because the block remains.
fn sanitize_mcp_metadata(value: Value) -> Value {
    match value {
        Value::Array(values) => {
            Value::Array(values.into_iter().map(sanitize_mcp_metadata).collect())
        }
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .filter(|(key, _)| key != "_meta")
                .map(|(key, value)| (key, sanitize_mcp_metadata(value)))
                .collect(),
        ),
        scalar => scalar,
    }
}

const MAX_OUTPUT_SCHEMA_DEPTH: usize = 32;

/// Validate the conservative, local subset of a declared JSON Schema used by
/// MCP tools. Unknown schema keywords are intentionally ignored: they neither
/// bless nor discard evidence. The work/depth bound prevents a server-owned
/// schema from turning result capture into unbounded validation.
fn validate_declared_output(schema: &Value, value: &Value) -> std::result::Result<(), String> {
    validate_schema_at(schema, value, "", 0)
}

fn validate_schema_at(
    schema: &Value,
    value: &Value,
    path: &str,
    depth: usize,
) -> std::result::Result<(), String> {
    if depth >= MAX_OUTPUT_SCHEMA_DEPTH {
        return Err(format!("schema validation exceeded depth limit at {path}"));
    }
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(constant) = schema.get("const")
        && value != constant
    {
        return Err(format!("{path} does not equal declared const"));
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && !values.iter().any(|candidate| candidate == value)
    {
        return Err(format!("{path} is not one of the declared enum values"));
    }
    if let Some(expected) = schema.get("type").and_then(Value::as_str)
        && !json_type_matches(expected, value)
    {
        return Err(format!("{path} must be {expected}"));
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        let object = value
            .as_object()
            .ok_or_else(|| format!("{path} must be an object to satisfy required fields"))?;
        for field in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(field) {
                return Err(format!("{path}/{field} is required"));
            }
        }
    }
    if let (Some(properties), Some(object)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (field, field_schema) in properties {
            if let Some(field_value) = object.get(field) {
                validate_schema_at(
                    field_schema,
                    field_value,
                    &format!("{path}/{field}"),
                    depth + 1,
                )?;
            }
        }
    }
    if let (Some(item_schema), Some(items)) = (schema.get("items"), value.as_array()) {
        for (index, item) in items.iter().enumerate() {
            validate_schema_at(item_schema, item, &format!("{path}/{index}"), depth + 1)?;
        }
    }
    Ok(())
}

fn json_type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

#[derive(Default)]
struct SchemaImportFlags {
    external_refs: usize,
    truncated: bool,
}

fn tool_effects(annotations: Option<&ToolAnnotations>) -> EffectSet {
    let read_only_hint = annotations.and_then(|annotation| annotation.read_only_hint);
    let destructive_hint = annotations.and_then(|annotation| annotation.destructive_hint);
    mcp_tool_annotation_effects(read_only_hint, destructive_hint)
}

fn resource_operation(resource: Resource) -> OperationProfile {
    let mut extra = Extra::new();
    extra.insert(
        "invocation".to_string(),
        json!({"mcp": {"kind": "resource", "uri": resource.uri}}),
    );
    if let Some(mime_type) = resource.mime_type {
        extra.insert("mime_type".to_string(), json!(mime_type));
    }
    if let Some(size) = resource.size {
        extra.insert("size".to_string(), json!(size));
    }
    OperationProfile {
        id: format!("resource:{}", resource.name),
        description: resource.description,
        // The operation already names its URI, so callers need not repeat it.
        input_schema: json!({
            "type": "object",
            "properties": {
                "uri": { "type": "string", "const": resource.uri }
            }
        }),
        output_shape: None,
        declared_output_schema: None,
        effects: resource_effects(),
        cache: CachePolicy::default(),
        pagination: None,
        source_state: None,
        extra,
    }
}

/// An MCP resource is spec-defined read-only: graded Proven and stored gated so
/// trust.auto_upgrade is a live runtime knob.
fn resource_effects() -> EffectSet {
    let mut effects = mcp_read_effects();
    effects.requires_confirmation = true;
    stamp_evidence_grade(&mut effects, EvidenceGrade::Proven);
    effects
}

fn resource_template_operation(
    template: ResourceTemplate,
    warnings: &mut Vec<String>,
) -> OperationProfile {
    let id = format!("resource-template:{}", template.name);
    let variables = UriTemplate::parse(&template.uri_template).map(|parsed| {
        parsed
            .variables()
            .into_iter()
            .map(|(name, required)| (name.to_string(), required))
            .collect::<Vec<_>>()
    });
    if variables.is_none() {
        warnings.push(format!(
            "'{id}' is listed but not callable: its URI template '{}' uses unsupported syntax",
            template.uri_template
        ));
    }
    let variables = variables.unwrap_or_default();
    let mut extra = Extra::new();
    extra.insert(
        "invocation".to_string(),
        json!({"mcp": {"kind": "resource_template", "uri_template": template.uri_template}}),
    );
    if let Some(title) = template.title {
        extra.insert("title".to_string(), json!(title));
    }
    if let Some(mime_type) = template.mime_type {
        extra.insert("mime_type".to_string(), json!(mime_type));
    }
    OperationProfile {
        id,
        description: template.description,
        // No type: the template says where a value goes, not what it looks
        // like, so nothing may invent an example and probe with it.
        input_schema: json!({
            "type": "object",
            "required": variables
                .iter()
                .filter(|(_, required)| *required)
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            "properties": variables
                .iter()
                .map(|(name, _)| (name.clone(), json!({"description": "part of the resource URI"})))
                .collect::<Map<_, _>>()
        }),
        output_shape: None,
        declared_output_schema: None,
        effects: resource_effects(),
        cache: CachePolicy::default(),
        pagination: None,
        source_state: None,
        extra,
    }
}

/// Names are labels and may repeat; URIs do not. Every member of a repeated
/// name gets its URI-based id, so an id never depends on listing order.
fn distinct_ids(
    operations: impl Iterator<Item = (OperationProfile, String)>,
) -> Vec<OperationProfile> {
    let operations = operations.collect::<Vec<_>>();
    let mut uses = BTreeMap::<String, usize>::new();
    for (operation, _) in &operations {
        *uses.entry(operation.id.clone()).or_default() += 1;
    }
    operations
        .into_iter()
        .map(|(mut operation, by_uri)| {
            if uses[&operation.id] > 1 {
                operation.id = by_uri;
            }
            operation
        })
        .collect()
}

fn prompt_operation(prompt: Prompt) -> OperationProfile {
    let mut properties = Map::new();
    let mut required = Vec::new();
    if let Some(arguments) = &prompt.arguments {
        for argument in arguments {
            properties.insert(
                argument.name.clone(),
                json!({
                    "type": "string",
                    "description": argument.description
                }),
            );
            if argument.required.unwrap_or(false) {
                required.push(argument.name.clone());
            }
        }
    }
    let mut extra = Extra::new();
    extra.insert(
        "invocation".to_string(),
        json!({"mcp": {"kind": "prompt", "name": prompt.name}}),
    );
    if let Some(title) = prompt.title {
        extra.insert("title".to_string(), json!(title));
    }
    OperationProfile {
        id: format!("prompt:{}", prompt.name),
        description: prompt.description,
        input_schema: json!({
            "type": "object",
            "required": required,
            "properties": properties
        }),
        output_shape: None,
        declared_output_schema: None,
        effects: EffectSet {
            read_only: false,
            mutating: false,
            network: false,
            shell: false,
            sensitive: false,
            cacheable: false,
            requires_confirmation: true,
            extra: Extra::new(),
        },
        cache: CachePolicy::default(),
        pagination: None,
        source_state: None,
        extra,
    }
}

fn import_schema(value: Value, max_depth: usize, flags: &mut SchemaImportFlags) -> Value {
    if max_depth == 0 {
        flags.truncated = true;
        return json!({"description": "schema omitted after max_schema_depth"});
    }
    match value {
        Value::Object(map) => {
            let mut output = Map::new();
            for (key, value) in map {
                if key == "$ref"
                    && let Some(reference) = value.as_str()
                    && is_external_ref(reference)
                {
                    flags.external_refs += 1;
                }
                output.insert(key, import_schema(value, max_depth - 1, flags));
            }
            Value::Object(output)
        }
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| import_schema(value, max_depth - 1, flags))
                .collect(),
        ),
        scalar => scalar,
    }
}

fn push_schema_warnings(
    operation: &str,
    field: &str,
    flags: &SchemaImportFlags,
    warnings: &mut Vec<String>,
) {
    if flags.external_refs > 0 {
        warnings.push(format!(
            "{operation} {field} contained {} external $ref value(s); refs were preserved without dereferencing",
            flags.external_refs
        ));
    }
    if flags.truncated {
        warnings.push(format!(
            "{operation} {field} exceeded max_schema_depth; nested schema content was truncated"
        ));
    }
}

fn is_external_ref(reference: &str) -> bool {
    reference.starts_with("http://")
        || reference.starts_with("https://")
        || reference.starts_with("urn:")
}

fn protocol_error(operation: &str, error: &rmcp::ErrorData) -> CoreError {
    CoreError::McpProtocol {
        operation: operation.to_string(),
        message: error.to_string(),
        preview: serde_json::to_value(error).unwrap_or_else(|_| json!({})),
    }
}

fn transport_error(operation: &str, message: &str) -> CoreError {
    CoreError::McpTransport {
        operation: operation.to_string(),
        message: redact_sensitive_text(message).0,
    }
}

fn content_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            ContentBlock::Resource(resource) => match &resource.resource {
                ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
                ResourceContents::BlobResourceContents { .. } => None,
                _ => None,
            },
            ContentBlock::Image(_) | ContentBlock::Audio(_) | ContentBlock::ResourceLink(_) => None,
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn resource_text(contents: &[ResourceContents]) -> String {
    contents
        .iter()
        .filter_map(|content| match content {
            ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
            ResourceContents::BlobResourceContents { .. } => None,
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn safe_prefix_len(text: &str, max_bytes: usize) -> usize {
    if text.len() <= max_bytes {
        return text.len();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_max_content_bytes() -> usize {
    1024 * 1024
}

fn default_max_stderr_bytes() -> usize {
    64 * 1024
}

fn default_max_message_bytes() -> usize {
    16 * 1024 * 1024
}

fn default_max_schema_depth() -> usize {
    32
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn multiline_secrets_are_redacted_in_tool_and_resource_text() {
        let source: McpSource =
            serde_json::from_value(json!({"id": "fixture", "command": "unused"})).unwrap();
        let text =
            "diagnostic marker\n{\"password\":\n\"MULTILINE_SECRET\", \"message\": \"benign\"}";
        let tool = source
            .normalize_tool_result(
                "fixture",
                serde_json::from_value(json!({
                    "content": [{"type": "text", "text": text}]
                }))
                .unwrap(),
            )
            .unwrap();
        let resource = source
            .normalize_resource_result(
                serde_json::from_value(json!({
                    "contents": [{"uri": "fixture://secret", "text": text}]
                }))
                .unwrap(),
            )
            .unwrap();
        for result in [tool, resource] {
            // Content-block metadata is still raw at the adapter boundary;
            // test the same persistence redaction applied by the caller.
            let safe = prog_core::RawPayload::new(result.data)
                .redact(&prog_core::RedactionPolicy::default());
            let rendered = safe.payload.as_value().to_string();
            assert!(!rendered.contains("MULTILINE_SECRET"), "{rendered}");
            assert!(rendered.contains("benign"), "{rendered}");
            assert!(rendered.contains("[REDACTED:observed_text_secret]"));
        }
    }
}
