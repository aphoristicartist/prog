//! Exploration never misses evidence silently: late failures are found,
//! filters run before caps, limits are reported, and every advertised path,
//! count, and continuation is usable.

use serde_json::{Value, json};

mod support;

use support::{
    prog,
    project::{Project, cursor, kinds, list, warnings},
    stdout,
};

fn numbered_lines(count: usize) -> String {
    (1..=count)
        .map(|line| format!("line {line} ok\n"))
        .collect::<String>()
}

fn late_fatal() -> String {
    format!(
        "warning: early notice\n{}2026-01-01T00:00:00Z FATAL database unreachable\ntail ok\n",
        numbered_lines(12_000)
    )
}

#[test]
fn a_fatal_line_after_twelve_thousand_lines_is_found_in_runs_and_files() {
    let project = Project::new();
    for (envelope, line_path) in [
        (project.run_printing(&late_fatal()), "/stdout/text"),
        (
            project.observe("late.log", &late_fatal(), &["--mime", "text/plain"]),
            "/lines/12001/text",
        ),
    ] {
        assert_eq!(kinds(&envelope)[0], "log_fatal", "{envelope:#}");
        assert_eq!(envelope["findings"][0]["path"], line_path);

        let inspected = project.output(&["inspect", cursor(&envelope), "--goal", "root cause"]);
        assert_eq!(kinds(&inspected)[0], "log_fatal", "{inspected:#}");
        assert_eq!(inspected["findings"][0]["path"], line_path);

        let found = project.output(&["search", cursor(&envelope), "database unreachable"]);
        assert!(!list(&found, "hits").is_empty(), "{found:#}");
    }
}

/// A registered source keeps every line up to its byte limit. A failure within
/// it is found; output beyond it is named as missing, in both views.
#[test]
fn a_failure_the_store_never_kept_is_reported_as_a_gap_in_both_views() {
    let project = Project::new();
    let data = project.write("late.txt", &late_fatal());
    let show = |name: &str, limit: usize| {
        json!({
            "name": name, "command": "cat", "args": [data], "max_stdout_bytes": limit,
            "effect": {
                "read_only": true, "mutating": false, "network": false, "shell": false,
                "sensitive": false, "cacheable": true, "requires_confirmation": false
            }
        })
    };
    let seed = project.write(
        "seed.json",
        &json!({"max_stdout_bytes": 1_000_000, "operations": [show("all", 1_000_000), show("cut", 10_000)]})
            .to_string(),
    );
    project.output(&["discover", "logs", "--kind", "cli", "--seed", &seed]);

    let all = project.output(&["call", "logs", "all", "--args", "{}", "--yes"]);
    assert_eq!(kinds(&all)[0], "log_fatal", "{all:#}");

    let call = ["call", "logs", "cut", "--args", "{}", "--yes"];
    let full = project.output(&call);
    assert!(!kinds(&full).contains(&"log_fatal"), "{full:#}");
    assert!(warnings(&full).contains("max_stdout_bytes"), "{full:#}");
    assert_eq!(full["observation"]["capture"]["can_prove_absence"], false);
    let compact = project.output(&[&["--format", "compact"][..], &call[..]].concat());
    assert!(
        compact["caveats"].to_string().contains("max_stdout_bytes"),
        "{compact:#}"
    );
}

#[test]
fn kind_filters_apply_before_candidate_caps() {
    let project = Project::new();
    let mut log = String::new();
    for index in 0..1_500 {
        log.push_str(&format!(
            "2026-01-01T00:00:00Z ERROR request {index} broke\n"
        ));
    }
    for index in 0..5 {
        log.push_str(&format!("warning: disk {index} is slow\n"));
    }
    let envelope = project.observe("many.log", &log, &["--mime", "text/plain"]);
    let found = project.output(&["find", cursor(&envelope), "--kind", "warning"]);
    assert!(list(&found, "hits").len() >= 5, "{found:#}");
    let inspected = project.output(&[
        "inspect",
        cursor(&envelope),
        "--goal",
        "warnings",
        "--kind",
        "warning",
    ]);
    assert!(list(&inspected, "findings").len() >= 5, "{inspected:#}");
    assert!(kinds(&inspected).iter().all(|kind| *kind == "warning"));
}

#[test]
fn inspect_and_envelopes_say_how_many_findings_they_leave_out() {
    let project = Project::new();
    let log = (0..40)
        .map(|index| format!("2026-01-01T00:00:00Z ERROR worker-{index} broke\n"))
        .collect::<String>();
    let envelope = project.observe("many.log", &log, &["--mime", "text/plain"]);
    assert_eq!(list(&envelope, "findings").len(), 3);
    let total = envelope["findings_total"].as_u64().unwrap();
    assert!(total >= 40, "{envelope:#}");
    let compact = project.output(&[
        "--format",
        "compact",
        "observe",
        "--file",
        project.path().join("many.log").to_str().unwrap(),
        "--mime",
        "text/plain",
    ]);
    assert_eq!(compact["findings_total"], total, "{compact:#}");

    let inspected = project.output(&[
        "inspect",
        cursor(&envelope),
        "--goal",
        "errors",
        "--limit",
        "3",
    ]);
    assert_eq!(list(&inspected, "findings").len(), 3);
    assert_eq!(inspected["findings_total"], total);
    assert!(warnings(&inspected).contains("--limit"), "{inspected:#}");
}

#[test]
fn error_kind_includes_fatal_lines() {
    let project = Project::new();
    let envelope = project.observe(
        "fatal.log",
        "ok\nFATAL: disk gone\nok\n",
        &["--mime", "text/plain"],
    );
    let found = project.output(&["find", cursor(&envelope), "--kind", "error"]);
    assert!(
        list(&found, "hits")
            .iter()
            .any(|hit| hit["path"] == "/lines/1/text"),
        "{found:#}"
    );
    let inspected = project.output(&[
        "inspect",
        cursor(&envelope),
        "--goal",
        "what broke",
        "--kind",
        "error",
    ]);
    assert!(kinds(&inspected).contains(&"log_fatal"), "{inspected:#}");
}

#[test]
fn search_reports_every_match_and_a_larger_limit_returns_more() {
    let project = Project::new();
    let envelope = project.run_printing(&numbered_lines(12_000));
    let few = project.output(&["search", cursor(&envelope), "ok", "--path", "/stdout/text"]);
    assert_eq!(few["matched"], 12_000, "{few:#}");
    assert_eq!(list(&few, "hits").len(), 20);
    assert!(warnings(&few).contains("--limit"), "{few:#}");
    let more = project.output(&[
        "search",
        cursor(&envelope),
        "ok",
        "--path",
        "/stdout/text",
        "--limit",
        "60",
    ]);
    assert_eq!(list(&more, "hits").len(), 60);
    assert_eq!(more["hits"][59]["line_range"]["start"], 60);

    let one = project.output(&["search", cursor(&envelope), "line 11999 ok"]);
    assert_eq!(
        one["matched"].as_u64(),
        Some(list(&one, "hits").len() as u64)
    );
    assert_eq!(warnings(&one), "[]");
}

#[test]
fn select_filters_keys_that_contain_slashes_and_tildes() {
    let project = Project::new();
    let records = json!([
        {"a/b": "v1", "c~d": "x", "n": 1},
        {"a/b": "v2", "c~d": "y", "n": 2}
    ]);
    let envelope = project.observe("escaped.json", &records.to_string(), &[]);
    for (filter, row) in [
        ("/a~1b=v1", "/0"),
        ("a~1b=v2", "/1"),
        ("/c~0d=y", "/1"),
        ("/c~0d~X", "/0"),
        ("/a~1b!=v1", "/1"),
    ] {
        let selected = project.output(&["select", cursor(&envelope), "--where", filter]);
        assert_eq!(selected["matched"], 1, "{filter}: {selected:#}");
        assert_eq!(selected["rows"][0]["path"], row, "{filter}");
    }
}

#[test]
fn unknown_fields_are_reported_instead_of_matching_or_returning_nothing() {
    let project = Project::new();
    let records = (0..30)
        .map(|index| json!({"id": index, "title": format!("t{index}"), "note": if index == 3 { json!("n") } else { Value::Null }}))
        .collect::<Vec<_>>();
    let envelope = project.observe("records.json", &json!(records).to_string(), &[]);
    let cursor = cursor(&envelope);

    let mistyped = project.output(&["select", cursor, "--where", "titel!=t1"]);
    assert_eq!(mistyped["matched"], 0, "{mistyped:#}");
    assert!(warnings(&mistyped).contains("/titel"), "{mistyped:#}");
    let projected = project.output(&["select", cursor, "--fields", "id,titel", "--limit", "2"]);
    assert!(warnings(&projected).contains("/titel"), "{projected:#}");
    let doubled = project.output(&["select", cursor, "--where", "title==t1"]);
    assert!(warnings(&doubled).contains("=="), "{doubled:#}");
    // A field some records have is known; its absence is still "not equal".
    let partial = project.output(&["select", cursor, "--where", "note!=n"]);
    assert_eq!(partial["matched"], 29);
    assert_eq!(warnings(&partial), "[]");

    let expanded = project.output(&["expand", cursor, "--path", "/1", "--fields", "id,nope"]);
    assert_eq!(expanded["data_preview"], json!({"id": 1}));
    assert!(warnings(&expanded).contains("nope"), "{expanded:#}");
    assert_ne!(
        expanded["observation"]["completeness"]["status"], "complete",
        "{expanded:#}"
    );
}

#[test]
fn expand_beyond_the_budget_returns_what_fits_and_how_to_continue() {
    let project = Project::new();
    let records = (0..5_000)
        .map(|index| json!({"id": index, "state": "open"}))
        .collect::<Vec<_>>();
    let envelope = project.observe("big.json", &json!(records).to_string(), &[]);
    let cursor = cursor(&envelope);
    let mut offset = 0u64;
    for _ in 0..3 {
        let page = project.output(&[
            "expand",
            cursor,
            "--limit",
            "4000",
            "--offset",
            &offset.to_string(),
        ]);
        let rows = page["data_preview"]
            .as_array()
            .unwrap_or_else(|| panic!("items should be returned: {page:#}"));
        assert!(rows.len() > 100, "only {} items", rows.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row["id"], offset + index as u64);
        }
        offset += rows.len() as u64;
        assert_eq!(page["next_offset"], offset);
        assert!(
            warnings(&page).contains(&format!("--offset {offset}")),
            "{}",
            warnings(&page)
        );
    }
    let last = project.output(&["expand", cursor, "--offset", "4998", "--limit", "50"]);
    assert_eq!(
        last["data_preview"],
        json!([{"id": 4998, "state": "open"}, {"id": 4999, "state": "open"}])
    );
    assert!(last["next_offset"].is_null());
}

#[test]
fn long_strings_can_be_paged_to_the_end_without_loss() {
    let project = Project::new();
    let text = (0..9_000)
        .map(|index| char::from_u32(0x4e00 + index % 5_000).unwrap())
        .collect::<String>();
    let envelope = project.observe("long.json", &json!({"body": text}).to_string(), &[]);
    let mut rebuilt = String::new();
    let mut offset = 0u64;
    for _ in 0..50 {
        let page = project.output(&[
            "expand",
            cursor(&envelope),
            "--path",
            "/body",
            "--limit",
            "6000",
            "--offset",
            &offset.to_string(),
        ]);
        let part = page["data_preview"].as_str().unwrap();
        match page["next_offset"].as_u64() {
            Some(next) => {
                let part = part.strip_suffix('…').expect("a cut is labelled");
                assert_eq!(offset + part.chars().count() as u64, next);
                rebuilt.push_str(part);
                offset = next;
            }
            None => {
                rebuilt.push_str(part);
                break;
            }
        }
    }
    assert_eq!(rebuilt, text);
}

#[test]
fn coverage_counts_expanded_records() {
    let project = Project::new();
    let records = (0..100)
        .map(|index| json!({"id": index}))
        .collect::<Vec<_>>();
    let envelope = project.observe("records.json", &json!(records).to_string(), &[]);
    let cursor = cursor(&envelope);
    project.output(&["expand", cursor, "--path", "/70"]);
    project.output(&["expand", cursor, "--path", "/71/id"]);
    project.output(&["expand", cursor, "--offset", "20", "--limit", "10"]);
    let coverage = project.output(&["coverage", cursor]);
    assert_eq!(coverage["returned"], 5 + 2 + 10, "{coverage:#}");
    assert_eq!(
        coverage["not_returned_ranges"],
        json!(["5-19", "30-69", "72-99"])
    );
}

#[test]
fn a_depth_limited_path_listing_blames_the_depth() {
    let project = Project::new();
    let envelope = project.observe("deep.json", r#"{"a":{"b":{"c":1}}}"#, &[]);
    let listed = project.output(&["paths", cursor(&envelope), "--depth", "1"]);
    let text = warnings(&listed);
    assert!(text.contains("--depth"), "{listed:#}");
    assert!(!text.contains("--limit"), "{listed:#}");
}

#[test]
fn healthy_text_and_metrics_are_not_errors() {
    let project = Project::new();
    let log = "Compiled with 0 errors\ntest result: ok. 5 passed; 0 failed\nretry succeeded, no exception raised\nlast error: none\nERROR_COUNT=0\n";
    for extra in [
        &["--mime", "text/plain"][..],
        &["--mime", "text/plain", "--lens", "logs"][..],
    ] {
        let envelope = project.observe("clean.log", log, extra);
        assert_eq!(kinds(&envelope), Vec::<&str>::new(), "{extra:?}");
    }
    let healthy = json!({"error_rate": 0.02, "last_error": "none", "errors": 0, "status": "ok", "failed_tests": []});
    let envelope = project.observe("health.json", &healthy.to_string(), &[]);
    assert!(
        list(&envelope, "findings")
            .iter()
            .all(|finding| finding["severity"] == "info"),
        "{envelope:#}"
    );
}

#[test]
fn renamed_lens_fields_point_at_paths_that_exist() {
    let project = Project::new();
    let pod = |index: usize| {
        json!({
            "metadata": {"name": format!("p{index}"), "namespace": "d"},
            "status": {"phase": "Running", "conditions": (0..8)
                .map(|_| json!({"type": "Ready", "status": "True", "message": "m".repeat(400)}))
                .collect::<Vec<_>>()}
        })
    };
    let pods = json!({"kind": "List", "items": [pod(0), pod(1), pod(2)]});
    let envelope = project.observe("pods.json", &pods.to_string(), &["--lens", "kubectl-json"]);
    let mut checked = 0;
    for region in list(&envelope, "omitted") {
        let path = region["path"].as_str().unwrap();
        if path.contains('*') {
            continue;
        }
        project.output(&["evidence", cursor(&envelope), "--path", path]);
        checked += 1;
    }
    assert!(checked > 0, "{envelope:#}");
}

#[test]
fn cost_never_calls_a_partial_expansion_lossless_and_matches_real_envelopes() {
    let project = Project::new();
    let profile = project.write(
        "model.json",
        r#"{"schema":"prog.model_profile","model":"m","input_price_per_million_tokens":3.0,"output_price_per_million_tokens":15.0,"context_window_tokens":200000,"pricing_source":"x","priced_at":"2026-12-01"}"#,
    );
    let items = json!({"items": (0..30)
        .map(|index| json!({"id": index, "title": "T".repeat(300), "body": "B".repeat(5_000)}))
        .collect::<Vec<_>>()});
    let raw = project.write("items.json", &items.to_string());
    let scenario = |report: &Value, name: &str| {
        list(report, "scenarios")
            .iter()
            .find(|scenario| scenario["name"] == name)
            .unwrap()
            .clone()
    };
    let cost = |path: &str| {
        project.output(&[
            "cost",
            "--model-profile",
            &profile,
            "--raw-file",
            &raw,
            "--expand-path",
            path,
        ])
    };
    let partial = cost("/items/0/id");
    for name in ["prog_observe_paths_expand", "repeated_cache_hits"] {
        assert_eq!(scenario(&partial, name)["lossless"], false, "{partial:#}");
    }

    let observed = project.output(&["observe", "--file", &raw]);
    let actual = observed["summary"]["estimated_envelope_tokens"]
        .as_u64()
        .unwrap();
    let estimated = scenario(&partial, "prog_observe_only")["input_tokens"]
        .as_u64()
        .unwrap();
    assert!(
        estimated.abs_diff(actual) * 10 <= actual,
        "estimate {estimated} should be within 10% of the real envelope's {actual} tokens"
    );
    let expanded = project.output(&["expand", cursor(&observed), "--path", "/items/0/id"]);
    let paths = project.output(&["paths", cursor(&observed)]);
    let actual_flow = actual
        + expanded["summary"]["estimated_envelope_tokens"]
            .as_u64()
            .unwrap()
        + (paths.to_string().len() as u64).div_ceil(4);
    let estimated_flow = scenario(&partial, "prog_observe_paths_expand")["input_tokens"]
        .as_u64()
        .unwrap();
    assert!(
        estimated_flow.abs_diff(actual_flow) * 5 <= actual_flow,
        "estimate {estimated_flow} should be within 20% of the real flow's {actual_flow} tokens"
    );
}

#[test]
fn a_default_path_listing_fits_the_default_budget() {
    let project = Project::new();
    let items = json!({"items": (0..80)
        .map(|index| json!({"id": index, "title": "T".repeat(300), "body": "B".repeat(5_000)}))
        .collect::<Vec<_>>()});
    let envelope = project.observe("items.json", &items.to_string(), &[]);
    let listed = project.output(&["paths", cursor(&envelope)]);
    let shown = list(&listed, "paths").len();
    assert!(shown > 10, "{listed:#}");
    assert!(warnings(&listed).contains("response budget"), "{listed:#}");
    assert!(warnings(&listed).contains("--prefix"), "{listed:#}");

    // The compact form of an entry is smaller, so more of them fit.
    let compact = project.output(&["--format", "compact", "paths", cursor(&envelope)]);
    assert!(list(&compact, "paths").len() > shown, "{compact:#}");
}

#[test]
fn path_filters_apply_before_the_limit() {
    let project = Project::new();
    let mut items = (0..300)
        .map(|index| json!({"id": index}))
        .collect::<Vec<_>>();
    items.push(json!({"id": 300, "needle": {"deep": 1}}));
    let envelope = project.observe("items.json", &json!({"items": items}).to_string(), &[]);
    let listed = project.output(&["paths", cursor(&envelope), "--field", "needle"]);
    let paths = list(&listed, "paths")
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["/items/300/needle", "/items/300/needle/deep"]);
    assert!(!warnings(&listed).contains("--limit"), "{listed:#}");
}

/// The number of bytes a `budget_too_small` error asks for.
fn required_bytes(error: &Value) -> usize {
    assert_eq!(error["error"]["kind"], "budget_too_small", "{error:#}");
    let hint = error["error"]["hint"].as_str().unwrap();
    hint.trim_end_matches('.')
        .rsplit(' ')
        .next()
        .and_then(|bytes| bytes.parse().ok())
        .unwrap_or_else(|| panic!("{hint}"))
}

/// A page with nothing on it would send the reader through every offset for no
/// data. Either a page shows part of the value, or it says what it needs.
#[test]
fn an_expanded_page_shows_something_or_names_the_budget_it_needs() {
    let project = Project::new();
    let payload = json!({
        "records": (0..40).map(|id| json!({"id": id, "name": format!("n{id}")})).collect::<Vec<_>>(),
        "numbers": (0..200).collect::<Vec<_>>(),
        "fields": (0..40).map(|id| (format!("k{id}"), json!(id))).collect::<serde_json::Map<_, _>>(),
        "text": "word ".repeat(400),
    });
    let envelope = project.observe("n.json", &payload.to_string(), &[]);
    let expand = |path: &str, format: &str, budget: usize| {
        let output = prog(&[
            "--dir",
            project.path().to_str().unwrap(),
            "--format",
            format,
            "--budget-bytes",
            &budget.to_string(),
            "expand",
            cursor(&envelope),
            "--path",
            path,
            "--limit",
            "30",
        ]);
        assert!(output.stdout.len() <= budget, "{path} at {budget}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.success(), value)
    };
    let shown = |value: &Value| {
        let data = value.get("data_preview").unwrap_or(&value["data"]);
        match data {
            Value::Array(items) => items.len(),
            Value::Object(fields) => fields.len(),
            Value::String(text) if text.starts_with("word") => text.len(),
            _ => 0,
        }
    };
    let coverage = |project: &Project| {
        project.output(&["coverage", cursor(&envelope), "--path", "/records"])["returned"].clone()
    };
    let before = coverage(&project);
    for path in ["/records", "/numbers", "/fields", "/text"] {
        for format in ["full", "compact"] {
            let mut needed = 0;
            for budget in [2_300, 2_800, 3_200, 3_600] {
                let (success, value) = expand(path, format, budget);
                if success {
                    assert!(shown(&value) > 1, "{path} {format} at {budget}: {value:#}");
                } else {
                    let required = required_bytes(&value);
                    assert!(required > budget, "{path} {format} at {budget}: {value:#}");
                    needed = required;
                }
            }
            if needed > 0 {
                let (success, value) = expand(path, format, needed);
                assert!(success && shown(&value) > 0, "{path} {format}: {value:#}");
            }
        }
        if path == "/records" && !expand(path, "full", 2_300).0 {
            let after = coverage(&project);
            assert!(after.as_u64() >= before.as_u64());
        }
    }
}

#[test]
fn a_response_that_was_not_sent_does_not_count_as_returned() {
    let project = Project::new();
    let records = (0..40)
        .map(|id| json!({"id": id, "fields": (0..60).map(|n| (format!("{}{n}", "long_name_".repeat(12)), json!(n))).collect::<serde_json::Map<_, _>>()}))
        .collect::<Vec<_>>();
    let envelope = project.observe("n.json", &json!({ "records": records }).to_string(), &[]);
    let returned = || {
        project.output(&["coverage", cursor(&envelope), "--path", "/records"])["returned"].clone()
    };
    let before = returned();
    for command in ["select", "expand"] {
        let output = prog(&[
            "--dir",
            project.path().to_str().unwrap(),
            "--budget-bytes",
            "2300",
            command,
            cursor(&envelope),
            "--path",
            "/records",
            "--offset",
            "20",
            "--limit",
            "10",
        ]);
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(required_bytes(&error) > 2_300, "{command}: {error:#}");
        assert_eq!(returned(), before, "{command}");
    }
}

#[test]
fn select_says_continue_only_when_records_remain() {
    let project = Project::new();
    let records = (0..12)
        .map(|id| {
            let mut record = json!({"id": id});
            for field in ["a", "b", "c", "d", "e", "f", "g", "h"] {
                record[field] = json!("z".repeat(3_000));
            }
            record
        })
        .collect::<Vec<_>>();
    let envelope = project.observe("n.json", &json!(records).to_string(), &[]);
    for budget in ["1500", "3000", "16384"] {
        let mut offset = 0;
        let mut seen = Vec::new();
        loop {
            let page = project.output(&[
                "--budget-bytes",
                budget,
                "select",
                cursor(&envelope),
                "--offset",
                &offset.to_string(),
                "--limit",
                "50",
            ]);
            seen.extend(
                list(&page, "rows")
                    .iter()
                    .map(|row| row["value"]["id"].clone()),
            );
            let next = page["next_offset"].as_u64();
            assert_eq!(
                warnings(&page).contains("continue with --offset"),
                next.is_some(),
                "{budget}: {}",
                page["warnings"]
            );
            match next {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(seen, (0..12).map(|id| json!(id)).collect::<Vec<_>>());
    }
}

/// An error quotes the input that caused it. A long quote is cut; the reader
/// still learns what went wrong, and no hint asks for a budget already given.
#[test]
fn a_long_error_is_shortened_instead_of_replaced_by_a_budget_hint() {
    let project = Project::new();
    let data = project.write("n.json", "{}");
    let lens = json!({
        "schema": "prog.lens_manifest", "id": "long", "match": {"source_id": "observe"},
        "view": {"root": "/items"},
        "omit": [{"path": "/a".repeat(100_000), "reason": "large_string", "expandable": true}]
    });
    std::fs::create_dir(project.path().join("lenses")).unwrap();
    project.write("lenses/long.json", &lens.to_string());
    let failing = |budget: usize| {
        let output = prog(&[
            "--dir",
            project.path().to_str().unwrap(),
            "--lens-dir",
            project.path().join("lenses").to_str().unwrap(),
            "--budget-bytes",
            &budget.to_string(),
            "observe",
            "--file",
            &data,
            "--lens",
            "long",
        ]);
        assert!(!output.status.success());
        assert!(
            output.stdout.len() <= budget.max(512),
            "{}",
            stdout(&output)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let error = failing(16_384);
    assert_eq!(error["error"]["kind"], "bad_args", "{error:#}");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("lens"), "{message}");
    assert!(message.ends_with("..."), "{message}");
    for budget in [512, 600, 700, 900, 1_500] {
        let error = failing(budget);
        if error["error"]["kind"] == "budget_too_small" {
            assert!(required_bytes(&error) > budget, "{budget}: {error:#}");
        } else {
            assert_eq!(error["error"]["kind"], "bad_args", "{error:#}");
        }
    }
}
