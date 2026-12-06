//! The recorded fixtures: where each response lives on disk, and loading them for replay.
//!
//! ```text
//! fixtures/
//!   version.json                         GET /version
//!   discovery/api.json                   GET /api   (aggregated discovery, apidiscovery.k8s.io/v2)
//!   discovery/apis.json                  GET /apis  (aggregated discovery)
//!   openapi/v3.json                      GET /openapi/v3 (only the recorded documents are listed)
//!   openapi/v3/<path>.json               GET /openapi/v3/<path>, e.g. apis/apps/v1
//!   tables/<group>/<version>/<resource>.json    Table list in all namespaces, includeObject=Metadata
//!   objects/<group>/<version>/<resource>.json   plain JSON list of the recorded objects
//! ```
//!
//! The core group is stored as `core`. `scripts/record-fixtures.sh` writes these files.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result, bail};
use kube::core::discovery::v2::APIGroupDiscoveryList;
use serde_json::Value;

use super::resources::ResourceIndex;

/// The fixtures committed with this crate.
pub const FIXTURES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures");

/// The directory name of the core (legacy, `/api`) group.
const CORE_DIR: &str = "core";

/// A group, version and resource (the plural, as in URLs).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Gvr {
    /// Empty for the core group.
    pub group: String,
    pub version: String,
    pub resource: String,
}

impl Gvr {
    pub fn new(group: &str, version: &str, resource: &str) -> Self {
        Gvr {
            group: group.to_owned(),
            version: version.to_owned(),
            resource: resource.to_owned(),
        }
    }

    /// A core group resource, such as `pods`.
    pub fn core(resource: &str) -> Self {
        Gvr::new("", "v1", resource)
    }

    /// `v1` or `apps/v1`.
    pub fn api_version(&self) -> String {
        if self.group.is_empty() {
            self.version.clone()
        } else {
            format!("{}/{}", self.group, self.version)
        }
    }

    /// The collection URL path, in all namespaces (`None`) or in one.
    pub fn collection_path(&self, namespace: Option<&str>) -> String {
        let base = if self.group.is_empty() {
            format!("/api/{}", self.version)
        } else {
            format!("/apis/{}/{}", self.group, self.version)
        };
        match namespace {
            Some(ns) => format!("{base}/namespaces/{ns}/{}", self.resource),
            None => format!("{base}/{}", self.resource),
        }
    }

    /// The fixture file of this resource below `dir` (`tables` or `objects`).
    fn file(&self, root: &Path, dir: &str) -> PathBuf {
        let group = if self.group.is_empty() {
            CORE_DIR
        } else {
            &self.group
        };
        root.join(dir)
            .join(group)
            .join(&self.version)
            .join(format!("{}.json", self.resource))
    }

    /// The inverse of [`Gvr::file`]: the resource a `<group>/<version>/<resource>.json` path
    /// relative to `tables` or `objects` names.
    fn from_relative(path: &Path) -> Option<Gvr> {
        let parts: Vec<&str> = path.iter().filter_map(|p| p.to_str()).collect();
        let [group, version, file] = parts.as_slice() else {
            return None;
        };
        let resource = file.strip_suffix(".json")?;
        let group = if *group == CORE_DIR { "" } else { group };
        Some(Gvr::new(group, version, resource))
    }
}

impl std::fmt::Display for Gvr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.api_version(), self.resource)
    }
}

/// Paths of the fixture files below a root directory.
#[derive(Debug, Clone)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Layout { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn version(&self) -> PathBuf {
        self.root.join("version.json")
    }

    /// Aggregated discovery of the core group (`/api`).
    pub fn discovery_core(&self) -> PathBuf {
        self.root.join("discovery/api.json")
    }

    /// Aggregated discovery of the named groups (`/apis`).
    pub fn discovery_groups(&self) -> PathBuf {
        self.root.join("discovery/apis.json")
    }

    pub fn openapi_index(&self) -> PathBuf {
        self.root.join("openapi/v3.json")
    }

    /// An OpenAPI v3 document by its path below `/openapi/v3/`, such as `apis/apps/v1`.
    pub fn openapi_document(&self, path: &str) -> PathBuf {
        self.root.join("openapi/v3").join(format!("{path}.json"))
    }

    pub fn table(&self, gvr: &Gvr) -> PathBuf {
        gvr.file(&self.root, "tables")
    }

    pub fn objects(&self, gvr: &Gvr) -> PathBuf {
        gvr.file(&self.root, "objects")
    }
}

/// Every recorded response, parsed.
#[derive(Debug, Clone)]
pub struct Fixtures {
    pub version: Value,
    pub discovery_core: Value,
    pub discovery_groups: Value,
    pub resources: ResourceIndex,
    pub openapi_index: Value,
    /// By path below `/openapi/v3/`.
    pub openapi: BTreeMap<String, Value>,
    /// Table lists in all namespaces.
    pub tables: BTreeMap<Gvr, Value>,
    /// Plain lists (`{"kind": "PodList", "items": [...]}`).
    pub objects: BTreeMap<Gvr, Value>,
}

impl Fixtures {
    /// The fixtures committed with this crate.
    pub fn load_default() -> Result<Self> {
        Fixtures::load(&Layout::new(FIXTURES_DIR))
    }

    /// The committed fixtures, parsed once per test binary and shared.
    pub fn shared_default() -> Result<Arc<Self>> {
        static SHARED: OnceLock<Result<Arc<Fixtures>, String>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                Fixtures::load_default()
                    .map(Arc::new)
                    .map_err(|e| format!("{e:#}"))
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }

    pub fn load(layout: &Layout) -> Result<Self> {
        let discovery_core = read_json(&layout.discovery_core())?;
        let discovery_groups = read_json(&layout.discovery_groups())?;
        let resources = ResourceIndex::from_discovery(
            &parse_discovery(&discovery_core)?,
            &parse_discovery(&discovery_groups)?,
        );
        let mut openapi = BTreeMap::new();
        let openapi_dir = layout.root().join("openapi/v3");
        for file in json_files(&openapi_dir)? {
            let rel = file
                .strip_prefix(&openapi_dir)
                .ok()
                .and_then(|p| p.to_str())
                .and_then(|p| p.strip_suffix(".json"))
                .map(str::to_owned);
            if let Some(rel) = rel {
                openapi.insert(rel, read_json(&file)?);
            }
        }
        Ok(Fixtures {
            version: read_json(&layout.version())?,
            discovery_core,
            discovery_groups,
            resources,
            openapi_index: read_json(&layout.openapi_index())?,
            openapi,
            tables: load_by_gvr(&layout.root().join("tables"))?,
            objects: load_by_gvr(&layout.root().join("objects"))?,
        })
    }
}

pub(crate) fn parse_discovery(value: &Value) -> Result<APIGroupDiscoveryList> {
    serde_json::from_value(value.clone()).context("aggregated discovery fixture")
}

/// Reads and parses one JSON file.
pub fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Writes `value` as pretty JSON with a trailing newline, creating parent directories.
pub fn write_json(path: &Path, value: &Value) -> Result<()> {
    write_text(path, &json_text(value, false)?)
}

/// Writes `value` as JSON on one line: for large documents nobody reviews line by line.
pub fn write_compact_json(path: &Path, value: &Value) -> Result<()> {
    write_text(path, &json_text(value, true)?)
}

/// A fixture file's text: pretty (or compact) JSON and a trailing newline.
pub fn json_text(value: &Value, compact: bool) -> Result<String> {
    let mut text = if compact {
        serde_json::to_string(value)?
    } else {
        serde_json::to_string_pretty(value)?
    };
    text.push('\n');
    Ok(text)
}

/// Writes `text` to `path`, creating parent directories.
pub fn write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Every `.json` file below `dir`, sorted. A missing directory has none.
pub fn json_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    if !dir.exists() {
        return Ok(found);
    }
    let mut pending = vec![dir.to_owned()];
    while let Some(current) = pending.pop() {
        for entry in
            fs::read_dir(&current).with_context(|| format!("listing {}", current.display()))?
        {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "json") {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// KEDA's `scaledobjects`, which the recorded cluster does not serve.
pub fn scaled_objects() -> Gvr {
    Gvr::new("keda.sh", "v1alpha1", "scaledobjects")
}

/// Karpenter's `nodepools`, which the recorded cluster does not serve.
pub fn node_pools() -> Gvr {
    Gvr::new("karpenter.sh", "v1", "nodepools")
}

/// Karpenter's `nodeclaims`, which the recorded cluster does not serve.
pub fn node_claims() -> Gvr {
    Gvr::new("karpenter.sh", "v1", "nodeclaims")
}

/// One resource an add-on's group serves, for [`copy_with_add_on`].
struct AddOnResource {
    resource: &'static str,
    kind: &'static str,
    singular: &'static str,
    namespaced: bool,
}

/// Copies the fixtures in `from` to `to`, adding KEDA's `scaledobjects` with none of them yet,
/// for a server that serves KEDA.
pub fn copy_with_keda(from: &Path, to: &Path) -> Result<()> {
    copy_with_add_on(
        from,
        to,
        &scaled_objects(),
        &[AddOnResource {
            resource: "scaledobjects",
            kind: "ScaledObject",
            singular: "scaledobject",
            namespaced: true,
        }],
    )
}

/// Copies the fixtures in `from` to `to`, adding Karpenter's `nodepools` and `nodeclaims` with
/// none of them yet, for a server that serves Karpenter.
pub fn copy_with_karpenter(from: &Path, to: &Path) -> Result<()> {
    copy_with_add_on(
        from,
        to,
        &node_pools(),
        &[
            AddOnResource {
                resource: "nodepools",
                kind: "NodePool",
                singular: "nodepool",
                namespaced: false,
            },
            AddOnResource {
                resource: "nodeclaims",
                kind: "NodeClaim",
                singular: "nodeclaim",
                namespaced: false,
            },
        ],
    )
}

/// A kind from the fixture's External Secrets API group.
pub fn external_secrets_gvr(version: &str, kind: flint_core::external_secrets::EsKind) -> Gvr {
    Gvr::new(flint_core::external_secrets::GROUP, version, kind.plural())
}

/// Copies the fixtures and adds the four External Secrets kinds at the supplied version.
pub fn copy_with_external_secrets(from: &Path, to: &Path, version: &str) -> Result<()> {
    use flint_core::external_secrets::EsKind;
    let resources = EsKind::ALL.map(|kind| AddOnResource {
        resource: kind.plural(),
        kind: kind.kind(),
        singular: kind.plural().strip_suffix('s').expect("plural"),
        namespaced: kind.namespaced(),
    });
    copy_with_add_on(
        from,
        to,
        &external_secrets_gvr(version, EsKind::ExternalSecret),
        &resources,
    )
}

/// An External Secrets resource for the fake API with the given status.
pub fn external_secrets_object(
    version: &str,
    kind: flint_core::external_secrets::EsKind,
    name: &str,
    status: Value,
) -> Value {
    let mut object = serde_json::json!({
        "apiVersion": format!("{}/{version}", flint_core::external_secrets::GROUP),
        "kind": kind.kind(),
        "metadata": {"name": name, "uid": format!("{}-{name}", kind.plural()), "resourceVersion": "1"},
        "status": status,
    });
    if kind.namespaced() {
        object["metadata"]["namespace"] = serde_json::json!("demo");
    }
    object
}

/// A Helm release record as Helm stores it: `record`'s JSON, gzipped, in base64.
pub fn helm_record_text(record: &Value) -> String {
    use base64::Engine as _;
    use std::io::Write as _;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(record.to_string().as_bytes())
        .and_then(|()| gz.flush())
        .expect("gzip in memory");
    base64::engine::general_purpose::STANDARD.encode(gz.finish().expect("gzip in memory"))
}

/// The storage object of revision `version` of Helm release `release` in `namespace`, as Helm's
/// Secret driver writes it, holding `record` ([`helm_record_text`]). Add it with
/// `set_object(&Gvr::core("secrets"), ..)`.
pub fn helm_release_secret(
    namespace: &str,
    release: &str,
    version: u64,
    status: &str,
    record: &Value,
) -> Value {
    use base64::Engine as _;
    let text = helm_record_text(record);
    let mut object = helm_storage_object(namespace, release, version, status, "Secret");
    object["type"] = "helm.sh/release.v1".into();
    // A Secret's data is base64 on the wire, once more.
    object["data"] =
        serde_json::json!({"release": base64::engine::general_purpose::STANDARD.encode(text)});
    object
}

/// [`helm_release_secret`] as Helm's ConfigMap driver writes it.
pub fn helm_release_config_map(
    namespace: &str,
    release: &str,
    version: u64,
    status: &str,
    record: &Value,
) -> Value {
    let mut object = helm_storage_object(namespace, release, version, status, "ConfigMap");
    object["data"] = serde_json::json!({"release": helm_record_text(record)});
    object
}

fn helm_storage_object(
    namespace: &str,
    release: &str,
    version: u64,
    status: &str,
    kind: &str,
) -> Value {
    let name = format!("sh.helm.release.v1.{release}.v{version}");
    serde_json::json!({
        "apiVersion": "v1",
        "kind": kind,
        "metadata": {
            "name": name,
            "namespace": namespace,
            "uid": format!("{namespace}-{name}"),
            "resourceVersion": "1",
            "creationTimestamp": "2026-11-23T10:00:00Z",
            "labels": {
                "owner": "helm",
                "name": release,
                "version": version.to_string(),
                "status": status,
            },
        },
    })
}

/// Copies the fixtures and adds one group, at the group and version of `group`, serving
/// `resources` with no objects.
fn copy_with_add_on(
    from: &Path,
    to: &Path,
    group: &Gvr,
    resources: &[AddOnResource],
) -> Result<()> {
    copy_tree(from, to)?;
    let layout = Layout::new(to);
    let discovery = layout.discovery_groups();
    let mut groups = read_json(&discovery)?;
    let Some(items) = groups["items"].as_array_mut() else {
        bail!("{} has no items", discovery.display());
    };
    let listed: Vec<Value> = resources
        .iter()
        .map(|r| {
            serde_json::json!({
                "resource": r.resource,
                "responseKind": {"group": group.group, "kind": r.kind, "version": group.version},
                "scope": if r.namespaced { "Namespaced" } else { "Cluster" },
                "singularResource": r.singular,
                "verbs": ["delete", "deletecollection", "get", "list", "patch", "create",
                          "update", "watch"],
            })
        })
        .collect();
    items.push(serde_json::json!({
        "metadata": {"name": group.group},
        "versions": [{"freshness": "Current", "version": group.version, "resources": listed}],
    }));
    write_json(&discovery, &groups)?;
    for r in resources {
        let gvr = Gvr::new(&group.group, &group.version, r.resource);
        write_json(
            &layout.table(&gvr),
            &serde_json::json!({
                "apiVersion": "meta.k8s.io/v1",
                "kind": "Table",
                "metadata": {"resourceVersion": "1"},
                "columnDefinitions": [
                    {"name": "Name", "type": "string", "format": "name", "priority": 0},
                    {"name": "Age", "type": "date", "format": "", "priority": 0},
                ],
                "rows": [],
            }),
        )?;
        write_json(
            &layout.objects(&gvr),
            &serde_json::json!({
                "apiVersion": format!("{}/{}", group.group, group.version),
                "kind": format!("{}List", r.kind),
                "metadata": {"resourceVersion": "1"},
                "items": [],
            }),
        )?;
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("listing {}", from.display()))? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("copying to {}", target.display()))?;
        }
    }
    Ok(())
}

fn load_by_gvr(dir: &Path) -> Result<BTreeMap<Gvr, Value>> {
    let mut map = BTreeMap::new();
    for file in json_files(dir)? {
        let rel = file.strip_prefix(dir).unwrap_or(&file);
        let Some(gvr) = Gvr::from_relative(rel) else {
            bail!("unexpected fixture file {}", file.display());
        };
        map.insert(gvr, read_json(&file)?);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_copy_with_karpenter_serves_node_pools_and_claims_and_keeps_the_rest() {
        let to = tempfile::tempdir().unwrap();
        copy_with_karpenter(Path::new(FIXTURES_DIR), to.path()).unwrap();
        let fixtures = Fixtures::load(&Layout::new(to.path())).unwrap();
        for gvr in [node_pools(), node_claims()] {
            assert!(fixtures.resources.get(&gvr).is_some_and(|r| !r.namespaced));
        }
        assert!(fixtures.resources.get(&Gvr::core("pods")).is_some());
    }

    #[test]
    fn a_copy_with_keda_serves_scaled_objects_and_keeps_the_rest() {
        let to = tempfile::tempdir().unwrap();
        copy_with_keda(Path::new(FIXTURES_DIR), to.path()).unwrap();
        let fixtures = Fixtures::load(&Layout::new(to.path())).unwrap();
        assert!(fixtures.resources.get(&scaled_objects()).is_some());
        assert!(fixtures.resources.get(&Gvr::core("pods")).is_some());
    }

    #[test]
    fn paths_round_trip_and_name_the_core_group() {
        let layout = Layout::new("/f");
        let pods = Gvr::core("pods");
        assert_eq!(
            layout.table(&pods),
            PathBuf::from("/f/tables/core/v1/pods.json")
        );
        let deployments = Gvr::new("apps", "v1", "deployments");
        assert_eq!(
            layout.objects(&deployments),
            PathBuf::from("/f/objects/apps/v1/deployments.json")
        );
        assert_eq!(
            Gvr::from_relative(Path::new("core/v1/pods.json")),
            Some(pods.clone())
        );
        assert_eq!(Gvr::from_relative(Path::new("v1/pods.json")), None);
        assert_eq!(pods.api_version(), "v1");
        assert_eq!(
            pods.collection_path(Some("demo")),
            "/api/v1/namespaces/demo/pods"
        );
        assert_eq!(
            deployments.collection_path(None),
            "/apis/apps/v1/deployments"
        );
        assert_eq!(deployments.to_string(), "apps/v1/deployments");
    }

    #[test]
    fn writes_and_reads_back_json_trees() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        let pods = Gvr::core("pods");
        write_json(&layout.table(&pods), &json!({"kind": "Table"})).unwrap();
        write_json(&layout.objects(&pods), &json!({"kind": "PodList"})).unwrap();
        let text = fs::read_to_string(layout.table(&pods)).unwrap();
        assert!(text.ends_with("}\n") && text.lines().count() == 3);
        let doc = layout.openapi_document("apis/apps/v1");
        write_compact_json(&doc, &json!({"a": {"b": 1}})).unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), "{\"a\":{\"b\":1}}\n");
        let tables = load_by_gvr(&dir.path().join("tables")).unwrap();
        assert_eq!(tables[&pods]["kind"], "Table");
        assert!(json_files(&dir.path().join("missing")).unwrap().is_empty());
        fs::write(dir.path().join("tables/stray.json"), "{}").unwrap();
        assert!(load_by_gvr(&dir.path().join("tables")).is_err());
    }

    #[test]
    fn the_committed_fixtures_load() {
        let fixtures = Fixtures::shared_default().unwrap();
        assert!(Arc::ptr_eq(&fixtures, &Fixtures::shared_default().unwrap()));
        assert_eq!(fixtures.version["major"], "1");
        assert!(fixtures.tables.contains_key(&Gvr::core("pods")));
        assert!(fixtures.resources.get(&Gvr::core("pods")).is_some());
        assert!(
            fixtures
                .objects
                .contains_key(&Gvr::new("apps", "v1", "deployments"))
        );
        assert!(!fixtures.openapi.is_empty());
    }
}
