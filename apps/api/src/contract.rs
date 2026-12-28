//! The published API contract (`docs/api/openapi.yaml`) as a test oracle,
//! for G0's criterion 7 (06 §4): a response is checked against the
//! operation the request matched.
//!
//! - The operation and its status code must be documented.
//! - The body must match the documented schema (the subset of JSON Schema the
//!   document uses; a keyword or pattern this checker doesn't know fails the
//!   check, so nothing is silently skipped).
//! - A refusal's `code` must be one the documented response names, in
//!   backticks in its description.
//! - A header documented with `required: true` must be present.

use std::{collections::BTreeMap, sync::OnceLock};

use serde_json::{Map, Value};
use yaml_rust2::{Yaml, YamlLoader};

/// One documented operation.
#[derive(Debug)]
struct Operation {
    method: String,
    template: String,
    responses: BTreeMap<String, Value>,
}

impl Operation {
    fn matches(&self, method: &str, path: &str) -> bool {
        if !self.method.eq_ignore_ascii_case(method) {
            return false;
        }
        let (expected, actual): (Vec<&str>, Vec<&str>) = (
            self.template.split('/').collect(),
            path.split('/').collect(),
        );
        expected.len() == actual.len()
            && expected
                .iter()
                .zip(&actual)
                .all(|(e, a)| (e.starts_with('{') && e.ends_with('}') && !a.is_empty()) || e == a)
    }
}

/// The document, parsed once.
#[derive(Debug)]
pub struct Contract {
    operations: Vec<Operation>,
    document: Value,
}

/// A checked response: the operation and status it was checked against.
pub type Covered = (String, String, u16);

/// The contract as compiled into these tests.
pub fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| Contract::parse(include_str!("../../../docs/api/openapi.yaml")))
}

impl Contract {
    pub fn parse(text: &str) -> Contract {
        let yaml = YamlLoader::load_from_str(text).expect("openapi.yaml parses");
        let document = to_json(&yaml[0]);
        let mut operations = Vec::new();
        for (template, item) in document["paths"].as_object().expect("paths") {
            for (method, operation) in item.as_object().expect("path item") {
                let responses = operation["responses"]
                    .as_object()
                    .unwrap_or_else(|| panic!("{method} {template} has responses"))
                    .iter()
                    .map(|(status, response)| (status.clone(), response.clone()))
                    .collect();
                operations.push(Operation {
                    method: method.clone(),
                    template: template.clone(),
                    responses,
                });
            }
        }
        Contract {
            operations,
            document,
        }
    }

    /// Every documented operation, as (`get`, `/v1/tills`).
    pub fn operations(&self) -> impl Iterator<Item = (&str, &str)> {
        self.operations
            .iter()
            .map(|op| (op.method.as_str(), op.template.as_str()))
    }

    /// Whether a request for `path` matches a documented operation.
    pub fn documents(&self, method: &str, path: &str) -> bool {
        self.operations.iter().any(|op| op.matches(method, path))
    }

    /// The documented statuses of one operation.
    pub fn statuses(&self, method: &str, template: &str) -> Vec<u16> {
        self.operations
            .iter()
            .find(|op| op.method == method && op.template == template)
            .map(|op| op.responses.keys().filter_map(|s| s.parse().ok()).collect())
            .unwrap_or_default()
    }

    /// Checks one response; `uri` may carry a query string.
    pub fn check(
        &self,
        method: &str,
        uri: &str,
        status: u16,
        headers: &axum::http::HeaderMap,
        body: &[u8],
    ) -> Result<Covered, String> {
        let path = uri.split('?').next().unwrap_or(uri);
        let operation = self
            .operations
            .iter()
            .find(|op| op.matches(method, path))
            .ok_or_else(|| format!("{method} {path} is not a documented operation"))?;
        let at = format!("{method} {} → {status}", operation.template);
        let response = operation
            .responses
            .get(&status.to_string())
            .ok_or_else(|| format!("{at}: status {status} is not documented"))?;
        let response = self.resolve(response);
        let mut errors = Vec::new();
        self.check_headers(response, headers, &mut errors);
        self.check_body(response, status, headers, body, &mut errors);
        if errors.is_empty() {
            Ok((operation.method.clone(), operation.template.clone(), status))
        } else {
            Err(format!(
                "{at}: {}\nbody: {}",
                errors.join("; "),
                String::from_utf8_lossy(body)
            ))
        }
    }

    fn check_headers(
        &self,
        response: &Value,
        headers: &axum::http::HeaderMap,
        errors: &mut Vec<String>,
    ) {
        if let Some(documented) = response["headers"].as_object() {
            for (name, header) in documented {
                if header["required"] == Value::Bool(true) && !headers.contains_key(name.as_str()) {
                    errors.push(format!("required header {name} is missing"));
                }
            }
        }
    }

    fn check_body(
        &self,
        response: &Value,
        status: u16,
        headers: &axum::http::HeaderMap,
        body: &[u8],
        errors: &mut Vec<String>,
    ) {
        let Some(content) = response["content"].as_object() else {
            if !body.is_empty() {
                errors.push("a body, where none is documented".to_owned());
            }
            return;
        };
        let media = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or_default()
            .trim()
            .to_owned();
        let Some(documented) = content.get(&media) else {
            errors.push(format!("content type {media:?} is not documented"));
            return;
        };
        let schema = &documented["schema"];
        if media != "application/json" {
            let text = Value::String(String::from_utf8_lossy(body).into_owned());
            self.validate(schema, &text, "$", errors);
            return;
        }
        let value: Value = match serde_json::from_slice(body) {
            Ok(value) => value,
            Err(_) => {
                errors.push("the body is not JSON".to_owned());
                return;
            }
        };
        self.validate(schema, &value, "$", errors);
        // A till's `code` is data; only a refusal's names a refusal.
        if status >= 400
            && let Some(code) = value.get("code").and_then(Value::as_str)
        {
            let codes = backticked(response["description"].as_str().unwrap_or_default());
            if !codes.iter().any(|c| c == code) {
                errors.push(format!(
                    "refusal code {code:?} is not named in the documented response (names {codes:?})"
                ));
            }
        }
    }

    /// Follows a local `$ref`, if any.
    fn resolve<'a>(&'a self, value: &'a Value) -> &'a Value {
        let Some(reference) = value.get("$ref").and_then(Value::as_str) else {
            return value;
        };
        let pointer = reference
            .strip_prefix('#')
            .unwrap_or_else(|| panic!("only local references: {reference}"));
        self.document
            .pointer(pointer)
            .unwrap_or_else(|| panic!("{reference} does not exist"))
    }

    /// Appends what's wrong with `value` against `schema`.
    fn validate(&self, schema: &Value, value: &Value, at: &str, errors: &mut Vec<String>) {
        let schema = self.resolve(schema);
        let Some(keywords) = schema.as_object() else {
            errors.push(format!("{at}: the schema is not an object"));
            return;
        };
        for (keyword, rule) in keywords {
            match keyword.as_str() {
                "description" | "example" | "examples" | "title" | "default" | "readOnly"
                | "writeOnly" => {}
                "type" => self.check_type(rule, value, at, errors),
                "enum" => {
                    if !rule
                        .as_array()
                        .is_some_and(|options| options.contains(value))
                    {
                        errors.push(format!("{at}: {value} is not in enum {rule}"));
                    }
                }
                "const" => {
                    if rule != value {
                        errors.push(format!("{at}: {value} is not the const {rule}"));
                    }
                }
                "format" => check_format(rule.as_str().unwrap_or_default(), value, at, errors),
                "pattern" => {
                    if let Some(text) = value.as_str() {
                        match matches_pattern(rule.as_str().unwrap_or_default(), text) {
                            Some(true) => {}
                            Some(false) => {
                                errors.push(format!("{at}: {text:?} doesn't match pattern {rule}"))
                            }
                            None => errors.push(format!("{at}: unsupported pattern {rule}")),
                        }
                    }
                }
                "minLength" | "maxLength" => {
                    if let (Some(text), Some(bound)) = (value.as_str(), rule.as_u64()) {
                        let length = text.chars().count() as u64;
                        let ok = if keyword == "minLength" {
                            length >= bound
                        } else {
                            length <= bound
                        };
                        if !ok {
                            errors.push(format!("{at}: length {length} breaks {keyword} {bound}"));
                        }
                    }
                }
                "minimum" | "maximum" => {
                    if let (Some(number), Some(bound)) = (value.as_f64(), rule.as_f64()) {
                        let ok = if keyword == "minimum" {
                            number >= bound
                        } else {
                            number <= bound
                        };
                        if !ok {
                            errors.push(format!("{at}: {number} breaks {keyword} {bound}"));
                        }
                    }
                }
                "required" => {
                    if let Some(object) = value.as_object() {
                        for name in rule
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                        {
                            if !object.contains_key(name) {
                                errors.push(format!("{at}: required property {name} is missing"));
                            }
                        }
                    }
                }
                "properties" => {
                    if let (Some(object), Some(properties)) = (value.as_object(), rule.as_object())
                    {
                        for (name, property) in properties {
                            if let Some(field) = object.get(name) {
                                self.validate(property, field, &format!("{at}.{name}"), errors);
                            }
                        }
                    }
                }
                "additionalProperties" => {
                    if let Some(object) = value.as_object() {
                        let known = keywords.get("properties").and_then(Value::as_object);
                        for (name, field) in object {
                            if known.is_some_and(|k| k.contains_key(name)) {
                                continue;
                            }
                            match rule {
                                Value::Bool(true) => {}
                                Value::Bool(false) => {
                                    errors.push(format!("{at}: additional property {name}"))
                                }
                                schema => {
                                    self.validate(schema, field, &format!("{at}.{name}"), errors)
                                }
                            }
                        }
                    }
                }
                "items" => {
                    if let Some(items) = value.as_array() {
                        for (i, item) in items.iter().enumerate() {
                            self.validate(rule, item, &format!("{at}[{i}]"), errors);
                        }
                    }
                }
                "minItems" | "maxItems" => {
                    if let (Some(items), Some(bound)) = (value.as_array(), rule.as_u64()) {
                        let length = items.len() as u64;
                        let ok = if keyword == "minItems" {
                            length >= bound
                        } else {
                            length <= bound
                        };
                        if !ok {
                            errors.push(format!("{at}: {length} items breaks {keyword} {bound}"));
                        }
                    }
                }
                "allOf" => {
                    for part in rule.as_array().into_iter().flatten() {
                        self.validate(part, value, at, errors);
                    }
                }
                "oneOf" | "anyOf" => {
                    let passing = rule
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|part| {
                            let mut part_errors = Vec::new();
                            self.validate(part, value, at, &mut part_errors);
                            part_errors.is_empty()
                        })
                        .count();
                    if keyword == "oneOf" && passing != 1 {
                        errors.push(format!("{at}: matches {passing} of oneOf, not exactly 1"));
                    } else if passing == 0 {
                        errors.push(format!("{at}: matches 0 of anyOf"));
                    }
                }
                other => errors.push(format!("{at}: unsupported keyword {other}")),
            }
        }
    }

    fn check_type(&self, rule: &Value, value: &Value, at: &str, errors: &mut Vec<String>) {
        let allowed: Vec<&str> = match rule {
            Value::String(one) => vec![one.as_str()],
            Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        let ok = allowed.iter().any(|kind| match *kind {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "object" => value.is_object(),
            "array" => value.is_array(),
            "null" => value.is_null(),
            _ => false,
        });
        if !ok {
            errors.push(format!("{at}: {value} is not of type {rule}"));
        }
    }
}

fn check_format(format: &str, value: &Value, at: &str, errors: &mut Vec<String>) {
    let Some(text) = value.as_str() else {
        return;
    };
    let ok = match format {
        "uuid" => uuid::Uuid::parse_str(text).is_ok(),
        "date-time" => is_rfc3339(text),
        "date" => text.len() == 10 && is_rfc3339(&format!("{text}T00:00:00Z")),
        // Number widths and descriptive formats constrain nothing here.
        "int64" | "int32" | "uri" => true,
        other => {
            errors.push(format!("{at}: unsupported format {other}"));
            return;
        }
    };
    if !ok {
        errors.push(format!("{at}: {text:?} is not a {format}"));
    }
}

/// `2026-12-19T09:21:42.050916Z` or with an offset such as `+02:00`.
fn is_rfc3339(text: &str) -> bool {
    let b = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        b.get(range.clone())
            .is_some_and(|d| d.len() == range.len() && d.iter().all(u8::is_ascii_digit))
    };
    if !(digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10)
        && matches!(b.get(10), Some(b'T' | b't'))
        && digits(11..13)
        && b.get(13) == Some(&b':')
        && digits(14..16)
        && b.get(16) == Some(&b':')
        && digits(17..19))
    {
        return false;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let end = fraction
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(fraction.len());
        if end == 0 {
            return false;
        }
        rest = &fraction[end..];
    }
    match rest.as_bytes() {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => [h1, h2, m1, m2].iter().all(|d| d.is_ascii_digit()),
        _ => false,
    }
}

/// The one pattern form the document uses: `^[class]{n}$` or `^[class]{m,n}$`.
/// `None` for anything else.
fn matches_pattern(pattern: &str, text: &str) -> Option<bool> {
    let inner = pattern.strip_prefix("^[")?.strip_suffix('$')?;
    let (class, count) = inner.split_once("]{")?;
    let count = count.strip_suffix('}')?;
    let (min, max): (usize, usize) = match count.split_once(',') {
        Some((min, max)) => (min.parse().ok()?, max.parse().ok()?),
        None => {
            let n = count.parse().ok()?;
            (n, n)
        }
    };
    let class: Vec<char> = class.chars().collect();
    let mut allowed: Vec<(char, char)> = Vec::new();
    let mut i = 0;
    while i < class.len() {
        if i + 2 < class.len() && class[i + 1] == '-' {
            allowed.push((class[i], class[i + 2]));
            i += 3;
        } else {
            allowed.push((class[i], class[i]));
            i += 1;
        }
    }
    let length = text.chars().count();
    Some(
        (min..=max).contains(&length)
            && text
                .chars()
                .all(|c| allowed.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))),
    )
}

/// The router layer every test router gets (`crate::app`): checks each
/// response to a documented operation, and panics, failing the test, if it
/// doesn't conform. A path that isn't documented is left to
/// `every_route_is_documented_in_the_openapi_document`.
pub async fn layer(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    if !contract().documents(&method, &path) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("a readable response body");
    conforms(
        &method,
        &path,
        parts.status.as_u16(),
        &parts.headers,
        &bytes,
    );
    axum::response::Response::from_parts(parts, axum::body::Body::from(bytes))
}

/// Panics unless the response conforms to the contract; for the suites
/// that send requests through the router.
pub fn conforms(
    method: &str,
    uri: &str,
    status: u16,
    headers: &axum::http::HeaderMap,
    body: &[u8],
) -> Covered {
    contract()
        .check(method, uri, status, headers, body)
        .unwrap_or_else(|problem| panic!("contract: {problem}"))
}

/// The identifiers in backticks in a description: `code_one`, `code_two`.
fn backticked(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter(|t| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        .map(str::to_owned)
        .collect()
}

fn to_json(yaml: &Yaml) -> Value {
    match yaml {
        Yaml::Hash(hash) => {
            let mut map = Map::new();
            for (key, value) in hash {
                let key = match key {
                    Yaml::String(s) => s.clone(),
                    Yaml::Integer(i) => i.to_string(),
                    Yaml::Boolean(b) => b.to_string(),
                    other => panic!("unsupported key {other:?}"),
                };
                map.insert(key, to_json(value));
            }
            Value::Object(map)
        }
        Yaml::Array(items) => Value::Array(items.iter().map(to_json).collect()),
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Integer(i) => Value::from(*i),
        Yaml::Real(r) => Value::from(r.parse::<f64>().expect("a number")),
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Null => Value::Null,
        other => panic!("unsupported YAML {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};
    use serde_json::json;

    use super::*;

    const DOC: &str = r##"
openapi: 3.1.0
paths:
  /v1/things/{id}:
    get:
      responses:
        "200":
          description: A thing.
          content: { application/json: { schema: { $ref: "#/components/schemas/Thing" } } }
        "404":
          description: "`thing_not_found`."
          content: { application/json: { schema: { $ref: "#/components/schemas/Error" } } }
        "429": { $ref: "#/components/responses/Limited" }
    delete:
      responses:
        "204":
          description: Gone.
  /health:
    get:
      responses:
        "200":
          description: ok
          content:
            text/plain:
              schema: { type: string, const: ok }
components:
  responses:
    Limited:
      description: "`rate_limited`."
      headers:
        Retry-After:
          required: true
          schema: { type: integer }
      content: { application/json: { schema: { $ref: "#/components/schemas/Error" } } }
  schemas:
    Error:
      type: object
      required: [code, message]
      properties:
        code: { type: string }
        message: { type: string }
    Thing:
      type: object
      additionalProperties: false
      required: [id, state, count, code, seen_at, tags, kind, either, detail]
      properties:
        id: { type: string, format: uuid }
        state: { type: string, enum: [open, closed] }
        count: { type: integer, minimum: 0, maximum: 10 }
        code: { type: string, pattern: "^[A-Za-z0-9]{1,8}$", minLength: 1, maxLength: 8 }
        seen_at: { type: string, format: date-time }
        tags: { type: array, minItems: 1, maxItems: 2, items: { type: string } }
        kind: { type: [string, "null"], enum: [big, small, null] }
        either: { type: [string, "null"] }
        detail:
          anyOf:
            - { type: object, required: [n], properties: { n: { type: integer } } }
            - { type: "null" }
        extra:
          oneOf:
            - { type: object, required: [a], properties: { a: { type: integer } } }
            - { type: object, required: [b], properties: { b: { type: integer } } }
        any:
          anyOf:
            - { type: object, required: [a] }
            - { type: object, required: [a, b] }
        both:
          allOf:
            - { type: object, required: [a] }
            - { type: object, required: [b] }
"##;

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers
    }

    fn thing() -> Value {
        json!({
            "id": "0193f3a4-7b2c-7d4e-8f00-1234567890ab",
            "state": "open",
            "count": 3,
            "code": "T01",
            "seen_at": "2026-12-19T09:21:42.050916Z",
            "tags": ["a"],
            "kind": null,
            "either": null,
            "detail": null,
        })
    }

    fn check(body: &Value) -> Result<Covered, String> {
        let contract = Contract::parse(DOC);
        contract.check(
            "GET",
            "/v1/things/0193f3a4-7b2c-7d4e-8f00-1234567890ab?x=1",
            200,
            &json_headers(),
            body.to_string().as_bytes(),
        )
    }

    fn fails(change: impl FnOnce(&mut Value), expected: &str) {
        let mut body = thing();
        change(&mut body);
        let err = check(&body).expect_err(expected);
        assert!(err.contains(expected), "expected {expected:?} in {err}");
    }

    #[test]
    fn a_matching_response_is_covered_under_its_template() {
        assert_eq!(
            check(&thing()),
            Ok(("get".to_owned(), "/v1/things/{id}".to_owned(), 200))
        );
        let mut both = thing();
        both["extra"] = json!({ "a": 1 });
        both["both"] = json!({ "a": 1, "b": 2 });
        both["either"] = json!("text");
        both["any"] = json!({ "a": 1, "b": 2 });
        both["kind"] = json!("big");
        both["detail"] = json!({ "n": 1 });
        assert!(check(&both).is_ok(), "{:?}", check(&both));
    }

    #[test]
    fn an_undocumented_operation_or_status_fails() {
        let contract = Contract::parse(DOC);
        let err = contract
            .check("POST", "/v1/things/x", 200, &json_headers(), b"{}")
            .unwrap_err();
        assert!(err.contains("not a documented operation"), "{err}");
        let err = contract
            .check("GET", "/v1/things/x", 500, &json_headers(), b"{}")
            .unwrap_err();
        assert!(err.contains("status 500 is not documented"), "{err}");
        let err = contract
            .check("GET", "/v1/things", 200, &json_headers(), b"{}")
            .unwrap_err();
        assert!(err.contains("not a documented operation"), "{err}");
    }

    #[test]
    fn each_schema_keyword_is_enforced() {
        fails(|b| b["id"] = json!("not-a-uuid"), "uuid");
        fails(|b| b["state"] = json!("lost"), "enum");
        fails(|b| b["count"] = json!(11), "maximum");
        fails(|b| b["count"] = json!(-1), "minimum");
        fails(|b| b["count"] = json!(1.5), "integer");
        fails(|b| b["code"] = json!("T-1"), "pattern");
        fails(|b| b["code"] = json!(""), "minLength");
        fails(|b| b["seen_at"] = json!("19 Dec 2026"), "date-time");
        fails(|b| b["tags"] = json!([]), "minItems");
        fails(|b| b["tags"] = json!(["a", "b", "c"]), "maxItems");
        fails(|b| b["tags"] = json!([1]), "string");
        fails(|b| b["either"] = json!(1), "type");
        fails(|b| b["kind"] = json!("medium"), "enum");
        fails(|b| b["kind"] = json!(1), "type");
        fails(|b| b["detail"] = json!({}), "anyOf");
        fails(|b| b["detail"] = json!("text"), "anyOf");
        fails(
            |b| {
                b.as_object_mut().unwrap().remove("state");
            },
            "required",
        );
        fails(|b| b["surprise"] = json!(1), "additional property");
        fails(|b| b["extra"] = json!({ "a": 1, "b": 2 }), "oneOf");
        fails(|b| b["extra"] = json!({}), "oneOf");
        fails(|b| b["both"] = json!({ "a": 1 }), "required");
        fails(|b| b["any"] = json!({ "b": 1 }), "anyOf");
    }

    #[test]
    fn a_refusal_code_must_be_named_by_its_documented_response() {
        let contract = Contract::parse(DOC);
        let named = json!({ "code": "thing_not_found", "message": "no" });
        assert!(
            contract
                .check(
                    "GET",
                    "/v1/things/x",
                    404,
                    &json_headers(),
                    named.to_string().as_bytes()
                )
                .is_ok()
        );
        let other = json!({ "code": "till_not_found", "message": "no" });
        let err = contract
            .check(
                "GET",
                "/v1/things/x",
                404,
                &json_headers(),
                other.to_string().as_bytes(),
            )
            .unwrap_err();
        assert!(err.contains("\"till_not_found\" is not named"), "{err}");
    }

    #[test]
    fn a_referenced_response_and_its_required_header_are_checked() {
        let contract = Contract::parse(DOC);
        let body = json!({ "code": "rate_limited", "message": "slow down" }).to_string();
        let err = contract
            .check("GET", "/v1/things/x", 429, &json_headers(), body.as_bytes())
            .unwrap_err();
        assert!(err.contains("Retry-After"), "{err}");
        let mut headers = json_headers();
        headers.insert("retry-after", HeaderValue::from_static("30"));
        assert!(
            contract
                .check("GET", "/v1/things/x", 429, &headers, body.as_bytes())
                .is_ok()
        );
    }

    #[test]
    fn bodies_and_content_types_must_be_as_documented() {
        let contract = Contract::parse(DOC);
        assert!(
            contract
                .check("DELETE", "/v1/things/x", 204, &HeaderMap::new(), b"")
                .is_ok()
        );
        let err = contract
            .check("DELETE", "/v1/things/x", 204, &json_headers(), b"{}")
            .unwrap_err();
        assert!(err.contains("none is documented"), "{err}");
        let mut text = HeaderMap::new();
        text.insert(
            "content-type",
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        assert!(contract.check("GET", "/health", 200, &text, b"ok").is_ok());
        let err = contract
            .check("GET", "/health", 200, &text, b"fine")
            .unwrap_err();
        assert!(err.contains("const"), "{err}");
        let err = contract
            .check("GET", "/health", 200, &json_headers(), b"\"ok\"")
            .unwrap_err();
        assert!(err.contains("content type"), "{err}");
    }

    #[test]
    fn an_unknown_keyword_or_pattern_fails_rather_than_being_skipped() {
        let contract = Contract::parse(DOC);
        let mut errors = Vec::new();
        contract.validate(
            &json!({ "type": "string", "pattern": "^a+$" }),
            &json!("aa"),
            "$",
            &mut errors,
        );
        contract.validate(
            &json!({ "type": "string", "multipleOf": 2 }),
            &json!("a"),
            "$",
            &mut errors,
        );
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("unsupported pattern"), "{errors:?}");
        assert!(
            errors[1].contains("unsupported keyword multipleOf"),
            "{errors:?}"
        );
    }

    #[test]
    fn the_openapi_3_0_nullable_keyword_is_refused() {
        // The document is OpenAPI 3.1: null is a `type` list entry or an
        // `anyOf` branch, and 3.1 tools ignore `nullable`.
        let contract = Contract::parse(DOC);
        let mut errors = Vec::new();
        contract.validate(
            &json!({ "type": "string", "nullable": true }),
            &Value::Null,
            "$",
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("unsupported keyword nullable")),
            "{errors:?}"
        );
    }

    #[test]
    fn the_published_document_uses_no_openapi_3_0_nullable_keyword() {
        fn find(value: &Value, at: &str, found: &mut Vec<String>) {
            match value {
                Value::Object(object) => {
                    for (key, child) in object {
                        let here = format!("{at}/{key}");
                        if key == "nullable" {
                            found.push(here.clone());
                        }
                        find(child, &here, found);
                    }
                }
                Value::Array(items) => {
                    for (i, child) in items.iter().enumerate() {
                        find(child, &format!("{at}/{i}"), found);
                    }
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        find(&contract().document, "", &mut found);
        assert!(
            found.is_empty(),
            "write these in the OpenAPI 3.1 form (`type: [x, \"null\"]` or `anyOf`): {found:#?}"
        );
    }

    #[test]
    fn the_published_document_parses_and_names_operations() {
        let operations: Vec<_> = contract().operations().collect();
        assert!(operations.contains(&("get", "/v1/tills")));
        assert!(contract().statuses("get", "/v1/tills").contains(&200));
    }
}
