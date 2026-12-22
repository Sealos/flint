//! M3 user paths for the write actions (UP-53, UP-54, UP-55, UP-92), read from the fake API
//! server's write recorder.
//!
//! Every test turns on `protect_local_clusters`, and the ones that write unlock the cluster
//! through its dialog, so none depends on the default protection of a loopback address.

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, Test};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{FakeApiServer, Gvr, Options, WriteRecord};
use http::Method;
use serde_json::{Value, json};

use crate::support::*;

const PODINFO: &str = "/apis/apps/v1/namespaces/demo/deployments/podinfo";
const RESTARTED_AT: &str = "/spec/template/metadata/annotations/kubectl.kubernetes.io~1restartedAt";
/// The row menu's resource actions on a Deployment.
const DEPLOYMENT_WRITES: [&str; 3] = ["Scale…", "Rollout Restart…", "Delete…"];
/// A node the protection test adds, already cordoned.
const CORDONED: &str = "cordoned-node";

/// Selects `name` in `demo` and opens the confirmation of `action` once the registry offers it
/// (a write still running on the object holds it back): returns what the dialog says.
fn confirmation(app: &App, name: &str, action: &str) -> Result<String> {
    select(app, Some("demo"), name)?;
    open_dialog(app, action)
}

/// Asserts the registry does not offer `action` and that dispatching it anyway is refused.
fn assert_refused(app: &App, action: &str) -> Result<()> {
    assert!(!offered(app, action)?, "{action} is offered");
    assert!(app.dispatch(action, Value::Null).is_err(), "{action} ran");
    Ok(())
}

/// Adds a copy of the object `name` called `copy`, with its own uid and `change` applied.
fn add_copy(
    fake: &FakeApiServer,
    gvr: &Gvr,
    namespace: Option<&str>,
    name: &str,
    copy: &str,
    change: impl FnOnce(&mut Value),
) -> Result<()> {
    let mut object = fake
        .object(gvr, namespace, name)
        .with_context(|| format!("no {name}"))?;
    object["metadata"]["name"] = copy.into();
    object["metadata"]["uid"] = format!("uid-{copy}").into();
    change(&mut object);
    fake.set_object(gvr, object);
    Ok(())
}

/// Opens the scale dialog of `name`, enters `count` and continues: returns the confirmation's
/// text, which names the new count.
fn scale_review(app: &App, name: &str, count: u32) -> Result<String> {
    confirmation(app, name, "workspace::ScaleObject")?;
    app.press_key("secondary-a")?;
    app.type_text(&count.to_string())?;
    app.dispatch("ui::Confirm", Value::Null)?;
    let state = app.wait_for("/dialog/text", Contains(format!("to {count}.").into()))?;
    Ok(state["dialog"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// What the row menu says under a resource action refused because the cluster is protected; the
/// Unlock entry after it names the cluster.
const PROTECTED_NOTE: &str = "Protected: read-only until unlocked";

/// Right-clicks the row `name`, waits until the one open menu lists each of `entries` (the
/// fields an entry must have: its `label`, `enabled` and `reason`), and closes it.
fn assert_row_menu(app: &App, name: &str, entries: &[Value]) -> Result<()> {
    let state = app.state()?;
    let row = state["list"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name))
        .and_then(|r| r["id"].as_str())
        .with_context(|| format!("no row {name}"))?
        .to_owned();
    app.right_click(&row)?;
    for entry in entries {
        app.wait_for("/menu/entries", Any(entry.clone()))?;
    }
    app.press_key("escape")?;
    app.wait_for("/menu", Equals(Value::Null))?;
    Ok(())
}

/// [`assert_row_menu`] on a protected cluster: each of `labels` is disabled with
/// [`PROTECTED_NOTE`], and the same menu offers to unlock `context`.
fn assert_protected_menu(app: &App, context: &str, name: &str, labels: &[&str]) -> Result<()> {
    let mut entries: Vec<Value> = labels
        .iter()
        .map(|label| json!({"label": label, "enabled": false, "reason": PROTECTED_NOTE}))
        .collect();
    entries.push(json!({"label": format!("Unlock {context}\u{2026}"), "enabled": true}));
    assert_row_menu(app, name, &entries)
}

fn assert_names(text: &str, cluster: &TestCluster, name: &str) {
    for part in [
        format!("Context: {}", cluster.context),
        cluster.server.clone(),
        "Namespace: demo".to_owned(),
        name.to_owned(),
    ] {
        assert!(text.contains(&part), "no {part} in {text}");
    }
}

/// The one write sent since `before` writes: not a dry run, and successful.
fn one_write(writes: &[WriteRecord], before: usize) -> &WriteRecord {
    let new = &writes[before..];
    assert_eq!(new.len(), 1, "{new:?}");
    assert!(!new[0].is_dry_run(), "{:?}", new[0]);
    assert!(
        new[0].status.is_some_and(|code| (200..300).contains(&code)),
        "{:?}",
        new[0]
    );
    &new[0]
}

// covers UP-53, UP-92
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_53_destructive_actions_confirm() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = launch_protected(&cluster)?;
    lift_protection(&app, &cluster.context, "UnlockCluster", "unlocked")?;
    open_live(&app, "deployments", 5)?;

    // Delete: Escape and Enter both cancel it, and nothing is sent before Confirm; Confirm deletes
    // the version reviewed.
    for key in ["escape", "enter"] {
        let text = confirmation(&app, "web", "workspace::DeleteObject")?;
        assert_names(&text, &cluster, "web");
        assert!(fake.writes().is_empty(), "{:?}", fake.writes());
        dismiss(&app, key)?;
        assert!(fake.writes().is_empty(), "{key}: {:?}", fake.writes());
    }
    let deployments = fake.gvr("deployments");
    let web = fake
        .object(&deployments, Some("demo"), "web")
        .context("no web")?;
    confirmation(&app, "web", "workspace::DeleteObject")?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    let writes = answered(fake, 1)?;
    let delete = one_write(&writes, 0);
    assert_eq!(delete.method, Method::DELETE);
    assert_eq!(delete.path, "/apis/apps/v1/namespaces/demo/deployments/web");
    // Only the version reviewed is deleted.
    let sent: Value = serde_json::from_slice(&delete.body)?;
    assert_eq!(
        sent["preconditions"]["uid"], web["metadata"]["uid"],
        "{sent}"
    );
    assert_eq!(
        sent["preconditions"]["resourceVersion"], web["metadata"]["resourceVersion"],
        "{sent}"
    );
    app.wait_for("/list/rows", Test::at_most(4))?;

    // Delete after a change: podinfo changes (a status update) while its confirmation is open.
    // Confirm deletes nothing and reviews it again, saying it changed; that review is cancelled.
    confirmation(&app, "podinfo", "workspace::DeleteObject")?;
    let mut changed = fake
        .object(&deployments, Some("demo"), "podinfo")
        .context("no podinfo")?;
    changed["metadata"]["resourceVersion"] = "9001".into();
    changed["status"]["observedGeneration"] = 9001.into();
    fake.set_object(&deployments, changed);
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for(
        "/dialog/text",
        Contains("podinfo changed since the last review".into()),
    )?;
    assert_eq!(
        fake.writes().len(),
        1,
        "no delete sent: {:?}",
        fake.writes()
    );
    dismiss(&app, "escape")?;
    assert_eq!(fake.writes().len(), 1, "{:?}", fake.writes());
    assert!(fake.object(&deployments, Some("demo"), "podinfo").is_some());

    // Rollout restart: cancelled, then sent once, to podinfo alone.
    let stored = || fake.object(&deployments, Some("demo"), "podinfo");
    let original = stored().context("no podinfo")?;
    assert!(original.pointer(RESTARTED_AT).is_none(), "{original}");
    assert_ne!(original.pointer("/spec/replicas"), Some(&json!(5)));
    let before = fake.writes().len();
    let text = confirmation(&app, "podinfo", "workspace::RestartObject")?;
    assert_names(&text, &cluster, "podinfo");
    dismiss(&app, "escape")?;
    assert_eq!(fake.writes().len(), before);
    confirmation(&app, "podinfo", "workspace::RestartObject")?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    let writes = answered(fake, before + 1)?;
    let restart = one_write(&writes, before);
    assert_eq!(restart.method, Method::PATCH);
    assert_eq!(restart.path, PODINFO);
    let restarted = stored().context("no podinfo")?;
    assert!(
        restarted
            .pointer(RESTARTED_AT)
            .is_some_and(Value::is_string),
        "{restarted}"
    );

    // Scale: the count comes first, then a confirmation showing it; only that one writes.
    let before = writes.len();
    let text = scale_review(&app, "podinfo", 5)?;
    assert_names(&text, &cluster, "podinfo");
    assert_eq!(fake.writes().len(), before, "nothing before Confirm");
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    let writes = answered(fake, before + 1)?;
    let scale = one_write(&writes, before);
    assert_eq!(scale.method, Method::PATCH);
    assert_eq!(scale.path, format!("{PODINFO}/scale"));
    let scaled = stored().context("no podinfo")?;
    assert_eq!(
        scaled.pointer("/spec/replicas"),
        Some(&json!(5)),
        "{scaled}"
    );

    // Scale to zero: cancelled at the count, and at the confirmation (which names the object and
    // says every pod stops) by Escape and by Enter alike; nothing is sent until Confirm, then one
    // write.
    let before = writes.len();
    confirmation(&app, "podinfo", "workspace::ScaleObject")?;
    dismiss(&app, "escape")?;
    assert_eq!(fake.writes().len(), before, "cancelled at the count");
    for key in ["escape", "enter"] {
        let text = scale_review(&app, "podinfo", 0)?;
        assert_names(&text, &cluster, "podinfo");
        assert!(text.contains("Replicas: 5 to 0."), "{text}");
        assert!(text.contains("Every pod of this workload stops."), "{text}");
        assert_eq!(fake.writes().len(), before, "nothing before Confirm");
        dismiss(&app, key)?;
        assert_eq!(
            fake.writes().len(),
            before,
            "{key} cancelled the confirmation"
        );
        assert_eq!(
            stored().context("no podinfo")?.pointer("/spec/replicas"),
            Some(&json!(5)),
            "{key}"
        );
    }
    scale_review(&app, "podinfo", 0)?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    let writes = answered(fake, before + 1)?;
    let zero = one_write(&writes, before);
    assert_eq!(zero.method, Method::PATCH);
    assert_eq!(zero.path, format!("{PODINFO}/scale"));
    let scaled = stored().context("no podinfo")?;
    assert_eq!(
        scaled.pointer("/spec/replicas"),
        Some(&json!(0)),
        "{scaled}"
    );
    // After quitting, so a repeated write would have arrived.
    app.quit()?;
    assert_eq!(fake.writes().len(), 4, "{:?}", fake.writes());
    Ok(())
}

/// Waits until the open confirmation takes keys: half a second after it was first seen, in frames.
/// Each state read draws one, as a window behind others gets none of its own.
fn wait_for_keys(app: &App) -> Result<()> {
    for _ in 0..12 {
        app.state()?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(())
}

// covers UP-53
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_53_enter_confirms_a_reversible_action() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = launch_protected(&cluster)?;
    lift_protection(&app, &cluster.context, "UnlockCluster", "unlocked")?;
    open_live(&app, "deployments", 5)?;

    // A restart and a scale to a non-zero count can be undone, so Enter confirms them: the
    // dialog's opening focus must not put it on Cancel.
    let before = fake.writes().len();
    confirmation(&app, "podinfo", "workspace::RestartObject")?;
    assert_eq!(fake.writes().len(), before, "nothing before Enter");
    wait_for_keys(&app)?;
    app.press_key("enter")?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    let writes = answered(fake, before + 1)?;
    assert_eq!(one_write(&writes, before).path, PODINFO);

    let before = writes.len();
    scale_review(&app, "podinfo", 5)?;
    wait_for_keys(&app)?;
    app.press_key("enter")?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    let writes = answered(fake, before + 1)?;
    assert_eq!(one_write(&writes, before).path, format!("{PODINFO}/scale"));
    app.quit()?;
    Ok(())
}

// covers UP-54
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_54_protected_cluster_is_read_only() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let nodes = fake.gvr("nodes");
    let node = fake.rows(&nodes)[0].name().to_owned();
    add_copy(fake, &nodes, None, &node, CORDONED, |object| {
        object["spec"]["unschedulable"] = true.into();
    })?;
    let context = cluster.context.as_str();
    let app = launch_protected(&cluster)?;

    // Each action is unavailable, dispatching it anyway is refused, and the row menu says why.
    open_live(&app, "nodes", 2)?;
    select(&app, None, &node)?;
    for action in ["workspace::CordonNode", "workspace::DrainNode"] {
        assert_refused(&app, action)?;
    }
    assert_protected_menu(&app, context, &node, &["Cordon…", "Drain…"])?;
    select(&app, None, CORDONED)?;
    assert_refused(&app, "workspace::UncordonNode")?;
    assert_protected_menu(&app, context, CORDONED, &["Uncordon…"])?;
    open_live(&app, "deployments", 5)?;
    select(&app, Some("demo"), "web")?;
    for action in [
        "workspace::ScaleObject",
        "workspace::RestartObject",
        "workspace::DeleteObject",
    ] {
        assert_refused(&app, action)?;
    }
    assert_protected_menu(&app, context, "web", &DEPLOYMENT_WRITES)?;
    select(&app, Some("demo"), "web")?;

    // The YAML editor is refused too, saying why.
    app.dispatch("detail::ShowYaml", Value::Null)?;
    app.wait_for("/detail/edit_blocked", Contains("protected".into()))?;
    assert!(app.dispatch("detail::EditYaml", Value::Null).is_err());
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());

    // Protection was the reason: unlocked, the same actions are offered, in the menu too.
    lift_protection(&app, context, "UnlockCluster", "unlocked")?;
    for action in [
        "workspace::ScaleObject",
        "workspace::RestartObject",
        "workspace::DeleteObject",
    ] {
        wait_offered(&app, action)?;
    }
    let enabled: Vec<Value> = DEPLOYMENT_WRITES
        .iter()
        .map(|label| json!({"label": label, "enabled": true, "reason": null}))
        .collect();
    assert_row_menu(&app, "web", &enabled)?;
    open_live(&app, "nodes", 2)?;
    select(&app, None, &node)?;
    for action in ["workspace::CordonNode", "workspace::DrainNode"] {
        wait_offered(&app, action)?;
    }
    select(&app, None, CORDONED)?;
    wait_offered(&app, "workspace::UncordonNode")?;
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    // After quitting, so a write still on its way would have arrived.
    app.quit()?;
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    Ok(())
}

// covers UP-55: an unlock and a trust are pinned to the server: a re-pointed context is protected
// again, its writes are refused on the new server, and nothing is written to either server.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_55_repointing_protects_again() -> Result<()> {
    const ONLY_ON_SECOND: &str = "only-on-second";
    const WRITES: [&str; 3] = [
        "workspace::ScaleObject",
        "workspace::RestartObject",
        "workspace::DeleteObject",
    ];
    for (action, protection) in [("UnlockCluster", "unlocked"), ("TrustCluster", "trusted")] {
        let cluster = TestCluster::fake(Options::default())?;
        let fake = cluster.fake_server().expect("a fake server");
        let other = FakeApiServer::start_blocking(Options::default())?;
        let deployments = other.gvr("deployments");
        add_copy(
            &other,
            &deployments,
            Some("demo"),
            "web",
            ONLY_ON_SECOND,
            |_| {},
        )?;
        let app = launch_protected(&cluster)?;
        lift_protection(&app, &cluster.context, action, protection)?;

        // Lifted: the first server's object offers every write.
        open_live(&app, "deployments", 5)?;
        select(&app, Some("demo"), "web")?;
        for write in WRITES {
            wait_offered(&app, write)?;
        }

        app.edit_kubeconfig([&cluster.kubeconfig], || {
            other.write_kubeconfig(&cluster.kubeconfig, None)
        })?;
        app.wait_for(
            "/clusters",
            Any(json!({"name": cluster.context, "protection": "protected"})),
        )?;

        // The app reconnects by itself. Views can open again once it has reached the second
        // server, and the row only that server has shows the list reads from it.
        until(
            "a request to the second server",
            || other.requests().len(),
            |count| *count > 0,
        )?;
        app.wait_for(
            "/clusters",
            Any(json!({"name": cluster.context, "connection": "connected"})),
        )?;
        app.wait_for("/nav/status", Equals("ready".into()))?;
        until(
            "the deployments view",
            || app.open_view("deployments").is_ok(),
            |opened| *opened,
        )?;
        app.wait_for("/list/rows", Any(json!({"name": ONLY_ON_SECOND})))?;
        select(&app, Some("demo"), ONLY_ON_SECOND)?;
        for write in WRITES {
            assert_refused(&app, write)?;
        }

        // Protection was the reason: lifted for this server, the same object offers them.
        lift_protection(&app, &cluster.context, action, protection)?;
        for write in WRITES {
            wait_offered(&app, write)?;
        }

        assert!(fake.writes().is_empty(), "{action}: {:?}", fake.writes());
        assert!(other.writes().is_empty(), "{action}: {:?}", other.writes());
        // After quitting, so a write still on its way would have arrived.
        app.quit()?;
        assert!(fake.writes().is_empty(), "{action}: {:?}", fake.writes());
        assert!(other.writes().is_empty(), "{action}: {:?}", other.writes());
    }
    Ok(())
}
