//! `flint-mcp` in a pod with only a mounted ServiceAccount (docs/FLINT-MCP-IN-POD.md): a
//! kubeconfig of that exact shape, a `tokenFile` and a `certificate-authority` file, pinned to
//! the server and limited by scope. The mounted files are stand-ins in a scratch directory.

use anyhow::Result;
use flint_e2e::fake_api::{FakeApiServer, Options};
use flint_e2e::mcp::Mcp;
use flint_e2e::scratch::Scratch;
use serde_json::json;

use crate::support::{NAMESPACE, POD};

const CONTEXT: &str = "pod-api";
const TOKEN: &str = "placeholder-service-account-token";
const OTHER_NAMESPACE: &str = "kube-system";

/// The ServiceAccount-shaped kubeconfig works: reads inside the scope succeed, a read outside
/// it is refused, and the server has no tool that writes.
#[test]
fn a_mounted_token_file_kubeconfig_reads_within_scope_and_cannot_write() -> Result<()> {
    let api = FakeApiServer::start_blocking(Options::default())?;
    let scratch = Scratch::new()?;
    let (token, ca) = (scratch.path().join("token"), scratch.path().join("ca.crt"));
    std::fs::write(&token, TOKEN)?;
    std::fs::write(&ca, api.ca_pem())?;
    let server = api.url();
    let kubeconfig = scratch.path().join("kubeconfig");
    std::fs::write(
        &kubeconfig,
        format!(
            "apiVersion: v1\nkind: Config\ncurrent-context: {CONTEXT}\n\
             clusters:\n- name: {CONTEXT}\n  cluster:\n    server: {server}\n    \
             certificate-authority: {ca}\n\
             users:\n- name: flint-mcp\n  user:\n    tokenFile: {token}\n\
             contexts:\n- name: {CONTEXT}\n  context:\n    cluster: {CONTEXT}\n    \
             user: flint-mcp\n    namespace: {NAMESPACE}\n",
            ca = ca.display(),
            token = token.display(),
        ),
    )?;
    scratch.write_settings(&format!(
        "\n[[ai_exposed_clusters]]\ncontext = \"{CONTEXT}\"\nserver = \"{server}\"\n\
         namespaces = [\"{NAMESPACE}\"]\nkinds = [\"pods\"]\n"
    ))?;
    let mut mcp = Mcp::start(&kubeconfig, &scratch.config_dir())?;

    let listed = mcp.call_json("list_clusters", json!({}))?;
    let row = listed["clusters"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == CONTEXT))
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["reachable"], json!(true), "{listed}");

    let pods = mcp.call_json(
        "list_resources",
        json!({"cluster": CONTEXT, "kind": "pods", "namespace": NAMESPACE}),
    )?;
    assert!(!pods["rows"].as_array().unwrap().is_empty(), "{pods}");
    let object = mcp.call(
        "get_resource",
        json!({"cluster": CONTEXT, "kind": "pods", "namespace": NAMESPACE, "name": POD}),
    )?;
    assert!(
        !object.is_error && object.text.contains(POD),
        "{}",
        object.text
    );
    let logs = mcp.call(
        "get_pod_logs",
        json!({"cluster": CONTEXT, "namespace": NAMESPACE, "pod": POD}),
    )?;
    assert!(!logs.is_error, "{}", logs.text);

    let outside = mcp.call(
        "list_resources",
        json!({"cluster": CONTEXT, "kind": "pods", "namespace": OTHER_NAMESPACE}),
    )?;
    assert!(outside.is_error, "{}", outside.text);
    assert!(
        outside.text.contains("outside the scope"),
        "{}",
        outside.text
    );

    // `get_events` needs the kind of the object each event concerns, which the scope names.
    let events = mcp.call(
        "get_events",
        json!({"cluster": CONTEXT, "namespace": NAMESPACE, "object_kind": "Pod"}),
    )?;
    assert!(!events.is_error, "{}", events.text);

    // Every request carried the mounted token, and pods were only listed in the namespace.
    let bearer = format!("Bearer {TOKEN}");
    let arrived = api.arrivals();
    assert!(!arrived.is_empty());
    for request in &arrived {
        assert_eq!(
            request.authorization.as_deref(),
            Some(bearer.as_str()),
            "{request}"
        );
    }
    let pods_path = format!("/api/v1/namespaces/{NAMESPACE}/pods");
    assert!(arrived.iter().any(|r| r.path == pods_path), "{arrived:?}");
    assert!(
        arrived.iter().all(|r| r.path != "/api/v1/pods"),
        "a cluster-wide pod request: {arrived:?}"
    );

    // Only the read tools exist.
    assert_eq!(
        mcp.tools()?,
        [
            "get_events",
            "get_pod_logs",
            "get_resource",
            "list_clusters",
            "list_resource_kinds",
            "list_resources",
        ]
    );
    Ok(())
}
