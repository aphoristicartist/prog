//! Source onboarding commands.

use crate::*;

pub(crate) async fn source_command(
    store: &Store,
    dir: &Path,
    command: &SourceCommand,
) -> Result<SourceAddReport> {
    match command {
        SourceCommand::AddHttp(args) => source_add_http(store, dir, args).await,
        SourceCommand::AddCli(args) => source_add_cli(store, dir, args).await,
        SourceCommand::AddMcp(args) => source_add_mcp(store, dir, args).await,
    }
}

async fn source_add_mcp(
    store: &Store,
    dir: &Path,
    args: &SourceAddMcpArgs,
) -> Result<SourceAddReport> {
    let Some((command, command_args)) = args.command.split_first() else {
        return Err(CoreError::BadArgs {
            operation: "source add-mcp".to_string(),
            reason: "pass an MCP stdio server command after --".to_string(),
        });
    };
    refuse_literal_credentials("source add-mcp", &args.command, "after --")?;
    let seed = json!({
        "kind": "mcp",
        "command": command,
        "args": command_args
    });
    let discovery =
        discover_from_seed(store, &args.source_id, SourceKind::Mcp, seed.clone(), false).await?;
    let profile = store
        .read_profile(&args.source_id)?
        .ok_or_else(|| CoreError::UnknownSource(args.source_id.clone()))?;
    let operations = profile
        .operations
        .iter()
        .map(|operation| operation.id.clone())
        .collect::<Vec<_>>();
    let mut next_steps = vec![format!(
        "prog --dir {} hints {}",
        shell_quote(&dir.to_string_lossy()),
        args.source_id
    )];
    for operation in &profile.operations {
        let (effects, _) = effective_effects(&operation.effects, &profile.trust);
        next_steps.extend(source_add_next_steps(
            dir,
            &args.source_id,
            &operation.id,
            &operation.input_schema,
            effects.mutating || effects.requires_confirmation,
        ));
    }
    next_steps.sort();
    next_steps.dedup();
    Ok(SourceAddReport {
        schema: DISCLOSURE_SCHEMA,
        source_id: args.source_id.clone(),
        kind: prog_core::SourceKind::Mcp,
        operation: operations
            .first()
            .cloned()
            .unwrap_or_else(|| "*".to_string()),
        operations,
        generated_seed: seed,
        next_steps,
        structured_output: Vec::new(),
        warnings: discovery.warnings.clone(),
        discovery,
    })
}

async fn source_add_http(
    store: &Store,
    dir: &Path,
    args: &SourceAddHttpArgs,
) -> Result<SourceAddReport> {
    let operation = source_add_operation(&args.operation, "source add-http")?;
    let method = normalize_http_method(&args.method)?;
    let url = split_http_url(&args.url)?;
    refuse_url_credentials(&url)?;
    let read_only = method == "GET";
    let mut warnings = Vec::new();
    if !read_only {
        warnings.push(format!(
            "generated HTTP operation '{}' is confirmation-gated because method '{}' is not GET",
            operation, method
        ));
    }
    let seed = json!({
        "kind": "http",
        "base_url": url.base_url,
        "operations": [{
            "name": operation,
            "method": method,
            "path": url.path,
            "query": url.query,
            "effect": generated_effect(read_only, true, false)
        }]
    });
    let discovery = discover_from_seed(
        store,
        &args.source_id,
        SourceKind::Http,
        seed.clone(),
        args.probe,
    )
    .await?;
    warnings.extend(discovery.warnings.clone());
    let input_schema = stored_input_schema(store, &args.source_id, &operation)?;
    let next_steps =
        source_add_next_steps(dir, &args.source_id, &operation, &input_schema, !read_only);
    Ok(SourceAddReport {
        schema: DISCLOSURE_SCHEMA,
        source_id: args.source_id.clone(),
        kind: prog_core::SourceKind::Http,
        operations: vec![operation.clone()],
        operation,
        generated_seed: seed,
        next_steps,
        structured_output: Vec::new(),
        warnings,
        discovery,
    })
}

async fn source_add_cli(
    store: &Store,
    dir: &Path,
    args: &SourceAddCliArgs,
) -> Result<SourceAddReport> {
    let operation = source_add_operation(&args.operation, "source add-cli")?;
    let Some((command, original_command_args)) = args.command.split_first() else {
        return Err(CoreError::BadArgs {
            operation: "source add-cli".to_string(),
            reason: "pass a command after --".to_string(),
        });
    };
    refuse_literal_credentials("source add-cli", &args.command, "after --")?;
    let read_only = args.read_only;
    let mut warnings = Vec::new();
    if !read_only {
        warnings.push(format!(
            "generated CLI operation '{}' is confirmation-gated; pass --read-only only for commands safe to invoke automatically",
            operation
        ));
    }
    let mut command_args = original_command_args.to_vec();
    let mut structured_output = cli_structured_output_hints(command, &command_args);
    if args.prefer_json {
        let applicable = structured_output
            .iter()
            .find(|hint| hint.status == "suggested" && hint.confidence == "high")
            .cloned()
            .ok_or_else(|| CoreError::BadArgs {
                operation: "source add-cli --prefer-json".to_string(),
                reason: "no high-confidence structured-output flag is known for this invocation; add the CLI's JSON flag explicitly after --".to_string(),
            })?;
        command_args.extend(applicable.flag.clone());
        structured_output = cli_structured_output_hints(command, &command_args);
        warnings.push(format!(
            "applied structured-output flag {} after explicit --prefer-json",
            applicable.flag.join(" ")
        ));
    } else if let Some(hint) = structured_output
        .iter()
        .find(|hint| hint.status == "suggested")
    {
        warnings.push(format!(
            "structured output available: add {} after --, or pass --prefer-json when the suggestion is high-confidence",
            hint.flag.join(" ")
        ));
    }
    let seed = json!({
        "kind": "cli",
        "operations": [{
            "name": operation,
            "command": command,
            "args": command_args,
            "effect": generated_effect(read_only, false, false)
        }]
    });
    let discovery = discover_from_seed(
        store,
        &args.source_id,
        SourceKind::Cli,
        seed.clone(),
        args.probe,
    )
    .await?;
    warnings.extend(discovery.warnings.clone());
    let input_schema = stored_input_schema(store, &args.source_id, &operation)?;
    let next_steps =
        source_add_next_steps(dir, &args.source_id, &operation, &input_schema, !read_only);
    Ok(SourceAddReport {
        schema: DISCLOSURE_SCHEMA,
        source_id: args.source_id.clone(),
        kind: prog_core::SourceKind::Cli,
        operations: vec![operation.clone()],
        operation,
        generated_seed: seed,
        next_steps,
        structured_output,
        warnings,
        discovery,
    })
}

/// Profiles are stored as plain text and reused, so a literal credential in a
/// registered command is refused before anything is written. `place` says
/// where the arguments were written.
pub(crate) fn refuse_literal_credentials(
    operation: &str,
    argv: &[String],
    place: &str,
) -> Result<()> {
    let redacted = resolve_redaction(None).redact_argv(argv);
    let literal = argv
        .iter()
        .zip(&redacted)
        .position(|(arg, redacted)| holds_literal(arg, redacted));
    let Some(index) = literal else {
        return Ok(());
    };
    Err(CoreError::BadArgs {
        operation: operation.to_string(),
        reason: format!(
            "argument {} {place} looks like a literal credential, and profiles are stored as plain text; the command inherits your environment, so let it read the credential from an environment variable or its own config file, or register a wrapper script that does",
            index + 1
        ),
    })
}

/// Where a URL holds a literal credential, if it does.
pub(crate) fn credential_place(url: &HttpUrlParts) -> Option<String> {
    let policy = resolve_redaction(None);
    if policy
        .redact_text(&format!("{}{}", url.base_url, url.path))
        .1
        > 0
    {
        return Some("the URL path".to_string());
    }
    let (name, _) = url.query.iter().find(|(name, value)| {
        let pair = format!("{name}={value}");
        let redacted = policy.redact_argv(std::slice::from_ref(&pair));
        holds_literal(&pair, &redacted[0])
    })?;
    Some(format!("query parameter '{}'", policy.redact_text(name).0))
}

fn refuse_url_credentials(url: &HttpUrlParts) -> Result<()> {
    let Some(place) = credential_place(url) else {
        return Ok(());
    };
    Err(CoreError::BadArgs {
        operation: "source add-http".to_string(),
        reason: format!(
            "{place} looks like a literal credential, and profiles are stored as plain text; use `prog discover <id> --kind http --seed <file>` with \"auth\": [{{\"name\": \"api\", \"env\": \"API_TOKEN\", \"header\": \"Authorization\", \"format\": \"Bearer {{value}}\"}}] to read it from an environment variable, or put a {{placeholder}} there and pass the value with --args"
        ),
    })
}

/// True when redaction replaced more than a reference such as `$TOKEN`,
/// `${TOKEN}` or `{token}`. The replaced part is what `arg` does not share with
/// `redacted` at either end.
fn holds_literal(arg: &str, redacted: &str) -> bool {
    if arg == redacted {
        return false;
    }
    let start = redacted.find("[REDACTED").unwrap_or(0);
    let tail = redacted.rfind(']').map_or(0, |at| redacted.len() - at - 1);
    let Some(value) = arg.get(start..arg.len().saturating_sub(tail)) else {
        return true;
    };
    let value = value.trim();
    // `Bearer {token}`: the scheme is not secret.
    let value = match value.split_once(' ') {
        Some((scheme, rest))
            if ["bearer", "basic", "token"].contains(&scheme.to_ascii_lowercase().as_str()) =>
        {
            rest.trim_start()
        }
        _ => value,
    };
    let reference = value
        .strip_prefix("${")
        .or_else(|| value.strip_prefix('{'))
        .and_then(|rest| rest.strip_suffix('}'))
        .or_else(|| value.strip_prefix('$'));
    !reference.is_some_and(|name| {
        name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    })
}

fn cli_structured_output_hints(command: &str, args: &[String]) -> Vec<StructuredOutputHint> {
    let program = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
        .to_ascii_lowercase();
    if let Some(flag) = detected_json_flag(args) {
        return vec![StructuredOutputHint {
            status: "detected",
            flag,
            confidence: "high",
            reason: "the authored command already requests structured output".to_string(),
        }];
    }

    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    let hint = match program.as_str() {
        "kubectl" if words.first().is_some_and(|word| *word == "get") => {
            Some(StructuredOutputHint {
                status: "suggested",
                flag: vec!["-o".to_string(), "json".to_string()],
                confidence: "high",
                reason: "kubectl get has a stable JSON output mode".to_string(),
            })
        }
        "gh" if words.starts_with(&["issue", "list"]) => Some(StructuredOutputHint {
            status: "suggested",
            flag: vec![
                "--json".to_string(),
                "number,title,state,labels,updatedAt,url".to_string(),
            ],
            confidence: "high",
            reason: "gh issue list supports an explicit JSON field set".to_string(),
        }),
        "gh" if words.starts_with(&["pr", "list"]) => Some(StructuredOutputHint {
            status: "suggested",
            flag: vec![
                "--json".to_string(),
                "number,title,state,author,labels,updatedAt,url".to_string(),
            ],
            confidence: "high",
            reason: "gh pr list supports an explicit JSON field set".to_string(),
        }),
        "gh" if words.starts_with(&["repo", "list"]) => Some(StructuredOutputHint {
            status: "suggested",
            flag: vec![
                "--json".to_string(),
                "nameWithOwner,description,isPrivate,updatedAt,url".to_string(),
            ],
            confidence: "high",
            reason: "gh repo list supports an explicit JSON field set".to_string(),
        }),
        "cargo"
            if !words.contains(&"--")
                && words
                    .first()
                    .is_some_and(|word| matches!(*word, "build" | "check" | "clippy" | "test")) =>
        {
            Some(StructuredOutputHint {
                status: "suggested",
                flag: vec!["--message-format=json".to_string()],
                confidence: "high",
                reason: "cargo supports newline-delimited JSON compiler messages".to_string(),
            })
        }
        "npm"
            if words.first().is_some_and(|word| {
                matches!(*word, "audit" | "list" | "ls" | "outdated" | "view")
            }) =>
        {
            Some(StructuredOutputHint {
                status: "suggested",
                flag: vec!["--json".to_string()],
                confidence: "high",
                reason: "this npm command supports JSON output".to_string(),
            })
        }
        _ => None,
    };
    hint.into_iter().collect()
}

fn detected_json_flag(args: &[String]) -> Option<Vec<String>> {
    for (index, arg) in args.iter().enumerate() {
        let normalized = arg.to_ascii_lowercase();
        if matches!(normalized.as_str(), "--json" | "--json=true")
            || normalized.starts_with("--message-format=json")
            || normalized.starts_with("--format=json")
            || normalized.starts_with("--output=json")
        {
            return Some(vec![arg.clone()]);
        }
        if matches!(normalized.as_str(), "--format" | "--output" | "-o")
            && args
                .get(index + 1)
                .is_some_and(|value| value.eq_ignore_ascii_case("json"))
        {
            return Some(vec![arg.clone(), args[index + 1].clone()]);
        }
    }
    None
}

fn source_add_operation(operation: &str, context: &str) -> Result<String> {
    let operation = operation.trim();
    if operation.is_empty() {
        return Err(CoreError::BadArgs {
            operation: context.to_string(),
            reason: "--operation must not be empty".to_string(),
        });
    }
    Ok(operation.to_string())
}

fn stored_input_schema(store: &Store, source_id: &str, operation: &str) -> Result<Value> {
    let profile = store
        .read_profile(source_id)?
        .ok_or_else(|| CoreError::UnknownSource(source_id.to_string()))?;
    Ok(profile_operation(&profile, operation)?.input_schema.clone())
}

/// `input_schema` supplies the names a caller must fill in, so the suggested
/// call shows every required argument instead of an empty object.
fn source_add_next_steps(
    dir: &Path,
    source_id: &str,
    operation: &str,
    input_schema: &Value,
    needs_yes: bool,
) -> Vec<String> {
    let confirmation = if needs_yes { " --yes" } else { "" };
    let dir = shell_quote(&dir.to_string_lossy());
    vec![
        format!("prog --dir {dir} hints {source_id} {operation}"),
        format!(
            "prog --dir {dir} call {source_id} {operation} --args {}{confirmation}",
            shell_quote(&example_args(input_schema).to_string())
        ),
    ]
}

pub(crate) fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':'))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn generated_effect(read_only: bool, network: bool, shell: bool) -> Value {
    json!({
        "read_only": read_only,
        "mutating": !read_only,
        "network": network,
        "shell": shell,
        "sensitive": !read_only,
        "cacheable": read_only,
        "requires_confirmation": !read_only
    })
}

fn normalize_http_method(method: &str) -> Result<String> {
    let method = method.trim().to_ascii_uppercase();
    if method.is_empty() || !method.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return Err(CoreError::BadArgs {
            operation: "source add-http".to_string(),
            reason: "--method must be an HTTP token such as GET or POST".to_string(),
        });
    }
    Ok(method)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HttpUrlParts {
    pub(crate) base_url: String,
    pub(crate) path: String,
    pub(crate) query: BTreeMap<String, String>,
}

pub(crate) fn split_http_url(raw: &str) -> Result<HttpUrlParts> {
    let raw = raw.trim();
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(CoreError::BadArgs {
            operation: "source add-http".to_string(),
            reason: "--url must include http:// or https://".to_string(),
        });
    };
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err(CoreError::BadArgs {
            operation: "source add-http".to_string(),
            reason: "--url scheme must be http or https".to_string(),
        });
    }
    if rest.contains('#') {
        return Err(CoreError::BadArgs {
            operation: "source add-http".to_string(),
            reason: "--url fragments are not part of HTTP requests; remove the fragment"
                .to_string(),
        });
    }
    let split_at = rest
        .find(|ch| ['/', '?'].contains(&ch))
        .unwrap_or(rest.len());
    let authority = &rest[..split_at];
    if authority.is_empty() || authority.contains('@') {
        return Err(CoreError::BadArgs {
            operation: "source add-http".to_string(),
            reason: "--url must include a host and must not embed credentials".to_string(),
        });
    }
    let tail = &rest[split_at..];
    let (path, query_raw) = if tail.is_empty() {
        ("/", "")
    } else if let Some(query) = tail.strip_prefix('?') {
        ("/", query)
    } else if let Some((path, query)) = tail.split_once('?') {
        (if path.is_empty() { "/" } else { path }, query)
    } else {
        (tail, "")
    };
    let query = split_http_query(query_raw)?;
    Ok(HttpUrlParts {
        base_url: format!("{scheme}://{authority}"),
        path: path.to_string(),
        query,
    })
}

fn split_http_query(raw: &str) -> Result<BTreeMap<String, String>> {
    let mut query = BTreeMap::new();
    if raw.is_empty() {
        return Ok(query);
    }
    for pair in raw.split('&').filter(|pair| !pair.is_empty()) {
        let Some((key, value)) = pair.split_once('=') else {
            let (pair, _) = resolve_redaction(None).redact_text(pair);
            return Err(CoreError::BadArgs {
                operation: "source add-http".to_string(),
                reason: format!("query parameter '{pair}' must use key=value form"),
            });
        };
        if key.is_empty() {
            return Err(CoreError::BadArgs {
                operation: "source add-http".to_string(),
                reason: "query parameter names must not be empty".to_string(),
            });
        }
        let name = decode_query_part(key).ok_or_else(|| not_utf8(key))?;
        // The stored value is a template: an encoded brace is data, and there
        // is no way to write a literal brace in a template.
        let encoded_brace = value.to_ascii_uppercase();
        if encoded_brace.contains("%7B") || encoded_brace.contains("%7D") {
            return Err(CoreError::BadArgs {
                operation: "source add-http".to_string(),
                reason: format!(
                    "query parameter '{name}' contains an encoded brace, which would be read as a template placeholder; use '{name}={{{name}}}' in --url and pass the value with --args"
                ),
            });
        }
        let value = decode_query_part(value).ok_or_else(|| not_utf8(&name))?;
        if query.insert(name.clone(), value).is_some() {
            return Err(CoreError::BadArgs {
                operation: "source add-http".to_string(),
                reason: format!("query parameter '{name}' appears more than once"),
            });
        }
    }
    Ok(query)
}

fn not_utf8(name: &str) -> CoreError {
    CoreError::BadArgs {
        operation: "source add-http".to_string(),
        reason: format!("query parameter '{name}' is not valid UTF-8 after percent-decoding"),
    }
}

/// Decode one form-encoded query name or value: `+` is a space, `%XX` a byte.
/// A `%` that starts no valid escape stands for itself. `None` means the bytes
/// are not UTF-8.
fn decode_query_part(raw: &str) -> Option<String> {
    let hex = |byte: Option<&u8>| byte.and_then(|byte| char::from(*byte).to_digit(16));
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match (bytes[at], hex(bytes.get(at + 1)), hex(bytes.get(at + 2))) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(u8::try_from(high * 16 + low).ok()?);
                at += 3;
            }
            (b'+', _, _) => {
                decoded.push(b' ');
                at += 1;
            }
            (byte, _, _) => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}
