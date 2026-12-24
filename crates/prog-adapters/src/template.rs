//! Request and command templates.
//!
//! A template is literal text with `{name}` placeholders. Braces that do not
//! enclose a valid name are literal, so JSON, shell-tool, and `find -exec`
//! arguments survive: in `{"id":"{id}"}` only the inner `{id}` is a
//! placeholder.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part<'a> {
    Literal(&'a str),
    Placeholder(&'a str),
}

/// Split a template into literals and placeholders. `is_name` decides which
/// brace contents are names; everything else is kept byte for byte.
pub(crate) fn parts(template: &str, is_name: fn(&str) -> bool) -> Vec<Part<'_>> {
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
            && is_name(&template[after..close])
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
