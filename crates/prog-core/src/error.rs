use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid command line: {0}")]
    CliUsage(String),

    #[error(
        "unknown source '{0}'; run `prog discover {0} --kind <http|cli|mcp> --seed <seed>` first"
    )]
    UnknownSource(String),

    #[error(
        "unknown operation '{operation}' on source '{source_id}'; run `prog hints {source_id}` to list operations"
    )]
    UnknownOperation {
        source_id: String,
        operation: String,
    },

    #[error(
        "invalid cursor '{0}': not found in the local store (it may belong to another .prog directory)"
    )]
    CursorNotFound(String),

    #[error("cursor '{0}' expired at {1}; re-run the original call to refresh the cache")]
    CursorExpired(String, String),

    #[error("path '{path}' escapes the cursor's provenance boundary '{boundary}'")]
    PathOutsideBoundary { path: String, boundary: String },

    #[error("path '{path}' does not exist in the cached payload{hint}")]
    PathNotFound { path: String, hint: String },

    #[error("path '{0}' is blocked by expansion redaction rule '{1}'")]
    ExpansionRedacted(String, String),

    #[error("cache entry '{0}' not found or expired")]
    CacheMiss(String),

    #[error("operation '{operation}' is {class}; pass --yes to confirm (effects: {effects})")]
    RequiresConfirmation {
        operation: String,
        class: String,
        effects: String,
    },

    #[error(
        "operation '{operation}' is shell-backed and the source profile does not set trust.allow_shell — edit the profile to allow it explicitly"
    )]
    ShellNotTrusted { operation: String },

    #[error(
        "operation '{operation}' is network-backed and the source profile does not set trust.allow_network — edit the profile to allow it explicitly"
    )]
    NetworkNotTrusted { operation: String },

    #[error(
        "discovery may only invoke read-only operations; '{operation}' is not marked read-only (effects: {effects})"
    )]
    DiscoveryNotReadOnly { operation: String, effects: String },

    #[error(
        "discovery may not invoke mutating operations; '{operation}' is mutating (effects: {effects})"
    )]
    DiscoveryMutating { operation: String, effects: String },

    #[error(
        "discovery may not invoke confirmation-gated operations; '{operation}' requires confirmation (effects: {effects})"
    )]
    DiscoveryRequiresConfirmation { operation: String, effects: String },

    #[error("invalid JSON pointer '{0}': must be empty or start with '/'")]
    BadPointer(String),

    #[error("invalid arguments for '{operation}': {reason}")]
    BadArgs { operation: String, reason: String },

    #[error("{operation} acquisition stopped before EOF; no artifact was persisted")]
    CaptureStopped {
        operation: String,
        capture: Box<crate::CaptureCompleteness>,
    },

    #[error(
        "disclosure budget of {requested_bytes} bytes is too small; at least {minimum_bytes} bytes are required"
    )]
    BudgetTooSmall {
        requested_bytes: usize,
        minimum_bytes: usize,
    },

    #[error("http operation '{operation}' timed out after {timeout_ms} ms")]
    HttpTimeout { operation: String, timeout_ms: u64 },

    #[error("http transport error for '{operation}': {message}")]
    HttpTransport { operation: String, message: String },

    #[error("http operation '{operation}' returned status {status}: {body_preview}")]
    HttpStatus {
        operation: String,
        status: u16,
        body_preview: serde_json::Value,
    },

    #[error("cli operation '{operation}' timed out after {timeout_ms} ms")]
    CliTimeout { operation: String, timeout_ms: u64 },

    #[error("cli transport error for '{operation}': {message}")]
    CliTransport { operation: String, message: String },

    #[error("source call cancelled by signal {signal}; upstream effects may be unknown")]
    CallCancelled { signal: i32 },

    #[error("cli operation '{operation}' exited with code {exit_code}: {stderr_preview}")]
    CliExit {
        operation: String,
        exit_code: i32,
        stderr_preview: serde_json::Value,
    },

    #[error("mcp operation '{operation}' timed out after {timeout_ms} ms")]
    McpTimeout { operation: String, timeout_ms: u64 },

    #[error("mcp transport error for '{operation}': {message}")]
    McpTransport { operation: String, message: String },

    #[error("mcp protocol error for '{operation}': {message}: {preview}")]
    McpProtocol {
        operation: String,
        message: String,
        preview: serde_json::Value,
    },

    #[error("mcp tool '{operation}' returned isError: {content_preview}")]
    McpToolError {
        operation: String,
        content_preview: serde_json::Value,
    },

    #[error("storage error: {0}")]
    Storage(String),

    #[error("storage remained busy after {attempts} attempts: {message}")]
    StorageBusy { attempts: usize, message: String },

    /// The database file has contents the database cannot interpret.
    #[error("the local store is damaged and cannot be read: {0}")]
    StorageDamaged(String),

    #[error(
        "the operation finished, but its result was not saved: the store stayed busy for {attempts} attempts ({message})"
    )]
    CaptureNotSaved {
        attempts: usize,
        message: String,
        /// File holding the redacted result, when it could be kept.
        saved_to: Option<String>,
    },

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("import error from {format}: {reason}")]
    ImportError { format: String, reason: String },
}

impl CoreError {
    pub fn storage(e: impl std::fmt::Display) -> Self {
        CoreError::Storage(e.to_string())
    }

    pub fn kind(&self) -> &'static str {
        match self {
            CoreError::CliUsage(_) => "cli_usage",
            CoreError::UnknownSource(_) => "unknown_source",
            CoreError::UnknownOperation { .. } => "unknown_operation",
            CoreError::CursorNotFound(_) => "cursor_not_found",
            CoreError::CursorExpired(_, _) => "cursor_expired",
            CoreError::PathOutsideBoundary { .. } => "path_outside_boundary",
            CoreError::PathNotFound { .. } => "path_not_found",
            CoreError::ExpansionRedacted(_, _) => "expansion_redacted",
            CoreError::CacheMiss(_) => "cache_miss",
            CoreError::RequiresConfirmation { .. } => "requires_confirmation",
            CoreError::ShellNotTrusted { .. } => "shell_not_trusted",
            CoreError::NetworkNotTrusted { .. } => "network_not_trusted",
            CoreError::DiscoveryNotReadOnly { .. } => "discovery_not_read_only",
            CoreError::DiscoveryMutating { .. } => "discovery_mutating",
            CoreError::DiscoveryRequiresConfirmation { .. } => "discovery_requires_confirmation",
            CoreError::BadPointer(_) => "bad_pointer",
            CoreError::BadArgs { .. } => "bad_args",
            CoreError::BudgetTooSmall { .. } => "budget_too_small",
            CoreError::CaptureStopped { .. } => "capture_stopped",
            CoreError::HttpTimeout { .. } => "http_timeout",
            CoreError::HttpTransport { .. } => "http_transport",
            CoreError::HttpStatus { .. } => "http_status",
            CoreError::CliTimeout { .. } => "cli_timeout",
            CoreError::CliTransport { .. } => "cli_transport",
            CoreError::CallCancelled { .. } => "call_cancelled",
            CoreError::CliExit { .. } => "cli_exit",
            CoreError::McpTimeout { .. } => "mcp_timeout",
            CoreError::McpTransport { .. } => "mcp_transport",
            CoreError::McpProtocol { .. } => "mcp_protocol",
            CoreError::McpToolError { .. } => "mcp_tool_error",
            CoreError::Storage(_) => "storage",
            CoreError::StorageBusy { .. } => "storage_busy",
            CoreError::CaptureNotSaved { .. } => "capture_not_saved",
            CoreError::StorageDamaged(_) => "storage_damaged",
            CoreError::Json(_) => "json",
            CoreError::Io(_) => "io",
            CoreError::ImportError { .. } => "import_error",
        }
    }

    pub fn hint(&self) -> String {
        match self {
            CoreError::CliUsage(_) => {
                "Run `prog --help` to see the supported command tree.".to_string()
            }
            CoreError::UnknownSource(source) => {
                format!("Run `prog discover {source} --kind <http|cli|mcp> --seed <seed>` first.")
            }
            CoreError::UnknownOperation { source_id, .. } => {
                format!("Run `prog hints {source_id}` to list operations.")
            }
            CoreError::CursorNotFound(_) => {
                "Check --dir/PROG_DIR or re-run the original call to create a cursor.".to_string()
            }
            CoreError::CursorExpired(_, _) => {
                "Re-run the original call to refresh the cache.".to_string()
            }
            CoreError::PathOutsideBoundary { .. } => {
                "Choose a path inside the cursor's root path.".to_string()
            }
            CoreError::PathNotFound { .. } => {
                "Use the reported ancestor keys to choose an existing JSON Pointer.".to_string()
            }
            CoreError::ExpansionRedacted(_, rule) => {
                format!("The expansion redaction rule '{rule}' blocks this path.")
            }
            CoreError::CacheMiss(_) => {
                "Re-run the original call or choose an unexpired cache key.".to_string()
            }
            CoreError::RequiresConfirmation { .. } => {
                "Pass --yes only after confirming the mutation is intended.".to_string()
            }
            CoreError::ShellNotTrusted { .. } => {
                "Set trust.allow_shell in the source profile only if this command is trusted."
                    .to_string()
            }
            CoreError::NetworkNotTrusted { .. } => {
                "Set trust.allow_network in the source profile only if this network source is trusted."
                    .to_string()
            }
            CoreError::DiscoveryNotReadOnly { .. } => {
                "Mark the operation read_only only when probing it cannot mutate upstream state."
                    .to_string()
            }
            CoreError::DiscoveryMutating { .. } => {
                "Set effects.mutating=false only when probing cannot mutate upstream state."
                    .to_string()
            }
            CoreError::DiscoveryRequiresConfirmation { .. } => {
                "Set effects.requires_confirmation=false only for operations safe to invoke automatically."
                    .to_string()
            }
            CoreError::BadPointer(_) => {
                "Use an RFC 6901 JSON Pointer such as /items/0/body.".to_string()
            }
            CoreError::BadArgs { .. } => "Fix the named missing or unknown arguments.".to_string(),
            CoreError::CaptureStopped { .. } => {
                "Check the input and capture stop reason; provide a complete artifact within --max-input-bytes and --timeout-ms, or explicitly raise those limits.".to_string()
            }
            CoreError::BudgetTooSmall { minimum_bytes, .. } => {
                format!("Raise --budget-bytes to at least {minimum_bytes}.")
            }
            CoreError::HttpTimeout { .. } => {
                "Increase the operation timeout or retry when the upstream is healthy.".to_string()
            }
            CoreError::HttpTransport { .. } => {
                "Check the upstream URL, network access, and TLS settings.".to_string()
            }
            CoreError::HttpStatus { .. } => {
                "Inspect the bounded response preview and adjust the request or credentials."
                    .to_string()
            }
            CoreError::CliTimeout { .. } => {
                "Increase the operation timeout or inspect the command for a hang.".to_string()
            }
            CoreError::CliTransport { .. } => {
                "Check that the executable and working directory exist.".to_string()
            }
            CoreError::CallCancelled { .. } => {
                "Inspect stored evidence and verify upstream state before retrying; interrupted network or mutating work may have taken effect.".to_string()
            }
            CoreError::CliExit { .. } => {
                "Inspect the bounded stderr preview and adjust the command arguments.".to_string()
            }
            CoreError::McpTimeout { .. } => {
                "Increase the MCP timeout or inspect the stdio server for a hang.".to_string()
            }
            CoreError::McpTransport { .. } => {
                "Check the MCP server command, arguments, environment, and stderr diagnostics."
                    .to_string()
            }
            CoreError::McpProtocol { .. } => {
                "Inspect the bounded MCP preview and verify the server follows the negotiated protocol."
                    .to_string()
            }
            CoreError::McpToolError { .. } => {
                "Inspect the bounded tool error content and adjust the call arguments.".to_string()
            }
            CoreError::Storage(_) => {
                "Check the local .prog store and filesystem permissions.".to_string()
            }
            CoreError::StorageBusy { attempts, .. } => format!(
                "Retry the operation; the local .prog store was busy for {attempts} bounded attempts."
            ),
            CoreError::CaptureNotSaved {
                saved_to: Some(path),
                ..
            } => format!(
                "Do not repeat the operation to recover its output: any side effects already happened. Read the redacted result with `prog observe --file {path}`."
            ),
            CoreError::StorageDamaged(_) => {
                "Move `cache/data.redb` out of the store directory to start with an empty cache; source profiles are separate files and stay. If this was `run` or `call`, the operation may already have run: check its effects before repeating it.".to_string()
            }
            CoreError::CaptureNotSaved { saved_to: None, .. } => {
                "Any side effects already happened. Check the resulting state before repeating the operation.".to_string()
            }
            CoreError::Json(_) => "Provide valid JSON for the requested argument.".to_string(),
            CoreError::Io(_) => "Check the referenced path and filesystem permissions.".to_string(),
            CoreError::ImportError { format, .. } => {
                format!("Check the {} import format and source schema.", format)
            }
        }
    }

    pub fn envelope(&self) -> ErrorEnvelope {
        ErrorEnvelope {
            error: ErrorBody {
                kind: self.kind().to_string(),
                message: self.to_string(),
                hint: self.hint(),
                retryable: matches!(self, CoreError::StorageBusy { .. }),
                capture: match self {
                    CoreError::CaptureStopped { capture, .. } => Some((**capture).clone()),
                    _ => None,
                },
                attempts: match self {
                    CoreError::StorageBusy { attempts, .. }
                    | CoreError::CaptureNotSaved { attempts, .. } => Some(*attempts),
                    _ => None,
                },
                saved_to: match self {
                    CoreError::CaptureNotSaved { saved_to, .. } => saved_to.clone(),
                    _ => None,
                },
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct ErrorBody {
    pub kind: String,
    pub message: String,
    pub hint: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempts: Option<usize>,
    /// Acquisition facts for a rejected input; no artifact or cursor was persisted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<crate::CaptureCompleteness>,
    /// File holding the redacted result of an operation that finished while
    /// the store was unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_to: Option<String>,
}

pub type Result<T> = std::result::Result<T, CoreError>;
