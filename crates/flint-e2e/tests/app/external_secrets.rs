//! The External Secrets screens in the app, against the fake API server (UP-129, UP-131): of one
//! cluster and of a set, in a wide window and at the narrowest one, where a failure's reason must
//! still be readable without opening its row. The screenshots are for looking at; what the screens
//! say is asserted here and, in full, by the app's view tests.

use std::path::Path;

use anyhow::Result;
use flint_core::external_secrets::EsKind;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::fixtures::{
    FIXTURES_DIR, copy_with_external_secrets, external_secrets_gvr, external_secrets_object,
};
use flint_e2e::fake_api::{FakeApiServer, Options};
use flint_e2e::scratch::Scratch;
use serde_json::{Value, json};

use crate::support::*;

const A: &str = TwoClusters::A;
const B: &str = TwoClusters::B;
/// More than one refresh takes, so the button says it takes part.
const BEHIND_A: usize = 130;

/// `failing` ExternalSecrets behind the store `vault`, which is not ready where `broken`.
fn seed(server: &FakeApiServer, failing: usize, broken: bool) {
    let ready = |ready: bool, reason: &str| {
        json!({"conditions": [{"type": "Ready", "status": if ready { "True" } else { "False" },
                               "reason": reason, "lastTransitionTime": "2026-01-01T00:00:00Z"}]})
    };
    let set = |kind: EsKind, name: &str, status: Value, spec: Value| {
        let mut object = external_secrets_object("v1", kind, name, status);
        object["spec"] = spec;
        server.set_object(&external_secrets_gvr("v1", kind), object);
    };
    set(
        EsKind::SecretStore,
        "vault",
        ready(!broken, "InvalidProviderConfig"),
        json!({"provider": {"vault": {}}}),
    );
    for n in 0..failing {
        set(
            EsKind::ExternalSecret,
            &format!("payments-gateway-credentials-{n:03}"),
            ready(false, "SecretSyncedError"),
            json!({"secretStoreRef": {"name": "vault"}, "refreshInterval": "1h"}),
        );
    }
}

fn clusters(fixtures: &Path) -> Result<TwoClusters> {
    copy_with_external_secrets(Path::new(FIXTURES_DIR), fixtures, "v1")?;
    let options = || Options {
        fixtures: fixtures.to_owned(),
        ..Options::default()
    };
    let two = TwoClusters::with_options(options(), options())?;
    // Its many failures stay behind the closed store, so the stores table is in view.
    seed(&two.a, BEHIND_A, true);
    seed(&two.b, 3, true);
    Ok(two)
}

fn shots(app: &App, name: &str) -> Result<()> {
    for width in [1440.0, 1000.0, 760.0] {
        app.request("resize_window", json!({"width": width, "height": 800}))?;
        app.screenshot(&format!("{name}-{width}"))?;
    }
    Ok(())
}

// covers UP-129, UP-131: one cluster's screen, and what it says of a refresh the cluster stored.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_129_external_secrets_of_one_cluster() -> Result<()> {
    let scratch = Scratch::new()?;
    let two = clusters(&scratch.path().join("fixtures"))?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    app.dispatch("workspace::OpenExternalSecrets", Value::Null)?;
    app.wait_for("/external_secrets/status", Equals("ready".into()))?;
    app.wait_for(
        "/external_secrets/attention",
        Any(json!({"name": "vault", "hidden_behind": BEHIND_A})),
    )?;
    shots(&app, "up129-external-secrets")?;

    app.dispatch(
        "workspace::RefreshExternalSecretsBehindStore",
        json!({"kind": "SecretStore", "namespace": "demo", "name": "vault",
               "cluster": A, "server": two.a.url()}),
    )?;
    app.wait_for("/dialog/title", Exists(true))?;
    app.request("resize_window", json!({"width": 1440.0, "height": 800}))?;
    app.screenshot("up131-review")?;
    app.click("ok")?;
    app.wait_for("/dialog/title", Contains("Refresh requested".into()))?;
    app.click("ok")?;
    let state = app.wait_for("/external_secrets/refreshes", Test::at_least(1))?;
    let said = state["external_secrets"]["refreshes"][0].to_string();
    // The fake cluster has no operator: nothing ever syncs, so nothing is said to have.
    anyhow::ensure!(
        said.contains("100 waiting for the operator"),
        "asked for, and no more: {said}"
    );
    shots(&app, "up131-asked")
}

// covers UP-129: a set's screen names the cluster of each row beside its reason.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_129_external_secrets_of_a_set() -> Result<()> {
    let scratch = Scratch::new()?;
    let two = clusters(&scratch.path().join("fixtures"))?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    app.dispatch("cluster_sets::ToggleClusterPicking", Value::Null)?;
    app.wait_for("/sets/picking", Equals(true.into()))?;
    for cluster in [A, B] {
        app.mark_selected(cluster);
        app.dispatch(
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )?;
    }
    app.dispatch("cluster_sets::OpenPickedClusters", Value::Null)?;
    app.wait_for("/sets/open", Exists(true))?;
    wait_offered(&app, "workspace::OpenExternalSecrets")?;
    app.dispatch("workspace::OpenExternalSecrets", Value::Null)?;
    // The broken store on the second cluster keeps its row beside the first one's many.
    app.wait_for(
        "/sets/open/external_secrets/attention",
        Any(json!({"cluster": B, "name": "vault"})),
    )?;
    app.wait_for(
        "/sets/open/external_secrets/attention",
        Any(json!({"cluster": A})),
    )?;
    shots(&app, "up129-external-secrets-set")?;

    // Narrowed to one cluster, in the narrowest window: Read by is below its store and opens the
    // combined list.
    app.click("external-secrets-set-member-0/only")?;
    app.wait_for("/sets/open/external_secrets/only", Equals(A.into()))?;
    // Too short for the stores on any screen, so the test scrolls to them.
    app.request("resize_window", json!({"width": 760.0, "height": 700}))?;
    app.screenshot("up129-external-secrets-set-only-760")?;
    let read_by = "external-secrets-set-store-0-secretstores/demo/vault/read-by";
    app.scroll_into_view("external-secrets-set", read_by)?;
    app.click(read_by)?;
    app.wait_for("/sets/open/external_secrets", Exists(false))?;
    app.wait_for(
        "/sets/open/list/kind",
        Equals("externalsecrets.external-secrets.io".into()),
    )?;
    app.wait_for("/sets/open/list/rows", Test::at_least(1))?;
    app.screenshot("up129-external-secrets-set-read-by")?;
    Ok(())
}
