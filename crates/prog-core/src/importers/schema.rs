//! Bounded copies of declared JSON Schemas, with local references followed.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::Warnings;

/// Nodes kept from one declared schema.
const MAX_SCHEMA_NODES: usize = 512;
/// Nodes copied through references over one whole import. A large document
/// repeats the same few schemas in every operation.
const MAX_REFERENCED_NODES: usize = 50_000;
/// Keywords that describe a schema without constraining it.
const ANNOTATIONS: &[&str] = &[
    "default",
    "deprecated",
    "description",
    "example",
    "examples",
    "readOnly",
    "summary",
    "title",
    "writeOnly",
];

pub(super) struct SchemaCopier<'a> {
    document: &'a Value,
    max_depth: usize,
    nodes: usize,
    referenced_nodes: usize,
    /// References being copied right now, outermost first.
    open: Vec<&'a str>,
}

impl<'a> SchemaCopier<'a> {
    pub(super) fn new(document: &'a Value, max_depth: usize) -> Self {
        Self {
            document,
            max_depth,
            nodes: 0,
            referenced_nodes: 0,
            open: Vec::new(),
        }
    }

    pub(super) fn copy(&mut self, schema: &'a Value, warnings: &mut Warnings) -> Value {
        self.nodes = 0;
        self.copy_at(schema, 0, warnings)
    }

    fn copy_at(&mut self, value: &'a Value, depth: usize, warnings: &mut Warnings) -> Value {
        self.nodes += 1;
        if !self.open.is_empty() {
            self.referenced_nodes += 1;
        }
        if depth > self.max_depth || self.nodes > MAX_SCHEMA_NODES {
            warnings.push(format!(
                "some declared schemas were cut at {} levels or {MAX_SCHEMA_NODES} values; the cut parts are marked x-prog-truncated_schema",
                self.max_depth
            ));
            return json!({"x-prog-truncated_schema": true});
        }
        match value {
            Value::Object(map) => match map.get("$ref").and_then(Value::as_str) {
                Some(reference) => self.copy_reference(reference, map, depth, warnings),
                None => Value::Object(
                    map.iter()
                        .map(|(key, child)| (key.clone(), self.copy_at(child, depth + 1, warnings)))
                        .collect(),
                ),
            },
            Value::Array(values) => Value::Array(
                values
                    .iter()
                    .map(|child| self.copy_at(child, depth + 1, warnings))
                    .collect(),
            ),
            scalar => scalar.clone(),
        }
    }

    fn copy_reference(
        &mut self,
        reference: &'a str,
        map: &'a Map<String, Value>,
        depth: usize,
        warnings: &mut Warnings,
    ) -> Value {
        let keep = |status: &str| json!({"$ref": reference, "x-prog-ref_status": status});
        if self.open.contains(&reference) {
            return keep("recursive");
        }
        if self.referenced_nodes > MAX_REFERENCED_NODES {
            warnings.push(
                "the document is large, so later schema references were cut short: they are kept without their content"
                    .to_string(),
            );
            return keep("preserved_not_dereferenced");
        }
        let target = match lookup(self.document, reference) {
            Ok(target) => target,
            Err(reason) => {
                warnings.push(format!("schema {reason}; kept without dereferencing"));
                return keep("preserved_not_dereferenced");
            }
        };
        self.open.push(reference);
        // A reference is not a level of nesting.
        let copied = self.copy_at(target, depth, warnings);
        self.open.pop();
        let siblings = map
            .iter()
            .filter(|(key, _)| *key != "$ref")
            .map(|(key, child)| (key.clone(), self.copy_at(child, depth + 1, warnings)))
            .collect::<Map<_, _>>();
        let only_annotates = siblings
            .keys()
            .all(|key| ANNOTATIONS.contains(&key.as_str()));
        match copied {
            copied if siblings.is_empty() => copied,
            Value::Object(mut copied) if only_annotates => {
                copied.extend(siblings);
                Value::Object(copied)
            }
            copied => {
                let mut combined = siblings;
                combined.insert("allOf".to_string(), json!([copied]));
                Value::Object(combined)
            }
        }
    }
}

/// Follow a chain of `$ref` objects to the value it ends at.
pub(super) fn resolve<'a>(document: &'a Value, mut value: &'a Value) -> Result<&'a Value, String> {
    let mut followed = BTreeSet::new();
    while let Some(reference) = value.get("$ref").and_then(Value::as_str) {
        if !followed.insert(reference) {
            return Err(format!("$ref '{reference}' refers to itself"));
        }
        value = lookup(document, reference)?;
    }
    Ok(value)
}

fn lookup<'a>(document: &'a Value, reference: &str) -> Result<&'a Value, String> {
    let Some(fragment) = reference.strip_prefix('#') else {
        return Err(format!(
            "$ref '{reference}' points outside this document; bundle the document into one file to import it"
        ));
    };
    percent_decode(fragment)
        .and_then(|pointer| document.pointer(&pointer))
        .ok_or_else(|| format!("$ref '{reference}' was not found in this document"))
}

/// The text behind percent-encoding, or `None` when it is malformed or not
/// UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let digits = text.get(index + 1..index + 3)?;
            if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                return None;
            }
            decoded.push(u8::from_str_radix(digits, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Whether an instance of `kind` can satisfy the schema.
pub(super) fn allows(schema: &Value, kind: &str) -> bool {
    match schema.get("type") {
        Some(Value::String(declared)) => return declared == kind,
        Some(Value::Array(declared)) => {
            return declared.iter().any(|declared| declared == kind);
        }
        _ => {}
    }
    let implied = match kind {
        "array" => schema.get("items").is_some(),
        "object" => schema.get("properties").is_some(),
        _ => false,
    };
    implied
        || ["oneOf", "anyOf", "allOf"].iter().any(|combinator| {
            schema
                .get(*combinator)
                .and_then(Value::as_array)
                .is_some_and(|options| options.iter().any(|option| allows(option, kind)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(document: &Value, schema: &Value) -> Value {
        let mut warnings = Warnings::default();
        SchemaCopier::new(document, 10).copy(schema, &mut warnings)
    }

    #[test]
    fn a_reference_keeps_what_is_written_next_to_it() {
        let document = json!({
            "defs": {"a b": {"type": "string", "description": "target"}},
            "described": {"$ref": "#/defs/a%20b", "description": "here"},
            "narrowed": {"$ref": "#/defs/a%20b", "maxLength": 3}
        });
        assert_eq!(
            copy(&document, &document["described"]),
            json!({"type": "string", "description": "here"})
        );
        assert_eq!(
            copy(&document, &document["narrowed"]),
            json!({"maxLength": 3, "allOf": [{"type": "string", "description": "target"}]})
        );
    }

    /// The same reference twice is repetition, not recursion.
    #[test]
    fn siblings_may_share_a_reference() {
        let document = json!({
            "id": {"type": "integer"},
            "pair": {"properties": {"a": {"$ref": "#/id"}, "b": {"$ref": "#/id"}}}
        });
        let copied = copy(&document, &document["pair"]);
        assert_eq!(copied["properties"]["a"], json!({"type": "integer"}));
        assert_eq!(copied["properties"]["b"], json!({"type": "integer"}));
    }

    #[test]
    fn a_property_named_ref_is_an_ordinary_property() {
        let document = json!({"properties": {"$ref": {"type": "string"}}});
        assert_eq!(copy(&document, &document), document);
    }

    #[test]
    fn malformed_escapes_are_not_found() {
        let document = json!({"a": {}});
        for reference in ["#/%", "#/%zz", "#/%ff", "#/%+1", "#a"] {
            assert!(lookup(&document, reference).is_err(), "{reference}");
        }
        assert!(lookup(&document, "#").is_ok());
    }
}
