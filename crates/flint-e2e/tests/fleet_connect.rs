//! Clusters only kept watching, connected for a fleet action without being selected, against
//! fake API servers and a fake exec plugin: what a write needs before it is let through, what
//! refuses the connection, what one click runs, and what is left once the connection is let go.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flint_core::events::Events;
use flint_core::fleet::{FleetAction, FleetCancel, FleetObject, FleetPlan, FleetPreview};
use flint_core::fleet_connect::{FleetConnectTarget, FleetConnection, FleetSignIn, FleetSlotState};
use flint_core::handle::{AdmittedMember, Command, CoreHandle, Event};
use flint_core::keep_watching::{BackgroundSignIn, KeepWatching, SignInTarget};
use flint_core::port_forward::{ForwardRequest, ForwardState, ForwardTarget};
use flint_core::settings::ClusterPin;
use flint_core::{ConnectionIdentity, ConnectionState, KindId, Settings};
use flint_e2e::fake_api::{FakeApiServer, Fault, Gvr, Options, Rollouts};
use serde_json::{Value, json};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

/// Long enough for a retry, a second run or a late result to have shown.
const QUIET: Duration = Duration::from_millis(500);
const LASTING: &str = "2099-01-01T00:00:00Z";
/// A token already due: the next request runs the plugin again.
const EXPIRED: &str = "2020-01-01T00:00:00Z";

fn deployments() -> Gvr {
    Gvr::new("apps", "v1", "deployments")
}

fn deployment() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "web", "namespace": "demo", "uid": "uid-web", "resourceVersion": "100",
            "generation": 1,
        },
        "spec": {"replicas": 2, "template": {"metadata": {}}},
    })
}

async fn server() -> FakeApiServer {
    let server = FakeApiServer::start_with(Options {
        rollouts: Rollouts::Finished,
        ..Options::default()
    })
    .await
    .unwrap();
    server.set_object(&deployments(), deployment());
    // A write with a plugin's credential asks who it is first.
    server.set_identity("casey");
    server
}

fn replicas(server: &FakeApiServer) -> u64 {
    let object = server.object(&deployments(), Some("demo"), "web").unwrap();
    object["spec"]["replicas"].as_u64().unwrap()
}

/// How a context signs in.
#[derive(Clone, Copy)]
enum SignsIn {
    /// With the fake servers' static credential.
    Static,
    /// With the fake plugin, run with this argument.
    Plugin(&'static str),
}
use SignsIn::{Plugin, Static};

/// A fake plugin that notes its argument in `plugin-runs`, waits while `plugin-waits` exists, and
/// answers with a token expiring at what `plugin-expires` holds.
fn write_plugin(dir: &Path) -> PathBuf {
    let script = dir.join("plugin.sh");
    let dir = dir.display();
    let text = format!(
        "#!/bin/sh\necho \"$1\" >> '{dir}/plugin-runs'\n\
         while [ -e '{dir}/plugin-waits' ]; do sleep 0.02; done\n\
         echo \"$1\" >> '{dir}/plugin-ends'\n\
         printf '{{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
         \"kind\":\"ExecCredential\",\"status\":{{\"token\":\"t\",\
         \"expirationTimestamp\":\"%s\"}}}}' \"$(cat '{dir}/plugin-expires')\"\n"
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A kubeconfig with one context for each of `contexts`.
fn config(contexts: &[(&str, &FakeApiServer, SignsIn)], script: &Path) -> String {
    let mut merged = json!({
        "apiVersion": "v1", "kind": "Config", "users": [], "clusters": [], "contexts": [],
    });
    for (name, server, signs_in) in contexts {
        let mut one = serde_json::to_value(server.kubeconfig_named(name, Some("demo"))).unwrap();
        one["users"][0]["name"] = format!("{name}-user").into();
        one["clusters"][0]["name"] = format!("{name}-cluster").into();
        one["contexts"][0]["context"]["user"] = format!("{name}-user").into();
        one["contexts"][0]["context"]["cluster"] = format!("{name}-cluster").into();
        if let Plugin(argument) = signs_in {
            one["users"][0]["user"] = json!({ "exec": {
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": script.to_str().unwrap(),
                "args": [argument],
                "interactiveMode": "IfAvailable",
            }});
        }
        for key in ["users", "clusters", "contexts"] {
            let entry = one[key][0].clone();
            merged[key].as_array_mut().unwrap().push(entry);
        }
    }
    merged.to_string()
}

/// A core with `a` selected and every other context only kept watching, its feed up.
struct Kept {
    core: Core,
    contexts: Vec<(&'static str, FakeApiServer, SignsIn)>,
    file: PathBuf,
    script: PathBuf,
    events: Events,
}

impl Kept {
    async fn start(kept: &[(&'static str, SignsIn)]) -> Kept {
        let mut contexts = vec![("a", server().await, Static)];
        for (name, signs_in) in kept {
            contexts.push((*name, server().await, *signs_in));
        }
        let dir = tempfile::tempdir().unwrap();
        let script = write_plugin(dir.path());
        std::fs::write(dir.path().join("plugin-expires"), LASTING).unwrap();
        let file = dir.path().join("kubeconfig");
        let drawn: Vec<_> = contexts.iter().map(|(n, s, c)| (*n, s, *c)).collect();
        std::fs::write(&file, config(&drawn, &script)).unwrap();
        let core = Core::start_on_context(dir, vec![file.clone()], Settings::default(), "a").await;
        let events = core.handle.events();
        let kept_now = Kept {
            core,
            contexts,
            file,
            script,
            events,
        };
        for (name, signs_in) in kept {
            kept_now.keep(name, *signs_in).await;
        }
        for (name, server, _) in &kept_now.contexts {
            kept_now.handle().unlock(name, &server.url());
        }
        kept_now
    }

    fn handle(&self) -> &CoreHandle {
        &self.core.handle
    }

    /// Keeps `name` watching and waits for its feed, signing it in once if it needs that.
    async fn keep(&self, name: &str, signs_in: SignsIn) {
        let view = self.handle().keep_watching().await[name].clone();
        self.handle().send(Command::SetKeepWatching {
            cluster: name.to_owned(),
            definition: view.definition,
        });
        if matches!(signs_in, Plugin(_)) {
            self.until_status(name, KeepWatching::NeedsConfirming).await;
            let url = self.server(name).url();
            self.handle()
                .sign_in_watched(
                    name,
                    &url,
                    view.definition,
                    view.shown_sign_in,
                    Instant::now(),
                )
                .await
                .expect("the home card signs it in");
        }
        self.until_watched(name).await;
    }

    async fn status(&self, name: &str) -> KeepWatching {
        self.handle().keep_watching().await[name].status
    }

    async fn until_status(&self, name: &str, wanted: KeepWatching) {
        eventually(async || self.status(name).await == wanted).await;
    }

    async fn until_watched(&self, name: &str) {
        self.until_status(name, KeepWatching::Watching).await;
        eventually(async || self.handle().telemetry(name).is_some()).await;
    }

    fn server(&self, name: &str) -> &FakeApiServer {
        &self.contexts.iter().find(|(n, ..)| *n == name).unwrap().1
    }

    fn path(&self, name: &str) -> PathBuf {
        self.core.dir.path().join(name)
    }

    /// The argument of every plugin run so far.
    fn runs(&self) -> Vec<String> {
        lines(&self.path("plugin-runs"))
    }

    async fn drawn(&self, name: &str) -> ConnectionIdentity {
        self.handle().connection_identity_of(name).await.unwrap()
    }

    async fn target(&self, name: &str) -> FleetConnectTarget {
        FleetConnectTarget {
            cluster: name.to_owned(),
            connection: self.drawn(name).await,
        }
    }

    /// Asks for a connection to `names` as they are drawn now.
    async fn connect(&self, names: &[&str]) -> Result<FleetConnection, String> {
        let mut targets = Vec::new();
        for name in names {
            targets.push(self.target(name).await);
        }
        self.handle().connect_fleet(targets).await
    }

    /// Writes the kubeconfig with `name` on `server`, and reads it.
    async fn repoint(&self, name: &str, server: &FakeApiServer) {
        let contexts: Vec<_> = self
            .contexts
            .iter()
            .map(|(n, s, c)| (*n, if *n == name { server } else { s }, *c))
            .collect();
        std::fs::write(&self.file, config(&contexts, &self.script)).unwrap();
        eventually(async || self.handle().reload_kubeconfig().await.is_ok()).await;
    }

    /// The review of scaling the Deployment to 5 on `names`, each bound to the connection drawn.
    async fn review(&self, names: &[&str]) -> Result<FleetPreview, String> {
        let mut drawn = Vec::new();
        for name in names {
            let pin = ClusterPin::new(*name, self.server(name).url());
            drawn.push((pin, Some(self.drawn(name).await)));
        }
        // Admitted with one more: a set holds at least two. Only `names` are in the plan.
        let mut pins = drawn.clone();
        let beside = self.contexts.iter().find(|(n, ..)| !names.contains(n));
        let (beside, server, _) = beside.unwrap();
        pins.push((
            ClusterPin::new(*beside, server.url()),
            Some(self.drawn(beside).await),
        ));
        let admitted = self.handle().preview_running_set_drawn(pins).await?;
        let mut members: Vec<AdmittedMember> = admitted.members;
        members.retain(|member| names.contains(&member.context()));
        let object = FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
        };
        let mut plan = FleetPlan::new(FleetAction::Scale { to: 5 }, object, members)
            .map_err(|e| e.to_string())?;
        for (pin, connection) in drawn {
            plan = plan
                .with_drawn_connection(&pin.context, connection.unwrap())
                .unwrap();
        }
        Ok(self.handle().preview_fleet(plan).await)
    }

    /// Whether a write to `name` can be reviewed now.
    async fn writable(&self, name: &str) -> bool {
        self.review(&[name])
            .await
            .is_ok_and(|review| review.entries()[0].refusal().is_none())
    }

    /// Fails if the selection moved since the last look at the events.
    async fn nothing_moved(&self) {
        for event in said(&self.events).await {
            assert!(
                !matches!(&event, Event::ActiveChanged(active) if active.as_deref() != Some("a")),
                "the selection moved: {event:?}"
            );
        }
    }
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

async fn eventually(check: impl AsyncFn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("in time");
}

fn state(connection: &FleetConnection, name: &str) -> FleetSlotState {
    let slots = connection.slots();
    let slot = slots.iter().find(|slot| slot.cluster == name);
    slot.expect("a cluster of the connection").state.clone()
}

async fn until_state(
    connection: &FleetConnection,
    name: &str,
    wanted: impl Fn(&FleetSlotState) -> bool,
) {
    let reached = tokio::time::timeout(WAIT, async {
        while !wanted(&state(connection, name)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "{name}: {:?}", state(connection, name));
}

async fn until_connected(connection: &FleetConnection, names: &[&str]) {
    for name in names {
        until_state(connection, name, |s| *s == FleetSlotState::Connected).await;
    }
}

fn refused(state: &FleetSlotState) -> bool {
    matches!(state, FleetSlotState::Refused(_))
}

fn sign_in(connection: &FleetConnection, name: &str) -> FleetSignIn {
    match state(connection, name) {
        FleetSlotState::NeedsSignIn(sign_in) => sign_in,
        other => panic!("{name} waits for no sign-in: {other:?}"),
    }
}

async fn click(connection: &FleetConnection, names: &[&str]) -> Result<(), String> {
    let targets: Vec<SignInTarget> = names
        .iter()
        .map(|name| sign_in(connection, name).target)
        .collect();
    connection.sign_in(targets, Instant::now()).await
}

/// Every event since the last look.
async fn said(events: &Events) -> Vec<Event> {
    let mut said = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(50), events.recv()).await {
        said.push(event);
    }
    said
}

/// The last state `events` gave `name`'s connection.
async fn last_state(events: &Events, name: &str) -> Option<ConnectionState> {
    let mut last = None;
    for event in said(events).await {
        if let Event::ConnectionChanged { cluster, state } = event
            && cluster == name
        {
            last = Some(state);
        }
    }
    last
}

// covers UP-103: a write to a cluster only watched is refused until its own connection is up;
// then it goes the usual way. The selection stays, and letting go of the connection puts the
// cluster back as it was, still watched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watched_cluster_is_written_to_only_while_connected_for_it() {
    let kept = Kept::start(&[("b", Static)]).await;
    assert!(!kept.writable("b").await, "nothing connected it");
    let (hold, held) = Fault::hold();
    kept.server("b").inject(hold);

    let connection = kept.connect(&["a", "b"]).await.unwrap();
    assert_eq!(state(&connection, "a"), FleetSlotState::Connected);
    assert_eq!(state(&connection, "b"), FleetSlotState::Connecting);
    held.reached().await;
    assert!(!kept.writable("b").await, "still connecting");
    kept.server("b").clear_faults();
    held.release();
    until_connected(&connection, &["b"]).await;

    let review = kept.review(&["b"]).await.unwrap();
    assert_eq!(review.entries()[0].refusal(), None);
    assert_eq!(replicas(kept.server("b")), 2, "a dry run");
    kept.handle()
        .run_fleet(review, FleetCancel::new(), |_| {})
        .await;
    assert_eq!(replicas(kept.server("b")), 5);
    kept.nothing_moved().await;

    drop(connection);
    eventually(async || !kept.writable("b").await).await;
    tokio::time::sleep(QUIET).await;
    assert!(!kept.writable("b").await, "nothing connects it again");
    assert_eq!(kept.status("b").await, KeepWatching::Watching);
    assert!(kept.handle().telemetry("b").is_some(), "its watch runs on");
    assert!(
        kept.writable("a").await,
        "the selected cluster is untouched"
    );
    assert!(kept.server("a").writes().iter().all(|w| w.is_dry_run()));
    kept.nothing_moved().await;
}

// No watch starts for a cluster connected for a fleet action beyond those that kept it watched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connecting_for_a_fleet_action_starts_no_watch() {
    let kept = Kept::start(&[("b", Static)]).await;
    tokio::time::sleep(QUIET).await;
    let pods = Gvr::core("pods");
    let before = kept.server("b").open_watches(&pods);

    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.server("b").open_watches(&pods), before);
    drop(connection);
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.server("b").open_watches(&pods), before);
}

// covers UP-103: another definition or server than the one drawn refuses the connection before it
// starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_changed_before_connecting_is_refused() {
    let kept = Kept::start(&[("b", Static)]).await;
    let drawn = kept.target("b").await;
    let elsewhere = server().await;
    kept.repoint("b", &elsewhere).await;

    let connection = kept.handle().connect_fleet(vec![drawn.clone()]).await;
    let connection = connection.unwrap();
    assert!(refused(&state(&connection, "b")));
    drop(connection);

    // Put back, it is still not what was drawn.
    kept.repoint("b", kept.server("b")).await;
    let connection = kept.handle().connect_fleet(vec![drawn]).await.unwrap();
    assert!(refused(&state(&connection, "b")));
    tokio::time::sleep(QUIET).await;
    assert!(!kept.writable("b").await);
}

// covers UP-103: a change while it connects ends that connection; nothing is written anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_changed_while_connecting_is_refused() {
    let kept = Kept::start(&[("b", Static)]).await;
    let (hold, held) = Fault::hold();
    kept.server("b").inject(hold);
    let connection = kept.connect(&["b"]).await.unwrap();
    held.reached().await;
    let elsewhere = server().await;

    kept.repoint("b", &elsewhere).await;
    until_state(&connection, "b", refused).await;
    kept.server("b").clear_faults();
    held.release();
    tokio::time::sleep(QUIET).await;
    assert!(elsewhere.writes().is_empty());
    assert!(refused(&state(&connection, "b")));
    assert!(!kept.writable("b").await);
}

// covers UP-103: the same once it is connected, and for a file that can't be read any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_changed_once_connected_is_refused() {
    let kept = Kept::start(&[("b", Static), ("c", Static)]).await;
    let connection = kept.connect(&["b", "c"]).await.unwrap();
    until_connected(&connection, &["b", "c"]).await;
    let review = kept.review(&["b"]).await.unwrap();
    let elsewhere = server().await;

    kept.repoint("b", &elsewhere).await;
    until_state(&connection, "b", refused).await;
    assert_eq!(state(&connection, "c"), FleetSlotState::Connected);
    kept.handle()
        .run_fleet(review, FleetCancel::new(), |_| {})
        .await;
    assert_eq!(replicas(kept.server("b")), 2);
    assert_eq!(replicas(&elsewhere), 2);

    std::fs::write(&kept.file, "clusters: [").unwrap();
    let _ = kept.handle().reload_kubeconfig().await;
    until_state(&connection, "c", refused).await;
}

// A disconnect refuses the cluster, while it connects and after; also one sent right before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnected_cluster_is_refused() {
    let kept = Kept::start(&[("b", Static), ("c", Static)]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    kept.handle()
        .send(Command::DisconnectCluster("b".to_owned()));
    until_state(&connection, "b", refused).await;
    drop(connection);
    assert!(!kept.writable("b").await);

    let (hold, held) = Fault::hold();
    kept.server("c").inject(hold);
    let connection = kept.connect(&["c"]).await.unwrap();
    held.reached().await;
    kept.handle()
        .send(Command::DisconnectCluster("c".to_owned()));
    until_state(&connection, "c", refused).await;
}

// covers UP-103: one run takes five clusters, and a sixth refuses the request as a whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sixth_cluster_is_never_connected() {
    let names = ["b", "c", "d", "e", "f", "g"];
    let all: Vec<_> = names.iter().map(|name| (*name, Static)).collect();
    let kept = Kept::start(&all).await;
    said(&kept.events).await;

    let refused = kept.connect(&names).await.unwrap_err();
    assert!(refused.contains("at most 5"), "{refused}");
    tokio::time::sleep(QUIET).await;
    for event in said(&kept.events).await {
        assert!(
            !matches!(event, Event::ConnectionChanged { .. }),
            "{event:?}"
        );
    }

    let connection = kept.connect(&names[..5]).await.unwrap();
    until_connected(&connection, &names[..5]).await;
    let second = kept.connect(&["g"]).await.unwrap_err();
    assert!(second.contains("Another fleet action"), "{second}");
    assert!(!kept.writable("g").await);
    drop(connection);
    let connection = kept.connect(&["g"]).await.unwrap();
    until_connected(&connection, &["g"]).await;
}

// covers UP-103: a sign-in command runs on its own click alone, once, and the write it was for
// runs nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_runs_the_sign_in_once_and_nothing_does_without() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    let before = kept.runs().len();

    let connection = kept.connect(&["b"]).await.unwrap();
    let asks = sign_in(&connection, "b");
    assert!(asks.command.contains("plugin.sh"), "{}", asks.command);
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), before, "nothing runs before the click");
    assert!(!kept.writable("b").await);

    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let review = kept.review(&["b"]).await.unwrap();
    assert_eq!(review.entries()[0].refusal(), None);
    kept.handle()
        .run_fleet(review, FleetCancel::new(), |_| {})
        .await;
    assert_eq!(replicas(kept.server("b")), 5);
    assert_eq!(kept.runs().len(), before + 1, "one run for one click");
    let again = connection.sign_in(vec![asks.target], Instant::now()).await;
    assert!(again.is_err(), "it waits for no sign-in");

    drop(connection);
    eventually(async || !kept.writable("b").await).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), before + 1);
    let view = kept.handle().keep_watching().await["b"].clone();
    assert_eq!(view.status, KeepWatching::Watching);
    assert_eq!(view.sign_in, BackgroundSignIn::Off, "nothing was saved");
    kept.nothing_moved().await;
}

// The consent saved for background sign-in is for watching: the fleet action asks for a click.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_sign_in_consent_does_not_connect_a_cluster_for_writing() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    let shown = kept.handle().keep_watching().await["b"].shown_sign_in;
    let offer = kept
        .handle()
        .offer_keep_watching("b", shown.unwrap())
        .await
        .unwrap();
    kept.handle()
        .send(Command::ApproveKeepWatching(offer.approve()));
    eventually(async || kept.handle().keep_watching().await["b"].sign_in == BackgroundSignIn::On)
        .await;
    kept.until_watched("b").await;
    tokio::time::sleep(QUIET).await;
    let before = kept.runs().len();

    let connection = kept.connect(&["b"]).await.unwrap();
    sign_in(&connection, "b");
    tokio::time::sleep(QUIET).await;
    sign_in(&connection, "b");
    assert_eq!(kept.runs().len(), before);
    assert!(!kept.writable("b").await);
}

// covers UP-103: one click never runs commands that differ. Those the same in every part share
// one, each with a run of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_click_covers_only_the_same_command() {
    let kept = Kept::start(&[
        ("b", Plugin("one")),
        ("c", Plugin("one")),
        ("d", Plugin("two")),
    ])
    .await;
    let before = kept.runs();
    let connection = kept.connect(&["b", "c", "d"]).await.unwrap();
    let run = |name| sign_in(&connection, name).execution;
    assert_eq!(run("b"), run("c"));
    assert_ne!(run("b"), run("d"));

    let refused = click(&connection, &["b", "d"]).await.unwrap_err();
    assert!(refused.contains("different commands"), "{refused}");
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs(), before, "nothing ran");

    click(&connection, &["b", "c"]).await.unwrap();
    until_connected(&connection, &["b", "c"]).await;
    sign_in(&connection, "d");
    assert_eq!(kept.runs()[before.len()..], ["one", "one"]);
    for event in said(&kept.events).await {
        assert!(
            !matches!(event, Event::SignInQueueChanged(_)),
            "not shown as a sign-in of Home's"
        );
    }
    click(&connection, &["d"]).await.unwrap();
    until_connected(&connection, &["d"]).await;
    assert_eq!(kept.runs()[before.len()..], ["one", "one", "two"]);
}

// Letting go while a command runs ends it, starts none that waits behind it, and leaves the
// watches running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn letting_go_ends_a_sign_in_under_way() {
    let kept = Kept::start(&[("b", Plugin("one")), ("c", Plugin("one"))]).await;
    let (runs, ends) = (kept.runs().len(), lines(&kept.path("plugin-ends")).len());
    std::fs::write(kept.path("plugin-waits"), "").unwrap();
    let connection = kept.connect(&["b", "c"]).await.unwrap();
    click(&connection, &["b", "c"]).await.unwrap();
    eventually(async || kept.runs().len() == runs + 1).await;
    assert_eq!(state(&connection, "c"), FleetSlotState::SignInQueued);

    drop(connection);
    tokio::time::sleep(QUIET).await;
    std::fs::remove_file(kept.path("plugin-waits")).unwrap();
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), runs + 1, "the second never started");
    assert_eq!(
        lines(&kept.path("plugin-ends")).len(),
        ends,
        "the first was killed"
    );
    for name in ["b", "c"] {
        assert!(!kept.writable(name).await);
        assert_eq!(kept.status(name).await, KeepWatching::Watching);
        assert!(kept.handle().telemetry(name).is_some());
    }
    // And another fleet action can start.
    let connection = kept.connect(&["b", "c"]).await.unwrap();
    click(&connection, &["b", "c"]).await.unwrap();
    until_connected(&connection, &["b", "c"]).await;
}

// The credential of one run ends: its command is not run again, and the cluster asks for a click.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_that_runs_out_waits_for_another_click() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    let before = kept.runs().len();
    std::fs::write(kept.path("plugin-expires"), EXPIRED).unwrap();
    let connection = kept.connect(&["b"]).await.unwrap();
    click(&connection, &["b"]).await.unwrap();

    until_state(
        &connection,
        "b",
        |state| matches!(state, FleetSlotState::NeedsSignIn(s) if s.failed.is_some()),
    )
    .await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), before + 1);
    assert!(!kept.writable("b").await);

    std::fs::write(kept.path("plugin-expires"), LASTING).unwrap();
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    assert_eq!(kept.runs().len(), before + 2);
}

// A cluster that can't be connected says why, is not tried again, and keeps its watch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_connection_says_why_and_leaves_nothing() {
    let kept = Kept::start(&[("b", Static)]).await;
    kept.server("b").inject(Fault::status(500));
    let connection = kept.connect(&["b"]).await.unwrap();
    until_state(&connection, "b", |s| matches!(s, FleetSlotState::Failed(_))).await;
    kept.server("b").clear_faults();

    tokio::time::sleep(QUIET).await;
    assert!(matches!(state(&connection, "b"), FleetSlotState::Failed(_)));
    assert_eq!(
        last_state(&kept.events, "b").await,
        Some(ConnectionState::Disconnected),
        "no failure is left on the cluster"
    );
    assert_eq!(kept.status("b").await, KeepWatching::Watching);
    drop(connection);
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
}

// One the person selects meanwhile is theirs: letting go does not touch it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_selected_meanwhile_stays_connected() {
    let kept = Kept::start(&[("b", Static)]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    kept.core.activate("b").await;
    assert_eq!(state(&connection, "b"), FleetSlotState::Connected);

    drop(connection);
    tokio::time::sleep(QUIET).await;
    assert!(kept.writable("b").await);
}

// A port-forward started on the connection keeps it until that forward ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_forward_started_meanwhile_keeps_its_connection() {
    let kept = Kept::start(&[("b", Static)]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let forward = kept.handle().port_forward(ForwardRequest {
        cluster: "b".into(),
        namespace: "demo".into(),
        target: ForwardTarget::Pod("web-69c6f74b8b-qv4xv".into()),
        remote_port: 8080,
        local_port: None,
        server: None,
        uid: None,
        on: None,
    });
    eventually(async || forward.snapshot().state != ForwardState::Starting).await;
    assert_eq!(forward.snapshot().state, ForwardState::Listening);

    drop(connection);
    tokio::time::sleep(QUIET).await;
    assert_eq!(forward.snapshot().state, ForwardState::Listening);
    drop(forward);
    eventually(async || !kept.writable("b").await).await;
}
