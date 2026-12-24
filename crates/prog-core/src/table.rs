//! Semantic table inference for non-JSON text artifacts.
//!
//! Pure and dependency-free (the module is a future Kani target alongside
//! redaction/shape). Provides readers for CSV/TSV (RFC 4180, with quoted
//! fields), GitHub-flavored markdown tables, and aligned/whitespace tables
//! (e.g. `kubectl get`, `ls -l`). Cells are stored as their original strings,
//! so disclosure projection never fabricates a value (INVARIANTS.md I1);
//! ambiguous parsing is flagged `lossy` rather than guessed.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableFormat {
    Csv,
    Tsv,
    Markdown,
    Aligned,
}

impl TableFormat {
    pub fn id(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Markdown => "markdown",
            Self::Aligned => "aligned",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV (RFC 4180)",
            Self::Tsv => "TSV (tab-separated)",
            Self::Markdown => "Markdown table",
            Self::Aligned => "Aligned/whitespace table",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTable {
    pub format: TableFormat,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// True when parsing made a lossy structural assumption (e.g. an aligned
    /// table, an unclosed quote, or a row whose cell count differs from the
    /// header). Such a row keeps every cell, so it can be longer than
    /// `columns`; missing cells are empty.
    pub lossy: bool,
    pub confidence: f64,
}

impl ParsedTable {
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TableDetection {
    pub format: TableFormat,
    pub confidence: f64,
    pub lossy: bool,
    pub reason: &'static str,
}

/// Detect the most likely table format in `text`, given an optional `mime`
/// hint. Returns `None` when the text does not look like a table (fewer than
/// two columns or fewer than two rows after parsing). Without a hint, a row
/// that does not fit the header means that the text is something else, such as
/// a log with commas in it.
pub fn detect_table(text: &str, mime: &str) -> Option<TableDetection> {
    let mime = mime.to_ascii_lowercase();
    let nonempty_lines = text.lines().filter(|line| !line.trim().is_empty()).count();

    // Explicit MIME hints win, but the content must still parse to a real table.
    if mime.contains("csv")
        && let Some(table) = parse_delimited(text, ',')
    {
        return Some(detection(
            TableFormat::Csv,
            0.95,
            table.lossy,
            "text/csv MIME hint",
        ));
    }
    if (mime.contains("tab-separated") || mime.contains("tsv") || mime.contains("tab+separated"))
        && let Some(table) = parse_delimited(text, '\t')
    {
        return Some(detection(
            TableFormat::Tsv,
            0.95,
            table.lossy,
            "tab-separated MIME hint",
        ));
    }

    // GitHub-flavored markdown table: header row + separator row of dashes.
    if looks_like_markdown_table(text)
        && let Some(table) = parse_markdown(text)
        && (!table.lossy || mime.contains("markdown"))
    {
        return Some(detection(
            TableFormat::Markdown,
            0.9,
            table.lossy,
            "markdown header and separator row",
        ));
    }

    // Comma- or tab-delimited content with a consistent column count.
    if nonempty_lines >= 2 {
        let first_line = text.lines().next().unwrap_or_default();
        for (delimiter, reason) in [
            (',', "comma-delimited rows with a consistent shape"),
            ('\t', "tab-delimited rows with a consistent shape"),
        ] {
            if first_line.contains(delimiter)
                && !(delimiter == ',' && is_log_line_with_commas(first_line))
                && parse_delimited(text, delimiter).is_some_and(|table| !table.lossy)
            {
                return Some(detection(delimited_format(delimiter), 0.7, false, reason));
            }
        }
    }

    // Aligned/whitespace table (heuristic, lossy).
    if nonempty_lines >= 2 && parse_aligned(text).is_some() {
        return Some(detection(
            TableFormat::Aligned,
            0.45,
            true,
            "whitespace-aligned columns",
        ));
    }

    None
}

/// Parse `text` as the given format, or `None` if it does not yield a table
/// with at least one column and one data row.
pub fn parse_table(text: &str, format: TableFormat) -> Option<ParsedTable> {
    let table = match format {
        TableFormat::Csv => parse_delimited(text, ',')?,
        TableFormat::Tsv => parse_delimited(text, '\t')?,
        TableFormat::Markdown => parse_markdown(text)?,
        TableFormat::Aligned => parse_aligned(text)?,
    };
    Some(table)
}

fn detection(
    format: TableFormat,
    confidence: f64,
    lossy: bool,
    reason: &'static str,
) -> TableDetection {
    TableDetection {
        format,
        confidence,
        lossy,
        reason,
    }
}

/// RFC 4180 reader for `delimiter`-separated records. Handles quoted fields
/// (with embedded delimiters, newlines, and escaped `""` quotes). The first
/// record is treated as the header row.
fn parse_delimited(text: &str, delimiter: char) -> Option<ParsedTable> {
    // Excel and many CSV exporters emit a leading UTF-8 BOM; strip it so the
    // first header cell is not corrupted.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let (records, unclosed_quote) = read_delimited(text, delimiter);
    let header = records.first()?;
    if header.len() < 2 {
        return None;
    }
    let columns = header.clone();
    let width = columns.len();
    let mut rows = Vec::new();
    let mut lossy = unclosed_quote;
    for record in records.iter().skip(1) {
        if record.len() == 1 && record[0].trim().is_empty() {
            continue;
        }
        lossy |= record.len() != width;
        rows.push(padded(record.clone(), width));
    }
    if rows.is_empty() {
        return None;
    }
    Some(ParsedTable {
        format: delimited_format(delimiter),
        columns,
        rows,
        lossy,
        confidence: 0.7,
    })
}

fn delimited_format(delimiter: char) -> TableFormat {
    if delimiter == '\t' {
        TableFormat::Tsv
    } else {
        TableFormat::Csv
    }
}

/// Fill a short row with empty cells. A long one keeps its extra cells.
fn padded(mut row: Vec<String>, width: usize) -> Vec<String> {
    if row.len() < width {
        row.resize(width, String::new());
    }
    row
}

/// Whether the first line of comma-separated text is a log line: its first
/// cell is a time with the fraction after the comma, as Python writes it
/// (`2026-01-01 12:00:00,123 INFO ready`), or a message with a level.
fn is_log_line_with_commas(line: &str) -> bool {
    let (cell, rest) = line.split_once(',').unwrap_or((line, ""));
    let ends_in_seconds = cell
        .rsplit_once(' ')
        .map_or(cell, |(_, time)| time)
        .trim_start_matches(['[', '('])
        .split(':')
        .filter(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit()))
        .count()
        == 3;
    let has_fraction = rest.len() >= 3 && rest.as_bytes()[..3].iter().all(u8::is_ascii_digit);
    (ends_in_seconds && has_fraction)
        || (cell.split_whitespace().nth(1).is_some()
            && cell.split_whitespace().take(4).any(is_log_level))
}

/// Whether one of the first words of a line is a time or a level, as in logs
/// and not in table headers.
fn is_log_line(line: &str) -> bool {
    line.split_whitespace()
        .take(3)
        .any(|word| starts_with_time(word) || is_log_level(word))
}

fn is_log_level(word: &str) -> bool {
    matches!(
        word.trim_matches(|character: char| !character.is_ascii_alphanumeric()),
        "TRACE" | "DEBUG" | "INFO" | "NOTICE" | "WARN" | "WARNING" | "ERROR" | "CRITICAL" | "FATAL"
    )
}

/// `2026-01-01…`, `[2026/01/01…`, `12:00…`.
fn starts_with_time(word: &str) -> bool {
    let word = word.trim_start_matches(['[', '(']).as_bytes();
    let digits = word.iter().take_while(|byte| byte.is_ascii_digit()).count();
    word.get(digits + 1).is_some_and(u8::is_ascii_digit)
        && match word.get(digits) {
            Some(b':') => matches!(digits, 1 | 2),
            Some(b'-' | b'/') => matches!(digits, 2 | 4),
            _ => false,
        }
}

/// The records of delimited text, and whether it ends inside a quoted cell.
fn read_delimited(text: &str, delimiter: char) -> (Vec<Vec<String>>, bool) {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    if matches!(chars.peek(), Some('"')) {
                        field.push('"');
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                }
                _ => field.push(ch),
            }
            continue;
        }
        match ch {
            // A quote inside a cell (`5" pipe`) belongs to its text.
            '"' if field.trim().is_empty() => in_quotes = true,
            ch if ch == delimiter => {
                record.push(std::mem::take(&mut field));
            }
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
            }
            // Part of the line break, not of the cell.
            '\r' if matches!(chars.peek(), None | Some('\n')) => {}
            _ => field.push(ch),
        }
    }
    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    (records, in_quotes)
}

fn looks_like_markdown_table(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty()).take(2);
    let Some(header) = lines.next() else {
        return false;
    };
    let Some(separator) = lines.next() else {
        return false;
    };
    header.contains('|') && is_markdown_separator_row(separator)
}

fn is_markdown_separator_row(line: &str) -> bool {
    let cells = split_markdown_cells(line);
    if cells.len() < 2 {
        return false;
    }
    cells
        .iter()
        .all(|cell| !cell.is_empty() && cell.chars().all(|c| matches!(c, ':' | '-')))
        && cells.iter().any(|cell| cell.contains('-'))
}

fn parse_markdown(text: &str) -> Option<ParsedTable> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header_line = lines.next()?;
    let separator_line = lines.next()?;
    if !is_markdown_separator_row(separator_line) {
        return None;
    }
    let columns = split_markdown_cells(header_line);
    if columns.len() < 2 {
        return None;
    }
    let width = columns.len();
    let mut rows = Vec::new();
    let mut lossy = false;
    for line in lines {
        // A line without a cell border has one cell, so it is kept and marked.
        let cells = split_markdown_cells(line);
        lossy |= cells.len() != width;
        rows.push(padded(cells, width));
    }
    if rows.is_empty() {
        return None;
    }
    Some(ParsedTable {
        format: TableFormat::Markdown,
        columns,
        rows,
        lossy,
        confidence: 0.9,
    })
}

fn split_markdown_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    // One pipe at each end is the border; another one closes an empty cell.
    let stripped = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let stripped = stripped.strip_suffix('|').unwrap_or(stripped);
    stripped
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

/// Aligned/whitespace table reader. Splits each line on whitespace and maps
/// columns positionally. To avoid mis-reading prose as a table, every data row
/// must have the same token count as the header; otherwise the input is treated
/// as non-tabular. The interpretation is still heuristic, so it is flagged
/// lossy.
fn parse_aligned(text: &str) -> Option<ParsedTable> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header_line = lines.next()?;
    if !has_aligned_gaps(header_line) || is_log_line(header_line) {
        return None;
    }
    let header_tokens = split_aligned_tokens(header_line);
    if header_tokens.len() < 2 {
        return None;
    }
    let columns: Vec<String> = header_tokens.iter().map(|t| t.to_string()).collect();
    let width = columns.len();
    let mut rows = Vec::new();
    for line in lines {
        let tokens = split_aligned_tokens(line);
        if tokens.is_empty() {
            continue;
        }
        if tokens.len() != width {
            return None;
        }
        rows.push(tokens.iter().map(|t| t.to_string()).collect());
    }
    if rows.is_empty() {
        return None;
    }
    Some(ParsedTable {
        format: TableFormat::Aligned,
        columns,
        rows,
        lossy: true,
        confidence: 0.45,
    })
}

fn split_aligned_tokens(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

fn has_aligned_gaps(line: &str) -> bool {
    // A real aligned header has at least one run of 2+ spaces between tokens.
    let mut run = 0usize;
    let mut found_gap = false;
    for ch in line.chars() {
        if ch == ' ' {
            run += 1;
            if run >= 2 {
                found_gap = true;
            }
        } else {
            run = 0;
        }
    }
    found_gap
}
