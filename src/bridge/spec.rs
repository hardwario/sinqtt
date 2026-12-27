//! Value specs from the configuration, parsed once.
//!
//! A spec is a literal, a JSONPath (contains `$.` or starts with `$[`) or an expression
//! (starts with `=`). Parsing a JSONPath or an expression costs much more than
//! evaluating it, so the bridge parses every spec when it starts and only
//! evaluates them for each message.

use crate::error::ExpressionError;
use crate::expr::Expression;
use jsonpath_rust::parser::model::{JpQuery, Segment, Selector};
use jsonpath_rust::parser::parse_json_path;
use jsonpath_rust::query::js_path_process;
use serde_json::Value;
use std::borrow::Cow;
use tracing::{debug, warn};

/// Whether a spec that is not an expression is a JSONPath and not a literal.
pub(crate) fn is_jsonpath(spec: &str) -> bool {
    spec.contains("$.") || spec.starts_with("$[")
}

/// Parse a JSONPath. Unlike the standard (RFC 9535), but like mqtt2influxdb, names can
/// contain hyphens without quotes: `$.payload.co2-level` is `$.payload['co2-level']`.
///
/// # Errors
///
/// Returns the parser's message if the path is not valid.
pub(crate) fn parse_path(path: &str) -> Result<JpQuery, String> {
    parse_json_path(&quote_hyphenated_names(path)).map_err(|e| e.to_string())
}

fn quote_hyphenated_names(path: &str) -> Cow<'_, str> {
    if !path.contains('-') {
        return Cow::Borrowed(path);
    }
    let mut quoted = String::with_capacity(path.len() + 8);
    let mut rest = path;
    while let Some(c) = rest.chars().next() {
        if c == '[' {
            // Brackets hold quoted names, negative indices and filters.
            let end = bracket_end(rest);
            quoted.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        rest = &rest[c.len_utf8()..];
        if c != '.' {
            quoted.push(c);
            continue;
        }
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.contains('-') {
            // A descendant segment keeps its two dots: `..['a-b']`.
            if quoted.ends_with('.') {
                quoted.push('.');
            }
            quoted.push_str("['");
            quoted.push_str(name);
            quoted.push_str("']");
        } else {
            quoted.push('.');
            quoted.push_str(name);
        }
        rest = &rest[end..];
    }
    Cow::Owned(quoted)
}

/// Index just past the `]` that closes the bracket at the start of `text`, or its end.
fn bracket_end(text: &str) -> usize {
    let mut depth = 0usize;
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((index, c)) = chars.next() {
        match quote {
            Some(_) if c == '\\' => {
                chars.next(); // the escaped character
            }
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' => quote = Some(c),
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        return index + 1;
                    }
                }
                _ => {}
            },
        }
    }
    text.len()
}

/// A parsed value spec: a literal, a JSONPath or an expression.
#[derive(Debug, Clone)]
pub enum ValueSpec {
    /// An empty spec, which has no value.
    Empty,
    /// A literal string.
    Literal(String),
    /// A JSONPath; its value is the first value it selects.
    Path(CompiledPath),
    /// An arithmetic expression over JSONPath variables.
    Expression(CompiledExpression),
    /// An expression that could not be parsed, with the parse error.
    /// Configuration validation rejects these, so only specs built outside a
    /// validated configuration can be invalid.
    InvalidExpression(String),
}

impl ValueSpec {
    /// Parse a spec: an expression if it starts with `=`, a JSONPath if it
    /// contains `$.` or starts with `$[`, and a literal otherwise.
    #[must_use]
    pub fn parse(spec: &str) -> Self {
        if spec.is_empty() {
            Self::Empty
        } else if spec.starts_with('=') {
            match CompiledExpression::parse(spec) {
                Ok(expression) => Self::Expression(expression),
                Err(e) => Self::InvalidExpression(e.to_string()),
            }
        } else if is_jsonpath(spec) {
            Self::Path(CompiledPath::parse(spec))
        } else {
            Self::Literal(spec.to_string())
        }
    }

    /// The value of the spec for a message object (see
    /// [`ParsedMessage::as_value`](super::ParsedMessage::as_value)).
    #[must_use]
    pub fn evaluate(&self, object: &Value) -> Option<Value> {
        match self {
            Self::Empty => None,
            Self::Literal(literal) => Some(Value::String(literal.clone())),
            Self::Path(path) => path.first(object).cloned(),
            Self::Expression(expression) => expression.evaluate(object).map(Value::from),
            Self::InvalidExpression(e) => {
                warn!("{e}");
                None
            }
        }
    }
}

/// A parsed JSONPath.
#[derive(Debug, Clone)]
pub struct CompiledPath {
    source: String,
    query: PathQuery,
}

#[derive(Debug, Clone)]
enum PathQuery {
    /// A path of names and indices only, such as `$.payload.a[0]` or
    /// `$.topic[1]`, which selects at most one value. It is walked directly,
    /// which is much faster than the general query.
    Steps(Vec<Step>),
    /// Any other path (wildcards, slices, filters, descendants).
    Query(JpQuery),
    /// A path that could not be parsed; it selects nothing.
    Invalid(String),
}

#[derive(Debug, Clone)]
enum Step {
    Name(String),
    Index(i64),
}

impl Step {
    /// Select like jsonpath-rust (RFC 9535): a name selects a member of an
    /// object, an index an element of an array, counted from the end if it
    /// is negative. Anything else selects nothing.
    fn select<'a>(&self, value: &'a Value) -> Option<&'a Value> {
        match (self, value) {
            (Self::Name(name), Value::Object(members)) => members.get(name),
            (Self::Index(index), Value::Array(items)) => {
                let position = if *index >= 0 {
                    usize::try_from(*index).ok()?
                } else {
                    let back = usize::try_from(index.unsigned_abs()).ok()?;
                    items.len().checked_sub(back)?
                };
                items.get(position)
            }
            _ => None,
        }
    }
}

impl CompiledPath {
    /// Parse a JSONPath. A path that cannot be parsed selects nothing.
    #[must_use]
    pub fn parse(path: &str) -> Self {
        let query = match parse_path(path) {
            Ok(query) => simple_steps(&query).map_or(PathQuery::Query(query), PathQuery::Steps),
            Err(e) => PathQuery::Invalid(e),
        };
        Self {
            source: path.to_string(),
            query,
        }
    }

    /// The JSONPath as written in the configuration.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The first value the path selects in `value`.
    #[must_use]
    pub fn first<'a>(&self, value: &'a Value) -> Option<&'a Value> {
        match &self.query {
            PathQuery::Steps(steps) => steps
                .iter()
                .try_fold(value, |current, step| step.select(current)),
            PathQuery::Query(query) => match js_path_process(query, value) {
                Ok(results) => results.into_iter().next().map(|result| result.val),
                Err(e) => {
                    debug!("JSONPath {} failed: {e}", self.source);
                    None
                }
            },
            PathQuery::Invalid(e) => {
                debug!("JSONPath {} failed: {e}", self.source);
                None
            }
        }
    }
}

/// The steps of a path made only of single names and indices, or `None` for
/// any other path.
fn simple_steps(query: &JpQuery) -> Option<Vec<Step>> {
    query
        .segments
        .iter()
        .map(|segment| match segment {
            Segment::Selector(selector) => simple_step(selector),
            Segment::Selectors(selectors) => match selectors.as_slice() {
                [selector] => simple_step(selector),
                _ => None,
            },
            Segment::Descendant(_) => None,
        })
        .collect()
}

fn simple_step(selector: &Selector) -> Option<Step> {
    match selector {
        Selector::Name(name) => Some(Step::Name(name.clone())),
        Selector::Index(index) => Some(Step::Index(*index)),
        _ => None,
    }
}

/// A parsed expression with its JSONPath variables parsed too.
#[derive(Debug, Clone)]
pub struct CompiledExpression {
    expression: Expression,
    variables: Vec<CompiledPath>,
}

impl CompiledExpression {
    /// Parse an expression (with or without the leading `=`).
    ///
    /// # Errors
    ///
    /// Returns [`ExpressionError::Parse`] if the text is not a valid expression.
    pub fn parse(spec: &str) -> Result<Self, ExpressionError> {
        let expression = Expression::parse(spec)?;
        let variables = expression
            .variables()
            .iter()
            .map(|path| CompiledPath::parse(path))
            .collect();
        Ok(Self {
            expression,
            variables,
        })
    }

    /// Evaluate the expression for a message object. `None` (logged at debug
    /// level) if a variable is missing or not numeric, or if the result is
    /// not a finite number.
    #[must_use]
    pub fn evaluate(&self, object: &Value) -> Option<f64> {
        let resolve = |path: &str| {
            self.variables
                .iter()
                .find(|variable| variable.source() == path)
                .and_then(|variable| variable.first(object))
                .and_then(as_f64)
        };
        match self.expression.evaluate(resolve) {
            Ok(result) => Some(result),
            Err(e) => {
                debug!(
                    "Expression '{}' not evaluated: {e}",
                    self.expression.source()
                );
                None
            }
        }
    }
}

/// Numeric view of a JSON value: numbers, numeric strings and booleans.
pub(crate) fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonpath_rust::JsonPath;
    use serde_json::json;

    /// The value jsonpath-rust gives for a path, as the bridge used it before
    /// paths were parsed once: the first result.
    fn reference(path: &str, value: &Value) -> Option<Value> {
        value
            .query(path)
            .ok()
            .and_then(|results| results.into_iter().next().cloned())
    }

    #[test]
    fn simple_paths_select_like_jsonpath_rust() {
        let documents = [
            json!({
                "topic": ["node", "dev-1", "thermometer", "0:1", "temperature"],
                "payload": {
                    "temperature": 21.5,
                    "battery": {"voltage": 3.61},
                    "pm2.5": 12,
                    "with space": "x",
                    "list": [1, [2, 3], {"a": "b"}],
                    "empty": [],
                    "null": null,
                    "0": "zero"
                },
                "qos": 1
            }),
            json!({"topic": [], "payload": [10, 20, 30], "qos": 0}),
            json!({"topic": ["a"], "payload": "raw string", "qos": 0}),
            json!({"topic": ["a"], "payload": null, "qos": 2}),
            json!({"topic": ["a"], "payload": 42, "qos": 0}),
        ];
        let paths = [
            "$.payload",
            "$.payload.temperature",
            "$.payload.battery.voltage",
            "$.payload.battery.missing",
            "$.payload['pm2.5']",
            "$.payload[\"pm2.5\"]",
            "$.payload['with space']",
            "$.payload.list[0]",
            "$.payload.list[1][1]",
            "$.payload.list[2].a",
            "$.payload.list[-1]",
            "$.payload.list[-3]",
            "$.payload.list[-4]",
            "$.payload.list[3]",
            "$.payload.empty[0]",
            "$.payload.empty[-1]",
            "$.payload.null",
            "$.payload.null.x",
            "$.payload['0']",
            "$.payload[0]",
            "$.payload[-1]",
            "$.payload.temperature.x",
            "$.payload.temperature[0]",
            "$.topic[0]",
            "$.topic[1]",
            "$.topic[3]",
            "$.topic[4]",
            "$.topic[5]",
            "$.topic[-1]",
            "$.topic[-5]",
            "$.topic[-6]",
            "$.topic.length",
            "$.qos",
            "$.missing",
        ];

        for document in &documents {
            for path in paths {
                let compiled = CompiledPath::parse(path);
                assert!(
                    matches!(compiled.query, PathQuery::Steps(_)),
                    "{path} should be a simple path"
                );
                assert_eq!(
                    compiled.first(document).cloned(),
                    reference(path, document),
                    "{path} in {document}"
                );
            }
        }
    }

    #[test]
    fn other_paths_use_jsonpath_rust() {
        let document = json!({
            "payload": {"items": [{"v": 1}, {"v": 5}, {"v": 9}], "a": {"b": {"v": 7}}}
        });
        for path in [
            "$.payload.items[*].v",
            "$.payload.items[1:].v",
            "$.payload.items[?@.v > 4].v",
            "$..v",
            "$.payload.items[0,2].v",
        ] {
            let compiled = CompiledPath::parse(path);
            assert!(
                matches!(compiled.query, PathQuery::Query(_)),
                "{path} should use the general query"
            );
            assert_eq!(
                compiled.first(&document).cloned(),
                reference(path, &document),
                "{path}"
            );
        }
    }

    #[test]
    fn invalid_path_selects_nothing() {
        let compiled = CompiledPath::parse("$.payload[");
        assert!(matches!(compiled.query, PathQuery::Invalid(_)));
        assert_eq!(compiled.first(&json!({"payload": [1]})), None);
    }

    #[test]
    fn names_with_hyphens_need_no_quotes() {
        for (path, quoted) in [
            ("$.payload.co2-level", "$.payload['co2-level']"),
            ("$.a-b.c.d-e[-1].f-g", "$['a-b'].c['d-e'][-1]['f-g']"),
            ("$..co2-level", "$..['co2-level']"),
            ("$.payload['a-b'].c", "$.payload['a-b'].c"),
            ("$.a-b[?@.x == 'it\\'s-]']", "$['a-b'][?@.x == 'it\\'s-]']"),
            ("$.payload[-1]", "$.payload[-1]"),
            ("$.a-b[", "$['a-b']["),
        ] {
            assert_eq!(quote_hyphenated_names(path), quoted, "{path}");
        }

        let object = json!({"payload": {"co2-level": 410, "a": {"co2-level": 5}}});
        let first = |path| CompiledPath::parse(path).first(&object).cloned();
        assert_eq!(first("$.payload.co2-level"), Some(json!(410)));
        assert_eq!(first("$.payload.a.co2-level"), Some(json!(5)));
        assert!(first("$..co2-level").is_some());
    }

    #[test]
    fn value_spec_kinds() {
        let object = json!({"topic": ["t", "x"], "payload": {"c": 20}});
        assert_eq!(ValueSpec::parse("").evaluate(&object), None);
        assert_eq!(
            ValueSpec::parse("literal").evaluate(&object),
            Some(json!("literal"))
        );
        assert_eq!(
            ValueSpec::parse("$.topic[1]").evaluate(&object),
            Some(json!("x"))
        );
        assert_eq!(
            ValueSpec::parse("$['topic'][1]").evaluate(&object),
            Some(json!("x"))
        );
        assert_eq!(ValueSpec::parse("$5").evaluate(&object), Some(json!("$5")));
        assert_eq!(
            ValueSpec::parse("= 32 + $.payload.c * 9 / 5").evaluate(&object),
            Some(json!(68.0))
        );
        assert_eq!(ValueSpec::parse("= $.payload.c +").evaluate(&object), None);
    }

    #[test]
    fn expression_with_repeated_and_missing_variables() {
        let object = json!({"payload": {"x": 3, "y": "4"}});
        let spec = ValueSpec::parse("= sqrt($.payload.x ^ 2 + $.payload.y ^ 2) + $.payload.x");
        assert_eq!(spec.evaluate(&object), Some(json!(8.0)));
        assert_eq!(
            ValueSpec::parse("= $.payload.z * 2").evaluate(&object),
            None
        );
    }
}
