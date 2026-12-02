//! What the External Secrets tests against the fake API server share: a server serving the
//! operator's kinds.

use std::path::Path;

use flint_e2e::fake_api::fixtures;
use serde_json::json;

/// The operator's API group.
pub const GROUP: &str = "external-secrets.io";

/// The committed fixtures plus the operator's four kinds, served at `v1` (preferred) and
/// `v1beta1`, as a cluster with the operator's CRDs installed.
pub fn fixtures_with_operator(dir: &Path) {
    copy_dir(Path::new(fixtures::FIXTURES_DIR), dir);
    let resource = |plural: &str, kind: &str, scope: &str, version: &str| {
        json!({
            "resource": plural,
            "responseKind": {"group": GROUP, "kind": kind, "version": version},
            "scope": scope,
            "singularResource": kind.to_lowercase(),
            "verbs": ["delete", "deletecollection", "get", "list", "patch", "create",
                "update", "watch"],
        })
    };
    let version = |version: &str| {
        json!({
            "freshness": "Current",
            "version": version,
            "resources": [
                resource("externalsecrets", "ExternalSecret", "Namespaced", version),
                resource("clusterexternalsecrets", "ClusterExternalSecret", "Cluster", version),
                resource("secretstores", "SecretStore", "Namespaced", version),
                resource("clustersecretstores", "ClusterSecretStore", "Cluster", version),
            ],
        })
    };
    let path = dir.join("discovery/apis.json");
    let mut groups = fixtures::read_json(&path).unwrap();
    groups["items"].as_array_mut().unwrap().push(json!({
        "metadata": {"name": GROUP},
        "versions": [version("v1"), version("v1beta1")],
    }));
    fixtures::write_json(&path, &groups).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

