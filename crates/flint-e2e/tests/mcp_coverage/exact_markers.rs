//! UP-14 and UP-15 together: what a scope that names Secrets still hides, and the exact markers
//! and count a full object read carries.

use anyhow::Result;
use flint_core::activity::{self, Outcome};
use serde_json::json;

use crate::support::{EXPOSED, NAMESPACE, Setup};

const SECRET_DATA: &str = "cGxhY2Vob2xkZXItc2NvcGVk";
const SECRET_TEXT: &str = "placeholder-scoped-text";
const ANNOTATION_TOKEN: &str = "placeholder-annotation-token";
const ARG_PASSWORD: &str = "placeholder-arg-password";
const ENV_PASSWORD: &str = "placeholder-env-password";
/// Held by variables whose names mark them as credentials, and shaped like nothing.
const NAMED_VALUE: &str = "hunter2";

fn plant_secret(setup: &Setup, namespace: &str, name: &str) {
    setup.api.set_object(
        &setup.api.gvr("secrets"),
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": name, "namespace": namespace},
            "type": "Opaque",
            "data": {"password": SECRET_DATA},
            "stringData": {"token": SECRET_TEXT},
        }),
    );
}

// covers UP-14 and UP-15: a scope that names `secrets` lets an agent read the object with every
// value masked, and still refuses a Secret in another namespace.
#[test]
fn up_15_a_secret_in_scope_is_read_with_every_value_masked() -> Result<()> {
    let setup = Setup::exposed()?;
    plant_secret(&setup, NAMESPACE, "held");
    plant_secret(&setup, "kube-system", "held");
    setup.expose(&[NAMESPACE], &["secrets"])?;
    let mut mcp = setup.mcp()?;

    let got = mcp.call(
        "get_resource",
        json!({"cluster": EXPOSED, "kind": "secrets", "namespace": NAMESPACE, "name": "held"}),
    )?;
    assert!(!got.is_error, "{}", got.text);
    for value in [SECRET_DATA, SECRET_TEXT] {
        assert!(!got.text.contains(value), "{}", got.text);
    }
    assert!(got.text.contains("name: held"), "{}", got.text);
    assert!(got.text.contains("password: <redacted>"), "{}", got.text);
    assert!(got.text.contains("token: <redacted>"), "{}", got.text);

    let listed = mcp.call(
        "list_resources",
        json!({"cluster": EXPOSED, "kind": "secrets", "namespace": NAMESPACE}),
    )?;
    assert!(!listed.is_error, "{}", listed.text);
    for value in [SECRET_DATA, SECRET_TEXT] {
        assert!(!listed.text.contains(value), "{}", listed.text);
    }

    let outside = mcp.call(
        "get_resource",
        json!({"cluster": EXPOSED, "kind": "secrets", "namespace": "kube-system", "name": "held"}),
    )?;
    assert!(outside.is_error, "{}", outside.text);
    assert!(
        outside.text.contains("outside the scope"),
        "{}",
        outside.text
    );

    let records = activity::read(&setup.scratch.config_dir());
    let outcomes: Vec<_> = records.iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, [Outcome::Ok, Outcome::Ok, Outcome::Denied]);
    Ok(())
}

// covers UP-15: a pod read through `get_resource` replaces a credential in an annotation, in a
// container argument and in an environment value with its marker, reports how many, and keeps
// the rest of each value as written.
#[test]
fn up_15_an_object_read_carries_exact_markers_and_the_count() -> Result<()> {
    let setup = Setup::exposed()?;
    setup.api.set_object(
        &setup.api.gvr("pods"),
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "holder",
                "namespace": NAMESPACE,
                "annotations": {"example.io/note": format!("Authorization: Bearer {ANNOTATION_TOKEN} kept")},
            },
            "spec": {"containers": [{
                "name": "web",
                "image": "example.io/app:1.0",
                "args": [format!("--password={ARG_PASSWORD}"), "--port=80"],
                "env": [
                    {"name": "DB", "value": format!("password={ENV_PASSWORD} host=db")},
                    {"name": "DB_PASSWORD", "value": NAMED_VALUE},
                    {"name": "AWS_SECRET_ACCESS_KEY", "value": NAMED_VALUE},
                    {"name": "LOG_LEVEL", "value": "debug"},
                    {"name": "FROM_SECRET", "valueFrom": {"secretKeyRef": {"name": "held", "key": "k"}}},
                ],
            }]},
        }),
    );
    let mut mcp = setup.mcp()?;

    let got = mcp.call(
        "get_resource",
        json!({"cluster": EXPOSED, "kind": "pod", "namespace": NAMESPACE, "name": "holder"}),
    )?;
    assert!(!got.is_error, "{}", got.text);
    for value in [ANNOTATION_TOKEN, ARG_PASSWORD, ENV_PASSWORD, NAMED_VALUE] {
        assert!(!got.text.contains(value), "{value}: {}", got.text);
    }
    assert!(
        got.text.contains("Bearer [REDACTED:authorization] kept"),
        "{}",
        got.text
    );
    assert!(
        got.text.contains("--password=[REDACTED:password]"),
        "{}",
        got.text
    );
    assert!(got.text.contains("--port=80"), "{}", got.text);
    assert!(
        got.text.contains("password=[REDACTED:password] host=db"),
        "{}",
        got.text
    );
    // Hidden by name, whatever the value; a harmless variable and a reference stay as written.
    let variable = |name: &str, value: &str| format!("- name: {name}\n      value: {value}");
    assert!(
        got.text
            .contains(&variable("DB_PASSWORD", "\"[REDACTED:password]\"")),
        "{}",
        got.text
    );
    assert!(
        got.text
            .contains(&variable("AWS_SECRET_ACCESS_KEY", "\"[REDACTED:secret]\"")),
        "{}",
        got.text
    );
    assert!(
        got.text.contains(&variable("LOG_LEVEL", "debug")),
        "{}",
        got.text
    );
    assert!(got.text.contains("secretKeyRef"), "{}", got.text);
    assert!(got.text.starts_with("# redacted=5\n"), "{}", got.text);
    Ok(())
}
