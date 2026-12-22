//! UP-103: a Restart from Home's problem list on two clusters only kept watching, which are
//! connected for it and let go of after it, against fake API servers.

use anyhow::{Result, ensure};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::{FakeApiServer, FakePod, Gvr, Options, Rollouts};
use serde_json::{Value, json};

use crate::support::*;

const A: &str = TwoClusters::A;
const B: &str = TwoClusters::B;

/// A StatefulSet `db` in `demo` whose pods crash over and over.
fn crash(fake: &FakeApiServer) {
    let pod = |name: &str| {
        FakePod::new("demo", name, &["app"])
            .owner("StatefulSet", "db")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", "CrashLoopBackOff")
    };
    let uid = pod("db-0").into_json()["metadata"]["ownerReferences"][0]["uid"].clone();
    for name in ["db-0", "db-1"] {
        fake.add_pod(pod(name));
    }
    fake.set_object(
        &Gvr::new("apps", "v1", "statefulsets"),
        json!({
            "apiVersion": "apps/v1", "kind": "StatefulSet",
            "metadata": {"namespace": "demo", "name": "db", "uid": uid, "generation": 1},
            "spec": {"replicas": 2, "template": {"metadata": {}}},
            "status": {"observedGeneration": 1, "replicas": 2, "readyReplicas": 2},
        }),
    );
}

fn written(fake: &FakeApiServer) -> usize {
    let writes = fake.writes();
    writes
        .iter()
        .filter(|w| !w.query.contains("dryRun=All"))
        .count()
}

fn restart(app: &App) -> Result<()> {
    app.dispatch(
        "workspace::FleetFromHomeProblem",
        json!({
            "action": "restart", "kind": "statefulsets", "namespace": "demo", "name": "db",
            "clusters": [A, B],
        }),
    )?;
    app.wait_for(
        "/dialog/title",
        Equals("Restart db: connect its clusters".into()),
    )?;
    Ok(())
}

fn wait_for_state(app: &App, wanted: &str) -> Result<()> {
    for cluster in [A, B] {
        app.wait_for(
            "/clusters",
            Any(json!({"name": cluster, "connection": wanted})),
        )?;
    }
    Ok(())
}

// covers UP-103: neither cluster is selected before, during or after the run; cancelling the
// connect step lets go of both with nothing sent.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_103_restarts_on_clusters_only_kept_watching() -> Result<()> {
    let finished = || Options {
        rollouts: Rollouts::Finished,
        ..Options::default()
    };
    let two = TwoClusters::with_options(finished(), finished())?;
    crash(&two.a);
    crash(&two.b);
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{A}\"\nserver = \"{}\"\n\
         [[watched_clusters]]\ncontext = \"{B}\"\nserver = \"{}\"\n",
        two.a.url(),
        two.b.url()
    );
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&settings)
            .kept_watching(A)
            .kept_watching(B),
    )?;
    app.wait_for(
        "/main/coverage",
        Contains("2 watched · 2 fully checked".into()),
    )?;
    // One row for both clusters.
    app.wait_for(
        "/main/problems/rows",
        Any(json!({"object": "StatefulSet demo/db", "count": 2})),
    )?;

    // A failure shows its own error, not the open dialog the teardown finds then.
    run(&app, &two).inspect_err(|_| app.mark_failing())?;
    app.quit()?;
    ensure!((written(&two.a), written(&two.b)) == (1, 1), "written once");
    Ok(())
}

/// Cancels a Restart at its connect step, then runs one to its end.
fn run(app: &App, two: &TwoClusters) -> Result<()> {
    restart(app)?;
    wait_for_state(app, "connected")?;
    app.screenshot("up-103-connect")?;
    app.dispatch("ui::Cancel", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    wait_for_state(app, "disconnected")?;
    ensure!(two.a.writes().is_empty() && two.b.writes().is_empty());

    restart(app)?;
    wait_for_state(app, "connected")?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for(
        "/dialog/title",
        Equals("Restart db: choose the clusters".into()),
    )?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for(
        "/dialog/title",
        Equals("Restart db on 2 of 2 clusters?".into()),
    )?;
    ensure!(
        written(&two.a) == 0 && written(&two.b) == 0,
        "only dry runs"
    );
    app.dispatch("ui::Confirm", Value::Null)?;
    until(
        "one restart on each cluster",
        || (written(&two.a), written(&two.b)),
        |written| *written == (1, 1),
    )?;
    // The run has ended: both are let go of though its report is open, still watched, and Home
    // still shows.
    wait_for_state(app, "disconnected")?;
    app.wait_for(
        "/dialog/title",
        Equals("Finished: restarted db on 2 of 2 clusters".into()),
    )?;
    app.click("ok")?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    app.wait_for("/main/view", Equals("home".into()))?;
    app.wait_for(
        "/main/coverage",
        Contains("2 watched · 2 fully checked".into()),
    )?;
    Ok(())
}
