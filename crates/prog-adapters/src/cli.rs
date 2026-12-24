use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use crate::process::{ProcessCapture, capture_process, configure_capture_process};

use crate::{
    template::{Part, parts_in_context, scalar_text},
    text::{hidden_lines, normalize_text, parse_structured, text_window},
};
use prog_core::{CoreError, RedactionPolicy, Result, TrustSettings, is_sensitive_name};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

use crate::execution_context::ExecutionContext;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliSource {
    pub id: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_output_bytes")]
    pub max_stdout_bytes: usize,
    #[serde(default = "default_max_output_bytes")]
    pub max_stderr_bytes: usize,
    #[serde(default)]
    pub trust: TrustSettings,
    #[serde(default)]
    pub operations: Vec<CliOperation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliOperation {
    pub id: String,
    #[serde(default)]
    pub input_schema: Value,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
    #[serde(default)]
    pub shell: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_stdout_bytes: Option<usize>,
    #[serde(default)]
    pub max_stderr_bytes: Option<usize>,
    #[serde(default)]
    pub sensitive_args: Vec<String>,
}

impl CliOperation {
    /// Every argument name the command, argv, and environment templates use.
    pub fn placeholders(&self) -> BTreeSet<String> {
        std::iter::once(&self.command)
            .chain(&self.args)
            .chain(self.env.values())
            .flat_map(|template| self.parts(template))
            .filter_map(|part| match part {
                Part::Placeholder(name) => Some(name.to_string()),
                Part::Literal(_) => None,
            })
            .collect()
    }

    /// `${HOME}` and Git's `HEAD@{upstream}` belong to the command, so they
    /// are literal unless the input schema declares the name. `user@{host}` is
    /// a placeholder.
    fn parts<'t>(&self, template: &'t str) -> Vec<Part<'t>> {
        let declared = |name: &str| {
            self.input_schema
                .get("properties")
                .is_some_and(|properties| properties.get(name).is_some())
        };
        let belongs_to_command = |before: &str, name: &str| {
            before.ends_with('$')
                || before.ends_with('@') && matches!(name, "upstream" | "u" | "push")
        };
        parts_in_context(template, |before, name| {
            is_placeholder_name(name) && (!belongs_to_command(before, name) || declared(name))
        })
    }

    /// Refuse a text argument that would start an argv element with `-`: the
    /// command would read it as an option, whatever the operation declares.
    fn refuse_option_values(&self, args: &Map<String, Value>) -> Result<()> {
        for template in self.args.iter().take_while(|template| *template != "--") {
            let first = self
                .parts(template)
                .into_iter()
                .find_map(|part| match part {
                    Part::Literal(_) => Some(None),
                    Part::Placeholder(name) => match args.get(name) {
                        Some(Value::String(text)) if text.is_empty() => None,
                        Some(Value::String(text)) if text.starts_with('-') => Some(Some(name)),
                        _ => Some(None),
                    },
                });
            if let Some(Some(name)) = first {
                return Err(CoreError::BadArgs {
                    operation: self.id.clone(),
                    reason: format!(
                        "the value of '{name}' starts with '-', so the command could read it as an option; pass a number as a JSON number, or register the command with -- before {{{name}}} or as --flag={{{name}}}"
                    ),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliCallResult {
    pub data: Value,
    pub provenance: CliProvenance,
    pub diagnostics: CliDiagnostics,
    pub received_error: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliProvenance {
    pub source_id: String,
    pub operation: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CliDiagnostics {
    pub stderr: Value,
}

impl CliSource {
    /// Capture the effective directory and inherited environment for one call.
    pub fn execution_context(&self, operation_id: &str) -> Result<ExecutionContext> {
        let operation = self
            .operations
            .iter()
            .find(|operation| operation.id == operation_id)
            .ok_or_else(|| CoreError::UnknownOperation {
                source_id: self.id.clone(),
                operation: operation_id.to_string(),
            })?;
        Ok(ExecutionContext::inherit(operation.working_dir.as_deref())?)
    }

    pub async fn execute(&self, operation_id: &str, args: &Value) -> Result<CliCallResult> {
        let context = self.execution_context(operation_id)?;
        self.execute_in_context(operation_id, args, &context).await
    }

    /// Execute using the same transient context used to identify this call.
    pub async fn execute_in_context(
        &self,
        operation_id: &str,
        args: &Value,
        context: &ExecutionContext,
    ) -> Result<CliCallResult> {
        let operation = self
            .operations
            .iter()
            .find(|operation| operation.id == operation_id)
            .ok_or_else(|| CoreError::UnknownOperation {
                source_id: self.id.clone(),
                operation: operation_id.to_string(),
            })?;
        if operation.shell && !self.trust.allow_shell {
            return Err(CoreError::ShellNotTrusted {
                operation: operation.id.clone(),
            });
        }
        let args_object = args_object(operation, args)?;
        validate_args(operation, args_object)?;
        operation.refuse_option_values(args_object)?;

        let render =
            |template: &String| substitute_template(operation.parts(template), args_object);
        let rendered_command = render(&operation.command)?;
        let rendered_args = operation
            .args
            .iter()
            .map(render)
            .collect::<Result<Vec<_>>>()?;
        let rendered_env = operation
            .env
            .iter()
            .map(|(name, template)| Ok((name.clone(), render(template)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let timeout_ms = operation.timeout_ms.unwrap_or(self.timeout_ms);
        let max_stdout_bytes = operation.max_stdout_bytes.unwrap_or(self.max_stdout_bytes);
        let max_stderr_bytes = operation.max_stderr_bytes.unwrap_or(self.max_stderr_bytes);

        let mut command = Command::new(&rendered_command);
        context.configure(&mut command);
        command
            .args(&rendered_args)
            .envs(rendered_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_capture_process(&mut command);

        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut child = command.spawn().map_err(|error| CoreError::CliTransport {
            operation: operation.id.clone(),
            message: error.to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| CoreError::CliTransport {
            operation: operation.id.clone(),
            message: "failed to capture stdout".to_string(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| CoreError::CliTransport {
            operation: operation.id.clone(),
            message: "failed to capture stderr".to_string(),
        })?;

        let stdout_task = tokio::spawn(read_bounded(stdout, max_stdout_bytes));
        let stderr_task = tokio::spawn(read_bounded(stderr, max_stderr_bytes));
        let capture = capture_process(
            child,
            stdout_task,
            stderr_task,
            deadline,
            std::future::pending(),
        )
        .await
        .map_err(|error| CoreError::CliTransport {
            operation: operation.id.clone(),
            message: error.to_string(),
        })?;
        let (status, stdout, stderr) = match capture {
            ProcessCapture::Complete {
                status,
                stdout,
                stderr,
            } => (status, stdout, stderr),
            ProcessCapture::Interrupted { .. } => {
                return Err(CoreError::CliTimeout {
                    operation: operation.id.clone(),
                    timeout_ms,
                });
            }
        };
        let duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        let exit_code = status.code().unwrap_or(-1);
        let stderr_text = normalize_capture(&stderr);
        let provenance = CliProvenance {
            source_id: self.id.clone(),
            operation: operation.id.clone(),
            argv: redact_argv(
                std::iter::once(rendered_command.clone())
                    .chain(rendered_args.clone())
                    .collect(),
                args_object,
                operation,
            ),
            exit_code: Some(exit_code),
            duration_ms,
            stdout_bytes: stdout.total_bytes,
            stderr_bytes: stderr.total_bytes,
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
            args: redacted_args(args_object, &operation.sensitive_args),
        };
        let diagnostics = CliDiagnostics {
            stderr: text_window(&stderr_text),
        };
        let mut warnings = Vec::new();
        if stdout.truncated {
            warnings.push(format!(
                "stdout exceeded max_stdout_bytes ({max_stdout_bytes}); output was truncated"
            ));
        }
        if stderr.truncated {
            warnings.push(format!(
                "stderr exceeded max_stderr_bytes ({max_stderr_bytes}); diagnostics were truncated"
            ));
        }

        // A failed command's stderr is part of the payload; a successful one's
        // is only summarized beside it.
        let hidden_stderr_lines = hidden_lines(&stderr_text);
        if status.success() && hidden_stderr_lines > 0 {
            warnings.push(format!(
                "{hidden_stderr_lines} stderr line(s) are not kept; diagnostics hold only the first and last lines"
            ));
        }

        if !status.success() {
            warnings.push(format!(
                "command exited with code {exit_code}; stdout and stderr captured as error evidence"
            ));
        }

        Ok(CliCallResult {
            data: if status.success() {
                normalize_stdout(&stdout)
            } else {
                json!({
                    "stdout": normalize_stdout(&stdout),
                    "stderr": stderr_text,
                    "exit_code": exit_code,
                })
            },
            provenance,
            diagnostics,
            received_error: !status.success(),
            warnings,
        })
    }
}

fn args_object<'a>(operation: &CliOperation, args: &'a Value) -> Result<&'a Map<String, Value>> {
    args.as_object().ok_or_else(|| CoreError::BadArgs {
        operation: operation.id.clone(),
        reason: "args must be a JSON object".to_string(),
    })
}

fn validate_args(operation: &CliOperation, args: &Map<String, Value>) -> Result<()> {
    let constraints = arg_constraints(operation)?;
    let missing: Vec<&String> = constraints
        .required
        .iter()
        .filter(|name| !args.contains_key(*name))
        .collect();
    let unknown: Vec<&String> = if constraints.allow_unknown {
        Vec::new()
    } else {
        args.keys()
            .filter(|name| !constraints.allowed.contains(*name))
            .collect()
    };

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

struct ArgConstraints {
    required: BTreeSet<String>,
    allowed: BTreeSet<String>,
    allow_unknown: bool,
}

fn arg_constraints(operation: &CliOperation) -> Result<ArgConstraints> {
    let referenced = operation.placeholders();
    if operation.input_schema.is_null() {
        return Ok(ArgConstraints {
            required: referenced.clone(),
            allowed: referenced,
            allow_unknown: false,
        });
    }

    let schema = operation
        .input_schema
        .as_object()
        .ok_or_else(|| CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "input_schema must be a JSON object".to_string(),
        })?;
    if let Some(schema_type) = schema.get("type").and_then(Value::as_str)
        && schema_type != "object"
    {
        return Err(CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "input_schema.type must be 'object'".to_string(),
        });
    }

    let mut required = referenced.clone();
    if let Some(required_values) = schema.get("required") {
        let required_values = required_values
            .as_array()
            .ok_or_else(|| CoreError::BadArgs {
                operation: operation.id.clone(),
                reason: "input_schema.required must be an array".to_string(),
            })?;
        for value in required_values {
            let name = value.as_str().ok_or_else(|| CoreError::BadArgs {
                operation: operation.id.clone(),
                reason: "input_schema.required entries must be strings".to_string(),
            })?;
            required.insert(name.to_string());
        }
    }

    let mut allowed = BTreeSet::new();
    if let Some(properties) = schema.get("properties") {
        let properties = properties.as_object().ok_or_else(|| CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: "input_schema.properties must be an object".to_string(),
        })?;
        allowed.extend(properties.keys().cloned());
    }
    allowed.extend(required.iter().cloned());

    Ok(ArgConstraints {
        required,
        allowed,
        allow_unknown: schema
            .get("additional_properties")
            .or_else(|| schema.get("additionalProperties"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn substitute_template(template: Vec<Part>, args: &Map<String, Value>) -> Result<String> {
    let mut output = String::new();
    for part in template {
        match part {
            Part::Literal(text) => output.push_str(text),
            Part::Placeholder(name) => {
                let value = args.get(name).ok_or_else(|| CoreError::BadArgs {
                    operation: "cli template".to_string(),
                    reason: format!("missing parameter '{name}'"),
                })?;
                output.push_str(&arg_to_string(name, value)?);
            }
        }
    }
    Ok(output)
}

fn is_placeholder_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn arg_to_string(name: &str, value: &Value) -> Result<String> {
    scalar_text(value).ok_or_else(|| CoreError::BadArgs {
        operation: "cli template".to_string(),
        reason: if value.is_null() {
            format!("parameter '{name}' cannot be null")
        } else {
            format!("parameter '{name}' must be scalar")
        },
    })
}

#[derive(Debug)]
struct Capture {
    bytes: Vec<u8>,
    total_bytes: usize,
    truncated: bool,
}

async fn read_bounded<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> std::io::Result<Capture> {
    let mut output = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read);
        let remaining = cap.saturating_sub(output.len());
        if remaining > 0 {
            output.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        if read > remaining || total_bytes > cap {
            truncated = true;
        }
    }
    Ok(Capture {
        bytes: output,
        total_bytes,
        truncated,
    })
}

fn normalize_stdout(stdout: &Capture) -> Value {
    parse_structured(&stdout.bytes, stdout.truncated).unwrap_or_else(|| normalize_capture(stdout))
}

fn normalize_capture(capture: &Capture) -> Value {
    normalize_text(&capture.bytes, capture.total_bytes, capture.truncated)
}

fn redacted_args(args: &Map<String, Value>, sensitive: &[String]) -> Value {
    RedactionPolicy::with_extra_persistence_names(sensitive)
        .apply_persistence(&Value::Object(args.clone()))
        .0
}

fn redact_argv(
    argv: Vec<String>,
    args: &Map<String, Value>,
    operation: &CliOperation,
) -> Vec<String> {
    let sensitive_values: Vec<String> = args
        .iter()
        .filter(|(name, _)| {
            operation.sensitive_args.iter().any(|arg| arg == *name) || is_sensitive_name(name)
        })
        .filter_map(|(_, value)| redaction_value(value))
        .collect();

    argv.into_iter()
        .map(|part| {
            sensitive_values.iter().fold(part, |redacted, secret| {
                redacted.replace(secret, "[REDACTED]")
            })
        })
        .collect()
}

fn redaction_value(value: &Value) -> Option<String> {
    let value = match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Null | Value::Array(_) | Value::Object(_) => return None,
    };
    (!value.is_empty()).then_some(value)
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_max_output_bytes() -> usize {
    1024 * 1024
}
