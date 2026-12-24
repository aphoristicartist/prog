//! Unit tests for the pure table-inference module (prog_core::table).

use prog_core::table::{TableFormat, detect_table, parse_table};

#[test]
fn parses_csv_with_quoted_fields_and_embedded_commas() {
    let csv = "name,role,note\nAda,engineer,\"lives in NYC, NY\"\n\"Lin, C\",manager,ok\n";
    let detection = detect_table(csv, "").unwrap();
    assert_eq!(detection.format, TableFormat::Csv);
    let table = parse_table(csv, detection.format).unwrap();
    assert_eq!(table.columns, vec!["name", "role", "note"]);
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.rows[0], vec!["Ada", "engineer", "lives in NYC, NY"]);
    // Embedded comma inside quotes is preserved, not split.
    assert_eq!(table.rows[1][0], "Lin, C");
    assert!(!table.lossy);
}

#[test]
fn csv_quoted_field_can_contain_newlines() {
    let csv = "a,b\n1,\"line1\nline2\"\n";
    let table = parse_table(csv, TableFormat::Csv).unwrap();
    assert_eq!(table.rows.len(), 1);
    assert_eq!(table.rows[0][1], "line1\nline2");
}

#[test]
fn parses_tsv_on_tabs() {
    let tsv = "id\tstatus\n1\topen\n2\tclosed\n";
    let detection = detect_table(tsv, "").unwrap();
    assert_eq!(detection.format, TableFormat::Tsv);
    let table = parse_table(tsv, detection.format).unwrap();
    assert_eq!(table.columns, vec!["id", "status"]);
    assert_eq!(table.rows[1], vec!["2", "closed"]);
}

#[test]
fn parses_markdown_table_with_alignment_markers() {
    let md = "| Name | Age |\n| --- | ---: |\n| Ada | 36 |\n| Lin | 41 |\n";
    let detection = detect_table(md, "").unwrap();
    assert_eq!(detection.format, TableFormat::Markdown);
    let table = parse_table(md, detection.format).unwrap();
    assert_eq!(table.columns, vec!["Name", "Age"]);
    assert_eq!(table.rows[0], vec!["Ada", "36"]);
    assert_eq!(table.rows[1], vec!["Lin", "41"]);
}

#[test]
fn parses_aligned_whitespace_table() {
    let text = "NAME       STATUS     AGE\nnode-1     Ready      5m\nnode-2     Ready      12m\n";
    let detection = detect_table(text, "").unwrap();
    assert_eq!(detection.format, TableFormat::Aligned);
    assert!(detection.lossy);
    let table = parse_table(text, detection.format).unwrap();
    assert_eq!(table.columns, vec!["NAME", "STATUS", "AGE"]);
    assert_eq!(table.rows[0], vec!["node-1", "Ready", "5m"]);
    // Aligned interpretation is heuristic, so it is flagged lossy even when
    // every row aligns.
    assert!(table.lossy);
}

#[test]
fn csv_mime_hint_forces_csv_detection() {
    let detection = detect_table("a,b\n1,2\n", "text/csv").unwrap();
    assert_eq!(detection.format, TableFormat::Csv);
    assert!(detection.confidence >= 0.9);
}

#[test]
fn prose_is_not_detected_as_a_table() {
    let prose = "This is a normal paragraph of prose with a single sentence.\n\
                 It does not look like a table at all even with some words here.\n";
    assert!(
        detect_table(prose, "").is_none(),
        "prose should not be detected as a table"
    );
}

#[test]
fn single_row_is_not_a_table() {
    assert!(detect_table("a,b,c\n", "").is_none());
}

#[test]
fn ragged_aligned_input_is_not_a_table() {
    // Inconsistent token counts across rows => not a clean aligned table.
    let text = "A   B\n1   2   3\n4   5\n";
    assert!(detect_table(text, "").is_none());
}

#[test]
fn cells_are_original_strings_never_coerced() {
    // INVARIANTS.md I1: projection must never fabricate values. Cells are the
    // original source strings, so "007" stays a string, not the number 7.
    let table = parse_table("x,y\n007,hello\n", TableFormat::Csv).unwrap();
    assert_eq!(table.rows[0][0], "007");
    assert_eq!(table.rows[0][1], "hello");
}

#[test]
fn ragged_csv_is_flagged_lossy_and_padded() {
    let csv = "a,b,c\n1,2,3\n4,5\n";
    let table = parse_table(csv, TableFormat::Csv).unwrap();
    assert!(table.lossy);
    assert_eq!(table.rows[1], vec!["4", "5", ""]);
}

#[test]
fn markdown_over_wide_row_is_flagged_lossy() {
    let md = "| A | B |\n| --- | --- |\n| 1 | 2 | 3 |\n";
    let table = parse_table(md, TableFormat::Markdown).unwrap();
    assert!(
        table.lossy,
        "an over-wide markdown row must be flagged lossy"
    );
    assert_eq!(table.columns, vec!["A", "B"]);
    assert_eq!(table.rows[0], vec!["1", "2", "3"]);
}

#[test]
fn csv_leading_utf8_bom_is_stripped_from_header() {
    let csv = "\u{FEFF}name,role\nAda,engineer\n";
    let table = parse_table(csv, TableFormat::Csv).unwrap();
    assert_eq!(table.columns[0], "name");
    assert_eq!(table.rows[0][0], "Ada");
}

#[test]
fn a_carriage_return_inside_a_cell_is_kept() {
    let table = parse_table(
        "name,note\r\nada,one\rtwo\r\nbob,\"three\r\"\n",
        TableFormat::Csv,
    )
    .unwrap();
    assert_eq!(table.columns, ["name", "note"]);
    assert_eq!(table.rows, [["ada", "one\rtwo"], ["bob", "three\r"]]);
    assert!(!table.lossy);
}

#[test]
fn empty_markdown_cells_at_the_edge_of_a_row_keep_their_column() {
    let table = parse_table(
        "| id | name | note |\n|---|---|---|\n|| ada | x |\n| 2 | bob ||\n",
        TableFormat::Markdown,
    )
    .unwrap();
    assert_eq!(table.rows, [["", "ada", "x"], ["2", "bob", ""]]);
    assert!(!table.lossy);
}

/// A table is guessed only when nothing in the text speaks against it. Reading
/// text as text loses nothing.
#[test]
fn text_that_only_resembles_a_table_is_not_guessed_to_be_one() {
    for text in [
        // Python's default log format, with and without further commas.
        "2026-01-01 12:00:00,123 INFO start\n2026-01-01 12:00:01,456 ERROR db failed, host=db1, reason=refused\n",
        "2026-01-01 12:00:00,123 INFO start\n2026-01-01 12:00:01,456 ERROR db failed\n",
        "[2026-01-01 12:00:00,123] start\n[2026-01-01 12:00:01,456] failed\n",
        "step\tname\nfoo\tbar\tERROR: something broke\n",
        "a,b\n1,2\nERROR: the export stopped\n",
        // One stray quote would join every line after it.
        "id,note\n1,5\" pipe\n2,\"open\n3,ok\n",
        // Aligned levels split a message into words.
        "2026-01-01T00:00:00Z INFO  server started\n2026-01-01T00:00:01Z ERROR server crashed\n",
        "12:00:00 INFO  server started\n12:00:01 ERROR server crashed\n",
        "Jan  1 12:00:00 host sshd[1]: started\nJan  1 12:00:01 host sshd[1]: crashed\n",
        "INFO  server started\nERROR server crashed\n",
        "INFO server started, ready\nERROR server crashed, retrying\n",
        "| id | name |\n|---|---|\n| 1 | ada |\nERROR: the runner crashed\n",
        "| id | name |\n|---|---|\n| 1 | ada | extra |\n",
    ] {
        assert!(detect_table(text, "").is_none(), "{text}");
        assert!(detect_table(text, "text/plain").is_none(), "{text}");
    }
}

#[test]
fn a_declared_table_keeps_every_cell() {
    let text = "a,b\n1,2,3,4\n5\n";
    let detection = detect_table(text, "text/csv").unwrap();
    assert!(detection.lossy);
    let table = parse_table(text, detection.format).unwrap();
    assert_eq!(table.columns, ["a", "b"]);
    assert_eq!(table.rows, [vec!["1", "2", "3", "4"], vec!["5", ""]]);

    let text = "a\tb\n1\t2\tERROR: something broke\n";
    let detection = detect_table(text, "text/tab-separated-values").unwrap();
    let table = parse_table(text, detection.format).unwrap();
    assert_eq!(table.rows[0], ["1", "2", "ERROR: something broke"]);
    assert!(table.lossy);

    let text = "| a | b |\n|---|---|\n| 1 | 2 | 3 |\nERROR: the runner crashed\n";
    let detection = detect_table(text, "text/markdown").unwrap();
    let table = parse_table(text, detection.format).unwrap();
    assert_eq!(
        table.rows,
        [vec!["1", "2", "3"], vec!["ERROR: the runner crashed", ""]]
    );
    assert!(table.lossy);
}

#[test]
fn only_quotes_around_a_cell_are_removed() {
    let table = parse_table(
        "size,note\n5\" pipe,say \"hi\"\n1, \"a, b\"\n",
        TableFormat::Csv,
    )
    .unwrap();
    assert_eq!(table.rows[0], ["5\" pipe", "say \"hi\""]);
    assert_eq!(table.rows[1], ["1", " a, b"]);
    assert!(!table.lossy);

    let open = parse_table("a,b\n1,\"open\n2,x\n", TableFormat::Csv).unwrap();
    assert!(open.lossy, "an unclosed quote joins the lines after it");
}

#[test]
fn tables_with_dates_and_levels_in_their_cells_are_still_tables() {
    for (text, format) in [
        ("2026-01-01,5\n2026-01-02,6\n", TableFormat::Csv),
        (
            "2026-01-01 12:00:00,5\n2026-01-01 12:00:01,6\n",
            TableFormat::Csv,
        ),
        ("level,count\nERROR,5\nINFO,6\n", TableFormat::Csv),
        ("time\tlevel\n12:00:00\tERROR\n", TableFormat::Tsv),
        (
            "NAME   LEVEL   SINCE\na      ERROR   12:00:00\n",
            TableFormat::Aligned,
        ),
        (
            "-rw-r--r--  1 ada staff 10 Jan 1 12:00 a\n-rw-r--r--  1 ada staff 10 Jan 1 12:01 b\n",
            TableFormat::Aligned,
        ),
    ] {
        assert_eq!(
            detect_table(text, "").map(|detection| detection.format),
            Some(format),
            "{text}"
        );
    }
}
