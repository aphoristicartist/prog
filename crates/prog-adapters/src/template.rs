//! Request and command templates.
//!
//! A template is literal text with `{name}` placeholders. Braces that do not
//! enclose a valid name are literal, so JSON, shell-tool, and `find -exec`
//! arguments survive: in `{"id":"{id}"}` only the inner `{id}` is a
//! placeholder.

use prog_core::RedactionPolicy;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part<'a> {
    Literal(&'a str),
    Placeholder(&'a str),
}

/// Split a template into literals and placeholders. `is_name` decides which
/// brace contents are names; everything else is kept byte for byte.
pub(crate) fn parts(template: &str, is_name: fn(&str) -> bool) -> Vec<Part<'_>> {
    parts_in_context(template, |_, name| is_name(name))
}

/// Like [`parts`], for names that also depend on the text before the brace.
pub(crate) fn parts_in_context(
    template: &str,
    is_name: impl Fn(&str, &str) -> bool,
) -> Vec<Part<'_>> {
    let mut parts = Vec::new();
    let mut literal_start = 0;
    let mut cursor = 0;
    while let Some(offset) = template[cursor..].find('{') {
        let open = cursor + offset;
        let after = open + 1;
        let close = template[after..]
            .find(['{', '}'])
            .map(|offset| after + offset)
            .filter(|close| template.as_bytes()[*close] == b'}');
        if let Some(close) = close
            && is_name(&template[..open], &template[after..close])
        {
            if literal_start < open {
                parts.push(Part::Literal(&template[literal_start..open]));
            }
            parts.push(Part::Placeholder(&template[after..close]));
            literal_start = close + 1;
            cursor = close + 1;
        } else {
            cursor = after;
        }
    }
    if literal_start < template.len() {
        parts.push(Part::Literal(&template[literal_start..]));
    }
    parts
}

/// Names a template refers to, in order of appearance.
pub(crate) fn placeholder_names(
    template: &str,
    is_name: fn(&str) -> bool,
) -> impl Iterator<Item = &str> {
    parts(template, is_name)
        .into_iter()
        .filter_map(|part| match part {
            Part::Placeholder(name) => Some(name),
            Part::Literal(_) => None,
        })
}

/// Text form of a scalar argument; `None` for null, arrays, and objects.
pub(crate) fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Stands in for a secret while a template is rendered. No encoding changes
/// it, so it can be found again in the result.
const WITHHELD: &str = "prog-withheld-argument";

/// The arguments as they may be shown inside a rendered template. Every value
/// that provenance would redact is replaced before it is encoded, because
/// afterwards it can no longer be recognized reliably.
pub(crate) fn recordable_args(
    args: &Map<String, Value>,
    sensitive: &[String],
) -> Map<String, Value> {
    fn withhold(value: &mut Value) {
        match value {
            Value::String(text) if text.contains("[REDACTED") => *text = WITHHELD.to_string(),
            Value::Array(items) => items.iter_mut().for_each(withhold),
            Value::Object(fields) => fields.values_mut().for_each(withhold),
            _ => {}
        }
    }
    let (mut redacted, _) = RedactionPolicy::with_extra_persistence_names(sensitive)
        .apply_persistence(&Value::Object(args.clone()));
    withhold(&mut redacted);
    match redacted {
        Value::Object(args) => args,
        _ => Map::new(),
    }
}

/// Mark the withheld values in a template rendered with [`recordable_args`].
pub(crate) fn mark_withheld(rendered: &str) -> String {
    rendered.replace(WITHHELD, "[REDACTED]")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identifier(name: &str) -> bool {
        !name.is_empty()
            && name
                .chars()
                .all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
    }

    #[test]
    fn placeholders_inside_json_and_tool_braces_are_found_and_the_rest_is_literal() {
        use Part::{Literal, Placeholder};
        for (template, expected) in [
            ("/items/{id}", vec![Literal("/items/"), Placeholder("id")]),
            (
                r#"{"id":"{id}","n":{n}}"#,
                vec![
                    Literal(r#"{"id":""#),
                    Placeholder("id"),
                    Literal(r#"","n":"#),
                    Placeholder("n"),
                    Literal("}"),
                ],
            ),
            ("{}", vec![Literal("{}")]),
            ("{print $1}", vec![Literal("{print $1}")]),
            ("{unclosed", vec![Literal("{unclosed")]),
            (
                "{{id}}",
                vec![Literal("{"), Placeholder("id"), Literal("}")],
            ),
            ("", vec![]),
        ] {
            assert_eq!(parts(template, identifier), expected, "{template}");
        }
    }

    #[test]
    fn parts_always_reassemble_the_template() {
        for template in [
            "a{b}c",
            "{",
            "}",
            "{}{",
            "é{b}ü",
            r#"{"a":{"b":"{c}"}}"#,
            "{a}{b}",
            "{ a }",
        ] {
            let rebuilt = parts(template, identifier)
                .into_iter()
                .map(|part| match part {
                    Part::Literal(text) => text.to_string(),
                    Part::Placeholder(name) => format!("{{{name}}}"),
                })
                .collect::<String>();
            assert_eq!(rebuilt, template);
        }
    }
}
