//! Cluster sets (UP-82 to UP-85): choosing clusters, saving a set, and the combined list, driven
//! through the set actions against fake API servers.

use anyhow::{Context as _, Result, ensure};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::{FakeApiServer, FakePod, Fault, Gvr, Options, write_kubeconfigs};
use http::Method;
use serde_json::{Value, json};

use crate::support::*;

const A: &str = TwoClusters::A;
const B: &str = TwoClusters::B;
const ROWS: &str = "/sets/open/list/rows";

/// Replaces the pods of `fake` with `pods`, as `(name, status)` in the namespace `demo`.
fn seed_pods(fake: &FakeApiServer, pods: &[(&str, &str)]) {
    let gvr = Gvr::core("pods");
    for row in fake.rows(&gvr) {
        fake.remove_row(&gvr, row.namespace(), row.name());
    }
    for (name, status) in pods {
        let row = fake.new_row(&gvr, Some("demo"), name, &[("Status", status)]);
        fake.set_row(&gvr, row);
    }
}

/// Chooses `clusters` in the sidebar and opens them together. Opening contacts each of them.
pub fn open_together(app: &App, clusters: &[&str]) -> Result<()> {
    pick(app, clusters)?;
    app.dispatch("cluster_sets::OpenPickedClusters", Value::Null)?;
    app.wait_for("/sets/open", Exists(true))?;
    Ok(())
}

fn pick(app: &App, clusters: &[&str]) -> Result<()> {
    app.dispatch("cluster_sets::ToggleClusterPicking", Value::Null)?;
    app.wait_for("/sets/picking", Equals(true.into()))?;
    for cluster in clusters {
        app.mark_selected(cluster);
        app.dispatch(
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )?;
    }
    app.wait_for("/sets/picked", Equals(json!(clusters)))?;
    Ok(())
}

/// The combined rows, in order, as `(cluster, name)`.
fn shown(state: &Value) -> Vec<(String, String)> {
    open_rows(state)
        .iter()
        .map(|r| (cell(r, "Cluster"), text(&r["name"])))
        .collect()
}

fn open_rows(state: &Value) -> Vec<Value> {
    state["sets"]["open"]["list"]["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn cell(row: &Value, column: &str) -> String {
    text(&row["cells_by_column"][column])
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(c, n)| ((*c).to_owned(), (*n).to_owned()))
        .collect()
}

fn member<'a>(state: &'a Value, cluster: &str) -> &'a Value {
    state["sets"]["open"]["members"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["cluster"] == cluster))
        .unwrap_or(&Value::Null)
}

fn assert_no_writes(fakes: &[&FakeApiServer]) -> Result<()> {
    for fake in fakes {
        ensure!(fake.writes().is_empty(), "{:?}", fake.writes());
    }
    Ok(())
}

/// GETs of exactly `path` that reached `fake`, answered or not.
fn arrived_gets(fake: &FakeApiServer, path: &str) -> usize {
    fake.arrivals()
        .iter()
        .filter(|r| r.method == Method::GET && r.path == path)
        .count()
}

/// GETs of exactly `path` that `fake` answered with a 200.
fn loaded_gets(fake: &FakeApiServer, path: &str) -> usize {
    fake.requests()
        .iter()
        .filter(|r| r.method == Method::GET && r.path == path && r.status == Some(200))
        .count()
}

/// Lets what the app sent just before it exited reach the fake servers' logs.
fn drain_after_quit() {
    std::thread::sleep(std::time::Duration::from_millis(250));
}

/// Waits until the navigation badges `kind` with `badge`, opening any collapsed section.
fn wait_for_badge(app: &App, kind: &str, badge: &str) -> Result<()> {
    until(
        &format!("{kind} badged {badge}"),
        || {
            let state = app.state().unwrap_or(Value::Null);
            let sections = state["nav"]["sections"].as_array().cloned();
            let mut found = Value::Null;
            for section in sections.unwrap_or_default() {
                if section["collapsed"] == true {
                    let title = section["title"].clone();
                    let _ = app.dispatch("workspace::ToggleNavSection", json!({"section": title}));
                }
                if let Some(entry) = section["entries"]
                    .as_array()
                    .and_then(|e| e.iter().find(|e| e["kind"] == kind))
                {
                    found = entry["badge"].clone();
                }
            }
            found
        },
        |found| found == badge,
    )?;
    Ok(())
}

// covers UP-82
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_82_combine_clusters_into_one_view() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(
        &two.a,
        &[("api", "Running"), ("crash-a", "CrashLoopBackOff")],
    );
    seed_pods(
        &two.b,
        &[("api", "Running"), ("crash-b", "CrashLoopBackOff")],
    );
    let tags = format!(
        "[[cluster_tags]]\ncontext = \"{A}\"\nserver = \"{}\"\ntag = \"red\"\n",
        two.a.url()
    );
    let app = App::launch(AppOptions::new(two.kubeconfig()).settings(&tags))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;

    let state = app.wait_for(ROWS, Test::at_least(4))?;
    let open = &state["sets"]["open"];
    assert_eq!(open["label"], "2 clusters");
    assert_eq!(open["list"]["kind"], "pods");
    assert_eq!(open["list"]["columns"][0], "Cluster");
    assert_eq!(member(&state, A)["tag"], "red");
    assert_eq!(member(&state, B)["tag"], Value::Null);
    assert_eq!(state["sets"]["picking"], false, "opening ends the choice");

    // Sorted by Status, the crashing pods of both clusters come first.
    app.dispatch(
        "combined_list::SortCombined",
        json!({"key": "server:Status", "occurrence": 0}),
    )?;
    let state = app.wait_for(
        "/sets/open/list/sort",
        Equals(json!({"column": "Status", "descending": false})),
    )?;
    let statuses: Vec<String> = open_rows(&state)
        .iter()
        .map(|r| cell(r, "Status"))
        .collect();
    assert_eq!(
        statuses,
        ["CrashLoopBackOff", "CrashLoopBackOff", "Running", "Running"]
    );
    let mut crashing: Vec<_> = shown(&state)[..2].to_vec();
    crashing.sort();
    assert_eq!(crashing, pairs(&[(A, "crash-a"), (B, "crash-b")]));

    // Grouped: one section per cluster over the same rows.
    app.dispatch("combined_list::ToggleGroupByCluster", Value::Null)?;
    let state = app.wait_for("/sets/open/groups", Test::at_least(2))?;
    assert_eq!(
        state["sets"]["open"]["groups"],
        json!([
            {"cluster": A, "count": 2, "collapsed": false},
            {"cluster": B, "count": 2, "collapsed": false},
        ])
    );
    assert_eq!(
        shown(&state),
        pairs(&[(A, "crash-a"), (A, "api"), (B, "crash-b"), (B, "api")])
    );
    app.dispatch("combined_list::ToggleClusterGroup", json!({"cluster": B}))?;
    let state = app.wait_for(ROWS, Test::at_most(2))?;
    assert_eq!(shown(&state), pairs(&[(A, "crash-a"), (A, "api")]));
    assert_eq!(state["sets"]["open"]["groups"][1]["count"], 2);
    app.dispatch("combined_list::ToggleClusterGroup", json!({"cluster": B}))?;
    app.wait_for(ROWS, Test::at_least(4))?;

    // A row of the same name opens from its own cluster.
    const PATH: &str = "/api/v1/namespaces/demo/pods/api";
    let uid = two
        .b
        .row(&Gvr::core("pods"), Some("demo"), "api")
        .context("the pod on b")?
        .uid()
        .to_owned();
    let on_a = arrived_gets(&two.a, PATH);
    let on_b = loaded_gets(&two.b, PATH);
    app.dispatch(
        "combined_list::SelectCombinedRow",
        json!({"cluster": B, "uid": uid}),
    )?;
    let state = app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    assert_eq!(state["detail"]["name"], "api");
    assert_eq!(state["detail"]["namespace"], "demo");
    until(
        "a successful read on b",
        || loaded_gets(&two.b, PATH),
        |n| *n > on_b,
    )?;

    app.quit()?;
    drain_after_quit();
    assert_eq!(
        arrived_gets(&two.a, PATH),
        on_a,
        "the other cluster was not read"
    );
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

/// The element id of the combined row of `name` on `cluster`.
fn row_id_of(state: &Value, cluster: &str, name: &str) -> Option<String> {
    open_rows(state)
        .iter()
        .find(|r| cell(r, "Cluster") == cluster && r["name"] == name)
        .and_then(|r| r["id"].as_str())
        .map(str::to_owned)
}

// covers UP-82: a set's row has the row menu, on its own cluster, by a right-click or the keys.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_82_a_set_rows_menu_opens_on_its_own_cluster() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &[("api", "Running")]);
    seed_pods(&two.b, &[("api", "Running")]);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    // The list and the detail side by side, whatever the screen: in a narrow window a click
    // brings the detail in front of the rows, where Shift-F10 has no row menu to open.
    let applied = app.request("resize_window", json!({"width": 1500.0, "height": 800}))?;
    ensure!(
        applied["width"].as_f64() == Some(1500.0),
        "the window did not become 1500 wide: {applied}"
    );
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    let state = app.wait_for(ROWS, Test::at_least(2))?;

    // A right-click selects the row of b, and its menu is named by cluster and uid.
    let on_b = row_id_of(&state, B, "api").context("b's row")?;
    app.right_click(&on_b)?;
    let state = app.wait_for("/menu/entries", Any(json!({"label": "Copy Name"})))?;
    let owner = state["menu"]["owner"].as_str().unwrap_or_default();
    ensure!(
        owner.starts_with(&format!("row-menu-{B}/")),
        "{}",
        state["menu"]
    );
    app.wait_for(ROWS, Any(json!({"id": on_b, "selected": true})))?;
    app.wait_for("/detail/name", Equals("api".into()))?;
    app.screenshot("up82-set-row-menu")?;
    app.press_key("escape")?;
    app.wait_for("/menu", Equals(Value::Null))?;

    // Shift-F10 on the selected row of a opens a's menu.
    let on_a = row_id_of(&state, A, "api").context("a's row")?;
    app.click(&on_a)?;
    app.wait_for(ROWS, Any(json!({"id": on_a, "selected": true})))?;
    app.press_key("shift-f10")?;
    let state = app.wait_for("/menu/entries", Any(json!({"label": "Copy Name"})))?;
    let owner = state["menu"]["owner"].as_str().unwrap_or_default();
    ensure!(
        owner.starts_with(&format!("row-menu-{A}/")),
        "{}",
        state["menu"]
    );
    app.press_key("escape")?;
    app.wait_for("/menu", Equals(Value::Null))?;

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-82: scrolled sideways, each row of a set's list still shows its cluster and name.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_82_cluster_and_name_stay_when_scrolled_sideways() -> Result<()> {
    const POD: &str = "payments-frontend-canary-7b9c8d5f4d-abcde-worker";
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &[(POD, "CrashLoopBackOff")]);
    seed_pods(&two.b, &[(POD, "ImagePullBackOff")]);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.request("resize_window", json!({"width": 1280.0, "height": 800}))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.wait_for(ROWS, Test::at_least(2))?;
    let right = |id: &str| -> Result<f32> {
        let [x, _, width, _] = app.wait_for_stable_bounds(id)?;
        Ok(x + width)
    };
    let pane = right("list-hscroll")?;
    let restarts = right("sort-server:Restarts-0")?;
    ensure!(restarts <= pane, "Restarts ends at {restarts} of {pane}");
    app.screenshot("up82-set-pods-1280")?;

    // Narrower, the table scrolls sideways.
    app.request("resize_window", json!({"width": 1000.0, "height": 800}))?;
    let before = right("sort-flint:name-0")?;
    let restarts = right("sort-server:Restarts-0")?;
    let [x, y, width, _] = app.wait_for_stable_bounds("list-hscroll")?;
    ensure!(restarts > x + width, "nothing to scroll at {width}");
    app.press_key("right")?;
    let after = right("sort-server:Restarts-0")?;
    ensure!(after < restarts, "Right scrolled nothing from {x},{y}");
    ensure!(right("sort-flint:name-0")? == before, "Name moved");
    app.screenshot("up82-set-pods-scrolled")?;
    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-83
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_83_save_and_reopen_a_cluster_set() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &[("on-a", "Running")]);
    seed_pods(&two.b, &[("on-b", "Running")]);
    let replacement = FakeApiServer::start_blocking(Options::default())?;
    seed_pods(&replacement, &[("on-replacement", "Running")]);

    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    pick(&app, &[A, B])?;
    app.dispatch("cluster_sets::SaveClusterSet", json!({"name": "regions"}))?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;

    // Saved with each member pinned to its server.
    let settings: toml::Table =
        std::fs::read_to_string(app.config_dir().join("settings.toml"))?.parse()?;
    let saved = &settings["cluster_sets"][0];
    assert_eq!(saved["name"].as_str(), Some("regions"));
    let members: Vec<_> = saved["members"]
        .as_array()
        .context("the saved members")?
        .iter()
        .map(|m| (m["context"].as_str(), m["server"].as_str()))
        .collect();
    let (url_a, url_b) = (two.a.url(), two.b.url());
    assert_eq!(
        members,
        [
            (Some(A), Some(url_a.as_str())),
            (Some(B), Some(url_b.as_str()))
        ]
    );

    // After a relaunch the same clusters open combined.
    let scratch = app.quit()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()).reuse(scratch))?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;
    connect(&app, A)?;
    app.mark_selected(B);
    app.dispatch("cluster_sets::OpenClusterSet", json!({"name": "regions"}))?;
    let state = app.wait_for(ROWS, Test::at_least(2))?;
    assert_eq!(state["sets"]["open"]["label"], "regions");
    let mut rows = shown(&state);
    rows.sort();
    assert_eq!(rows, pairs(&[(A, "on-a"), (B, "on-b")]));

    // A member re-pointed while open is marked changed and loses its rows; the new server's
    // rows never appear under the set.
    app.edit_kubeconfig([two.kubeconfig()], || {
        write_kubeconfigs(
            &two.kubeconfig(),
            &[(&two.a, A, None), (&replacement, B, None)],
        )
    })?;
    let state = app.wait_for(
        "/sets/open/members",
        Any(json!({"cluster": B, "note": "Changed"})),
    )?;
    assert_eq!(member(&state, A)["note"], Value::Null);
    let state = app.wait_for(ROWS, Test::at_most(1))?;
    assert_eq!(shown(&state), pairs(&[(A, "on-a")]));

    app.quit()?;
    drain_after_quit();
    ensure!(
        replacement.arrivals().is_empty(),
        "the replacement server was contacted: {:?}",
        replacement.arrivals()
    );
    assert_no_writes(&[&two.a, &two.b, &replacement])?;
    Ok(())
}

// covers UP-83
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_83_a_repointed_member_is_left_out_when_the_set_opens() -> Result<()> {
    const C: &str = "kind-fake-c";
    let two = TwoClusters::start()?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    let replacement = FakeApiServer::start_blocking(Options::default())?;
    seed_pods(&two.a, &[("on-a", "Running")]);
    seed_pods(&two.b, &[("on-b", "Running")]);
    seed_pods(&c, &[("on-c", "Running")]);
    seed_pods(&replacement, &[("on-replacement", "Running")]);
    let kubeconfig = two.kubeconfig();
    write_kubeconfigs(
        &kubeconfig,
        &[(&two.a, A, None), (&two.b, B, None), (&c, C, None)],
    )?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    pick(&app, &[A, B, C])?;
    app.dispatch("cluster_sets::SaveClusterSet", json!({"name": "regions"}))?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;
    let scratch = app.quit()?;
    drain_after_quit();

    write_kubeconfigs(
        &kubeconfig,
        &[(&two.a, A, None), (&replacement, B, None), (&c, C, None)],
    )?;
    let on_old_b = two.b.arrivals().len();
    let app = App::launch(AppOptions::new(&kubeconfig).reuse(scratch))?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;
    connect(&app, A)?;
    app.mark_selected(C);
    app.dispatch("cluster_sets::OpenClusterSet", json!({"name": "regions"}))?;
    let state = app.wait_for(ROWS, Test::at_least(2))?;

    let open = &state["sets"]["open"];
    assert_eq!(open["left_out"], json!([B]));
    let members: Vec<_> = open["members"]
        .as_array()
        .context("the members")?
        .iter()
        .map(|m| text(&m["cluster"]))
        .collect();
    assert_eq!(members, [A, C]);
    let mut rows = shown(&state);
    rows.sort();
    assert_eq!(rows, pairs(&[(A, "on-a"), (C, "on-c")]));

    app.quit()?;
    drain_after_quit();
    ensure!(
        replacement.arrivals().is_empty(),
        "the replacement server was contacted: {:?}",
        replacement.arrivals()
    );
    assert_eq!(
        two.b.arrivals().len(),
        on_old_b,
        "the old server was left alone"
    );
    assert_no_writes(&[&two.a, &two.b, &c, &replacement])?;
    Ok(())
}

// covers UP-83
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_83_a_set_error_never_quotes_the_settings_file() -> Result<()> {
    const CANARY: &str = "e2e-canary-credential";
    let two = TwoClusters::start()?;
    let malformed = format!(
        "[[cluster_sets]]\nname = \"broken\"\n[[cluster_sets.members]]\ncontext = \"{A}\"\n\
         server = \"https://flint:{CANARY}@bad host\n"
    );
    let app = App::launch(AppOptions::new(two.kubeconfig()).settings(&malformed))?;

    // Loading the saved sets.
    let state = app.wait_for("/sets/error", Exists(true))?;
    let error = text(&state["sets"]["error"]);
    ensure!(error.starts_with("invalid TOML"), "{error}");
    ensure!(!error.contains(CANARY), "{error}");

    // The file's proxy setting is unknown, so a cluster without a proxy-url of its own is
    // refused rather than reached without it. Neither the refusal nor the banner quotes the file.
    app.select_cluster(A)?;
    let state = app.wait_for("/clusters", Any(json!({"name": A, "connection": "failed"})))?;
    let refused = state["clusters"]
        .as_array()
        .and_then(|clusters| clusters.iter().find(|c| c["name"] == A))
        .map(|c| text(&c["error"]))
        .unwrap_or_default();
    ensure!(
        refused.starts_with("settings.toml could not be read"),
        "{refused}"
    );
    ensure!(!refused.contains(CANARY), "{refused}");
    let state = app.wait_for("/banners", Any(json!({"id": "settings-error"})))?;
    let banners = state["banners"].to_string();
    ensure!(
        banners.contains("proxy setting could not be applied"),
        "{banners}"
    );
    ensure!(!banners.contains(CANARY), "{banners}");

    // Saving over the same file.
    pick(&app, &[A, B])?;
    app.wait_for("/sets/error", Exists(false))?;
    app.dispatch("cluster_sets::SaveClusterSet", json!({"name": "regions"}))?;
    let state = app.wait_for("/sets/error", Exists(true))?;
    let error = text(&state["sets"]["error"]);
    ensure!(error.starts_with("invalid TOML"), "{error}");
    ensure!(!error.contains(CANARY), "{error}");

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-84: Namespaces open in a set, without the single-cluster aggregate columns.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_namespaces_open_in_a_set() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;

    app.open_view("namespaces")?;
    app.wait_for("/sets/open/list/kind", Equals("namespaces".into()))?;
    let gvr = Gvr::core("namespaces");
    let expected = two.a.rows(&gvr).len() + two.b.rows(&gvr).len();
    let state = app.wait_for(ROWS, Test::at_least(expected as u32))?;
    let columns = &state["sets"]["open"]["list"]["columns"];
    ensure!(columns[0] == "Cluster", "{columns}");
    ensure!(
        columns
            .as_array()
            .is_some_and(|c| !c.iter().any(|n| n == "Problems" || n == "Pods")),
        "{columns}"
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

/// Waits until beta's pod in `finance` is the set list's only row.
fn wait_for_only_ledger(app: &App) -> Result<()> {
    app.wait_for("/sets/open/list/rows/0/name", Equals("ledger".into()))?;
    app.wait_for("/sets/open/list/rows/1", Exists(false))?;
    Ok(())
}

// covers UP-31, UP-33, UP-84
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_search_and_filter_across_a_set() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &[("api", "Running")]);
    seed_pods(&two.b, &[("billing", "Running")]);
    let pods = Gvr::core("pods");
    let ledger = two
        .b
        .new_row(&pods, Some("finance"), "ledger", &[("Status", "Running")]);
    two.b.set_row(&pods, ledger);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.wait_for(ROWS, Test::at_least(3))?;

    // Cmd-P finds an object on the member that holds it, and Enter opens it there.
    app.press_key("secondary-p")?;
    app.wait_for("/palette/mode", Equals("resources".into()))?;
    app.wait_for("/focus", Equals("palette".into()))?;
    app.type_text("ledger")?;
    app.wait_for("/palette/rows/0/label", Equals("finance/ledger".into()))?;
    app.wait_for("/palette/rows/0/cluster", Equals(B.into()))?;
    app.press_key("enter")?;
    app.wait_for("/palette", Equals(Value::Null))?;
    let state = app.wait_for(ROWS, Any(json!({"name": "ledger", "selected": true})))?;
    ensure!(
        shown(&state) == pairs(&[(B, "ledger")]),
        "{:?}",
        shown(&state)
    );

    // Choosing namespaces ends that narrowing and filters every member's rows.
    app.dispatch(
        "workspace::SetNamespaces",
        json!({ "namespaces": ["finance"] }),
    )?;
    app.wait_for("/sets/open/namespace_button", Equals("finance".into()))?;
    wait_for_only_ledger(&app)?;

    // Open Kind… opens across the set, which keeps its filter.
    app.press_key("secondary-shift-p")?;
    app.wait_for("/palette/mode", Equals("actions".into()))?;
    app.wait_for("/focus", Equals("palette".into()))?;
    app.type_text("open kind")?;
    app.wait_for("/palette/rows/0/label", Equals("Open Kind…".into()))?;
    app.press_key("enter")?;
    app.wait_for("/palette/argument", Equals("kind".into()))?;
    app.type_text("deployments")?;
    app.wait_for("/palette/rows/0/label", Equals("Deployments".into()))?;
    app.press_key("enter")?;
    app.wait_for("/sets/open/list/kind", Equals("deployments.apps".into()))?;
    app.wait_for("/sets/open/namespaces", Equals(json!(["finance"])))?;

    app.open_view("pods")?;
    app.wait_for("/sets/open/list/kind", Equals("pods".into()))?;
    wait_for_only_ledger(&app)?;
    app.dispatch("workspace::ShowAllNamespaces", Value::Null)?;
    app.wait_for(
        "/sets/open/namespace_button",
        Equals("All namespaces".into()),
    )?;
    app.wait_for(ROWS, Test::at_least(3))?;

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-84
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_columns_and_versions_that_differ() -> Result<()> {
    let configmaps = Gvr::core("configmaps");
    let a = FakeApiServer::start_blocking(Options {
        version: Some("v1.31.4".to_owned()),
        ..Options::default()
    })?;
    // Answers without Tables, so it returns none of the server's own columns.
    let b = FakeApiServer::start_blocking(Options {
        version: Some("v1.29.8".to_owned()),
        plain_only: vec![configmaps.clone()],
        ..Options::default()
    })?;
    for (fake, name) in [(&a, "only-a"), (&b, "only-b")] {
        for row in fake.rows(&configmaps) {
            fake.remove_row(&configmaps, row.namespace(), row.name());
        }
        fake.set_object(
            &configmaps,
            json!({
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": {"name": name, "namespace": "demo", "uid": name,
                             "resourceVersion": "1"},
                "data": {"key": "value"},
            }),
        );
    }
    let row = a.new_row(&configmaps, Some("demo"), "only-a", &[("Data", "1")]);
    a.set_row(&configmaps, row);
    let scratch = flint_e2e::scratch::Scratch::new()?;
    let kubeconfig = scratch.path().join("kubeconfig");
    write_kubeconfigs(&kubeconfig, &[(&a, A, None), (&b, B, None)])?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.open_view("configmaps")?;
    app.wait_for("/sets/open/list/kind", Equals("configmaps".into()))?;
    let state = app.wait_for(ROWS, Test::at_least(2))?;

    let rows = open_rows(&state);
    let row = |name: &str| rows.iter().find(|r| r["name"] == name);
    let on_a = row("only-a").context("a's row")?;
    let on_b = row("only-b").context("b's row")?;
    assert_eq!(cell(on_a, "Cluster"), A);
    assert_eq!(cell(on_b, "Cluster"), B);
    assert_eq!(cell(on_a, "Data"), "1", "the column a returns");
    assert_eq!(
        on_b["cells_by_column"]["Data"],
        json!(""),
        "blank where b has no such column"
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&a, &b])?;
    Ok(())
}

// covers UP-84
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_kinds_that_only_some_members_serve() -> Result<()> {
    const C: &str = "kind-fake-c";
    const GADGETS: &str = "gadgets.fixtures.flint.dev";
    const INGRESSES: &str = "ingresses.networking.k8s.io";
    let gadgets = Gvr::new("fixtures.flint.dev", "v1", "gadgets");
    let ingresses = Gvr::new("networking.k8s.io", "v1", "ingresses");
    // The active member serves neither kind; only b serves ingresses.
    let a = FakeApiServer::start_blocking(Options {
        hidden: vec![gadgets.clone(), ingresses.clone()],
        ..Options::default()
    })?;
    let b = FakeApiServer::start_blocking(Options::default())?;
    let c = FakeApiServer::start_blocking(Options {
        hidden: vec![ingresses.clone()],
        ..Options::default()
    })?;
    let on_b = b.rows(&ingresses).len();
    ensure!(on_b > 0, "the fixtures hold ingresses");
    let scratch = flint_e2e::scratch::Scratch::new()?;
    let kubeconfig = scratch.path().join("kubeconfig");
    write_kubeconfigs(&kubeconfig, &[(&a, A, None), (&b, B, None), (&c, C, None)])?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    open_together(&app, &[A, B, C])?;
    wait_for_badge(&app, GADGETS, "2/3")?;
    wait_for_badge(&app, INGRESSES, "1/3")?;

    app.open_view(INGRESSES)?;
    app.wait_for("/sets/open/list/kind", Equals(INGRESSES.into()))?;
    let state = app.wait_for(ROWS, Test::at_least(on_b as u32))?;
    ensure!(
        shown(&state).iter().all(|(cluster, _)| cluster == B),
        "{:?}",
        shown(&state)
    );

    app.open_view(GADGETS)?;
    app.wait_for("/sets/open/list/kind", Equals(GADGETS.into()))?;
    let expected = b.rows(&gadgets).len() + c.rows(&gadgets).len();
    let state = app.wait_for(ROWS, Test::at_least(expected as u32))?;
    ensure!(
        shown(&state).iter().all(|(cluster, _)| cluster != A),
        "{:?}",
        shown(&state)
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&a, &b, &c])?;
    Ok(())
}

// covers UP-84
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_a_crd_on_one_member_names_the_other() -> Result<()> {
    let gadgets = Gvr::new("fixtures.flint.dev", "v1", "gadgets");
    let a = FakeApiServer::start_blocking(Options::default())?;
    let b = FakeApiServer::start_blocking(Options {
        hidden: vec![gadgets.clone()],
        ..Options::default()
    })?;
    let expected = a.rows(&gadgets).len();
    ensure!(expected > 0, "the fixtures hold gadgets");
    let scratch = flint_e2e::scratch::Scratch::new()?;
    let kubeconfig = scratch.path().join("kubeconfig");
    write_kubeconfigs(&kubeconfig, &[(&a, A, None), (&b, B, None)])?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.open_view("gadgets.fixtures.flint.dev")?;
    app.wait_for(
        "/sets/open/list/kind",
        Equals("gadgets.fixtures.flint.dev".into()),
    )?;
    app.wait_for(ROWS, Test::at_least(expected as u32))?;

    // B's own answer, not its loading banner, with A's rows in the same snapshot.
    let state = app.wait_for(
        "/sets/open/list/banners",
        Any(json!({"id": format!("list-member-{B}"), "text": format!("{B}: unavailable")})),
    )?;
    let rows = shown(&state);
    assert_eq!(rows.len(), expected, "{rows:?}");
    ensure!(rows.iter().all(|(cluster, _)| cluster == A), "{rows:?}");

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&a, &b])?;
    Ok(())
}

// covers UP-84
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_an_unreachable_member_does_not_block_the_others() -> Result<()> {
    let TwoClusters { a, b, scratch } = TwoClusters::start()?;
    seed_pods(&a, &[("still-here", "Running")]);
    let kubeconfig = scratch.path().join("kubeconfig");
    // B stays bound, so nothing else can take its port, and drops every connection.
    b.inject(Fault::drop_connection());

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;

    // A's list loads independently of B's failure, so wait for both rather than
    // reading A's rows at the instant B's note appears.
    let state = until(
        "a failure or reconnecting note on b after an attempt, and a's pods shown",
        || {
            let attempted = !b.arrivals().is_empty();
            (attempted, app.state().unwrap_or(Value::Null))
        },
        |(attempted, state)| {
            let note = text(&member(state, B)["note"]);
            *attempted
                && (note.starts_with("Failed") || note.starts_with("Reconnecting"))
                && shown(state) == pairs(&[(A, "still-here")])
        },
    )?
    .1;
    assert_eq!(member(&state, A)["note"], Value::Null);
    assert_eq!(shown(&state), pairs(&[(A, "still-here")]));

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&a, &b])?;
    Ok(())
}

/// Answers at once with a credential the fake servers accept.
const ANSWERING_PLUGIN: &str = r#"#!/bin/sh
printf '%s' '{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","status":{"token":"e2e-stub-token"}}'
"#;

/// Makes every user in `two`'s kubeconfig sign in through a command that answers at once.
fn sign_in_through_a_command(two: &TwoClusters) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let plugin = two.scratch.path().join("flint-e2e-answering-plugin");
    std::fs::write(&plugin, ANSWERING_PLUGIN)?;
    std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755))?;
    let path = two.kubeconfig();
    let mut config = kube::config::Kubeconfig::read_from(&path)?;
    for user in &mut config.auth_infos {
        let auth = user.auth_info.as_mut().context("a user's credential")?;
        auth.exec = Some(serde_json::from_value(json!({
            "apiVersion": "client.authentication.k8s.io/v1beta1",
            "command": plugin,
            "interactiveMode": "Never",
        }))?);
    }
    flint_e2e::fake_api::kubeconfig::write(&path, &config)?;
    Ok(())
}

// covers UP-84: a member that signs in through a command, not selected and without consent, asks
// for sign-in. The set view shows no consent toggle for it: that stays on the cluster's overview.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_an_exec_member_asks_for_sign_in() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_pods(&two.a, &[("on-a", "Running")]);
    seed_pods(&two.b, &[("on-b", "Running")]);
    sign_in_through_a_command(&two)?;

    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;

    let state = until(
        "b asking for sign-in, and a's pods shown",
        || app.state().unwrap_or(Value::Null),
        |state| {
            member(state, B)["note"] == "Sign-in needed" && shown(state) == pairs(&[(A, "on-a")])
        },
    )?;
    assert_eq!(member(&state, A)["note"], Value::Null);

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

/// Replaces the pods of `fake` with crashing ones named `crashing` and healthy ones named
/// `healthy`, all in `demo`.
fn seed_workloads(fake: &FakeApiServer, crashing: &[&str], healthy: &[&str]) {
    let gvr = Gvr::core("pods");
    for row in fake.rows(&gvr) {
        fake.remove_row(&gvr, row.namespace(), row.name());
    }
    for name in crashing {
        fake.add_pod(
            FakePod::new("demo", name, &["app"])
                .restarted("app")
                .restarted("app")
                .restarted("app")
                .restarted("app")
                .waiting("app", "CrashLoopBackOff"),
        );
    }
    for name in healthy {
        fake.add_pod(FakePod::new("demo", name, &["app"]));
    }
}

fn dashboard(state: &Value) -> &Value {
    &state["sets"]["open"]["dashboard"]
}

/// The dashboard's cards as `(cluster, state, failing pods)`, worst first.
fn cards(state: &Value) -> Vec<(String, String, Option<u64>)> {
    dashboard(state)["cards"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|card| {
            let failing = card["counts"]
                .as_array()
                .and_then(|counts| counts.iter().find(|c| c["category"] == "failing_pods"))
                .and_then(|count| count["count"].as_u64());
            (text(&card["cluster"]), text(&card["state"]), failing)
        })
        .collect()
}

fn total<'a>(state: &'a Value, category: &str) -> &'a Value {
    dashboard(state)["totals"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["category"] == category))
        .unwrap_or(&Value::Null)
}

/// The rows the open combined list shows, sorted, as `(cluster, name)`.
fn sorted_rows(state: &Value) -> Vec<(String, String)> {
    let mut rows = shown(state);
    rows.sort();
    rows
}

// covers UP-85
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_85_set_dashboard() -> Result<()> {
    const C: &str = "kind-fake-c";
    let two = TwoClusters::start()?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    seed_workloads(&two.a, &["crash-a1", "crash-a2"], &["ok-a"]);
    seed_workloads(&two.b, &["crash-b"], &["ok-b1", "ok-b2"]);
    seed_workloads(&c, &[], &["ok-c"]);
    c.inject(Fault::drop_connection());
    let kubeconfig = two.kubeconfig();
    write_kubeconfigs(
        &kubeconfig,
        &[(&two.a, A, None), (&two.b, B, None), (&c, C, None)],
    )?;
    let tags = format!(
        "[[cluster_tags]]\ncontext = \"{B}\"\nserver = \"{}\"\ntag = \"blue\"\n",
        two.b.url()
    );
    let app = App::launch(AppOptions::new(&kubeconfig).settings(&tags))?;
    connect(&app, A)?;
    open_together(&app, &[A, B, C])?;
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;

    // A card per member, the one with the most problems first. The unreachable member has a
    // card of its own that counts nothing.
    let state = until(
        "a and b counted, c with a card of its own",
        || app.state().unwrap_or(Value::Null),
        |state| {
            let cards = cards(state);
            cards.len() == 3
                && cards[..2]
                    == [
                        (A.to_owned(), "live".to_owned(), Some(2)),
                        (B.to_owned(), "live".to_owned(), Some(1)),
                    ]
                && cards[2].0 == C
        },
    )?;
    let last = &dashboard(&state)["cards"][2];
    assert_ne!(last["state"], "live", "{last}");
    assert_eq!(last["counts"][0]["count"], Value::Null, "{last}");
    assert_eq!(dashboard(&state)["problems"]["not_covered"], json!([C]));
    assert_eq!(dashboard(&state)["cards"][1]["tag"], "blue");
    assert_eq!(dashboard(&state)["cards"][0]["tag"], Value::Null);
    app.screenshot("up85-set-dashboard")?;

    // The totals add up what could be counted and say what could not.
    let failing = total(&state, "failing_pods");
    assert_eq!(failing["known"], 3, "{failing}");
    assert_eq!(failing["missing"], 1, "{failing}");
    assert_eq!(failing["value"], "3+", "{failing}");
    assert_eq!(failing["opens"], true);
    assert!(
        text(&dashboard(&state)["partial"]).contains("1 of 3"),
        "{}",
        dashboard(&state)["partial"]
    );

    // The set's Helm releases are under the cards. A cell opens that member's release in the
    // dock, and the dashboard stays.
    app.wait_for("/sets/open/dashboard/helm", Test::at_least(1))?;
    app.scroll_into_view("set-dashboard", "set-helm-table")?;
    app.screenshot("up85-set-helm")?;
    app.dispatch(
        "cluster_sets::OpenSetHelmRelease",
        json!({"cluster": B, "namespace": "demo", "name": "podinfo"}),
    )?;
    let state = app.wait_for("/dock/tabs/0/helm/release", Equals("demo/podinfo".into()))?;
    assert_eq!(state["dock"]["tabs"][0]["kind"], "helm_releases");
    assert!(state["sets"]["open"]["dashboard"].is_object(), "{state}");
    app.screenshot("up85-set-helm-release")?;

    // A count on a card opens the combined list of what it counted, on that cluster only.
    app.dispatch(
        "cluster_sets::OpenSetProblem",
        json!({"category": "failing_pods", "cluster": A}),
    )?;
    app.wait_for("/sets/open/dashboard", Exists(false))?;
    let state = app.wait_for(ROWS, Test::at_least(2))?;
    assert_eq!(state["sets"]["open"]["list"]["kind"], "pods");
    assert_eq!(
        sorted_rows(&state),
        pairs(&[(A, "crash-a1"), (A, "crash-a2")])
    );

    // A total opens it across the members that counted.
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;
    app.wait_for("/sets/open/dashboard/cards", Test::at_least(3))?;
    app.dispatch(
        "cluster_sets::OpenSetProblem",
        json!({"category": "failing_pods"}),
    )?;
    app.wait_for("/sets/open/dashboard", Exists(false))?;
    let state = app.wait_for(ROWS, Test::at_least(3))?;
    assert_eq!(
        sorted_rows(&state),
        pairs(&[(A, "crash-a1"), (A, "crash-a2"), (B, "crash-b")])
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b, &c])?;
    Ok(())
}

// covers UP-128
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_128_problems_on_home_and_the_set_dashboard() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_workloads(&two.a, &["home-crash"], &[]);
    seed_workloads(&two.b, &[], &[]);
    for name in ["db-0", "db-1"] {
        two.b.add_pod(
            FakePod::new("demo", name, &["app"])
                .owner("StatefulSet", "db")
                .restarted("app")
                .restarted("app")
                .restarted("app")
                .restarted("app")
                .waiting("app", "CrashLoopBackOff"),
        );
    }
    two.b.set_object(
        &Gvr::new("apps", "v1", "statefulsets"),
        json!({
            "apiVersion": "apps/v1", "kind": "StatefulSet",
            "metadata": {"namespace": "demo", "name": "db", "generation": 1},
            "spec": {"replicas": 2},
            "status": {"observedGeneration": 1, "replicas": 2, "readyReplicas": 2}
        }),
    );
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{A}\"\nserver = \"{}\"\n",
        two.a.url()
    );
    // A is kept watching, so the app reads it in the background from the launch.
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&settings)
            .kept_watching(A),
    )?;
    let state = app.wait_for("/main/problems/rows", Any(json!({
        "cluster": A, "object": "Pod demo/home-crash (app)", "reason": "CrashLoopBackOff", "count": 1
    })))?;
    let home = &state["main"]["problems"];
    assert_eq!(home["total"], 1, "{home}");
    assert_eq!(home["not_covered"], json!([]));
    assert_eq!(state["active_cluster"], Value::Null);
    assert!(two.b.arrivals().is_empty());

    app.click(
        home["rows"][0]["id"]
            .as_str()
            .context("the Home problem link")?,
    )?;
    app.wait_for("/active_cluster", Equals(A.into()))?;
    app.wait_for("/detail/name", Equals("home-crash".into()))?;
    two.a.replace_pod(
        "demo",
        "home-crash",
        FakePod::new("demo", "home-crash", &["app"]),
    );
    app.dispatch("workspace::OpenHome", Value::Null)?;
    app.wait_for("/main/problems/status", Equals("No problems found.".into()))?;
    app.wait_for("/main/problems/total", Equals(0.into()))?;

    pick(&app, &[A, B])?;
    app.dispatch("cluster_sets::SaveClusterSet", json!({"name": "regions"}))?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;
    app.dispatch("cluster_sets::OpenClusterSet", json!({"name": "regions"}))?;
    app.wait_for("/sets/open", Exists(true))?;
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;
    let state = app.wait_for(
        "/sets/open/dashboard/problems/rows",
        Any(json!({
            "cluster": B, "object": "StatefulSet demo/db", "reason": "CrashLoopBackOff", "count": 2
        })),
    )?;
    let group = &dashboard(&state)["problems"]["rows"][0];
    assert_eq!(group["object"], "StatefulSet demo/db", "{group}");
    let link = group["id"].as_str().context("the set problem link")?;
    // The problems list is below the member cards: on a short screen, scroll down to it.
    app.scroll_into_view("set-dashboard", link)?;
    app.click(link)?;
    app.wait_for("/active_cluster", Equals(B.into()))?;
    let state = app.wait_for("/detail/name", Equals("db".into()))?;
    assert_eq!(state["list"]["kind"], "statefulsets.apps");

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-123: Disconnect keeps a cluster saved as kept watching watched in the background: its
// home card stays, and a new problem on it still shows. A cluster not kept watching is fully
// disconnected: nothing reaches its server.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn disconnect_keeps_a_watched_cluster_watching() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_workloads(&two.a, &[], &["web"]);
    seed_workloads(&two.b, &[], &["api"]);
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{A}\"\nserver = \"{}\"\n",
        two.a.url()
    );
    let app = App::launch(
        AppOptions::new(two.kubeconfig())
            .settings(&settings)
            .kept_watching(A),
    )?;
    app.wait_for(
        "/main/watched",
        Any(json!({"cluster": A, "status": "watching"})),
    )?;

    connect(&app, A)?;
    app.dispatch("workspace::DisconnectCluster", json!({"cluster": A}))?;
    app.wait_for("/active_cluster", Equals(Value::Null))?;
    app.wait_for(
        "/clusters",
        Any(json!({"name": A, "connection": "disconnected"})),
    )?;
    app.dispatch("workspace::OpenHome", Value::Null)?;
    app.wait_for(
        "/main/watched",
        Any(json!({"cluster": A, "status": "watching"})),
    )?;
    two.a.add_pod(
        FakePod::new("demo", "late-crash", &["app"])
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", "CrashLoopBackOff"),
    );
    let state = app.wait_for(
        "/main/problems/rows",
        Any(json!({
            "cluster": A, "object": "Pod demo/late-crash (app)", "reason": "CrashLoopBackOff"
        })),
    )?;
    let saved = std::fs::read_to_string(app.config_dir().join("settings.toml"))?;
    ensure!(saved.contains(A), "the saved choice stays: {saved}");
    // The new problem opens its cluster, connecting it again.
    let link = state["main"]["problems"]["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["object"] == "Pod demo/late-crash (app)")
        })
        .and_then(|row| row["id"].as_str())
        .context("the new problem's link")?
        .to_owned();
    app.click(&link)?;
    app.wait_for("/active_cluster", Equals(A.into()))?;
    app.wait_for("/detail/name", Equals("late-crash".into()))?;

    connect(&app, B)?;
    app.dispatch("workspace::DisconnectCluster", json!({"cluster": B}))?;
    app.wait_for(
        "/clusters",
        Any(json!({"name": B, "connection": "disconnected"})),
    )?;
    app.dispatch("workspace::OpenHome", Value::Null)?;
    let state = app.wait_for("/main/unwatched", Any(json!({"cluster": B})))?;
    let watched = state["main"]["watched"].to_string();
    ensure!(!watched.contains(B), "{watched}");
    let before = two.b.requests().len();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    ensure!(
        two.b.requests().len() == before,
        "the disconnected cluster was reached"
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-128
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_128_home_orders_worst_first_and_views_all_problems() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_workloads(&two.a, &[], &["ok-a"]);
    let crashing: [String; 21] = std::array::from_fn(|i| format!("crash-b-{i}"));
    seed_workloads(&two.b, &crashing.each_ref().map(String::as_str), &[]);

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
    let coverage = "2 watched · 2 fully checked";
    app.wait_for("/main/coverage", Contains(coverage.into()))?;
    let state = app.wait_for("/main/problems/total", Equals(crashing.len().into()))?;
    let home = &state["main"];
    assert!(text(&home["coverage"]).starts_with(coverage), "{home}");
    assert_eq!(home["worst_first"], true);
    assert_eq!(home["watched"][0]["cluster"], B);
    assert_eq!(home["watched"][1]["cluster"], A);
    for i in 0..2 {
        let card = &home["watched"][i];
        assert!(card["updated"].is_string(), "{card}");
        assert_eq!(card["stale"], false, "{card}");
    }
    let problems = &home["problems"];
    assert_eq!(problems["expanded"], false);
    assert_eq!(problems["rows"].as_array().map(Vec::len), Some(20));

    app.dispatch("workspace::ToggleHomeOrder", Value::Null)?;
    let state = app.wait_for("/main/worst_first", Equals(false.into()))?;
    assert_eq!(state["main"]["watched"][0]["cluster"], A);

    app.dispatch("workspace::ToggleHomeProblems", Value::Null)?;
    let state = app.wait_for("/main/problems/expanded", Equals(true.into()))?;
    let rows = &state["main"]["problems"]["rows"];
    assert_eq!(rows.as_array().map(Vec::len), Some(crashing.len()));

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-85: Watch Set keeps every member watched, each with its own entry, and the set bar
// shows each member's watch and alert state.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_85_watch_a_set_as_one_unit() -> Result<()> {
    let two = TwoClusters::start()?;
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    // A running set reads each member while it is open; none is kept, so none says it is watched
    // or posts alerts.
    for cluster in [A, B] {
        app.wait_for(
            "/sets/open/members",
            Any(json!({"cluster": cluster, "watch": "connected · alerts off"})),
        )?;
    }
    ensure!(
        !std::fs::read_to_string(app.config_dir().join("settings.toml"))
            .unwrap_or_default()
            .contains("[[watched_clusters]]"),
        "nothing kept watching before Watch Set"
    );

    app.dispatch("cluster_sets::WatchClusterSet", Value::Null)?;
    app.wait_for(
        "/sets/open/watch_note",
        Equals("Keep Watching turned on for 2 members.".into()),
    )?;
    for cluster in [A, B] {
        app.wait_for(
            "/sets/open/members",
            Any(json!({"cluster": cluster, "watch": "watching · alerts on, but only Flint.app can post notifications"})),
        )?;
    }
    let settings = std::fs::read_to_string(app.config_dir().join("settings.toml"))?;
    ensure!(
        settings.matches("[[watched_clusters]]").count() == 2
            && [A, B]
                .iter()
                .all(|c| settings.contains(&format!("context = \"{c}\""))),
        "each member saved as kept watching: {settings}"
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

/// A saved set in `settings.toml`, its members as `(context, server)`.
fn saved_set_toml(name: &str, members: &[(&str, String)]) -> String {
    let mut toml = format!("[[cluster_sets]]\nid = \"{name}\"\nname = \"{name}\"\n");
    for (context, server) in members {
        toml.push_str(&format!(
            "[[cluster_sets.members]]\ncontext = \"{context}\"\nserver = \"{server}\"\n"
        ));
    }
    toml
}

// covers UP-83: a saved set's members are changed from the set view, by choosing them again, and
// the set opens again on what was saved.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_83_edit_a_saved_sets_members() -> Result<()> {
    const C: &str = "kind-fake-c";
    let two = TwoClusters::start()?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    let kubeconfig = two.kubeconfig();
    write_kubeconfigs(
        &kubeconfig,
        &[(&two.a, A, None), (&two.b, B, None), (&c, C, None)],
    )?;
    let settings = saved_set_toml(
        "regions",
        &[(A, two.a.url().to_string()), (B, two.b.url().to_string())],
    );
    let app = App::launch(AppOptions::new(&kubeconfig).settings(&settings))?;
    connect(&app, A)?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;
    app.mark_selected(B);
    app.dispatch("cluster_sets::OpenClusterSet", json!({"name": "regions"}))?;
    app.wait_for("/sets/open/label", Equals("regions".into()))?;

    app.dispatch("cluster_sets::EditClusterSet", json!({"name": "regions"}))?;
    app.wait_for("/sets/editing", Equals("regions".into()))?;
    app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    app.mark_selected(C);
    app.dispatch("cluster_sets::TogglePickedCluster", json!({"cluster": C}))?;
    app.dispatch("cluster_sets::TogglePickedCluster", json!({"cluster": B}))?;
    app.wait_for("/sets/picked", Equals(json!([A, C])))?;
    app.screenshot("up83-edit-set-members")?;
    app.dispatch("cluster_sets::UpdateClusterSet", Value::Null)?;

    app.wait_for("/sets/editing", Equals(Value::Null))?;
    app.wait_for("/sets/open/members", Any(json!({"cluster": C})))?;
    let state = app.state()?;
    assert_eq!(state["sets"]["picking"], false);
    assert_eq!(member(&state, B), &Value::Null, "{state}");
    let written = std::fs::read_to_string(app.config_dir().join("settings.toml"))?;
    ensure!(
        written.contains(&format!("context = \"{C}\""))
            && !written.contains(&format!("context = \"{B}\""))
            && written.contains("id = \"regions\""),
        "the set keeps its id with the new members: {written}"
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b, &c])?;
    Ok(())
}

// covers UP-85: Home lists the saved sets worst first by their members' problems, from the
// clusters kept watching, and opening Home connects nothing else.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_85_home_ranks_saved_sets_worst_first() -> Result<()> {
    const C: &str = "kind-fake-c";
    let two = TwoClusters::start()?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    seed_workloads(&two.a, &["home-crash"], &[]);
    seed_workloads(&two.b, &[], &["ok-b"]);
    let kubeconfig = two.kubeconfig();
    write_kubeconfigs(
        &kubeconfig,
        &[(&two.a, A, None), (&two.b, B, None), (&c, C, None)],
    )?;
    let (a, b) = (two.a.url().to_string(), two.b.url().to_string());
    let settings = [
        saved_set_toml("quiet", &[(B, b.clone()), (C, c.url().to_string())]),
        saved_set_toml("broken", &[(A, a.clone()), (B, b.clone())]),
        format!("[[watched_clusters]]\ncontext = \"{A}\"\nserver = \"{a}\"\n"),
        format!("[[watched_clusters]]\ncontext = \"{B}\"\nserver = \"{b}\"\n"),
    ]
    .concat();
    let app = App::launch(
        AppOptions::new(&kubeconfig)
            .settings(&settings)
            .kept_watching(A)
            .kept_watching(B),
    )?;
    let state = until(
        "the set with the crashing member comes first",
        || app.state().unwrap_or(Value::Null),
        |state| {
            let sets = &state["main"]["sets"];
            sets[0]["name"] == "broken"
                && text(&sets[0]["line"]).contains("critical")
                && sets[1]["name"] == "quiet"
        },
    )?;
    assert!(
        text(&state["main"]["sets"][1]["line"]).ends_with(" · 1 not watched"),
        "{}",
        state["main"]["sets"]
    );
    assert_eq!(state["active_cluster"], Value::Null);
    assert!(c.arrivals().is_empty(), "{:?}", c.arrivals());
    app.screenshot("up85-home-sets")?;

    app.mark_selected(B);
    app.click("home-open-set-broken")?;
    app.wait_for("/sets/open/label", Equals("broken".into()))?;

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b, &c])?;
    Ok(())
}

// covers UP-82, UP-61, UP-40: read actions on a set row keep its member, even when both
// clusters serve exactly the same workload and pod UID.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn set_row_pods_metrics_and_logs_stay_on_the_rows_member() -> Result<()> {
    use flint_e2e::fake_api::{ContainerLog, MetricsTarget};

    const POD: &str = "fixture-db-0";
    const WORKLOAD: &str = "fixture-db";
    let two = TwoClusters::with_options(
        Options {
            no_metrics: true,
            ..Default::default()
        },
        Options::default(),
    )?;
    for fake in [&two.a, &two.b] {
        let gvr = Gvr::core("pods");
        for row in fake.rows(&gvr) {
            if row.name() != POD {
                fake.remove_row(&gvr, row.namespace(), row.name());
            }
        }
        fake.add_pod(FakePod::new("demo", "unrelated", &["app"]));
    }
    two.b.add_pod(
        two.b
            .pod("demo", POD)
            .context("fixture db pod")?
            .sibling("second-db"),
    );
    two.b.restart_container("demo", POD, "db");
    let log = ContainerLog::new("demo", POD).container("db");
    two.b.set_container_log(&log, "current on b");
    two.b.set_container_log(&log.previous(), "previous on b");
    two.b
        .set_metrics(&MetricsTarget::pod("demo", POD), "250m", "64Mi");
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    app.request("resize_window", json!({"width": 1500.0, "height": 850}))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.wait_for(
        "/sets/open/list/banners",
        Any(json!({
            "id": "list-usage-hint", "text": format!("No metrics-server on {A}.")
        })),
    )?;
    app.wait_for(ROWS, Any(json!({"name": POD, "cells_by_column": {"Cluster": B, "CPU": "250m", "Memory": "64Mi"}})))?;
    app.wait_for(
        ROWS,
        Any(json!({"name": POD, "cells_by_column": {"Cluster": A, "CPU": "—", "Memory": "—"}})),
    )?;

    app.open_view("statefulsets.apps")?;
    let state = app.wait_for(
        ROWS,
        Any(json!({"name": WORKLOAD, "cells_by_column": {"Cluster": B}})),
    )?;
    app.right_click(&row_id_of(&state, B, WORKLOAD).context("b's workload")?)?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    choose_menu_entry(&app, "Show Pods")?;
    app.wait_for("/sets/open/list/kind", Equals("pods".into()))?;
    app.wait_for("/sets/open/list/banners", Any(json!({"id": "combined-objects-note", "text": format!("Showing only pods of demo/{WORKLOAD} on {B}")})))?;
    app.wait_for("/sets/open/list/total", Equals(5.into()))?;
    let state = app.wait_for(ROWS, Any(json!({"name": "second-db"})))?;
    assert_eq!(shown(&state), pairs(&[(B, POD), (B, "second-db")]));
    let quorum_list = |fake: &FakeApiServer| {
        fake.requests().iter().any(|r| {
            let q = r.parsed_query();
            r.path == "/api/v1/namespaces/demo/pods"
                && q.label_selector.as_deref() == Some("app=fixture-db")
                && q.resource_version.is_none()
                && r.status == Some(200)
        })
    };
    assert!(quorum_list(&two.b));
    assert!(!quorum_list(&two.a));
    // A replacement under the same name is outside the original UID selection.
    let replacement = two
        .b
        .pod("demo", "second-db")
        .context("second pod")?
        .sibling("second-db");
    two.b.replace_pod("demo", "second-db", replacement);
    app.wait_for("/sets/open/list/shown", Equals(1.into()))?;
    app.click("combined-show-all")?;
    let state = app.wait_for(ROWS, Test::at_least(5))?;
    let row = row_id_of(&state, B, POD).context("b's pod")?;
    for (index, label, line) in [
        (0, "Logs", "current on b"),
        (1, "Previous Logs", "previous on b"),
    ] {
        app.right_click(&row)?;
        choose_menu_entry(&app, label)?;
        app.wait_for(
            &format!("/dock/tabs/{index}/logs/last_lines"),
            Any(json!({"text": line})),
        )?;
    }
    app.quit()?;
    drain_after_quit();
    for previous in [false, true] {
        assert!(two.b.log_requests().iter().any(|r| r.path
            == format!("/api/v1/namespaces/demo/pods/{POD}/log")
            && r.parsed_query().previous == previous));
    }
    assert!(two.a.log_requests().is_empty());
    assert_no_writes(&[&two.a, &two.b])
}

// covers UP-82: choosing from the keyboard. Space adds or removes the cluster under the sidebar's
// cursor, Enter connects nothing, and a 33rd is refused with a notice, the sidebar open or
// collapsed.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_82_choose_clusters_from_the_keyboard() -> Result<()> {
    const LIMIT: usize = flint_core::cluster_sets::MAX_CLUSTER_SET_MEMBERS;
    let more: Vec<_> = (2..=LIMIT).map(|i| format!("kind-fake-c-{i:02}")).collect();
    let names: Vec<_> = [A, B]
        .into_iter()
        .chain(more.iter().map(String::as_str))
        .collect();
    let first = FakeApiServer::start_blocking(Options::default())?;
    let others = FakeApiServer::start_blocking(Options::default())?;
    let scratch = flint_e2e::scratch::Scratch::new()?;
    let kubeconfig = scratch.path().join("kubeconfig");
    let contexts: Vec<_> = names
        .iter()
        .map(|&name| (if name == A { &first } else { &others }, name, None))
        .collect();
    write_kubeconfigs(&kubeconfig, &contexts)?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    // Esc in the empty cluster filter leaves it for the sidebar's rows.
    app.click("cluster-filter")?;
    app.wait_for("/focus", Equals("cluster_filter".into()))?;
    app.press_key("escape")?;
    app.wait_for("/focus", Equals("sidebar".into()))?;
    app.dispatch("cluster_sets::ToggleClusterPicking", Value::Null)?;
    app.wait_for("/sets/picking", Equals(true.into()))?;
    app.wait_for("/focus", Equals("sidebar".into()))?;

    let cursor_on = |name: &str| {
        app.wait_for("/clusters", Any(json!({"name": name, "cursor": true})))
            .map(drop)
    };
    cursor_on(A)?;
    app.press_key("space")?;
    app.wait_for("/sets/picked", Equals(json!([A])))?;
    app.press_key("down")?;
    cursor_on(B)?;
    app.press_key("space")?;
    app.wait_for("/sets/picked", Equals(json!([A, B])))?;
    app.press_key("enter")?;
    let state = app.state()?;
    assert_eq!(state["active_cluster"], A, "Enter while choosing connects");
    assert_eq!(state["sets"]["picked"], json!([A, B]));
    for (chosen, name) in names.iter().enumerate().take(LIMIT).skip(2) {
        app.press_key("down")?;
        cursor_on(name)?;
        app.press_key("space")?;
        app.wait_for("/sets/picked", Equals(json!(names[..=chosen])))?;
    }

    let refused = json!({"id": "action-error", "text": format!("A cluster set holds at most {LIMIT} clusters.")});
    app.press_key("down")?;
    cursor_on(names[LIMIT])?;
    app.press_key("space")?;
    let state = app.wait_for("/banners", Any(refused.clone()))?;
    assert_eq!(state["sets"]["picked"], json!(names[..LIMIT]));

    // The notice goes by itself, so the next one is the collapsed sidebar's own.
    until(
        "the notice to go",
        || app.state().ok().map(|state| state["banners"].to_string()),
        |banners| {
            banners
                .as_ref()
                .is_some_and(|banners| !banners.contains("action-error"))
        },
    )?;
    app.dispatch("workspace::ToggleClusterSidebar", Value::Null)?;
    app.wait_for("/panes/clusters_collapsed", Equals(true.into()))?;
    app.wait_for("/focus", Equals("sidebar".into()))?;
    app.press_key("space")?;
    let state = app.wait_for("/banners", Any(refused))?;
    assert_eq!(state["sets"]["picked"], json!(names[..LIMIT]));
    app.screenshot("up82-cluster-limit")?;

    // Space on a chosen cluster takes it out again, which makes room for the last cluster.
    app.press_key("up")?;
    cursor_on(names[LIMIT - 1])?;
    app.press_key("space")?;
    app.wait_for("/sets/picked", Equals(json!(names[..LIMIT - 1])))?;
    app.press_key("down")?;
    cursor_on(names[LIMIT])?;
    app.press_key("space")?;
    app.wait_for(
        "/sets/picked",
        Equals(json!([&names[..LIMIT - 1], &names[LIMIT..]].concat())),
    )?;

    app.quit()?;
    drain_after_quit();
    ensure!(
        others.arrivals().is_empty(),
        "choosing contacted another cluster"
    );
    assert_no_writes(&[&first, &others])?;
    Ok(())
}

// covers UP-82: a set row's menu closes once the row's cluster is re-pointed, and the new server
// is not contacted.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_82_a_row_menu_closes_when_its_cluster_changes() -> Result<()> {
    let two = TwoClusters::start()?;
    let replacement = FakeApiServer::start_blocking(Options::default())?;
    seed_pods(&two.a, &[("on-a", "Running")]);
    seed_pods(&two.b, &[("on-b", "Running")]);
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    let state = app.wait_for(ROWS, Test::at_least(2))?;
    app.right_click(&row_id_of(&state, B, "on-b").context("b's row")?)?;
    app.wait_for("/menu/entries", Any(json!({"label": "Copy Name"})))?;

    app.edit_kubeconfig([two.kubeconfig()], || {
        write_kubeconfigs(
            &two.kubeconfig(),
            &[(&two.a, A, None), (&replacement, B, None)],
        )
    })?;
    app.wait_for("/menu", Equals(Value::Null))?;
    let state = app.wait_for(ROWS, Test::at_most(1))?;
    assert_eq!(shown(&state), pairs(&[(A, "on-a")]));

    app.quit()?;
    drain_after_quit();
    ensure!(
        replacement.arrivals().is_empty(),
        "the replacement server was contacted: {:?}",
        replacement.arrivals()
    );
    assert_no_writes(&[&two.a, &two.b, &replacement])?;
    Ok(())
}

// covers UP-83: cancelling an edit writes nothing, a member gone from kubeconfig can still be
// taken out, one that stays keeps its saved server (also where its context has since moved), and
// editing contacts no cluster.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_83_cancel_an_edit_and_remove_a_member_gone_from_kubeconfig() -> Result<()> {
    const GONE: &str = "kind-fake-gone";
    let two = TwoClusters::start()?;
    // b was saved on another server than its context names now.
    let (a, b) = (two.a.url().to_string(), "https://b-saved.invalid");
    let settings = saved_set_toml(
        "regions",
        &[
            (A, a.clone()),
            (B, b.to_owned()),
            (GONE, "https://gone.invalid".to_owned()),
        ],
    );
    let app = App::launch(AppOptions::new(two.kubeconfig()).settings(&settings))?;
    app.wait_for("/sets/saved", Equals(json!(["regions"])))?;
    let file = app.config_dir().join("settings.toml");
    let before = std::fs::read_to_string(&file)?;
    let edit = || -> Result<()> {
        app.dispatch("cluster_sets::EditClusterSet", json!({"name": "regions"}))?;
        app.wait_for("/sets/editing", Equals("regions".into()))?;
        app.wait_for("/sets/picked", Equals(json!([A, B, GONE])))?;
        let remove = format!("remove-member-{GONE}");
        app.wait_for_stable_bounds(&remove)?;
        app.click(&remove)?;
        app.wait_for("/sets/picked", Equals(json!([A, B])))?;
        Ok(())
    };

    edit()?;
    app.wait_for_stable_bounds("cancel-edit-cluster-set")?;
    app.click("cancel-edit-cluster-set")?;
    app.wait_for("/sets/editing", Equals(Value::Null))?;
    app.wait_for("/sets/picking", Equals(false.into()))?;
    assert_eq!(std::fs::read_to_string(&file)?, before, "Cancel wrote");

    edit()?;
    app.dispatch("cluster_sets::UpdateClusterSet", Value::Null)?;
    app.wait_for("/sets/editing", Equals(Value::Null))?;
    let written: toml::Table = std::fs::read_to_string(&file)?.parse()?;
    let members: Vec<_> = written["cluster_sets"][0]["members"]
        .as_array()
        .context("the saved members")?
        .iter()
        .map(|m| (m["context"].as_str(), m["server"].as_str()))
        .collect();
    assert_eq!(members, [(Some(A), Some(a.as_str())), (Some(B), Some(b))]);
    assert!(!written.contains_key("watched_clusters"), "{written}");

    app.quit()?;
    drain_after_quit();
    ensure!(
        two.a.arrivals().is_empty() && two.b.arrivals().is_empty(),
        "editing contacted a cluster"
    );
    Ok(())
}

// covers UP-84: Open Kind… counts the members serving a kind, and a member re-pointed while the
// set is open adds nothing to Cmd-P.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_84_open_kind_counts_members_and_a_changed_one_adds_nothing() -> Result<()> {
    const C: &str = "kind-fake-c";
    const GADGETS: &str = "gadgets.fixtures.flint.dev";
    let a = FakeApiServer::start_blocking(Options {
        hidden: vec![Gvr::new("fixtures.flint.dev", "v1", "gadgets")],
        ..Options::default()
    })?;
    let b = FakeApiServer::start_blocking(Options::default())?;
    let c = FakeApiServer::start_blocking(Options::default())?;
    let replacement = FakeApiServer::start_blocking(Options::default())?;
    seed_pods(&a, &[("on-a", "Running")]);
    seed_pods(&b, &[("zqxj-b", "Running")]);
    seed_pods(&c, &[("zqxj-c", "Running")]);
    let scratch = flint_e2e::scratch::Scratch::new()?;
    let kubeconfig = scratch.path().join("kubeconfig");
    write_kubeconfigs(&kubeconfig, &[(&a, A, None), (&b, B, None), (&c, C, None)])?;

    let app = App::launch(AppOptions::new(&kubeconfig))?;
    connect(&app, A)?;
    open_together(&app, &[A, B, C])?;
    app.wait_for(ROWS, Test::at_least(3))?;
    wait_for_badge(&app, GADGETS, "2/3")?;

    app.press_key("secondary-shift-p")?;
    app.wait_for("/palette/mode", Equals("actions".into()))?;
    app.wait_for("/focus", Equals("palette".into()))?;
    app.type_text("open kind")?;
    app.wait_for("/palette/rows/0/label", Equals("Open Kind…".into()))?;
    app.press_key("enter")?;
    app.wait_for("/palette/argument", Equals("kind".into()))?;
    app.type_text("gadgets")?;
    app.wait_for(
        "/palette/rows/0/detail",
        Equals(format!("{GADGETS} · 2/3 clusters").into()),
    )?;
    // Esc goes back to the actions, and then closes the palette.
    app.press_key("escape")?;
    app.wait_for("/palette/argument", Equals(Value::Null))?;
    app.press_key("escape")?;
    app.wait_for("/palette", Equals(Value::Null))?;

    // Cmd-P lists b's pod while b is a member, and nothing of it once b is re-pointed. c's pod
    // matches the same search, so the list is read once it has answered.
    let search = || -> Result<()> {
        app.press_key("secondary-p")?;
        app.wait_for("/palette/mode", Equals("resources".into()))?;
        app.wait_for("/focus", Equals("palette".into()))?;
        app.type_text("zqxj")?;
        Ok(())
    };
    search()?;
    app.wait_for(
        "/palette/rows",
        Any(json!({"label": "demo/zqxj-b", "cluster": B})),
    )?;
    app.press_key("escape")?;
    app.wait_for("/palette", Equals(Value::Null))?;
    app.edit_kubeconfig([&kubeconfig], || {
        write_kubeconfigs(
            &kubeconfig,
            &[(&a, A, None), (&replacement, B, None), (&c, C, None)],
        )
    })?;
    app.wait_for(
        "/sets/open/members",
        Any(json!({"cluster": B, "note": "Changed"})),
    )?;
    search()?;
    let state = app.wait_for(
        "/palette/rows",
        Any(json!({"label": "demo/zqxj-c", "cluster": C})),
    )?;
    let rows = state["palette"]["rows"].as_array().context("the rows")?;
    ensure!(rows.iter().all(|row| row["cluster"] != B), "{rows:?}");
    app.press_key("escape")?;
    app.wait_for("/palette", Equals(Value::Null))?;

    app.quit()?;
    drain_after_quit();
    ensure!(
        replacement.arrivals().is_empty(),
        "the replacement server was contacted: {:?}",
        replacement.arrivals()
    );
    assert_no_writes(&[&a, &b, &c, &replacement])?;
    Ok(())
}

/// A Job of `demo` that failed two hours before the fixtures' "now", past every grace period.
fn failed_job(name: &str) -> Value {
    let at = flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS - 2 * 60 * 60;
    let at = k8s_openapi::jiff::Timestamp::from_second(at)
        .map(|t| t.to_string())
        .unwrap_or_default();
    json!({
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"namespace": "demo", "name": name, "uid": format!("uid-{name}"),
                     "creationTimestamp": at},
        "status": {"conditions": [{"type": "Failed", "status": "True",
                                   "reason": "BackoffLimitExceeded", "lastTransitionTime": at}]},
    })
}

// covers UP-85: the cards rank by worst severity before the number of problems.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_85_one_critical_member_ranks_over_one_with_more_warnings() -> Result<()> {
    let two = TwoClusters::start()?;
    seed_workloads(&two.a, &[], &["ok-a"]);
    seed_workloads(&two.b, &["crash-b"], &[]);
    let jobs = Gvr::new("batch", "v1", "jobs");
    for name in ["failed-1", "failed-2", "failed-3"] {
        two.a.set_object(&jobs, failed_job(name));
    }
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;

    // a has three warnings and comes first by name; b has one critical problem and ranks first.
    until(
        "b ranked over a with both counted",
        || app.state().unwrap_or(Value::Null),
        |state| {
            let failed_jobs = dashboard(state)["cards"][1]["counts"]
                .as_array()
                .and_then(|counts| counts.iter().find(|c| c["category"] == "failed_jobs"))
                .and_then(|count| count["count"].as_u64());
            cards(state)
                == [
                    (B.to_owned(), "live".to_owned(), Some(1)),
                    (A.to_owned(), "live".to_owned(), Some(0)),
                ]
                && failed_jobs == Some(3)
        },
    )?;
    app.screenshot("up85-severity-before-count")?;
    // covers #1167: b's critical problem draws its card as a saved set's card draws one; a's
    // warnings draw it as a warning.
    let state = app.state()?;
    let tones: Vec<_> = dashboard(&state)["cards"]
        .as_array()
        .context("the cards")?
        .iter()
        .map(|card| (card["cluster"].clone(), card["tone"].clone()))
        .collect();
    assert_eq!(
        tones,
        [(json!(B), json!("critical")), (json!(A), json!("warning"))],
        "{tones:?}"
    );

    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])?;
    Ok(())
}

// covers UP-128 (#1345): from the set dashboard, one workload's logs on both members open in one
// tab, each line labelled with its cluster, each member read on its own connection.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_128_one_workloads_logs_across_a_set() -> Result<()> {
    // Deployment demo/web's pods in the fake API's fixtures.
    const POD: &str = "web-69c6f74b8b-qv4xv";
    let two = TwoClusters::start()?;
    two.a.set_log("demo", POD, "hello from a");
    two.b.set_log("demo", POD, "hello from b");
    let app = App::launch(AppOptions::new(two.kubeconfig()))?;
    connect(&app, A)?;
    open_together(&app, &[A, B])?;
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;
    until(
        "both members' cards live",
        || app.state().unwrap_or(Value::Null),
        |state| {
            let cards = cards(state);
            cards.len() == 2 && cards.iter().all(|(_, state, _)| state == "live")
        },
    )?;

    app.dispatch(
        "cluster_sets::OpenSetWorkloadLogs",
        json!({"kind": "deployments", "namespace": "demo", "name": "web"}),
    )?;
    let lines = "/dock/tabs/0/set_logs/last_lines";
    app.wait_for(lines, Any(json!({"cluster": A, "text": "hello from a"})))?;
    let state = app.wait_for(lines, Any(json!({"cluster": B, "text": "hello from b"})))?;
    let tab = &state["dock"]["tabs"][0];
    assert_eq!(tab["kind"], "set_logs", "{tab}");
    assert_eq!(tab["set_logs"]["workload"], "Deployment demo/web", "{tab}");
    let members = tab["set_logs"]["members"].as_array().context("members")?;
    assert_eq!(members.len(), 2, "{tab}");
    assert!(members.iter().all(|m| m["reading"] == true), "{tab}");
    app.screenshot("up128-set-workload-logs")?;

    // Asked again while both members stream, it shows the tab it opened.
    app.dispatch(
        "cluster_sets::OpenSetWorkloadLogs",
        json!({"kind": "deployments", "namespace": "demo", "name": "web"}),
    )?;
    let state = app.state()?;
    let tabs = state["dock"]["tabs"].as_array().context("tabs")?;
    assert_eq!(tabs.len(), 1, "{tabs:?}");

    // Each member's lines came from its own server.
    for fake in [&two.a, &two.b] {
        ensure!(
            fake.log_requests()
                .iter()
                .any(|r| r.path == format!("/api/v1/namespaces/demo/pods/{POD}/log")),
            "a log request on each member"
        );
    }
    app.quit()?;
    drain_after_quit();
    assert_no_writes(&[&two.a, &two.b])
}
