//! RFC 6570 expansion for resource templates, limited to scalar arguments.

use serde_json::{Map, Value};

use crate::{http::percent_encode, template::scalar_text};

pub(super) struct UriTemplate<'a> {
    parts: Vec<Part<'a>>,
}

enum Part<'a> {
    Literal(&'a str),
    Expression {
        operator: &'static Operator,
        names: Vec<&'a str>,
    },
}

/// One row of the table in RFC 6570, appendix A.
struct Operator {
    symbol: &'static str,
    first: &'static str,
    separator: &'static str,
    named: bool,
    if_empty: &'static str,
    reserved: bool,
}

#[rustfmt::skip]
const OPERATORS: &[Operator] = &[
    Operator { symbol: "+", first: "",  separator: ",", named: false, if_empty: "",  reserved: true },
    Operator { symbol: "#", first: "#", separator: ",", named: false, if_empty: "",  reserved: true },
    Operator { symbol: ".", first: ".", separator: ".", named: false, if_empty: "",  reserved: false },
    Operator { symbol: "/", first: "/", separator: "/", named: false, if_empty: "",  reserved: false },
    Operator { symbol: ";", first: ";", separator: ";", named: true,  if_empty: "",  reserved: false },
    Operator { symbol: "?", first: "?", separator: "&", named: true,  if_empty: "=", reserved: false },
    Operator { symbol: "&", first: "&", separator: "&", named: true,  if_empty: "=", reserved: false },
    // Simple expansion has no symbol, so it matches everything left over.
    Operator { symbol: "",  first: "",  separator: ",", named: false, if_empty: "",  reserved: false },
];

impl<'a> UriTemplate<'a> {
    /// `None` when the template is malformed or needs an unsupported modifier.
    pub(super) fn parse(template: &'a str) -> Option<Self> {
        let mut parts = Vec::new();
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            let end = start + rest[start..].find('}')?;
            parts.push(Part::Literal(&rest[..start]));
            let expression = &rest[start + 1..end];
            let operator = OPERATORS
                .iter()
                .find(|operator| expression.starts_with(operator.symbol))?;
            let names = expression[operator.symbol.len()..]
                .split(',')
                // `*` changes only lists and maps, which are not accepted.
                .map(|name| name.strip_suffix('*').unwrap_or(name))
                .map(|name| is_variable_name(name).then_some(name))
                .collect::<Option<Vec<_>>>()?;
            parts.push(Part::Expression { operator, names });
            rest = &rest[end + 1..];
        }
        if rest.contains('}') {
            return None;
        }
        parts.push(Part::Literal(rest));
        Some(Self { parts })
    }

    /// Every variable, with whether the URI is incomplete without it.
    pub(super) fn variables(&self) -> Vec<(&'a str, bool)> {
        let mut variables: Vec<(&str, bool)> = Vec::new();
        for part in &self.parts {
            let Part::Expression { operator, names } = part else {
                continue;
            };
            for name in names {
                let required = !operator.named;
                match variables.iter_mut().find(|(known, _)| known == name) {
                    Some((_, known)) => *known |= required,
                    None => variables.push((name, required)),
                }
            }
        }
        variables
    }

    pub(super) fn expand(&self, args: &Map<String, Value>) -> Result<String, String> {
        for (name, required) in self.variables() {
            match args.get(name) {
                None if required => return Err(format!("missing parameters: {name}")),
                Some(value) if scalar_text(value).is_none() => {
                    return Err(format!("parameter '{name}' must be scalar"));
                }
                _ => {}
            }
        }
        let mut uri = String::new();
        for part in &self.parts {
            let (operator, names) = match part {
                Part::Literal(text) => {
                    uri.push_str(text);
                    continue;
                }
                Part::Expression { operator, names } => (operator, names),
            };
            let mut prefix = operator.first;
            for name in names {
                let Some(value) = args.get(*name).and_then(scalar_text) else {
                    continue;
                };
                uri.push_str(prefix);
                prefix = operator.separator;
                if operator.named {
                    uri.push_str(name);
                    uri.push_str(if value.is_empty() {
                        operator.if_empty
                    } else {
                        "="
                    });
                }
                if operator.reserved {
                    uri.push_str(&encode_keeping_reserved(&value));
                } else {
                    uri.push_str(&percent_encode(&value));
                }
            }
        }
        Ok(uri)
    }
}

fn is_variable_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'%'))
}

fn encode_keeping_reserved(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ":/?#[]@!$&'()*+,;=".contains(ch) {
                ch.to_string()
            } else {
                percent_encode(ch.encode_utf8(&mut [0; 4]))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn expand(template: &str) -> Result<String, String> {
        let args = json!({
            "var": "value", "hello": "Hello World!", "path": "/foo/bar", "empty": "",
            "x": 1024, "y": 768, "list": ["a"]
        });
        UriTemplate::parse(template)
            .unwrap()
            .expand(args.as_object().unwrap())
    }

    /// Scalar rows of the examples in RFC 6570, section 3.2.
    #[test]
    fn expands_the_rfc_examples() {
        for (template, expected) in [
            ("{var}", "value"),
            ("{hello}", "Hello%20World%21"),
            ("{path}/here", "%2Ffoo%2Fbar/here"),
            ("{+path}/here", "/foo/bar/here"),
            ("{+hello}", "Hello%20World!"),
            ("X{#path}", "X#/foo/bar"),
            ("map?{x,y}", "map?1024,768"),
            ("X{.x,y}", "X.1024.768"),
            ("{/var,x}/here", "/value/1024/here"),
            ("{;x,y,empty}", ";x=1024;y=768;empty"),
            ("{?x,y,empty}", "?x=1024&y=768&empty="),
            ("?fixed=yes{&x}", "?fixed=yes&x=1024"),
            ("{?undefined,y}", "?y=768"),
            ("O{?undefined}X", "OX"),
        ] {
            assert_eq!(expand(template).unwrap(), expected, "{template}");
        }
    }

    #[test]
    fn reports_missing_and_non_scalar_arguments() {
        assert!(expand("a/{nope}").unwrap_err().contains("nope"));
        assert!(expand("a/{list}").unwrap_err().contains("scalar"));
        assert_eq!(
            UriTemplate::parse("{a}{?b,a}").unwrap().variables(),
            [("a", true), ("b", false)]
        );
    }

    #[test]
    fn refuses_templates_it_cannot_expand_exactly() {
        for template in ["{var:3}", "{", "a}b", "{}", "{=x}", "{a b}", "{a,}"] {
            assert!(UriTemplate::parse(template).is_none(), "{template}");
        }
    }
}
