//! An object checked against its kind's schema in one of the cluster's OpenAPI v3 documents
//! (`/openapi/v3/apis/<group>/<version>`, `/openapi/v3/api/v1`), for the YAML editor's inline
//! validation (UP-50, [`crate::yaml_check`]).
//!
//! This is the subset the editor needs to underline a field: wrong types, unknown fields and
//! missing required fields, with `$ref`s inside the document, `allOf`, `oneOf` (int-or-string,
//! quantities) and the Kubernetes extensions that loosen a check. Anything it does not read is
//! accepted: the server's dry run still decides. Messages name fields and types, never values.

use serde_json::{Map, Value};

/// One step of a path into an object.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Seg {
    Key(String),
    Index(usize),
}

/// What a problem is about: a field's value, or the field (its key) itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    Key,
    Value,
}

/// A problem the schema finds at `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub path: Vec<Seg>,
    pub anchor: Anchor,
    pub message: String,
}

/// How deep a check goes; a deeper object is accepted below it.
const MAX_DEPTH: usize = 64;

/// One OpenAPI v3 document of a group version.
#[derive(Debug, Clone)]
pub struct ObjectSchemas {
    document: Value,
}

impl ObjectSchemas {
    pub fn new(document: Value) -> Self {
        ObjectSchemas { document }
    }

    /// The document's path below `/openapi/v3/` for an `apiVersion`: `api/v1` for the core
    /// group, `apis/<group>/<version>` for the others. None for a malformed one.
    pub fn document_path(api_version: &str) -> Option<String> {
        let valid = |part: &str| {
            part.starts_with(|c: char| c.is_ascii_alphanumeric())
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        };
        match api_version.split_once('/') {
            None if valid(api_version) => Some(format!("api/{api_version}")),
            Some((group, version)) if valid(group) && valid(version) => {
                Some(format!("apis/{group}/{version}"))
            }
            _ => None,
        }
    }

    /// The problems the schema of `object`'s `apiVersion` and `kind` finds. None when the
    /// document has no schema for them.
    pub fn check(&self, object: &Value) -> Vec<Issue> {
        let mut issues = Vec::new();
        if let Some(root) = self.root(object) {
            self.value(root, object, &mut Vec::new(), &mut issues, 0);
        }
        issues
    }

    /// The schema whose `x-kubernetes-group-version-kind` names `object`'s kind.
    fn root(&self, object: &Value) -> Option<&Value> {
        let api_version = object.get("apiVersion")?.as_str()?;
        let kind = object.get("kind")?.as_str()?;
        let (group, version) = api_version.split_once('/').unwrap_or(("", api_version));
        self.document
            .pointer("/components/schemas")?
            .as_object()?
            .values()
            .find(|schema| {
                schema
                    .get("x-kubernetes-group-version-kind")
                    .and_then(Value::as_array)
                    .is_some_and(|kinds| {
                        kinds.iter().any(|gvk| {
                            gvk.get("group").and_then(Value::as_str).unwrap_or("") == group
                                && gvk.get("version").and_then(Value::as_str) == Some(version)
                                && gvk.get("kind").and_then(Value::as_str) == Some(kind)
                        })
                    })
            })
    }

    /// `schema` and every schema it takes on through `$ref` and `allOf`, outermost first.
    fn parts<'a>(&'a self, schema: &'a Value, parts: &mut Vec<&'a Value>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        parts.push(schema);
        if let Some(target) = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| self.resolve(r))
        {
            self.parts(target, parts, depth + 1);
        }
        for member in schema
            .get("allOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.parts(member, parts, depth + 1);
        }
    }

    /// A `$ref` inside this document (`#/components/schemas/...`). Others are not followed.
    fn resolve(&self, reference: &str) -> Option<&Value> {
        let pointer = reference.strip_prefix('#')?;
        self.document.pointer(pointer)
    }

    fn value(
        &self,
        schema: &Value,
        value: &Value,
        path: &mut Vec<Seg>,
        issues: &mut Vec<Issue>,
        depth: usize,
    ) {
        // The server treats a null field as one left out.
        if depth > MAX_DEPTH || value.is_null() {
            return;
        }
        let mut parts = Vec::new();
        self.parts(schema, &mut parts, 0);
        let flag = |name: &str| {
            parts
                .iter()
                .any(|p| p.get(name).and_then(Value::as_bool) == Some(true))
        };
        let field = |name: &str| parts.iter().find_map(|p| p.get(name));

        if flag("x-kubernetes-int-or-string") {
            if !(is_integer(value) || value.is_string()) {
                issues.push(wrong_type(path, "an integer or a string", value));
            }
            return;
        }
        if let Some(choices) = field("oneOf").and_then(Value::as_array) {
            let fits = choices.iter().any(|choice| {
                let mut inner = Vec::new();
                self.parts(choice, &mut inner, 0);
                match inner
                    .iter()
                    .find_map(|p| p.get("type"))
                    .and_then(Value::as_str)
                {
                    Some(ty) => has_type(value, ty),
                    None => true,
                }
            });
            if !fits {
                let names: Vec<&str> = choices
                    .iter()
                    .filter_map(|c| c.get("type").and_then(Value::as_str))
                    .map(type_name)
                    .collect();
                issues.push(wrong_type(path, &names.join(" or "), value));
            }
            return;
        }
        let ty = field("type").and_then(Value::as_str);
        if let Some(ty) = ty
            && !has_type(value, ty)
        {
            issues.push(wrong_type(path, type_name(ty), value));
            return;
        }
        if let Some(allowed) = field("enum").and_then(Value::as_array)
            && !allowed.is_empty()
            && !allowed.contains(value)
        {
            let names: Vec<String> = allowed
                .iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                .collect();
            issues.push(Issue {
                path: path.clone(),
                anchor: Anchor::Value,
                message: format!("{} must be one of: {}", field_name(path), names.join(", ")),
            });
        }
        match value {
            Value::Object(fields) => self.object(&parts, flag, fields, path, issues, depth),
            Value::Array(items) => {
                if let Some(item) = field("items") {
                    for (at, element) in items.iter().enumerate() {
                        path.push(Seg::Index(at));
                        self.value(item, element, path, issues, depth + 1);
                        path.pop();
                    }
                }
            }
            _ => {}
        }
    }

    fn object(
        &self,
        parts: &[&Value],
        flag: impl Fn(&str) -> bool,
        fields: &Map<String, Value>,
        path: &mut Vec<Seg>,
        issues: &mut Vec<Issue>,
        depth: usize,
    ) {
        let properties: Vec<&Map<String, Value>> = parts
            .iter()
            .filter_map(|p| p.get("properties").and_then(Value::as_object))
            .collect();
        let additional = parts.iter().find_map(|p| p.get("additionalProperties"));
        let open = flag("x-kubernetes-preserve-unknown-fields")
            || flag("x-kubernetes-embedded-resource") && properties.is_empty();
        let mut required: Vec<&str> = parts
            .iter()
            .filter_map(|p| p.get("required").and_then(Value::as_array))
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        required.sort_unstable();
        required.dedup();
        for name in required {
            if fields.get(name).is_none_or(Value::is_null) {
                issues.push(Issue {
                    path: path.clone(),
                    anchor: Anchor::Key,
                    message: format!(
                        "{} is missing the required field \"{name}\"",
                        field_name(path)
                    ),
                });
            }
        }
        for (name, element) in fields {
            path.push(Seg::Key(name.clone()));
            match properties.iter().find_map(|p| p.get(name)) {
                Some(child) => self.value(child, element, path, issues, depth + 1),
                None => match additional {
                    Some(child @ Value::Object(_)) => {
                        self.value(child, element, path, issues, depth + 1);
                    }
                    Some(Value::Bool(true)) => {}
                    // Only a schema that lists its fields can say one is unknown.
                    _ if open || properties.is_empty() => {}
                    _ => issues.push(Issue {
                        path: path.clone(),
                        anchor: Anchor::Key,
                        message: format!(
                            "unknown field \"{name}\" in {}",
                            field_name(&path[..path.len() - 1])
                        ),
                    }),
                },
            }
            path.pop();
        }
    }
}

fn is_integer(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

fn has_type(value: &Value, ty: &str) -> bool {
    match ty {
        "string" => value.is_string(),
        "integer" => is_integer(value),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        _ => true,
    }
}

fn type_name(ty: &str) -> &str {
    match ty {
        "string" => "a string",
        "integer" => "an integer",
        "number" => "a number",
        "boolean" => "true or false",
        "object" => "a mapping",
        "array" => "a list",
        other => other,
    }
}

/// What `value` is, in the words of [`type_name`]. Never the value itself.
fn found(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(n) if n.is_f64() => "a decimal number",
        Value::Number(_) => "an integer",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "a mapping",
    }
}

fn wrong_type(path: &[Seg], expected: &str, value: &Value) -> Issue {
    Issue {
        path: path.to_vec(),
        anchor: Anchor::Value,
        message: format!(
            "{} must be {expected}, not {}",
            field_name(path),
            found(value)
        ),
    }
}

/// A path as `spec.template.spec.containers[0].image`.
pub fn path_text(path: &[Seg]) -> String {
    let mut text = String::new();
    for seg in path {
        match seg {
            Seg::Key(key) => {
                if !text.is_empty() {
                    text.push('.');
                }
                text.push_str(key);
            }
            Seg::Index(at) => text.push_str(&format!("[{at}]")),
        }
    }
    text
}

fn field_name(path: &[Seg]) -> String {
    if path.is_empty() {
        "the object".to_owned()
    } else {
        format!("\"{}\"", path_text(path))
    }
}

/// Reads the OpenAPI v3 document of `api_version` from the cluster: the index, then the
/// document it lists (`GET`s only, which a read-only client allows), within `deadline`.
pub async fn fetch(
    client: &kube::Client,
    api_version: &str,
    deadline: std::time::Duration,
) -> Result<ObjectSchemas, crate::cluster::ClusterError> {
    use crate::cluster::ClusterError;
    let Some(path) = ObjectSchemas::document_path(api_version) else {
        return Err(ClusterError::Kube(format!(
            "\"{api_version}\" is not an apiVersion"
        )));
    };
    let read = async {
        let index = get_json(client, "/openapi/v3").await?;
        let url = document_url(&index, &path);
        get_json(client, &url).await
    };
    let document = tokio::time::timeout(deadline, read)
        .await
        .map_err(|_| ClusterError::timeout(deadline, None))??;
    Ok(ObjectSchemas::new(document))
}

/// The URL the index gives for `path`, kept only if it stays below `/openapi/v3/`; otherwise
/// the document's own path.
fn document_url(index: &Value, path: &str) -> String {
    let fallback = format!("/openapi/v3/{path}");
    index
        .get("paths")
        .and_then(|paths| paths.get(path))
        .and_then(|entry| entry.get("serverRelativeURL"))
        .and_then(Value::as_str)
        .filter(|url| url.starts_with(&format!("{fallback}?")))
        .map_or(fallback.clone(), str::to_owned)
}

/// The most a schema document (or the index) may take. The apps/v1 document is about 0.5 MiB and
/// the largest built-in one a few MiB; a larger answer is not read on, and the editor falls back
/// to checking the syntax alone.
pub const MAX_SCHEMA_BYTES: u64 = 16 * 1024 * 1024;

async fn get_json(client: &kube::Client, url: &str) -> Result<Value, crate::cluster::ClusterError> {
    use crate::cluster::ClusterError;
    let request = http::Request::get(url)
        .header(http::header::ACCEPT, "application/json")
        .body(Vec::new())
        .map_err(|e| ClusterError::Kube(e.to_string()))?;
    let body = client
        .request_stream(request)
        .await
        .map_err(ClusterError::kube)?;
    let bytes = read_capped(body, MAX_SCHEMA_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| ClusterError::Kube(format!("cannot read the schema: {e}")))
}

/// All of `body`, unless it is longer than `cap` bytes: then an error, after reading one byte
/// past the cap and no more.
async fn read_capped(
    body: impl futures::AsyncRead,
    cap: u64,
) -> Result<Vec<u8>, crate::cluster::ClusterError> {
    use futures::AsyncReadExt as _;
    let mut bytes = Vec::new();
    std::pin::pin!(body.take(cap + 1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| crate::cluster::ClusterError::Kube(format!("cannot read the schema: {e}")))?;
    if bytes.len() as u64 > cap {
        return Err(crate::cluster::ClusterError::Kube(format!(
            "the schema is larger than {} MiB",
            cap / (1024 * 1024)
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "yaml_schema_tests.rs"]
mod tests;
