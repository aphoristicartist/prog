//! Artifact observation and normalization commands.

use crate::commands::markup;
use crate::*;

pub(crate) async fn observe_artifact(
    store: &Store,
    lens_dir: Option<&Path>,
    args: &ObserveArgs,
    ctx: &mut InvocationContext,
) -> Result<DisclosureEnvelope> {
    store.release()?;
    ctx.set_capture(super::observe_input::budget(args));
    let input = read_observation_input(args).await?;
    let mut normalized = normalize_observation(&input.bytes, &input.mime)?;
    let selection = match &args.generated_by {
        Some(generated) => {
            let text = String::from_utf8_lossy(&input.bytes);
            if generated.tool == prog_core::ReportTool::Playwright {
                markup::name_playwright_projects(&mut normalized.payload, &text);
            }
            let proven = prog_core::attach_report_command(
                &mut normalized.payload,
                prog_core::GeneratedReport {
                    tool: generated.tool,
                    command: generated.command.clone(),
                    stdout: &generated.stdout,
                    text: &text,
                    read_source: &|path| super::run::read_test_source(&generated.cwd.join(path)),
                },
            );
            generated_report_selection(args, &input.name, &normalized.payload, proven)
        }
        None => selection_coverage(&args.selection_scopes, args.selection_exhaustive),
    };
    let lens = match &args.lens {
        Some(id) => {
            let lens = load_lens(lens_dir, id, "observe --lens")?;
            validate_lens_matches_observe(&lens, &input, &normalized)?;
            Some(lens)
        }
        None => None,
    };
    let redaction = resolve_redaction(None);
    let redacted = RawPayload::new(normalized.payload).redact(&redaction);
    let redacted_paths = redacted.redacted_paths;
    let value_scan = redacted.value_scan;
    let payload = redacted.payload;
    let redacted_bytes = serde_json::to_vec(payload.as_value())?;
    let payload_bytes = redacted_bytes.len().try_into().unwrap_or(u64::MAX);
    // Text lines are redacted before they become values, so the value layer
    // alone does not tell whether anything was removed.
    let was_redacted = !redacted_paths.is_empty()
        || redacted_bytes
            .windows(b"[REDACTED:".len())
            .any(|window| window == b"[REDACTED:");
    let cache_key = Store::cache_key(
        "observe",
        &input.name,
        &json!({
            "kind": normalized.kind,
            "mime": input.mime,
            "redacted_sha256": hex_sha256(&redacted_bytes)
        }),
    )?;
    // Cache identity includes the payload digest so distinct artifact states
    // retain distinct entries. Invocation identity must describe how the
    // artifact was acquired, not what it contained; otherwise every content
    // change makes a repeated observation incomparable by construction.
    let invocation_input = args.invocation_identity.as_ref().unwrap_or(&input.input);
    let invocation_fingerprint = Store::cache_key(
        "observe",
        &input.name,
        &json!({
            "input": invocation_input,
            "mime": &input.mime,
        }),
    )?;
    let payload_hash = store.put_payload(&payload)?;
    let ttl: i64 = args
        .ttl_seconds
        .try_into()
        .map_err(|_| CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: "ttl_seconds is too large".to_string(),
        })?;
    let mut entry = new_cache_entry(
        cache_key.clone(),
        payload_hash.clone(),
        "observe".to_string(),
        input.name.clone(),
        payload_bytes,
        ttl,
    );
    entry.provenance = Some(observation_provenance(
        &cache_key,
        &input,
        &normalized.kind,
        redacted_paths.len(),
    ));
    let (availability, mut capture) = complete_capture(payload_bytes, true, was_redacted);
    let input_bytes = input.bytes.len() as u64;
    capture.total_bytes = Some(input_bytes);
    capture.captured_bytes = input_bytes;
    capture.budget = super::observe_input::budget(args);
    ctx.set_capture(capture.budget.clone());
    let observation_id = record_capture(
        store,
        payload_hash.clone(),
        availability,
        capture,
        invocation_fingerprint,
        "observe".to_string(),
        input.name.clone(),
        args.comparison_family.clone(),
        selection,
        entry.provenance.clone(),
        Some(cache_key.clone()),
        was_redacted,
        None,
        Some(normalized.parser.id.to_string()),
        lens.as_ref(),
        None,
        // prog has no revalidation mechanism for observed artifacts (no
        // ETag/mtime check): the file could have changed since observation
        // and there is no proof either way, so this stays Unknown. A report
        // the recipe itself generated is that command's output, like stdout.
        if args.generated_by.is_some() {
            prog_core::SourceValidity::ConfirmedUnchanged
        } else {
            prog_core::SourceValidity::Unknown
        },
    )?;
    entry.observation_id = Some(observation_id.clone());
    super::open_failures::note_open_failures(store, &observation_id);
    let cache_retained = store.put_entry(&cache_key, &entry)?;

    let requested_view = SliceRequest {
        path: None,
        limit: None,
        depth: None,
        fields: Vec::new(),
        omit: Vec::new(),
        extra: Extra::new(),
    };
    let slice = match &lens {
        Some(lens) => lens_slice_request(lens, &requested_view)?,
        None => requested_view,
    };
    let root_path = slice.path.clone().unwrap_or_default();
    let cursor = cache_retained
        .then(|| {
            store.create_cursor_with_extra(
                &cache_key,
                "observe",
                &input.name,
                crate::commands::envelope::existing_view_root(
                    lens.as_ref(),
                    payload.as_value(),
                    &root_path,
                )?,
                ttl,
                cursor_lens_extra(lens.as_ref()),
            )
        })
        .transpose()?;
    let mut warnings = normalized.warnings;
    if !redacted_paths.is_empty() {
        warnings.push(format!(
            "redacted {} sensitive path(s) before persistence",
            redacted_paths.len()
        ));
    } else if was_redacted {
        warnings.push("redacted sensitive text before persistence".to_string());
    }
    if !cache_retained {
        warnings.push(
            "cache retention policy evicted this payload before it could be reused".to_string(),
        );
    }
    envelope_for_payload(
        store,
        EnvelopeInput {
            source_baseline: Some(prog_core::SourceByteBaseline {
                bytes: input.bytes.len().try_into().unwrap_or(u64::MAX),
                basis: prog_core::SourceByteBasis::Artifact,
            }),
            value_scan: Some(value_scan),
            source_id: "observe".to_string(),
            operation: input.name.clone(),
            source_kind: Some("artifact".to_string()),
            payload,
            root_path,
            slice,
            payload_bytes,
            observation_id: Some(observation_id),
            provenance: entry.provenance.clone(),
            cache: Some(if cache_retained {
                cache_info(CacheStatus::Stored, &entry, Some(0))
            } else {
                CacheInfo {
                    status: CacheStatus::Skipped,
                    ttl_seconds: None,
                    expires_at: None,
                    age_seconds: None,
                    refresh_after_seconds: None,
                }
            }),
            effects: None,
            auto_upgrade_audit: None,
            redacted_paths: redacted_paths.len(),
            cache_disabled_reason: None,
            warnings,
            schema_hints: BTreeMap::new(),
            next_action_operation: None,
            additional_next_actions: Vec::new(),
            observation_parser: Some(parser_metadata(&normalized.parser)),
            lens,
        },
        cursor,
        ctx.max_envelope_bytes(),
    )
}

/// A report covers everything its command selected, unless it cannot prove
/// that. Scopes the caller declares keep their names and never widen it.
fn generated_report_selection(
    args: &ObserveArgs,
    name: &str,
    payload: &Value,
    proven: bool,
) -> SelectionCoverage {
    let declared = !args.selection_scopes.is_empty();
    let mut selection = if declared {
        selection_coverage(&args.selection_scopes, args.selection_exhaustive)
    } else {
        selection_coverage(&[name.to_string()], true)
    };
    let covered = selection.exhaustive && proven;
    let skipped = prog_core::TestPopulation::from_payload(payload)
        .and_then(|tests| tests.skipped)
        .unwrap_or(0);
    selection.exhaustive = covered && skipped == 0;
    if covered && skipped > 0 {
        selection.extra.insert(
            prog_core::SELECTION_EXCLUDES_SKIPPED_TESTS.to_string(),
            Value::Bool(true),
        );
    }
    selection
}

async fn read_observation_input(args: &ObserveArgs) -> Result<ObservationInput> {
    let bytes = super::observe_input::read(args).await?;
    let (name, input) = if let Some(path) = &args.file {
        (
            args.name.clone().unwrap_or_else(|| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("file")
                    .to_string()
            }),
            json!({ "kind": "file", "path": path.to_string_lossy() }),
        )
    } else {
        (
            args.name.clone().unwrap_or_else(|| "stdin".to_string()),
            json!({"kind": "stdin"}),
        )
    };

    let mime = args
        .mime
        .clone()
        .unwrap_or_else(|| infer_mime(args.file.as_deref(), &bytes).to_string());
    Ok(ObservationInput {
        name,
        input,
        mime,
        bytes,
    })
}

const OBSERVATION_PARSERS: &[ObservationParser] = &[
    ObservationParser {
        id: "sarif",
        detect: detect_sarif_observation,
        parse: parse_sarif_observation,
    },
    ObservationParser {
        id: "ndjson",
        detect: detect_ndjson_observation,
        parse: parse_ndjson_observation,
    },
    ObservationParser {
        id: "json",
        detect: detect_json_observation,
        parse: parse_json_observation,
    },
    ObservationParser {
        id: "junit_xml",
        detect: detect_junit_xml_observation,
        parse: parse_junit_xml_observation,
    },
    ObservationParser {
        id: "html_basic",
        detect: detect_html_observation,
        parse: parse_html_observation,
    },
    ObservationParser {
        id: "unified_diff",
        detect: detect_diff_observation,
        parse: parse_diff_observation,
    },
    ObservationParser {
        id: "table",
        detect: detect_table_observation,
        parse: parse_table_observation,
    },
    ObservationParser {
        id: "text_fallback",
        detect: detect_text_observation,
        parse: parse_text_observation,
    },
];

pub(crate) fn normalize_observation(bytes: &[u8], mime: &str) -> Result<NormalizedObservation> {
    let mut parser_errors = Vec::new();
    for parser in OBSERVATION_PARSERS {
        let Some(matched) = (parser.detect)(bytes, mime) else {
            continue;
        };
        match (parser.parse)(bytes, mime, matched) {
            Ok(mut normalized) => {
                normalized.warnings.extend(parser_errors);
                return Ok(normalized);
            }
            Err(error) => parser_errors.push(format!("{}: {error}", parser.id)),
        }
    }

    if is_binaryish(bytes) {
        return Err(CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: "input appears to be binary; pass a text, JSON, NDJSON, diff, XML, HTML, or SARIF artifact".to_string(),
        });
    }
    let mut normalized = parse_text_observation(
        bytes,
        mime,
        ParserMatch {
            confidence: 0.25,
            reason: "all specific parsers failed; using text fallback",
        },
    )?;
    normalized.warnings.extend(parser_errors);
    Ok(normalized)
}

fn detect_sarif_observation(bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let normalized_mime = mime.to_ascii_lowercase();
    if !normalized_mime.contains("sarif") && !normalized_mime.contains("json") {
        return None;
    }
    let value = serde_json::from_slice::<Value>(without_bom(bytes)).ok()?;
    if value.get("runs").and_then(Value::as_array).is_some()
        && value.get("version").and_then(Value::as_str).is_some()
    {
        Some(ParserMatch {
            confidence: 0.98,
            reason: "JSON object contains SARIF version and runs",
        })
    } else {
        None
    }
}

fn parse_sarif_observation(
    bytes: &[u8],
    mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let mut normalized = parse_json_observation(bytes, mime, matched)?;
    normalized.kind = "sarif".to_string();
    normalized.parser.id = "sarif";
    normalized.parser.label = "SARIF JSON";
    normalized.parser.path_semantics = "sarif JSON pointer";
    Ok(normalized)
}

fn detect_ndjson_observation(_bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let normalized_mime = mime.to_ascii_lowercase();
    (normalized_mime.contains("ndjson") || normalized_mime.contains("jsonlines")).then_some(
        ParserMatch {
            confidence: 0.98,
            reason: "mime declares NDJSON or JSON Lines",
        },
    )
}

fn detect_json_observation(bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let normalized_mime = mime.to_ascii_lowercase();
    if normalized_mime.contains("ndjson") || normalized_mime.contains("jsonlines") {
        return None;
    }
    (normalized_mime.contains("json") || sniff_mime_from_bytes(bytes) == "application/json")
        .then_some(ParserMatch {
            confidence: 0.95,
            reason: "mime or byte sniffing indicates JSON",
        })
}

fn parse_json_observation(
    bytes: &[u8],
    mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let payload =
        serde_json::from_slice(without_bom(bytes)).map_err(|error| CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: format!("input with mime '{mime}' must be valid JSON: {error}"),
        })?;
    Ok(NormalizedObservation {
        kind: "json".to_string(),
        payload,
        parser: ObservationParserInfo {
            id: "json",
            label: "JSON tree",
            confidence: matched.confidence,
            lossy: false,
            fallback: false,
            reason: matched.reason,
            path_semantics: "json pointer",
            range_semantics: "tree nodes",
        },
        warnings: Vec::new(),
    })
}

fn parse_ndjson_observation(
    bytes: &[u8],
    _mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let text = std::str::from_utf8(without_bom(bytes)).map_err(|error| CoreError::BadArgs {
        operation: "observe".to_string(),
        reason: format!("NDJSON input must be valid UTF-8: {error}"),
    })?;
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record = serde_json::from_str::<Value>(line).map_err(|error| CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: format!("NDJSON line {} is not valid JSON: {error}", index + 1),
        })?;
        records.push(record);
    }
    let record_count = records.len();
    let line_count = text.lines().count();
    Ok(NormalizedObservation {
        kind: "ndjson".to_string(),
        payload: json!({
            "format": "ndjson",
            "records": records,
            "record_count": record_count,
            "line_count": line_count,
            "byte_count": bytes.len()
        }),
        parser: ObservationParserInfo {
            id: "ndjson",
            label: "NDJSON records",
            confidence: matched.confidence,
            lossy: false,
            fallback: false,
            reason: matched.reason,
            path_semantics: "json pointer over /records",
            range_semantics: "line-delimited records",
        },
        warnings: Vec::new(),
    })
}

fn detect_junit_xml_observation(bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let normalized_mime = mime.to_ascii_lowercase();
    let prefix = text_prefix(bytes).to_ascii_lowercase();
    (normalized_mime.contains("junit")
        || (normalized_mime.contains("xml")
            && (prefix.contains("<testsuite")
                || markup::has_junit_root(&String::from_utf8_lossy(bytes)))))
    .then_some(ParserMatch {
        confidence: 0.90,
        reason: "mime or XML root indicates JUnit",
    })
}

fn parse_junit_xml_observation(
    bytes: &[u8],
    _mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let (text, mut warnings, utf8_valid) = decode_text(bytes);
    let report = markup::parse_junit(&text);
    let mut payload = text_payload(&text, bytes.len(), utf8_valid, "junit_xml");
    payload["testcase_count"] = json!(report.cases.len());
    payload["counts"] = report.counts;
    payload["testcases"] = Value::Array(report.cases);
    // Receipts and comparisons read the payload, not the warnings.
    if let Some(reason) = report.warnings.first() {
        payload["report"] = json!({ "incomplete": reason });
    }
    warnings.extend(report.warnings);
    Ok(NormalizedObservation {
        kind: "junit_xml".to_string(),
        payload,
        parser: ObservationParserInfo {
            id: "junit_xml",
            label: "JUnit XML",
            confidence: matched.confidence,
            lossy: true,
            fallback: false,
            reason: matched.reason,
            path_semantics: "json pointer over parsed testcases and /lines",
            range_semantics: "line ranges from XML text",
        },
        warnings: {
            warnings.push(
                "JUnit XML parser is lightweight and preserves raw line expansion".to_string(),
            );
            warnings
        },
    })
}

fn detect_html_observation(bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let normalized_mime = mime.to_ascii_lowercase();
    let prefix = text_prefix(bytes).to_ascii_lowercase();
    (normalized_mime.contains("html")
        || prefix.contains("<html")
        || prefix.contains("<!doctype html"))
    .then_some(ParserMatch {
        confidence: 0.88,
        reason: "mime or text prefix indicates HTML",
    })
}

fn parse_html_observation(
    bytes: &[u8],
    _mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let (text, mut warnings, utf8_valid) = decode_text(bytes);
    let mut payload = text_payload(&text, bytes.len(), utf8_valid, "html");
    payload["title"] = json!(markup::element_texts(&text, "title").into_iter().next());
    payload["headings"] = Value::Array(
        ["h1", "h2", "h3"]
            .into_iter()
            .flat_map(|tag| markup::element_texts(&text, tag))
            .map(Value::String)
            .collect(),
    );
    payload["links"] = Value::Array(markup::links(&text));
    Ok(NormalizedObservation {
        kind: "html".to_string(),
        payload,
        parser: ObservationParserInfo {
            id: "html_basic",
            label: "Basic HTML",
            confidence: matched.confidence,
            lossy: true,
            fallback: false,
            reason: matched.reason,
            path_semantics: "json pointer over title/headings/links and /lines",
            range_semantics: "line ranges from HTML source",
        },
        warnings: {
            warnings.push("HTML parser does not render or execute the document".to_string());
            warnings
        },
    })
}

fn detect_diff_observation(bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let normalized_mime = mime.to_ascii_lowercase();
    let prefix = text_prefix(bytes);
    (normalized_mime.contains("diff")
        || normalized_mime.contains("patch")
        || markup::has_diff_header(&prefix))
    .then_some(ParserMatch {
        confidence: 0.86,
        reason: "mime or diff markers indicate unified diff",
    })
}

fn parse_diff_observation(
    bytes: &[u8],
    _mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let (text, mut warnings, utf8_valid) = decode_text(bytes);
    let mut payload = text_payload(&text, bytes.len(), utf8_valid, "unified_diff");
    let markup::ParsedDiff {
        files,
        miscounted_hunks,
    } = markup::parse_diff_files(&text);
    let unparsed = files.is_empty() && !text.trim().is_empty();
    if let Some(line) = miscounted_hunks.first() {
        warnings.push(format!(
            "{} hunk(s) do not have as many lines as their header states, first at line {line}; the diff was cut off or edited, so changes may be missing",
            miscounted_hunks.len()
        ));
    }
    if unparsed {
        warnings.push("no file headers were recognized in this diff; read /lines".to_string());
    }
    payload["files"] = Value::Array(files);
    Ok(NormalizedObservation {
        kind: "unified_diff".to_string(),
        payload,
        parser: ObservationParserInfo {
            id: "unified_diff",
            label: "Unified diff",
            confidence: matched.confidence,
            lossy: unparsed || !miscounted_hunks.is_empty(),
            fallback: false,
            reason: matched.reason,
            path_semantics: "json pointer over diff files and /lines",
            range_semantics: "line ranges from diff text",
        },
        warnings,
    })
}

fn detect_text_observation(bytes: &[u8], _mime: &str) -> Option<ParserMatch> {
    (!is_binaryish(bytes)).then_some(ParserMatch {
        confidence: 0.50,
        reason: "fallback text parser accepted non-binary bytes",
    })
}

fn detect_table_observation(bytes: &[u8], mime: &str) -> Option<ParserMatch> {
    let text = std::str::from_utf8(bytes).ok()?;
    let detection = prog_core::table::detect_table(text, mime)?;
    Some(ParserMatch {
        confidence: detection.confidence,
        reason: detection.reason,
    })
}

fn parse_table_observation(
    bytes: &[u8],
    mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    let (text, mut warnings, utf8_valid) = decode_text(bytes);
    let detection =
        prog_core::table::detect_table(&text, mime).ok_or_else(|| CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: "input matched a table detector but could not be re-detected during parse"
                .to_string(),
        })?;
    let table = prog_core::table::parse_table(&text, detection.format).ok_or_else(|| {
        CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: "table detected but no rows parsed".to_string(),
        }
    })?;
    let lossy = table.lossy || !utf8_valid;
    let payload = json!({
        "format": table.format.id(),
        "columns": table.columns,
        "rows": table.rows,
        "row_count": table.row_count(),
        "column_count": table.column_count(),
        "byte_count": bytes.len(),
        "truncated": false,
        "utf8_valid": utf8_valid,
        "lossy": lossy
    });
    if table.lossy {
        warnings.push(format!(
            "table parsed as {}, but {}; cells are original strings",
            table.format.id(),
            if table.format == prog_core::table::TableFormat::Aligned {
                "its columns are a guess from the spacing"
            } else {
                "some rows do not fit the header, or a quote is not closed: missing cells are empty and extra cells are kept"
            }
        ));
    }
    Ok(NormalizedObservation {
        kind: "table".to_string(),
        payload,
        parser: ObservationParserInfo {
            id: "table",
            label: table.format.label(),
            confidence: matched.confidence,
            lossy,
            fallback: false,
            reason: matched.reason,
            path_semantics: "json pointer over /rows",
            range_semantics: "row indices over /rows",
        },
        warnings,
    })
}

fn parse_text_observation(
    bytes: &[u8],
    _mime: &str,
    matched: ParserMatch,
) -> Result<NormalizedObservation> {
    if is_binaryish(bytes) {
        return Err(CoreError::BadArgs {
            operation: "observe".to_string(),
            reason: "input appears to be binary; pass a text, JSON, or NDJSON artifact".to_string(),
        });
    }

    let (text, warnings, utf8_valid) = decode_text(bytes);
    let mut payload = text_payload(&text, bytes.len(), utf8_valid, "text");
    payload["repeated_stack_traces"] = json!(count_repeated_stack_trace_lines(&text));
    Ok(NormalizedObservation {
        kind: "text".to_string(),
        payload,
        parser: ObservationParserInfo {
            id: "text_fallback",
            label: "Text fallback",
            confidence: matched.confidence,
            lossy: !utf8_valid,
            fallback: true,
            reason: matched.reason,
            path_semantics: "json pointer over /lines",
            range_semantics: "line ranges from text",
        },
        warnings,
    })
}

fn text_payload(text: &str, byte_count: usize, utf8_valid: bool, format: &str) -> Value {
    // The whole text at once: a PEM body or a value on the line after its name
    // cannot be recognized one line at a time.
    let (texts, _) = resolve_redaction(None).redact_text_lines(text);
    let lines = texts
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            json!({
                "number": index + 1,
                "text": line
            })
        })
        .collect::<Vec<_>>();
    let line_count = lines.len();
    let head = lines
        .iter()
        .take(10)
        .map(|line| line["text"].clone())
        .collect::<Vec<_>>();
    let tail_start = lines.len().saturating_sub(10).max(head.len());
    let tail = lines
        .iter()
        .skip(tail_start)
        .map(|line| line["text"].clone())
        .collect::<Vec<_>>();

    json!({
        "format": format,
        "head": head,
        "tail": tail,
        "lines": lines,
        "line_count": line_count,
        "byte_count": byte_count,
        "utf8_valid": utf8_valid
    })
}

fn parser_metadata(parser: &ObservationParserInfo) -> Value {
    json!({
        "id": parser.id,
        "label": parser.label,
        "confidence": parser.confidence,
        "lossy": parser.lossy,
        "fallback": parser.fallback,
        "reason": parser.reason,
        "path_semantics": parser.path_semantics,
        "range_semantics": parser.range_semantics
    })
}

/// A byte order mark says how a file is encoded; it is not content.
fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

fn decode_text(bytes: &[u8]) -> (String, Vec<String>, bool) {
    let bytes = without_bom(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_string(), Vec::new(), true),
        Err(_) => (
            String::from_utf8_lossy(bytes).to_string(),
            vec!["input was not valid UTF-8; replacement characters were used".to_string()],
            false,
        ),
    }
}

fn text_prefix(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_string()
}

fn count_repeated_stack_trace_lines(text: &str) -> usize {
    let mut counts = BTreeMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with("at ") || line.starts_with("File \"") {
            *counts.entry(line.to_string()).or_insert(0usize) += 1;
        }
    }
    counts.values().filter(|count| **count > 1).count()
}

/// The media type of an artifact given without `--mime`: its extension when
/// that names a format its bytes cannot contradict, else its bytes.
fn infer_mime(path: Option<&Path>, bytes: &[u8]) -> &'static str {
    let extension = path
        .and_then(Path::extension)
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("ndjson" | "jsonl" | "jsonlines") => "application/x-ndjson",
        Some("sarif") => "application/sarif+json",
        Some("diff" | "patch") => "text/x-diff",
        Some("csv") => "text/csv",
        Some("tsv") => "text/tab-separated-values",
        _ => sniff_mime_from_bytes(bytes),
    }
}

pub(crate) fn sniff_mime_from_bytes(bytes: &[u8]) -> &'static str {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let body = without_bom(&bytes[start..]);
    match body.first() {
        Some(b'{' | b'[') if starts_with_two_json_lines(body) => "application/x-ndjson",
        Some(b'{' | b'[') => "application/json",
        Some(b'<')
            if body.starts_with(b"<?xml")
                || markup::has_junit_root(&String::from_utf8_lossy(body)) =>
        {
            "application/xml"
        }
        _ => "text/plain",
    }
}

/// Two complete JSON containers on the first two non-empty lines: NDJSON. A
/// pretty-printed document's first line is not complete JSON by itself.
fn starts_with_two_json_lines(bytes: &[u8]) -> bool {
    let mut lines = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty());
    let container = |line: Option<&[u8]>| {
        line.is_some_and(|line| {
            serde_json::from_slice::<Value>(line).is_ok_and(|value| !is_scalar(&value))
        })
    };
    container(lines.next()) && container(lines.next())
}

fn is_scalar(value: &Value) -> bool {
    !matches!(value, Value::Object(_) | Value::Array(_))
}

fn is_binaryish(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes.contains(&0) {
        return true;
    }
    // Escape bytes colour the output of test runners.
    let suspicious = bytes
        .iter()
        .filter(|byte| byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r' | b'\t' | b'\x1b'))
        .count();
    suspicious.saturating_mul(10) > bytes.len()
}

fn observation_provenance(
    cache_key: &str,
    input: &ObservationInput,
    kind: &str,
    redacted_paths: usize,
) -> CallProvenance {
    let mut extra = Extra::new();
    extra.insert(
        "observe".to_string(),
        json!({
            "name": &input.name,
            "input": &input.input,
            "mime": &input.mime,
            "kind": kind,
            "input_bytes": input.bytes.len(),
            "redacted_paths": redacted_paths
        }),
    );
    CallProvenance {
        source_call_id: format!(
            "observe_{}",
            Utc::now()
                .timestamp_nanos_opt()
                .unwrap_or_else(|| Utc::now().timestamp_micros())
        ),
        cache_key: Some(cache_key.to_string()),
        captured_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        status: Some("observed".to_string()),
        duration_ms: None,
        extra,
    }
}
