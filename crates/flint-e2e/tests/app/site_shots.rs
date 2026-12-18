//! Screenshots for the website: real windows, in Flint Light and Flint Dark, of a believable
//! fleet staged on fake API servers (never a real kubeconfig). Each test writes
//! `site-<scene>-light.png` and `site-<scene>-dark.png`; `scripts/site-screenshots.sh` turns them
//! into the site's images.
//!
//! CI's app e2e step skips them (`--skip site_shots::`); run them on purpose:
//!
//! ```sh
//! FLINT_AUTOMATION_SCREENSHOTS="$PWD/target/site-shots" \
//!   cargo test -p flint-e2e --test app site_shots -- --ignored
//! scripts/site-screenshots.sh target/site-shots
//! ```

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::fake_api::clock::{self, FIXTURE_NOW_SECONDS};
use flint_e2e::fake_api::{
    ContainerLog, FakeApiServer, FakePod, Gvr, MetricsTarget, Options, write_kubeconfigs,
};
use flint_e2e::record::normalize::stable_uid;
use flint_e2e::scratch::Scratch;
use serde_json::{Value, json};

use crate::support::*;

/// One window size for every shot, in points.
const WIDTH: f64 = 1440.0;
const HEIGHT: f64 = 900.0;

/// The namespace the staged workloads run in.
const NS: &str = "shop";
/// The fixtures' one node.
const NODE: &str = "flint-dev-control-plane";

/// The cluster with problems, ranked first on Home.
const TROUBLED: &str = "prod-eu";
/// The saved set of the production clusters.
const SET: &str = "production";

const MINUTE: i64 = 60;
const DAY: i64 = 24 * 60 * MINUTE;

/// Whether `cluster` is kept watching (and a member of the saved set): the production ones.
fn watched(cluster: &str) -> bool {
    cluster.starts_with("prod-")
}

/// How many clusters are kept watching.
fn watched_count() -> usize {
    CLUSTERS.iter().filter(|c| watched(c.name)).count()
}

/// A staged cluster: its context, colour tag, version and node usage.
struct Cluster {
    name: &'static str,
    tag: &'static str,
    version: &'static str,
    cpu: &'static str,
    memory: &'static str,
}

const CLUSTERS: [Cluster; 5] = [
    Cluster {
        name: "prod-eu",
        tag: "purple",
        version: "v1.36.4-eks-8f2a1c3",
        cpu: "1420m",
        memory: "2050Mi",
    },
    Cluster {
        name: "prod-us",
        tag: "purple",
        version: "v1.36.4-eks-8f2a1c3",
        cpu: "1080m",
        memory: "1730Mi",
    },
    Cluster {
        name: "prod-ap",
        tag: "purple",
        version: "v1.36.2-eks-5b7e9d1",
        cpu: "760m",
        memory: "1390Mi",
    },
    Cluster {
        name: "staging",
        tag: "teal",
        version: "v1.37.1-gke.1150000",
        cpu: "430m",
        memory: "980Mi",
    },
    Cluster {
        name: "dev",
        tag: "blue",
        version: "v1.37.0+k3s1",
        cpu: "180m",
        memory: "640Mi",
    },
];

/// A healthy workload pod: name, owner kind and name, container, image, age in days, CPU and
/// memory.
type Healthy = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    i64,
    &'static str,
    &'static str,
);

const HEALTHY: [Healthy; 10] = [
    (
        "api-gateway-7d9f8c6b5-2xk4p",
        "ReplicaSet",
        "api-gateway-7d9f8c6b5",
        "gateway",
        "ghcr.io/acme/api-gateway:3.12.0",
        6,
        "182m",
        "214Mi",
    ),
    (
        "api-gateway-7d9f8c6b5-q8m7d",
        "ReplicaSet",
        "api-gateway-7d9f8c6b5",
        "gateway",
        "ghcr.io/acme/api-gateway:3.12.0",
        6,
        "164m",
        "198Mi",
    ),
    (
        "cart-84f6d5c7b9-pl3vx",
        "ReplicaSet",
        "cart-84f6d5c7b9",
        "cart",
        "ghcr.io/acme/cart:1.9.4",
        3,
        "41m",
        "96Mi",
    ),
    (
        "catalog-6b7c9d8f5-hq2lp",
        "ReplicaSet",
        "catalog-6b7c9d8f5",
        "catalog",
        "ghcr.io/acme/catalog:4.2.0",
        9,
        "96m",
        "312Mi",
    ),
    (
        "checkout-5c8d7f9b6-mz8qt",
        "ReplicaSet",
        "checkout-5c8d7f9b6",
        "checkout",
        "ghcr.io/acme/checkout:2.8.1",
        2,
        "128m",
        "176Mi",
    ),
    (
        "checkout-5c8d7f9b6-t4wnz",
        "ReplicaSet",
        "checkout-5c8d7f9b6",
        "checkout",
        "ghcr.io/acme/checkout:2.8.1",
        2,
        "117m",
        "169Mi",
    ),
    (
        "search-5f7d8c9b6-wr9kz",
        "ReplicaSet",
        "search-5f7d8c9b6",
        "search",
        "ghcr.io/acme/search:0.31.2",
        12,
        "254m",
        "487Mi",
    ),
    (
        "worker-7c9d8f6b5-jx5rn",
        "ReplicaSet",
        "worker-7c9d8f6b5",
        "worker",
        "ghcr.io/acme/worker:2.8.1",
        2,
        "73m",
        "141Mi",
    ),
    (
        "postgres-0",
        "StatefulSet",
        "postgres",
        "postgres",
        "postgres:17.2",
        21,
        "212m",
        "604Mi",
    ),
    (
        "redis-0",
        "StatefulSet",
        "redis",
        "redis",
        "redis:7.4.1",
        21,
        "34m",
        "58Mi",
    ),
];

/// The crash-looping pod on the troubled cluster.
const CRASHING: &str = "payments-6f8b7c9d4-hx2lq";
/// The pod stuck Pending on the troubled cluster.
const PENDING: &str = "report-builder-5d6c7b8a9-kq4zt";
/// The pod whose detail and logs are shown.
const SHOWN: &str = "checkout-5c8d7f9b6-mz8qt";

/// An RFC 3339 time `seconds` before the fixtures' now.
fn ago(seconds: i64) -> String {
    clock::format(FIXTURE_NOW_SECONDS - seconds, 0)
}

/// A running pod of `owner` with one container running `image`.
fn workload_pod(name: &str, kind: &str, owner: &str, container: &str, image: &str) -> FakePod {
    let mut pod = FakePod::new(NS, name, &[container]).into_json();
    pod["spec"]["containers"][0]["image"] = image.into();
    pod["status"]["containerStatuses"][0]["image"] = image.into();
    // A ReplicaSet is named after its Deployment and a hash.
    let app = match kind {
        "ReplicaSet" => owner.rsplit_once('-').map_or(owner, |(app, _)| app),
        _ => owner,
    };
    FakePod::from_json(pod)
        .owner(kind, owner)
        .label("app.kubernetes.io/name", app)
}

/// Makes the pod `name` look `seconds` old: its object and row both carry the creation time.
fn age(fake: &FakeApiServer, name: &str, seconds: i64) -> Result<()> {
    let pod = fake.pod(NS, name).context("the staged pod")?;
    let mut object = pod.into_json();
    object["metadata"]["creationTimestamp"] = ago(seconds).into();
    object["status"]["startTime"] = ago(seconds).into();
    fake.set_object(&Gvr::core("pods"), object);
    Ok(())
}

/// A Warning event about the pod `pod`, last seen `seconds` ago.
fn warning(reason: &str, pod: &str, message: &str, seconds: i64, count: u32) -> Value {
    json!({
        "apiVersion": "v1", "kind": "Event",
        "metadata": {"name": format!("{pod}.{}", reason.to_lowercase()), "namespace": NS,
                     "uid": format!("uid-{pod}-{reason}"), "creationTimestamp": ago(seconds)},
        "type": "Warning", "reason": reason, "message": message,
        "involvedObject": {"kind": "Pod", "apiVersion": "v1", "namespace": NS, "name": pod},
        "firstTimestamp": ago(seconds), "lastTimestamp": ago(seconds.min(40)), "count": count,
    })
}

/// A pod of the workload `app` that crashes on start and backs off, as after a bad release.
fn crashing(name: &str, app: &str) -> FakePod {
    let owner = name.rsplit_once('-').map_or(name, |(owner, _)| owner);
    let mut pod = workload_pod(
        name,
        "ReplicaSet",
        owner,
        app,
        &format!("ghcr.io/acme/{app}:1.14.2"),
    );
    for _ in 0..6 {
        pod = pod.restarted(app);
    }
    pod.waiting(app, "CrashLoopBackOff")
}

/// A pod no node has room for.
fn unschedulable(name: &str) -> FakePod {
    let mut pod = workload_pod(
        name,
        "ReplicaSet",
        "report-builder-5d6c7b8a9",
        "builder",
        "ghcr.io/acme/report-builder:0.9.0",
    )
    .into_json();
    if let Some(spec) = pod["spec"].as_object_mut() {
        spec.remove("nodeName");
    }
    pod["status"] = json!({
        "phase": "Pending",
        "qosClass": "Burstable",
        "conditions": [{
            "type": "PodScheduled", "status": "False", "reason": "Unschedulable",
            "message": "0/6 nodes are available: 6 Insufficient memory.",
        }],
    });
    FakePod::from_json(pod)
}

/// Replaces the fixtures' demo pods and warnings with the shop's workloads, their usage, and on
/// the troubled cluster a crash-looping and a long-Pending pod.
fn stage(fake: &FakeApiServer, cluster: &Cluster) -> Result<()> {
    let pods = Gvr::core("pods");
    for row in fake.rows(&pods) {
        if row.namespace() == Some("demo") {
            fake.remove_object(&pods, Some("demo"), row.name());
        }
    }
    let events = Gvr::core("events");
    for row in fake.rows(&events) {
        let namespace = row.namespace().map(str::to_owned);
        let warns = fake
            .object(&events, namespace.as_deref(), row.name())
            .is_some_and(|event| event["type"] == "Warning");
        if warns || namespace.as_deref() == Some("demo") {
            fake.remove_object(&events, namespace.as_deref(), row.name());
        }
    }
    fake.set_object(
        &Gvr::core("namespaces"),
        json!({"apiVersion": "v1", "kind": "Namespace",
               "metadata": {"name": NS, "uid": "uid-ns-shop", "resourceVersion": "1",
                            "creationTimestamp": ago(60 * DAY)},
               "status": {"phase": "Active"}}),
    );
    for (name, kind, owner, container, image, days, cpu, memory) in HEALTHY {
        fake.add_pod(workload_pod(name, kind, owner, container, image));
        age(fake, name, days * DAY + 3 * 60 * MINUTE)?;
        fake.set_metrics(&MetricsTarget::pod(NS, name), cpu, memory);
    }
    if cluster.name == TROUBLED {
        fake.add_pod(crashing(CRASHING, "payments"));
        age(fake, CRASHING, 26 * MINUTE)?;
        fake.set_metrics(&MetricsTarget::pod(NS, CRASHING), "3m", "41Mi");
        fake.add_pod(unschedulable(PENDING));
        age(fake, PENDING, 19 * MINUTE)?;
        fake.set_object(
            &events,
            warning(
                "BackOff",
                CRASHING,
                "Back-off restarting failed container payments in pod payments-6f8b7c9d4-hx2lq",
                24 * MINUTE,
                31,
            ),
        );
        fake.set_object(
            &events,
            warning(
                "FailedScheduling",
                PENDING,
                "0/6 nodes are available: 6 Insufficient memory.",
                19 * MINUTE,
                8,
            ),
        );
    }
    add_deployment(
        fake,
        "checkout",
        "checkout-5c8d7f9b6",
        "ghcr.io/acme/checkout:2.8.1",
        2,
    )?;
    // Every ReplicaSet a staged pod names, the alerts' ones included.
    let mut owners: Vec<&str> = HEALTHY
        .iter()
        .filter(|pod| pod.1 == "ReplicaSet")
        .map(|pod| pod.2)
        .chain([
            "payments-6f8b7c9d4",
            "report-builder-5d6c7b8a9",
            "notifications-5d9f7c8b6",
            "inventory-7b8c9d6f5",
        ])
        .collect();
    owners.sort_unstable();
    owners.dedup();
    for owner in owners {
        let replicas = HEALTHY.iter().filter(|pod| pod.2 == owner).count().max(1);
        add_replicaset(fake, owner, replicas)?;
    }
    fake.set_metrics(&MetricsTarget::node(NODE), cluster.cpu, cluster.memory);
    Ok(())
}

/// The ReplicaSet `name` of its Deployment, with `replicas` pods, so alerts can tell which
/// workload a pod belongs to: made from the fixtures' `web` one, with the uid the pods' owner
/// references carry.
fn add_replicaset(fake: &FakeApiServer, name: &str, replicas: usize) -> Result<()> {
    let replicasets = fake.gvr("replicasets");
    let mut object = fake
        .object(&replicasets, Some("demo"), "web-69c6f74b8b")
        .context("the fixtures' web ReplicaSet")?;
    let deployment = name.rsplit_once('-').map_or(name, |(d, _)| d);
    let uid = |kind: &str, of: &str| stable_uid(&format!("fake-owner/{NS}/{kind}/{of}"));
    let meta = &mut object["metadata"];
    meta["name"] = name.into();
    meta["namespace"] = NS.into();
    meta["uid"] = uid("ReplicaSet", name).into();
    meta["labels"] = json!({"app.kubernetes.io/name": deployment});
    meta["ownerReferences"][0]["name"] = deployment.into();
    meta["ownerReferences"][0]["uid"] = uid("Deployment", deployment).into();
    if let Some(meta) = meta.as_object_mut() {
        meta.remove("resourceVersion");
        meta.remove("managedFields");
    }
    let count = replicas.to_string();
    let row = fake.new_row(
        &replicasets,
        Some(NS),
        name,
        &[("Desired", &count), ("Current", &count), ("Ready", &count)],
    );
    fake.set_row(&replicasets, row);
    fake.set_object(&replicasets, object);
    Ok(())
}

/// A Deployment `name` of `image`, running as `replicaset`, in the shop with `replicas` ready, made from the fixtures' `web`.
fn add_deployment(
    fake: &FakeApiServer,
    name: &str,
    replicaset: &str,
    image: &str,
    replicas: u32,
) -> Result<()> {
    let deployments = fake.gvr("deployments");
    let web = fake
        .object(&deployments, Some("demo"), "web")
        .context("the fixtures' web Deployment")?;
    // Its labels, selector and conditions name the new Deployment and its ReplicaSet.
    let text = serde_json::to_string(&web)?
        .replace(
            r#""app":"web""#,
            &format!(r#""app.kubernetes.io/name":"{name}""#),
        )
        .replace("web-69c6f74b8b", replicaset);
    let mut object: Value = serde_json::from_str(&text)?;
    object["metadata"]["name"] = name.into();
    object["metadata"]["namespace"] = NS.into();
    object["metadata"]["uid"] = format!("uid-deployment-{name}").into();
    object["metadata"]["creationTimestamp"] = ago(40 * DAY).into();
    if let Some(meta) = object["metadata"].as_object_mut() {
        meta.remove("resourceVersion");
    }
    object["spec"]["replicas"] = replicas.into();
    let container = &mut object["spec"]["template"]["spec"]["containers"][0];
    container["name"] = name.into();
    container["image"] = image.into();
    let count = replicas.to_string();
    let ready = format!("{replicas}/{replicas}");
    let selector = format!("app.kubernetes.io/name={name}");
    let row = fake.new_row(
        &deployments,
        Some(NS),
        name,
        &[
            ("Ready", &ready),
            ("Up-to-date", &count),
            ("Available", &count),
            ("Containers", name),
            ("Images", image),
            ("Selector", &selector),
        ],
    );
    fake.set_row(&deployments, row);
    fake.set_object(&deployments, object);
    Ok(())
}

/// Five tagged clusters, the production ones kept watching and saved as a set.
struct Fleet {
    servers: Vec<FakeApiServer>,
    scratch: Scratch,
}

impl Fleet {
    fn start() -> Result<Fleet> {
        let mut servers = Vec::new();
        for cluster in &CLUSTERS {
            let fake = FakeApiServer::start_blocking(Options {
                version: Some(cluster.version.to_owned()),
                ..Options::default()
            })?;
            stage(&fake, cluster)?;
            servers.push(fake);
        }
        let scratch = Scratch::new()?;
        let named: Vec<_> = servers
            .iter()
            .zip(&CLUSTERS)
            .map(|(fake, cluster)| (fake, cluster.name, None))
            .collect();
        write_kubeconfigs(&scratch.path().join("kubeconfig"), &named)?;
        Ok(Fleet { servers, scratch })
    }

    fn server(&self, cluster: &str) -> &FakeApiServer {
        let at = CLUSTERS
            .iter()
            .position(|c| c.name == cluster)
            .expect("a staged cluster");
        &self.servers[at]
    }

    fn settings(&self) -> String {
        let mut toml = String::new();
        let mut set = format!("[[cluster_sets]]\nid = \"{SET}\"\nname = \"{SET}\"\n");
        for (fake, cluster) in self.servers.iter().zip(&CLUSTERS) {
            let (context, server, tag) = (cluster.name, fake.url(), cluster.tag);
            toml.push_str(&format!(
                "[[cluster_tags]]\ncontext = \"{context}\"\nserver = \"{server}\"\ntag = \"{tag}\"\n"
            ));
            if watched(context) {
                toml.push_str(&format!(
                    "[[watched_clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\n"
                ));
                set.push_str(&format!(
                    "[[cluster_sets.members]]\ncontext = \"{context}\"\nserver = \"{server}\"\n"
                ));
            }
        }
        toml + &set
    }

    /// Launches the app on the fleet at the shots' size and waits until Home has read every
    /// cluster.
    fn launch(&self) -> Result<App> {
        let mut options =
            AppOptions::new(self.scratch.path().join("kubeconfig")).settings(&self.settings());
        for cluster in CLUSTERS.iter().filter(|c| watched(c.name)) {
            options = options.kept_watching(cluster.name);
        }
        let app = App::launch(options)?;
        let applied = app.request("resize_window", json!({"width": WIDTH, "height": HEIGHT}))?;
        anyhow::ensure!(
            applied["width"].as_f64() == Some(WIDTH),
            "the window did not become {WIDTH} wide: {applied}"
        );
        app.wait_for("/main/view", Equals("home".into()))?;
        app.wait_for(
            "/main/coverage",
            Contains(format!("{n} watched · {n} fully checked", n = watched_count()).into()),
        )?;
        Ok(app)
    }
}

/// Saves the state beside the shots (to check what they show), then shoots both themes.
fn shoot(app: &App, scene: &str) -> Result<()> {
    let name = format!("site-{scene}");
    let state = app.state()?;
    std::fs::write(
        app.screenshots_dir().join(format!("{name}-state.json")),
        serde_json::to_string_pretty(&state)?,
    )?;
    app.screenshot_themes(&name)?;
    Ok(())
}

/// Waits until every Home card shows its usage and was read.
fn wait_for_cards(app: &App) -> Result<Value> {
    for i in 0..watched_count() {
        app.wait_for(
            &format!("/main/watched/{i}/cpu_level"),
            Test::NotEquals(Value::Null),
        )?;
        app.wait_for(
            &format!("/main/watched/{i}/updated"),
            Test::NotEquals(Value::Null),
        )?;
    }
    Ok(app.wait_for("/main/problems/total", Test::at_least(2))?)
}

/// Connects the troubled cluster and opens its shop pods with their usage.
fn open_shop_pods(app: &App) -> Result<()> {
    connect(app, TROUBLED)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": [NS]}))?;
    open_live(app, "pods", HEALTHY.len() + 2)?;
    app.wait_for("/list/columns", Contains(json!("CPU")))?;
    app.wait_for(
        "/list/rows",
        Any(json!({"name": HEALTHY[0].0, "cells_by_column": {"CPU": HEALTHY[0].6}})),
    )?;
    Ok(())
}

// Home: the production clusters kept watching, the one with a crash loop and a pod stuck Pending first.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn site_home() -> Result<()> {
    let fleet = Fleet::start()?;
    let app = fleet.launch()?;
    let state = wait_for_cards(&app)?;
    assert_eq!(state["main"]["watched"][0]["cluster"], TROUBLED, "{state}");
    app.wait_for("/main/sets", Any(json!({"name": SET})))?;
    shoot(&app, "home")?;
    app.quit()?;
    Ok(())
}

// The Alerts inbox, open, with new incidents on two clusters.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn site_alerts() -> Result<()> {
    let fleet = Fleet::start()?;
    let app = fleet.launch()?;
    wait_for_cards(&app)?;
    for cluster in [TROUBLED, "prod-us"] {
        app.wait_for("/alerts/checked", Contains(cluster.into()))?;
    }
    fleet
        .server(TROUBLED)
        .add_pod(crashing("notifications-5d9f7c8b6-wd8fj", "notifications"));
    fleet
        .server("prod-us")
        .add_pod(crashing("inventory-7b8c9d6f5-n2c5s", "inventory"));
    app.wait_for_within(
        "/alerts/unacknowledged",
        Test::at_least(2),
        std::time::Duration::from_secs(90),
    )?;
    let state = app.state()?;
    std::fs::write(
        app.screenshots_dir().join("site-alerts-state.json"),
        serde_json::to_string_pretty(&state)?,
    )?;
    // The menu closes when the appearance changes, so it opens again for each theme.
    for (action, theme) in [
        ("flint::AppearanceLight", "light"),
        ("flint::AppearanceDark", "dark"),
    ] {
        app.dispatch(action, Value::Null)?;
        app.wait_for("/appearance", Equals(theme.into()))?;
        app.click("alerts-menu")?;
        app.wait_for("/menu/entries", Test::at_least(2))?;
        app.screenshot(&format!("site-alerts-{theme}"))?;
        app.press_key("escape")?;
        app.wait_for("/menu", Equals(Value::Null))?;
    }
    app.quit()?;
    Ok(())
}

// A saved set's dashboard: a card per production cluster, worst first, and the totals.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn site_set_dashboard() -> Result<()> {
    let fleet = Fleet::start()?;
    let app = fleet.launch()?;
    wait_for_cards(&app)?;
    app.dispatch("cluster_sets::OpenClusterSet", json!({"name": SET}))?;
    app.wait_for("/sets/open/label", Equals(SET.into()))?;
    app.dispatch("cluster_sets::OpenClusterSetDashboard", Value::Null)?;
    until(
        "a live card with metrics per member, the troubled one first",
        || app.state().unwrap_or(Value::Null),
        |state| {
            let cards = state["sets"]["open"]["dashboard"]["cards"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            cards.len() == 3
                && cards[0]["cluster"] == TROUBLED
                && cards
                    .iter()
                    .all(|card| card["state"] == "live" && card["note"].is_null())
        },
    )?;
    app.wait_for(
        "/sets/open/dashboard/problems/not_covered",
        Equals(json!([])),
    )?;
    app.wait_for("/sets/open/dashboard/problems/rows", Test::at_least(1))?;
    // A card's "Waiting for the first metrics sample" note can come back between polls, so each
    // theme waits for every card's metrics again right before its shot, and checks after it.
    let all_measured = |state: &Value| {
        state["sets"]["open"]["dashboard"]["cards"]
            .as_array()
            .is_some_and(|cards| cards.iter().all(|card| card["note"].is_null()))
    };
    for (action, theme) in [
        ("flint::AppearanceLight", "light"),
        ("flint::AppearanceDark", "dark"),
    ] {
        app.dispatch(action, Value::Null)?;
        app.wait_for("/appearance", Equals(theme.into()))?;
        until(
            "metrics on every card",
            || app.state().unwrap_or(Value::Null),
            all_measured,
        )?;
        app.screenshot(&format!("site-set-dashboard-{theme}"))?;
        let state = app.state()?;
        anyhow::ensure!(
            all_measured(&state),
            "a card lost its metrics during the {theme} shot"
        );
    }
    let state = app.state()?;
    std::fs::write(
        app.screenshots_dir().join("site-set-dashboard-state.json"),
        serde_json::to_string_pretty(&state)?,
    )?;
    app.quit()?;
    Ok(())
}

/// What the checkout service logs: a few minutes of orders, with a slow call and a failed one.
const CHECKOUT_LOG: &str = "\
INFO  checkout listening on :8080 (build 2.8.1, region eu-west-1)
INFO  connected to postgres://postgres.shop.svc:5432/orders (pool 20)
INFO  POST /v1/orders 201 42ms order=ord_8f2k1 items=3 total=84.20 EUR
INFO  POST /v1/orders 201 38ms order=ord_8f2k2 items=1 total=19.90 EUR
INFO  GET  /v1/orders/ord_8f2k1 200 6ms
INFO  POST /v1/orders 201 51ms order=ord_8f2k3 items=2 total=47.50 EUR
WARN  payments: slow response from payments.shop.svc (1.8s), retrying
INFO  POST /v1/orders 201 1904ms order=ord_8f2k4 items=4 total=132.00 EUR
INFO  GET  /healthz 200 1ms
INFO  POST /v1/orders 201 44ms order=ord_8f2k5 items=1 total=24.00 EUR
ERROR payments: POST /v1/charges failed: connection refused (payments.shop.svc:8443)
WARN  order ord_8f2k6 parked for retry (attempt 1 of 5)
INFO  POST /v1/orders 202 12ms order=ord_8f2k6 status=pending_payment
INFO  GET  /v1/cart/c_19a 200 9ms
ERROR payments: POST /v1/charges failed: connection refused (payments.shop.svc:8443)
WARN  order ord_8f2k7 parked for retry (attempt 1 of 5)
INFO  POST /v1/orders 202 11ms order=ord_8f2k7 status=pending_payment
INFO  GET  /healthz 200 1ms
INFO  retry worker: 2 orders waiting for payments
INFO  GET  /v1/orders/ord_8f2k5 200 5ms
WARN  circuit breaker for payments is now open (5 failures in 30s)
INFO  POST /v1/orders 202 9ms order=ord_8f2k8 status=pending_payment
INFO  GET  /metrics 200 3ms";

// A pod's logs in the dock, warnings and errors marked.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn site_logs() -> Result<()> {
    let fleet = Fleet::start()?;
    let app = fleet.launch()?;
    open_shop_pods(&app)?;
    select(&app, Some(NS), SHOWN)?;
    app.dispatch("detail::OpenLogs", Value::Null)?;
    app.wait_for("/dock/tabs", Test::at_least(1))?;
    app.wait_for(
        "/dock/tabs",
        Any(json!({"kind": "pod_logs", "status": {"state": "streaming"}})),
    )?;
    app.dispatch("workspace::SetDockHeight", json!({"height": 440}))?;
    let fake = fleet.server(TROUBLED);
    fake.append_log(&ContainerLog::new(NS, SHOWN), CHECKOUT_LOG);
    let last = CHECKOUT_LOG.lines().last().unwrap_or_default();
    until(
        "the log's last line",
        || {
            app.state()
                .map(|s| s["dock"].to_string())
                .unwrap_or_default()
        },
        |dock| dock.contains(last),
    )?;
    shoot(&app, "logs")?;
    app.quit()?;
    Ok(())
}

// Rollout Restart across the production set: the one confirmation, listing each member.
#[test]
#[ignore = "app e2e: needs macOS with a GUI session (see docs/TESTING.md)"]
fn site_fleet_confirm() -> Result<()> {
    const ROWS: &str = "/sets/open/list/rows";
    let fleet = Fleet::start()?;
    let app = fleet.launch()?;
    wait_for_cards(&app)?;
    app.dispatch("cluster_sets::OpenClusterSet", json!({"name": SET}))?;
    app.wait_for("/sets/open/label", Equals(SET.into()))?;
    // Loopback clusters are protected: unlocked for the session, as a person would.
    for cluster in CLUSTERS.iter().filter(|c| watched(c.name)) {
        lift_protection(&app, cluster.name, "UnlockCluster", "unlocked")?;
    }
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": [NS]}))?;
    app.open_view("deployments.apps")?;
    app.wait_for("/sets/open/list/kind", Equals("deployments.apps".into()))?;
    let state = app.wait_for(
        ROWS,
        Any(json!({"name": "checkout", "cells_by_column": {"Cluster": TROUBLED}})),
    )?;
    app.wait_for(ROWS, Test::at_least(3))?;
    let id = state["sets"]["open"]["list"]["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["name"] == "checkout" && row["cells_by_column"]["Cluster"] == TROUBLED)
        .and_then(|row| row["id"].as_str())
        .context("the troubled cluster's checkout row")?
        .to_owned();
    app.click(&id)?;
    app.wait_for("/detail/name", Equals("checkout".into()))?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    wait_offered(&app, "cluster_sets::RestartAcrossSet")?;
    app.dispatch("cluster_sets::RestartAcrossSet", Value::Null)?;
    until(
        "the plan for every member",
        || app.state().unwrap_or(Value::Null),
        |state| {
            let title = state["dialog"]["title"].as_str().unwrap_or_default();
            let text = state["dialog"]["text"].as_str().unwrap_or_default();
            title.starts_with("Restart")
                && CLUSTERS
                    .iter()
                    .filter(|c| watched(c.name))
                    .all(|c| text.contains(c.name))
        },
    )?;
    shoot(&app, "fleet-confirm")?;
    app.dispatch("ui::Cancel", Value::Null)?;
    app.wait_for("/dialog", Equals(Value::Null))?;
    // Only the preview's dry runs reached the clusters.
    for cluster in &CLUSTERS {
        let fake = fleet.server(cluster.name);
        anyhow::ensure!(
            fake.writes().iter().all(|w| w.query.contains("dryRun=All")),
            "{}: {:?}",
            cluster.name,
            fake.writes()
        );
    }
    app.quit()?;
    Ok(())
}
