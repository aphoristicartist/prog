//! Upstream auto-pagination helpers.
//!
//! Pure (no I/O): canonical pagination-shape detection from a page body and a
//! `Link` header, deriving the next-page target, parsing an RFC 8288
//! `Link: rel="next"` header, merging page shapes monotonically (I5), and the
//! page/byte/time cap types. The async fetch loop lives in the CLI, which
//! composes these with the adapter so the pure decisions stay testable.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::shape::{self, Shape};

/// Cursor-family response fields, in the priority order used to pick the
/// normalized `next_cursor` token. `next` is handled separately because it may
/// be a full URL rather than a token.
const CURSOR_FAMILY: &[&str] = &[
    "cursor",
    "next_cursor",
    "next_token",
    "continuation",
    "continuation_token",
    "nextPageToken",
    "next_page_token",
    "nextCursor",
    "next_page",
    "starting_after",
    "after",
];

/// Response fields that name the *next* page. An explicit `null`, `false`, or
/// empty value in one of these is the source saying there is no next page; the
/// other cursor-family names may only echo the request.
const NEXT_FAMILY: &[&str] = &[
    "next",
    "next_cursor",
    "next_token",
    "nextPageToken",
    "next_page_token",
    "nextCursor",
    "next_page",
];

/// Request parameters that carry a cursor token, in the order they are tried.
const CURSOR_PARAMS: &[&str] = &[
    "cursor",
    "page_token",
    "next_token",
    "starting_after",
    "continuation_token",
    "after",
    "pageToken",
    "nextToken",
    "next_page_token",
    "nextPageToken",
    "next_cursor",
    "nextCursor",
    "continuation",
    "continuationToken",
];

/// Scan order for a cursor token inside an already-built hints object. The
/// resolver consumes only the normalized `next_cursor` key produced by
/// [`extract_pagination_hints`]; the raw family fields are normalized there and
/// are not re-read here.
const CURSOR_TOKEN_PRIORITY: &[&str] = &["next_cursor"];

/// Hard caps for a pagination follow loop. Reaching any cap stops the loop and
/// surfaces a continuation rather than running away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct PageCaps {
    pub max_pages: usize,
    pub max_total_bytes: u64,
    pub max_wall_ms: u64,
}

impl Default for PageCaps {
    fn default() -> Self {
        Self {
            max_pages: 5,
            max_total_bytes: 8 * 1024 * 1024,
            max_wall_ms: 60_000,
        }
    }
}

/// Where to fetch the next page from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PageTarget {
    /// Fetch with updated operation args (a cursor token, page increment, ...).
    Args(Value),
    /// Fetch a literal next URL (Link `rel="next"` or a `next` URL field).
    Url(String),
}

/// Why a pagination loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The source reported no next page.
    NoMore,
    /// The page-count cap was reached.
    PageCap,
    /// The total-byte cap was reached.
    ByteCap,
    /// The wall-clock cap was reached.
    TimeCap,
    /// A next page exists but could not be retrieved: timeout, transport
    /// failure, refused link, or rejected arguments.
    FetchFailed,
    /// The next page was retrieved but the source answered with an error.
    PageError,
    /// The source says or may say more exists, but the request for it could not
    /// be derived.
    Unresolved,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoMore => "no_more",
            Self::PageCap => "page_cap",
            Self::ByteCap => "byte_cap",
            Self::TimeCap => "time_cap",
            Self::FetchFailed => "fetch_failed",
            Self::PageError => "page_error",
            Self::Unresolved => "unresolved",
        }
    }

    /// True only when the chain is known to have ended. Every other reason
    /// leaves pages unread, so callers must not treat the result as complete.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::NoMore)
    }
}

/// Detect canonical pagination hints from a page `body` and (optionally) an
/// RFC 8288 `Link` header value. Pure: performs no I/O. The HTTP adapter is a
/// one-line caller; this is the single testable source of truth for "how does
/// this page advertise its next page".
///
/// The returned object is the hint shape consumed by [`next_args_from_hints`].
/// All keys are optional:
/// - `link_rel_next`: `Link` header value when it carries `rel="next"`. The
///   target may be relative here; the adapter that knows the request URL makes
///   it absolute.
/// - `next_cursor`: a non-empty, non-URL continuation token (string or
///   integer), normalized from the first present member of the cursor family.
/// - `cursor_param`: the response field name that supplied `next_cursor`.
/// - `next_url`: a `next` field holding a URL or a path with a query.
/// - `has_more`: "more pages exist" flag (`has_more` or `hasMore`). Without
///   one: `false` when a `next*` field is present but explicitly empty, `true`
///   when it names a next page in a form that cannot be followed.
/// - `page_strategy`: `"page_number"` (body echoes `page` + `per_page` /
///   `page_size`) or `"offset_limit"` (body echoes `offset` + `limit`).
/// - `page_limit`: the `limit` echoed next to `offset`.
///
/// Next links and tokens are read from the top level and from the places where
/// Slack (`response_metadata.next_cursor`), OData (`@odata.nextLink`), JSON:API
/// (`links.next`), and HAL (`_links.next`) keep them.
pub fn extract_pagination_hints(body: &Value, link_header: Option<&str>) -> Option<Value> {
    let mut hints = Map::new();

    if let Some(link) = link_header
        && parse_link_rel_next(link).is_some()
    {
        hints.insert("link_rel_next".to_string(), Value::String(link.to_string()));
    }

    if let Value::Object(map) = body {
        // Cursor family: first usable token wins (priority order).
        for &field in CURSOR_FAMILY {
            // An integer is only a token under a `next*` name; elsewhere it is
            // usually a position echo, and `cursor: 0` often means "done".
            if let Some(token) = map
                .get(field)
                .filter(|value| !value.is_number() || NEXT_FAMILY.contains(&field))
                .and_then(token_value)
            {
                hints.insert("next_cursor".to_string(), token);
                hints.insert("cursor_param".to_string(), Value::String(field.to_string()));
                break;
            }
        }

        // `next` field: URL-valued -> next_url; otherwise a cursor token.
        if let Some(next) = map.get("next") {
            if let Some(url) = next.as_str().filter(|next| is_url_reference(next)) {
                hints.insert("next_url".to_string(), Value::String(url.to_string()));
            } else if !hints.contains_key("next_cursor")
                && let Some(token) = token_value(next)
            {
                hints.insert("next_cursor".to_string(), token);
                hints.insert(
                    "cursor_param".to_string(),
                    Value::String("next".to_string()),
                );
            }
        }

        let mut declared_next = NEXT_FAMILY
            .iter()
            .filter_map(|field| map.get(*field))
            .map(|value| match value {
                Value::Null | Value::Bool(false) => NextField::End,
                Value::String(text) if text.is_empty() => NextField::End,
                Value::String(_) => NextField::Followable,
                value if token_value(value).is_some() => NextField::Followable,
                _ => NextField::Unusable,
            })
            .collect::<Vec<_>>();
        for (key, target) in styled_next(map) {
            declared_next.push(match target {
                Ok(target) => {
                    // A token is preferred over a link, and the top level over
                    // the places below it.
                    if !hints.contains_key("next_cursor") && !hints.contains_key("next_url") {
                        if key == "next_cursor" {
                            hints.insert("cursor_param".to_string(), Value::from(key));
                        }
                        hints.insert(key.to_string(), target);
                    }
                    NextField::Followable
                }
                Err(field) => field,
            });
        }

        // has_more / hasMore.
        for key in ["has_more", "hasMore"] {
            if let Some(value) = map.get(key).and_then(Value::as_bool) {
                hints.insert("has_more".to_string(), Value::Bool(value));
                break;
            }
        }
        if !["has_more", "next_cursor", "next_url"]
            .iter()
            .any(|key| hints.contains_key(*key))
        {
            if declared_next.contains(&NextField::Unusable) {
                hints.insert("has_more".to_string(), Value::Bool(true));
            } else if declared_next.contains(&NextField::End) {
                hints.insert("has_more".to_string(), Value::Bool(false));
            }
        }

        // Strategy detection from echoed paging params.
        if map.contains_key("page")
            && (map.contains_key("per_page") || map.contains_key("page_size"))
        {
            hints.insert(
                "page_strategy".to_string(),
                Value::String("page_number".to_string()),
            );
        }
        if map.contains_key("offset") && map.contains_key("limit") {
            hints.insert(
                "page_strategy".to_string(),
                Value::String("offset_limit".to_string()),
            );
            if let Some(limit) = map.get("limit").filter(|limit| limit.is_u64()) {
                hints.insert("page_limit".to_string(), limit.clone());
            }
        }
    }

    if hints.is_empty() {
        None
    } else {
        Some(Value::Object(hints))
    }
}

/// What one `next*` field says.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NextField {
    /// There is no next page.
    End,
    /// The next page is named by a token or a link.
    Followable,
    /// The next page is named in a form that cannot be turned into a request.
    Unusable,
}

/// The next page as common API styles name it outside the top-level fields:
/// the hint key it belongs to, and its target or why there is none.
fn styled_next(body: &Map<String, Value>) -> Vec<(&'static str, Result<Value, NextField>)> {
    let token = body
        .get("response_metadata")
        .and_then(|metadata| metadata.get("next_cursor"))
        .map(|value| match value {
            Value::Null => Err(NextField::End),
            Value::String(text) if text.is_empty() => Err(NextField::End),
            value => token_value(value).ok_or(NextField::Unusable),
        });
    let links = [
        body.get("@odata.nextLink"),
        body.get("links").and_then(|links| links.get("next")),
        body.get("_links").and_then(|links| links.get("next")),
    ];
    token
        .map(|token| ("next_cursor", token))
        .into_iter()
        .chain(
            links
                .into_iter()
                .flatten()
                .map(|link| ("next_url", link_target(link))),
        )
        .collect()
}

/// A link written as a URL reference or as an object with an `href`.
fn link_target(link: &Value) -> Result<Value, NextField> {
    // A templated link needs values that only the caller knows.
    if link.get("templated") == Some(&Value::Bool(true)) {
        return Err(NextField::Unusable);
    }
    match link.get("href").unwrap_or(link) {
        Value::Null => Err(NextField::End),
        Value::String(url) if url.is_empty() => Err(NextField::End),
        Value::String(url) => Ok(Value::String(url.clone())),
        _ => Err(NextField::Unusable),
    }
}

/// The number of records on a page: the length of the only array at the top
/// level or, when there is none, directly below it. With several arrays there
/// is no telling which one holds the records.
pub fn page_record_count(body: &Value) -> Option<usize> {
    fn only_array<'v>(values: impl Iterator<Item = &'v Value>) -> Option<Option<usize>> {
        let mut arrays = values.filter_map(Value::as_array);
        let first = arrays.next()?;
        Some(arrays.next().is_none().then_some(first.len()))
    }
    match body {
        Value::Array(records) => Some(records.len()),
        Value::Object(map) => only_array(map.values())
            .or_else(|| {
                only_array(
                    map.values()
                        .filter_map(Value::as_object)
                        .flat_map(Map::values),
                )
            })
            .flatten(),
        _ => None,
    }
}

/// Parse the `rel="next"` target from an RFC 8288 Link header value. Relation
/// names are case-insensitive, may be unquoted, and may share one `rel` with
/// other relations; targets and quoted parameters may contain commas. The
/// target is returned as written, so it can be a relative reference.
pub fn parse_link_rel_next(link_header: &str) -> Option<String> {
    let mut rest = link_header;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let end = after.find('>')?;
        let target = after[..end].trim();
        let params = &after[end + 1..];
        let params_end = link_params_end(params);
        if link_params_have_next(&params[..params_end]) && !target.is_empty() {
            return Some(target.to_string());
        }
        rest = &params[params_end..];
    }
    None
}

/// Byte offset of the comma that ends one link's parameters, ignoring commas
/// inside quoted strings.
fn link_params_end(params: &str) -> usize {
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in params.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => return index,
            _ => {}
        }
    }
    params.len()
}

fn link_params_have_next(params: &str) -> bool {
    params.split(';').any(|param| {
        param.split_once('=').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("rel")
                && value
                    .trim()
                    .trim_matches('"')
                    .split_ascii_whitespace()
                    .any(|relation| relation.eq_ignore_ascii_case("next"))
        })
    })
}

/// Derive the next-page target from a page's pagination `hints` (the shape
/// produced by [`extract_pagination_hints`]) and the `current_args` used for
/// this page.
///
/// Resolution order: a cursor token (written to the caller's existing
/// cursor-ish param, or `page_token`), then a Link `rel="next"` URL, then a
/// normalized `next_url`, then a page-number increment, then an offset/limit
/// increment. What the source names comes before what is only computed: a
/// server that returns fewer records than the caller's `limit` names the right
/// next page, while adding `limit` to `offset` would skip records.
/// `has_more: false` rules out every derived request; only an explicit next
/// link outranks it. Returns `None` when there is no next page.
pub fn next_args_from_hints(hints: &Value, current_args: &Value) -> Option<PageTarget> {
    next_target(hints, current_args, None, PagePosition::Arguments(None))
}

/// Like [`next_args_from_hints`], for an operation whose accepted argument
/// names are known. A token is only written to a parameter the operation
/// accepts, so an optional cursor argument omitted on page 1 still receives it.
pub fn next_target_for_operation(
    hints: &Value,
    current_args: &Value,
    declared_args: &[String],
    position: PagePosition,
) -> Option<PageTarget> {
    next_target(hints, current_args, Some(declared_args), position)
}

/// What tells where the current page is in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagePosition {
    /// The arguments; the page holds this many records, when that is known
    /// (see [`page_record_count`]).
    Arguments(Option<usize>),
    /// A followed link, so nothing can be computed from the arguments.
    Link,
}

/// True when the page says how far the next offset is: by the records it holds
/// or by the limit it applied. Without that, adding the caller's `limit` to
/// `offset` may skip the records a lower server limit left out.
pub fn offset_step_is_known(hints: &Value, records: Option<usize>) -> bool {
    records.is_some() || hints.get("page_limit").is_some_and(Value::is_u64)
}

/// True when the source named the next page by a token or a link. Such a source
/// ends the chain with a page that names none. A bare "more pages exist" flag
/// has no such convention: a later page without the flag proves nothing.
pub fn names_next_page(hints: &Value) -> bool {
    ["next_cursor", "next_url", "link_rel_next"]
        .iter()
        .any(|key| hints.get(*key).is_some())
}

/// True when the hints do not prove the chain ended: the source says more
/// exists, names a next page, or describes paging without saying whether this
/// was the last page. A chain must not be called finished while this holds.
pub fn chain_may_continue(hints: &Value) -> bool {
    match hints.get("has_more").and_then(Value::as_bool) {
        Some(more) => more,
        None => ["next_cursor", "next_url", "link_rel_next", "page_strategy"]
            .iter()
            .any(|key| hints.get(*key).is_some()),
    }
}

fn next_target(
    hints: &Value,
    current_args: &Value,
    declared_args: Option<&[String]>,
    position: PagePosition,
) -> Option<PageTarget> {
    let mut next_args = match current_args {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let ended = hints.get("has_more") == Some(&Value::Bool(false));

    // 1. A cursor token (URL-valued `next` is excluded here).
    if !ended
        && let Some(token) = cursor_token_from_hints(hints)
        && let Some(param) = cursor_param(&next_args, hints, declared_args)
    {
        next_args.insert(param, token);
        return Some(PageTarget::Args(Value::Object(next_args)));
    }

    // 2. Link rel="next" URL.
    if let Some(link) = hints.get("link_rel_next").and_then(Value::as_str)
        && let Some(url) = parse_link_rel_next(link)
    {
        return Some(PageTarget::Url(url));
    }

    // 3. Normalized next_url.
    if let Some(url) = hints.get("next_url").and_then(Value::as_str) {
        return Some(PageTarget::Url(url.to_string()));
    }

    let PagePosition::Arguments(records) = position else {
        return None;
    };
    if ended {
        return None;
    }
    let argument = |name: &str| next_args.get(name).and_then(Value::as_u64);

    // 4. Page-number increment. `has_more`, a page strategy, or the caller's
    // own `page` argument all identify page-number paging.
    if let Some(page) = argument("page") {
        next_args.insert("page".to_string(), Value::from(page.saturating_add(1)));
        return Some(PageTarget::Args(Value::Object(next_args)));
    }

    // 5. Offset/limit increment, by no more than the page is known to hold.
    if let (Some(offset), Some(limit)) = (argument("offset"), argument("limit")) {
        let known = [
            hints.get("page_limit").and_then(Value::as_u64),
            records.and_then(|records| u64::try_from(records).ok()),
        ];
        let step = known
            .into_iter()
            .flatten()
            .filter(|step| *step > 0)
            .fold(limit, u64::min);
        next_args.insert(
            "offset".to_string(),
            Value::from(offset.saturating_add(step)),
        );
        return Some(PageTarget::Args(Value::Object(next_args)));
    }

    None
}

/// Merge a page's shape into an accumulated multi-page shape. Monotonic by
/// construction because it delegates to [`shape::join`] (I5); `None` is the
/// identity (the first page seeds the accumulation). Named so the invariant
/// harness has a stable target and so callers do not reach past the
/// pagination module into the shape lattice directly.
pub fn merge_page_shapes(accumulated: Option<&Shape>, page: &Shape) -> Shape {
    match accumulated {
        Some(prior) => shape::join(prior, page),
        None => page.clone(),
    }
}

/// True when an operation's effects permit auto-pagination: read-only and not
/// mutating, shell-backed, or sensitive (I6/I7). The follow loop never chases
/// pages on an operation that could mutate state or touch secrets.
pub fn pagination_allowed(effects: &crate::EffectSet) -> bool {
    effects.read_only && !effects.mutating && !effects.shell && !effects.sensitive
}

/// The request parameter that should carry the token: one the caller already
/// uses, then one the operation declares, then the generic default when the
/// operation's parameters are unknown.
fn cursor_param(
    args: &Map<String, Value>,
    hints: &Value,
    declared_args: Option<&[String]>,
) -> Option<String> {
    let response_field = hints.get("cursor_param").and_then(Value::as_str);
    // A response `next_page` value is the next value of a `page` argument.
    let candidates = response_field
        .filter(|field| *field == "next_page")
        .map(|_| "page")
        .into_iter()
        .chain(CURSOR_PARAMS.iter().copied())
        .chain(response_field);
    let mut candidates = candidates.collect::<Vec<_>>();
    if let Some(found) = candidates.iter().find(|name| args.contains_key(**name)) {
        return Some((*found).to_string());
    }
    let Some(declared) = declared_args else {
        return Some("page_token".to_string());
    };
    candidates.retain(|name| declared.iter().any(|declared| declared == name));
    candidates.first().map(|name| (*name).to_string())
}

fn cursor_token_from_hints(hints: &Value) -> Option<Value> {
    let map = hints.as_object()?;
    CURSOR_TOKEN_PRIORITY
        .iter()
        .find_map(|field| map.get(*field).and_then(token_value))
}

/// A usable continuation token: a non-empty string that is not a URL, or an
/// integer.
fn token_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(token) if !token.is_empty() && !is_url_reference(token) => {
            Some(value.clone())
        }
        Value::Number(number) if number.is_u64() || number.is_i64() => Some(value.clone()),
        _ => None,
    }
}

/// An absolute http(s) URL, or a rooted or query-only relative reference with a
/// query. A bare leading `/` is not enough: base64 tokens may start with one.
fn is_url_reference(value: &str) -> bool {
    value.starts_with("http://")
        || value.starts_with("https://")
        || value.starts_with('?')
        || (value.starts_with('/') && value.contains('?'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::infer;

    #[test]
    fn parses_rfc8288_link_rel_next_case_insensitively() {
        let link = "<https://api.example.com/page2>; rel=\"next\", <https://api.example.com/last>; rel=\"last\"";
        assert_eq!(
            parse_link_rel_next(link).as_deref(),
            Some("https://api.example.com/page2")
        );
        // Case-insensitive rel, single section.
        assert_eq!(
            parse_link_rel_next("<https://x/p2>; REL=\"next\"").as_deref(),
            Some("https://x/p2")
        );
        // No next rel.
        assert!(parse_link_rel_next("<https://x/p1>; rel=\"prev\"").is_none());
    }

    #[test]
    fn link_targets_with_commas_shared_relations_and_unquoted_rels_are_found() {
        for (header, expected) in [
            (
                "<https://x/i?ids=1,2>; rel=\"next\"",
                Some("https://x/i?ids=1,2"),
            ),
            ("<https://x/2>; rel=next", Some("https://x/2")),
            (
                "<https://x/2>; title=\"a, b\"; rel=\"next last\"",
                Some("https://x/2"),
            ),
            (
                "<https://x/1>; rel=\"prev\", </2>; rel=\"next\"",
                Some("/2"),
            ),
            // `next` outside a rel value, or as part of another word, is not a relation.
            ("<https://x/1>; title=\"next\"; rel=\"prev\"", None),
            ("<https://x/1>; rel=\"nextish\"", None),
            ("<>; rel=\"next\"", None),
            ("https://x/2; rel=\"next\"", None),
        ] {
            assert_eq!(parse_link_rel_next(header).as_deref(), expected, "{header}");
        }
    }

    #[test]
    fn explicit_end_markers_outrank_derived_requests_but_not_a_next_link() {
        // `has_more: false` beats the page and offset arguments and an echoed cursor.
        for (body, args) in [
            (json!({"has_more": false}), json!({"page": 1})),
            (
                json!({"hasMore": false, "offset": 0, "limit": 5}),
                json!({"offset": 0, "limit": 5}),
            ),
            (
                json!({"has_more": false, "cursor": "echo"}),
                json!({"cursor": "echo"}),
            ),
            (
                json!({"next": null, "page": 3, "per_page": 5}),
                json!({"page": 3}),
            ),
            (json!({"next_cursor": ""}), json!({"cursor": "start"})),
            (json!({"nextPageToken": null}), json!({"page": 1})),
        ] {
            let hints = extract_pagination_hints(&body, None).unwrap();
            assert_eq!(next_args_from_hints(&hints, &args), None, "{body}");
            assert!(!chain_may_continue(&hints), "{body}");
        }
        let hints =
            extract_pagination_hints(&json!({"has_more": false}), Some("</2>; rel=\"next\""))
                .unwrap();
        assert_eq!(
            next_args_from_hints(&hints, &json!({"page": 1})),
            Some(PageTarget::Url("/2".to_string()))
        );
        // A null echo of the request cursor is not an end marker.
        assert_eq!(
            extract_pagination_hints(&json!({"cursor": null}), None),
            None
        );
    }

    #[test]
    fn a_chain_without_a_proven_end_may_continue() {
        for body in [
            json!({"has_more": true}),
            json!({"next_cursor": "t"}),
            json!({"page": 1, "per_page": 20}),
        ] {
            let hints = extract_pagination_hints(&body, None).unwrap();
            assert!(chain_may_continue(&hints), "{body}");
        }
    }

    #[test]
    fn tokens_go_only_to_parameters_the_operation_accepts() {
        let hints = extract_pagination_hints(&json!({"nextPageToken": "t"}), None).unwrap();
        let declared = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            next_target_for_operation(
                &hints,
                &json!({}),
                &declared(&["q", "pageToken"]),
                PagePosition::Arguments(None)
            ),
            Some(PageTarget::Args(json!({"pageToken": "t"})))
        );
        assert_eq!(
            next_target_for_operation(
                &hints,
                &json!({}),
                &declared(&["q"]),
                PagePosition::Arguments(None)
            ),
            None
        );
        let hints = extract_pagination_hints(&json!({"next_page": 2}), None).unwrap();
        assert_eq!(
            next_target_for_operation(
                &hints,
                &json!({}),
                &declared(&["page"]),
                PagePosition::Arguments(None)
            ),
            Some(PageTarget::Args(json!({"page": 2})))
        );
        assert_eq!(extract_pagination_hints(&json!({"cursor": 0}), None), None);
    }

    #[test]
    fn next_pages_below_the_top_level_are_named_ended_or_unusable() {
        let hints = |body: Value| extract_pagination_hints(&body, None);
        for (body, key, expected) in [
            (
                json!({"response_metadata": {"next_cursor": "c2"}}),
                "next_cursor",
                json!("c2"),
            ),
            (
                json!({"@odata.nextLink": "Items?$skiptoken=2"}),
                "next_url",
                json!("Items?$skiptoken=2"),
            ),
            (
                json!({"links": {"next": "/items?page=2"}}),
                "next_url",
                json!("/items?page=2"),
            ),
            (
                json!({"links": {"next": {"href": "/items/2"}}}),
                "next_url",
                json!("/items/2"),
            ),
            (
                json!({"_links": {"next": {"href": "/items/2", "templated": false}}}),
                "next_url",
                json!("/items/2"),
            ),
            // Explicit ends.
            (
                json!({"response_metadata": {"next_cursor": ""}}),
                "has_more",
                json!(false),
            ),
            (json!({"links": {"next": null}}), "has_more", json!(false)),
            (json!({"next": false}), "has_more", json!(false)),
            // A next page nobody can ask for is still a next page.
            (
                json!({"_links": {"next": {"href": "/i{?p}", "templated": true}}}),
                "has_more",
                json!(true),
            ),
            (json!({"links": {"next": 2}}), "has_more", json!(true)),
            (json!({"next": {"page": 2}}), "has_more", json!(true)),
            // The top level wins, and an explicit flag stays as it is.
            (
                json!({"next_cursor": "top", "links": {"next": "/i?p=2"}}),
                "next_cursor",
                json!("top"),
            ),
            (
                json!({"has_more": true, "links": {"next": null}}),
                "has_more",
                json!(true),
            ),
        ] {
            let found = hints(body.clone()).unwrap_or_else(|| panic!("{body}"));
            assert_eq!(found[key], expected, "{body}");
        }
        // The absence of a link in a page that has other links is no statement
        // on its own.
        assert_eq!(hints(json!({"_links": {"self": "/items"}})), None);
    }

    #[test]
    fn offsets_advance_by_what_is_known_of_the_page() {
        let next = |body: Value| {
            let hints = extract_pagination_hints(&body, None).unwrap();
            let records = page_record_count(&body);
            let target = next_target_for_operation(
                &hints,
                &json!({"offset": 0, "limit": 1000}),
                &[],
                PagePosition::Arguments(records),
            );
            let Some(PageTarget::Args(args)) = target else {
                panic!("{body}");
            };
            (
                args["offset"].as_u64().unwrap(),
                offset_step_is_known(&hints, records),
            )
        };
        for (body, expected) in [
            (json!({"items": [1, 2], "has_more": true}), (2, true)),
            (
                json!({"data": {"rows": [1, 2]}, "has_more": true}),
                (2, true),
            ),
            (json!({"offset": 0, "limit": 100}), (100, true)),
            // A server that echoes the request but returns less.
            (
                json!({"items": [1, 2], "offset": 0, "limit": 1000}),
                (2, true),
            ),
            // An empty page must not stop the chain in place.
            (json!({"items": [], "has_more": true}), (1000, true)),
            (
                json!({"items": [1, 2], "errors": [], "has_more": true}),
                (1000, false),
            ),
        ] {
            assert_eq!(next(body.clone()), expected, "{body}");
        }
    }

    #[test]
    fn a_page_reached_by_a_link_is_not_counted_from_the_arguments() {
        let hints = json!({"has_more": true});
        let declared = ["page".to_string()];
        let target =
            |position| next_target_for_operation(&hints, &json!({"page": 1}), &declared, position);
        assert_eq!(
            target(PagePosition::Arguments(None)),
            Some(PageTarget::Args(json!({"page": 2})))
        );
        assert_eq!(target(PagePosition::Link), None);
    }

    #[test]
    fn relative_next_fields_are_urls_but_slash_led_tokens_are_not() {
        let hints = extract_pagination_hints(&json!({"next": "/items?page=2"}), None).unwrap();
        assert_eq!(hints["next_url"], "/items?page=2");
        let hints = extract_pagination_hints(&json!({"next": "/9j/4AAQ=="}), None).unwrap();
        assert_eq!(hints["next_cursor"], "/9j/4AAQ==");
    }

    #[test]
    fn next_page_url_from_link_header_hint() {
        let hints = json!({"link_rel_next": "<https://api/p2>; rel=\"next\""});
        let target = next_args_from_hints(&hints, &json!({})).unwrap();
        assert_eq!(target, PageTarget::Url("https://api/p2".to_string()));
    }

    #[test]
    fn next_page_url_from_next_field() {
        // Resolver consumes the normalized `next_url` key (produced by
        // extract_pagination_hints); raw `next` is no longer passed through.
        let hints = json!({"next_url": "https://api/items?cursor=xyz"});
        let target = next_args_from_hints(&hints, &json!({"limit": 10})).unwrap();
        assert_eq!(
            target,
            PageTarget::Url("https://api/items?cursor=xyz".to_string())
        );
    }

    #[test]
    fn cursor_token_written_to_existing_param() {
        let hints = json!({"next_cursor": "TOKEN-2"});
        // Use a non-default cursor param (starting_after) so the test fails if
        // the cursor_param candidate scan regresses.
        let target =
            next_args_from_hints(&hints, &json!({"starting_after": "TOKEN-1", "limit": 5}));
        match target {
            Some(PageTarget::Args(args)) => {
                assert_eq!(args["starting_after"], json!("TOKEN-2"));
                assert_eq!(args["limit"], json!(5));
            }
            other => panic!("expected Args target, got {other:?}"),
        }
    }

    #[test]
    fn cursor_token_defaults_to_page_token_param() {
        let hints = json!({"next_cursor": "abc"});
        let target = next_args_from_hints(&hints, &json!({"limit": 5})).unwrap();
        match target {
            PageTarget::Args(args) => assert_eq!(args["page_token"], json!("abc")),
            other => panic!("expected Args target, got {other:?}"),
        }
    }

    #[test]
    fn cursor_token_wins_over_unsupported_link_url() {
        // Both a followable cursor and a Link rel="next" URL are present: the
        // cursor must win so the follow loop can chase it instead of aborting
        // on the URL continuation when a token is available.
        let hints = json!({
            "link_rel_next": "<https://api/p2>; rel=\"next\"",
            "next_cursor": "CURSOR-2"
        });
        let target = next_args_from_hints(&hints, &json!({"page_token": "CURSOR-1"})).unwrap();
        match target {
            PageTarget::Args(args) => assert_eq!(args["page_token"], json!("CURSOR-2")),
            other => panic!("expected Args (cursor) target, got {other:?}"),
        }
    }

    #[test]
    fn page_number_increments_when_caller_uses_page() {
        let hints = json!({"has_more": true});
        let target = next_args_from_hints(&hints, &json!({"page": 2, "per_page": 20})).unwrap();
        match target {
            PageTarget::Args(args) => {
                assert_eq!(args["page"], json!(3));
                assert_eq!(args["per_page"], json!(20));
            }
            other => panic!("expected Args target, got {other:?}"),
        }
    }

    #[test]
    fn no_next_page_returns_none() {
        assert!(next_args_from_hints(&json!({"has_more": false}), &json!({})).is_none());
        assert!(next_args_from_hints(&json!({}), &json!({})).is_none());
    }

    // --- New coverage for the gap-closure work ---

    #[test]
    fn extract_pagination_hints_detects_cursor_family() {
        for field in [
            "cursor",
            "next_cursor",
            "next_token",
            "continuation",
            "continuation_token",
            "nextPageToken",
            "next_page",
            "starting_after",
            "after",
        ] {
            let body = json!({ field: "TOKEN-XYZ" });
            let hints =
                extract_pagination_hints(&body, None).unwrap_or_else(|| panic!("for {field}"));
            assert_eq!(hints["next_cursor"], json!("TOKEN-XYZ"), "field {field}");
            assert_eq!(hints["cursor_param"], json!(field), "field {field}");
        }
    }

    #[test]
    fn extract_pagination_hints_classifies_url_vs_token_next() {
        // URL-valued `next` -> next_url, NOT next_cursor.
        let url_body = json!({"next": "https://api.example.com/page2"});
        let url_hints = extract_pagination_hints(&url_body, None).unwrap();
        assert_eq!(
            url_hints["next_url"],
            json!("https://api.example.com/page2")
        );
        assert!(url_hints.get("next_cursor").is_none());

        // String next_page (non-URL) -> next_cursor (a token), NOT next_url.
        let token_body = json!({"next_page": "opaque-cursor-1"});
        let token_hints = extract_pagination_hints(&token_body, None).unwrap();
        assert_eq!(token_hints["next_cursor"], json!("opaque-cursor-1"));
        assert_eq!(token_hints["cursor_param"], json!("next_page"));
        assert!(token_hints.get("next_url").is_none());
    }

    #[test]
    fn extract_pagination_hints_detects_page_and_offset_strategies() {
        let page_body = json!({"items": [1], "page": 1, "per_page": 25});
        let page_hints = extract_pagination_hints(&page_body, None).unwrap();
        assert_eq!(page_hints["page_strategy"], json!("page_number"));

        let offset_body = json!({"items": [1], "offset": 0, "limit": 25});
        let offset_hints = extract_pagination_hints(&offset_body, None).unwrap();
        assert_eq!(offset_hints["page_strategy"], json!("offset_limit"));
    }

    #[test]
    fn extract_pagination_hints_emits_only_normalized_keys() {
        // The hint shape carries only the normalized keys the resolver consumes
        // (`next_cursor`/`cursor_param`/`next_url`/`has_more`/`page_strategy`/
        // `link_rel_next`); raw body fields are no longer copied through.
        let body = json!({"items": [1], "next_page": "tok_2", "has_more": true});
        let hints = extract_pagination_hints(
            &body,
            Some("<https://api.example.com/items?page=2>; rel=\"next\""),
        )
        .unwrap();
        // Normalized: the string-valued `next_page` is promoted to next_cursor.
        assert_eq!(hints["next_cursor"], json!("tok_2"));
        assert_eq!(hints["cursor_param"], json!("next_page"));
        assert_eq!(hints["has_more"], json!(true));
        assert!(
            hints["link_rel_next"]
                .as_str()
                .unwrap()
                .contains("rel=\"next\"")
        );
        // The raw `next_page` field is NOT copied through verbatim.
        assert!(hints.get("next_page").is_none());
        assert!(hints.get("items").is_none());
    }

    #[test]
    fn extract_pagination_hints_none_when_empty() {
        assert!(extract_pagination_hints(&json!({"items": [1, 2, 3]}), None).is_none());
        assert!(extract_pagination_hints(&json!({}), None).is_none());
    }

    #[test]
    fn next_args_increments_offset_by_limit() {
        let hints = json!({"page_strategy": "offset_limit"});
        let target = next_args_from_hints(&hints, &json!({"offset": 100, "limit": 25})).unwrap();
        match target {
            PageTarget::Args(args) => {
                assert_eq!(args["offset"], json!(125));
                assert_eq!(args["limit"], json!(25));
            }
            other => panic!("expected Args target, got {other:?}"),
        }
    }

    #[test]
    fn next_args_page_number_strategy_preserves_per_page() {
        let hints = json!({"page_strategy": "page_number"});
        let target = next_args_from_hints(&hints, &json!({"page": 2, "per_page": 20})).unwrap();
        match target {
            PageTarget::Args(args) => {
                assert_eq!(args["page"], json!(3));
                assert_eq!(args["per_page"], json!(20));
            }
            other => panic!("expected Args target, got {other:?}"),
        }
    }

    #[test]
    fn next_args_writes_cursor_to_existing_starting_after_param() {
        // The response advertises a token under one name (`continuation`),
        // but the request already uses `starting_after`; the existing request
        // param wins over the generic `page_token` default. Exercises the full
        // extract_pagination_hints -> next_args_from_hints pipeline.
        let hints = extract_pagination_hints(&json!({"continuation": "tok_2"}), None).unwrap();
        assert_eq!(hints["next_cursor"], json!("tok_2"));
        let target = next_args_from_hints(&hints, &json!({"starting_after": "tok_1", "limit": 5}));
        match target {
            Some(PageTarget::Args(args)) => {
                assert_eq!(args["starting_after"], json!("tok_2"));
                assert_eq!(args["limit"], json!(5));
            }
            other => panic!("expected Args target, got {other:?}"),
        }
    }

    #[test]
    fn next_args_url_target_only_when_no_cursor() {
        // A cursor wins over a Link rel="next" URL (existing behavior preserved).
        let hints = extract_pagination_hints(
            &json!({"nextPageToken": "CURSOR-2"}),
            Some("<https://api/p2>; rel=\"next\""),
        )
        .unwrap();
        let target = next_args_from_hints(&hints, &json!({"page_token": "CURSOR-1"})).unwrap();
        assert_eq!(target, PageTarget::Args(json!({"page_token": "CURSOR-2"})));
    }

    #[test]
    fn next_args_none_when_has_more_false_and_no_cursor() {
        let hints = extract_pagination_hints(&json!({"has_more": false}), None).unwrap();
        assert!(next_args_from_hints(&hints, &json!({})).is_none());
    }

    #[test]
    fn merge_page_shapes_none_is_identity_and_join_is_monotone() {
        let page1 = infer(&json!({"id": 1, "name": "a"}));
        let page2 = infer(&json!({"id": 2, "label": "b"}));

        // None seeds with the page itself.
        let seed = merge_page_shapes(None, &page1);
        assert_eq!(seed, page1);

        // Folding page2 joins both object fields (monotone: superset of keys).
        let merged = merge_page_shapes(Some(&seed), &page2);
        match &merged {
            Shape::Object { fields, .. } => {
                assert!(fields.contains_key("id"));
                assert!(fields.contains_key("name"));
                assert!(fields.contains_key("label"));
            }
            other => panic!("expected Object, got {other:?}"),
        }

        // Idempotent: joining merged with itself is a no-op.
        let again = merge_page_shapes(Some(&merged), &merged);
        assert_eq!(again, merged);
    }

    #[test]
    fn pagination_allowed_is_false_for_each_unsafe_effect_independently() {
        fn effects(
            read_only: bool,
            mutating: bool,
            shell: bool,
            sensitive: bool,
        ) -> crate::EffectSet {
            crate::EffectSet {
                read_only,
                mutating,
                network: true,
                shell,
                sensitive,
                cacheable: true,
                requires_confirmation: false,
                extra: crate::Extra::new(),
            }
        }

        // Every unsafe combination is independently forbidden.
        assert!(!pagination_allowed(&effects(true, true, false, false))); // mutating
        assert!(!pagination_allowed(&effects(true, false, true, false))); // shell
        assert!(!pagination_allowed(&effects(true, false, false, true))); // sensitive
        assert!(!pagination_allowed(&effects(false, false, false, false))); // not read_only

        // Only the all-safe combination is allowed.
        assert!(pagination_allowed(&effects(true, false, false, false)));
    }

    use serde_json::json;
}
