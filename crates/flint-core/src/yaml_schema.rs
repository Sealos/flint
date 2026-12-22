//! An object checked against its kind's schema in one of the cluster's OpenAPI v3 documents
//! (`/openapi/v3/apis/<group>/<version>`, `/openapi/v3/api/v1`), for the YAML editor's inline
//! validation (UP-50, [`crate::yaml_check`]).
//!
//! This is the subset the editor needs to underline a field: wrong types, unknown fields and
//! missing required fields, with `$ref`s inside the document, `allOf`, `oneOf` (int-or-string,
//! quantities) and the Kubernetes extensions that loosen a check. Anything it does not read is
//! accepted: the server's dry run still decides. Messages name fields and types, never values.
//!
//! A document read is kept for the connection it was read on and served again
//! only while the cluster's index still names that same content.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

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

/// What a check of an object found.
#[derive(Debug, Default)]
struct Found {
    issues: Vec<Issue>,
    /// A field was not checked: only a branch of a `oneOf` or `anyOf` says what it may be.
    skipped: bool,
}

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

    /// Whether the document has a schema for this `apiVersion` and `kind`. Without one,
    /// [`Self::check`] finds nothing however wrong the object is.
    pub fn covers(&self, api_version: &str, kind: &str) -> bool {
        self.kind_schema(api_version, kind).is_some()
    }

    /// Whether the schema for this `apiVersion` and `kind` says what any field beyond the
    /// ones every object has (and its status, which the server writes) may hold. A custom
    /// resource without a structural schema has an entry that says nothing about its fields.
    pub fn types_fields(&self, api_version: &str, kind: &str) -> bool {
        let Some(root) = self.kind_schema(api_version, kind) else {
            return false;
        };
        let mut parts = Vec::new();
        self.parts(root, &mut parts, 0);
        parts
            .iter()
            .filter_map(|p| p.get("properties").and_then(Value::as_object))
            .flatten()
            .filter(|(name, _)| {
                !["apiVersion", "kind", "metadata", "status"].contains(&name.as_str())
            })
            .any(|(_, field)| self.types(field))
    }

    /// Whether `schema` says more about a value than that it may be any mapping.
    fn types(&self, schema: &Value) -> bool {
        let mut parts = Vec::new();
        self.parts(schema, &mut parts, 0);
        parts.iter().any(|p| {
            [
                "properties",
                "items",
                "enum",
                "oneOf",
                "x-kubernetes-int-or-string",
            ]
            .iter()
            .any(|key| p.get(key).is_some())
                || p.get("additionalProperties").is_some_and(Value::is_object)
                || p.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|ty| ty != "object")
        })
    }

    /// The problems the schema of `object`'s `apiVersion` and `kind` finds. None when the
    /// document has no schema for them.
    pub fn check(&self, object: &Value) -> Vec<Issue> {
        self.check_fields(object).0
    }

    /// [`Self::check`], and whether it left a field unchecked because only a branch of a
    /// `oneOf` or `anyOf` says what it may be.
    pub fn check_fields(&self, object: &Value) -> (Vec<Issue>, bool) {
        let mut found = Found::default();
        if let Some(root) = self.root(object) {
            self.value(root, object, &mut Vec::new(), &mut found, 0);
        }
        (found.issues, found.skipped)
    }

    /// Every part of every branch of the `oneOf`s and `anyOf`s in `parts`.
    fn branches<'a>(&'a self, parts: &[&'a Value]) -> Vec<&'a Value> {
        let mut branches = Vec::new();
        for choice in parts
            .iter()
            .flat_map(|p| ["oneOf", "anyOf"].map(|key| p.get(key).and_then(Value::as_array)))
            .flatten()
            .flatten()
        {
            self.parts(choice, &mut branches, 0);
        }
        branches
    }

    /// The schema whose `x-kubernetes-group-version-kind` names `object`'s kind.
    fn root(&self, object: &Value) -> Option<&Value> {
        let api_version = object.get("apiVersion")?.as_str()?;
        self.kind_schema(api_version, object.get("kind")?.as_str()?)
    }

    fn kind_schema(&self, api_version: &str, kind: &str) -> Option<&Value> {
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
        found: &mut Found,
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
                found
                    .issues
                    .push(wrong_type(path, "an integer or a string", value));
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
                found
                    .issues
                    .push(wrong_type(path, &names.join(" or "), value));
                return;
            }
            // What stands beside the choices holds whichever one does, so it is checked. With
            // nothing beside them, fields only a choice names are left to the server.
            let beside = [
                "type",
                "properties",
                "items",
                "additionalProperties",
                "enum",
            ];
            if beside.iter().all(|key| field(key).is_none()) {
                let branches = self.branches(&parts);
                let names = |key| branches.iter().any(|p| p.get(key).is_some());
                found.skipped |= match value {
                    Value::Object(_) => names("properties") || names("additionalProperties"),
                    Value::Array(_) => names("items"),
                    _ => false,
                };
                return;
            }
        }
        let ty = field("type").and_then(Value::as_str);
        if let Some(ty) = ty
            && !has_type(value, ty)
        {
            found.issues.push(wrong_type(path, type_name(ty), value));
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
            found.issues.push(Issue {
                path: path.clone(),
                anchor: Anchor::Value,
                message: format!("{} must be one of: {}", field_name(path), names.join(", ")),
            });
        }
        match value {
            Value::Object(fields) => self.object(&parts, flag, fields, path, found, depth),
            Value::Array(items) => {
                if field("items").is_none() {
                    found.skipped |= self
                        .branches(&parts)
                        .iter()
                        .any(|p| p.get("items").is_some());
                }
                if let Some(item) = field("items") {
                    for (at, element) in items.iter().enumerate() {
                        path.push(Seg::Index(at));
                        self.value(item, element, path, found, depth + 1);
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
        found: &mut Found,
        depth: usize,
    ) {
        let branches = self.branches(parts);
        // A branch can name fields nothing outside it does: they are not unknown.
        let in_a_branch = |name: &str| {
            branches.iter().any(|p| {
                p.get("properties").and_then(|p| p.get(name)).is_some()
                    || p.get("additionalProperties")
                        .is_some_and(|a| *a != Value::Bool(false))
                    || p.get("x-kubernetes-preserve-unknown-fields") == Some(&Value::Bool(true))
            })
        };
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
                found.issues.push(Issue {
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
                Some(child) => self.value(child, element, path, found, depth + 1),
                None => match additional {
                    Some(child @ Value::Object(_)) => {
                        self.value(child, element, path, found, depth + 1);
                    }
                    Some(Value::Bool(true)) => {}
                    _ if in_a_branch(name) => found.skipped = true,
                    // Only a schema that lists its fields can say one is unknown.
                    _ if open || properties.is_empty() => {}
                    _ => found.issues.push(Issue {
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

/// The most the kept documents may take together, as the server sent them, over all clusters,
/// and the most documents kept. Past either, the one unused the longest goes.
const MAX_CACHED_BYTES: u64 = 2 * MAX_SCHEMA_BYTES;
const MAX_CACHED_DOCUMENTS: usize = 16;

/// The schema documents read, each for the one connection that read it (#31).
///
/// A connection is named by a [`SchemaScope`] its cluster's slot holds and drops when the
/// connection ends, which drops its documents then. That covers a changed definition and a
/// reconnect to an upgraded server. A document is
/// kept under the URL the index gives it, whose `hash` names its content, and every read asks
/// for the index again: a server upgraded or a CRD changed while connected names another URL.
#[derive(Debug, Default)]
pub(crate) struct SchemaCache {
    /// The one used last is at the end.
    kept: Mutex<Vec<Cached>>,
}

/// One connection's place in the [`SchemaCache`]: dropping it drops what was kept for it.
#[derive(Debug)]
pub(crate) struct SchemaScope {
    cache: Arc<SchemaCache>,
    token: Option<Arc<()>>,
}

impl SchemaScope {
    /// Names the connection to [`SchemaCache::fetch`].
    pub(crate) fn connection(&self) -> Weak<()> {
        self.token.as_ref().map(Arc::downgrade).unwrap_or_default()
    }
}

impl Drop for SchemaScope {
    fn drop(&mut self) {
        // The token first: a document still being read is then not kept for it.
        self.token = None;
        drop(self.cache.kept());
    }
}

#[derive(Debug)]
struct Cached {
    connection: Weak<()>,
    url: String,
    bytes: u64,
    schemas: Arc<ObjectSchemas>,
}

impl SchemaCache {
    /// A place for one new connection.
    pub(crate) fn scope(self: &Arc<Self>) -> SchemaScope {
        SchemaScope {
            cache: self.clone(),
            token: Some(Arc::default()),
        }
    }

    /// The documents of connections still up; those of ended ones are dropped.
    fn kept(&self) -> MutexGuard<'_, Vec<Cached>> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|cached| cached.connection.strong_count() > 0);
        kept
    }

    fn get(&self, connection: &Weak<()>, url: &str) -> Option<Arc<ObjectSchemas>> {
        let mut kept = self.kept();
        let at = kept
            .iter()
            .position(|c| c.connection.ptr_eq(connection) && c.url == url)?;
        let cached = kept.remove(at);
        let schemas = cached.schemas.clone();
        kept.push(cached);
        Some(schemas)
    }

    /// Keeps `schemas` in place of what `connection` had at the same path.
    fn keep(&self, connection: Weak<()>, url: String, bytes: u64, schemas: Arc<ObjectSchemas>) {
        let path = |url: &str| url.split('?').next().unwrap_or_default().to_owned();
        let mut kept = self.kept();
        // Ended while the document was read: nothing to keep it for.
        if connection.strong_count() == 0 {
            return;
        }
        kept.retain(|c| !(c.connection.ptr_eq(&connection) && path(&c.url) == path(&url)));
        kept.push(Cached {
            connection,
            url,
            bytes,
            schemas,
        });
        while kept.len() > MAX_CACHED_DOCUMENTS
            || kept.iter().map(|c| c.bytes).sum::<u64>() > MAX_CACHED_BYTES
        {
            kept.remove(0);
        }
    }

    /// [`fetch`] on `connection`, reading the document itself only if the index names one not
    /// kept for it.
    pub(crate) async fn fetch(
        &self,
        connection: Weak<()>,
        client: &kube::Client,
        api_version: &str,
        deadline: Duration,
    ) -> Result<Arc<ObjectSchemas>, crate::cluster::ClusterError> {
        read(client, api_version, deadline, Some((self, connection))).await
    }
}

/// Reads the OpenAPI v3 document of `api_version` from the cluster: the index, then the
/// document it lists (`GET`s only, which a read-only client allows), within `deadline`.
pub async fn fetch(
    client: &kube::Client,
    api_version: &str,
    deadline: Duration,
) -> Result<Arc<ObjectSchemas>, crate::cluster::ClusterError> {
    read(client, api_version, deadline, None).await
}

async fn read(
    client: &kube::Client,
    api_version: &str,
    deadline: Duration,
    cache: Option<(&SchemaCache, Weak<()>)>,
) -> Result<Arc<ObjectSchemas>, crate::cluster::ClusterError> {
    use crate::cluster::ClusterError;
    let Some(path) = ObjectSchemas::document_path(api_version) else {
        return Err(ClusterError::Kube(format!(
            "\"{api_version}\" is not an apiVersion"
        )));
    };
    let read = async {
        let index = parse(&get_bytes(client, "/openapi/v3").await?)?;
        let url = document_url(&index, &path);
        // Only a URL with a hash says what it holds; another is read every time.
        let cache = cache.filter(|_| url.contains("?hash="));
        if let Some((cache, connection)) = &cache
            && let Some(schemas) = cache.get(connection, &url)
        {
            return Ok(schemas);
        }
        let body = get_bytes(client, &url).await?;
        let schemas = Arc::new(ObjectSchemas::new(parse(&body)?));
        if let Some((cache, connection)) = cache {
            cache.keep(connection, url, body.len() as u64, schemas.clone());
        }
        Ok(schemas)
    };
    tokio::time::timeout(deadline, read)
        .await
        .map_err(|_| ClusterError::timeout(deadline, None))?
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

fn parse(bytes: &[u8]) -> Result<Value, crate::cluster::ClusterError> {
    serde_json::from_slice(bytes)
        .map_err(|e| crate::cluster::ClusterError::Kube(format!("cannot read the schema: {e}")))
}

async fn get_bytes(
    client: &kube::Client,
    url: &str,
) -> Result<Vec<u8>, crate::cluster::ClusterError> {
    use crate::cluster::ClusterError;
    let request = http::Request::get(url)
        .header(http::header::ACCEPT, "application/json")
        .body(Vec::new())
        .map_err(|e| ClusterError::Kube(e.to_string()))?;
    let body = client
        .request_stream(request)
        .await
        .map_err(ClusterError::kube)?;
    read_capped(body, MAX_SCHEMA_BYTES).await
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
