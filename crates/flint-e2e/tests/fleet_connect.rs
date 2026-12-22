//! Clusters only kept watching, connected for a fleet action without being selected, against
//! fake API servers and a fake exec plugin: what a write needs before it is let through, what
//! refuses the connection, what one click runs, and what is left once the connection is let go.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use flint_core::cluster_status::{FeedSource, Presence};
use flint_core::events::Events;
use flint_core::fleet::{
    FleetAction, FleetCancel, FleetObject, FleetPlan, FleetPreview, FleetReport, FleetResult,
    FleetSkip, FleetStatus,
};
use flint_core::fleet_connect::{FleetConnectTarget, FleetConnection, FleetSignIn, FleetSlotState};
use flint_core::handle::{AdmittedMember, Command, CoreHandle, Event, MemberStatus};
use flint_core::keep_watching::{BackgroundSignIn, KeepWatching, SignInTarget};
use flint_core::logs::{LogOptions, LogState, LogTarget};
use flint_core::port_forward::{ForwardRequest, ForwardState, ForwardTarget, PortForward};
use flint_core::settings::ClusterPin;
use flint_core::sign_in_click::SignInClick;
use flint_core::{ConnectionIdentity, ConnectionState, KindId, LogSession, Settings};
use flint_e2e::fake_api::{
    ContainerLog, FakeApiServer, FakePod, Fault, Gvr, Options, Rollouts, Verb,
};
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
                    SignInClick::now(),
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

    /// Selects `name`, and waits until it is: every request after this finds it selected, though not
    /// connected yet. Commands and requests go through queues with no order between them, so one
    /// sent right after the command may be handled before it. A discovery, which
    /// [`Core::activate`] waits for, may be that of the connection a fleet action made.
    async fn select(&self, name: &str) {
        let events = self.handle().events();
        self.handle().send(Command::Activate(name.to_owned()));
        tokio::time::timeout(WAIT, async {
            loop {
                if let Event::ActiveChanged(Some(id)) = events.recv().await.expect("core running")
                    && id == name
                {
                    return;
                }
            }
        })
        .await
        .expect("selected in time");
    }

    /// Asks for a connection to `names` as they are drawn now.
    async fn connect(&self, names: &[&str]) -> Result<FleetConnection, String> {
        let mut targets = Vec::new();
        for name in names {
            targets.push(self.target(name).await);
        }
        let opened = self.handle().connect_fleet(targets).await;
        opened.map_err(|refused| refused.why)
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

    /// Runs `review` on `connection`.
    async fn run(
        &self,
        review: FleetPreview,
        connection: &FleetConnection,
        heard: impl FnMut(&FleetResult) + Send + 'static,
    ) -> FleetReport {
        let review = review.on(connection.hold());
        let run = self.handle().run_fleet(review, FleetCancel::new(), heard);
        tokio::time::timeout(WAIT, run).await.expect("in time")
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

fn connection_ended(name: &str) -> FleetStatus {
    FleetStatus::Skipped(FleetSkip::ConnectionEnded(name.to_owned()))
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
    connection.sign_in(targets, SignInClick::now()).await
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
    // Home and the sidebar show it as before meanwhile: read by its watch.
    let watching = Presence::Watching {
        source: FeedSource::Kept,
    };
    let shown = || kept.handle().cluster_status("b").unwrap().presence;
    assert_eq!(shown(), watching);
    kept.server("b").clear_faults();
    held.release();
    until_connected(&connection, &["b"]).await;
    assert_eq!(shown(), watching);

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
    let again = connection
        .sign_in(vec![asks.target], SignInClick::now())
        .await;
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
    kept.select("b").await;
    assert_eq!(state(&connection, "b"), FleetSlotState::Connected);

    drop(connection);
    tokio::time::sleep(QUIET).await;
    assert!(kept.writable("b").await);
}

fn forward(kept: &Kept, name: &str) -> PortForward {
    kept.handle().port_forward(ForwardRequest {
        cluster: name.into(),
        namespace: "demo".into(),
        target: ForwardTarget::Pod("web-69c6f74b8b-qv4xv".into()),
        remote_port: 8080,
        local_port: None,
        server: None,
        uid: None,
        on: None,
    })
}

async fn until_started(forward: &PortForward) -> ForwardState {
    eventually(async || forward.snapshot().state != ForwardState::Starting).await;
    forward.snapshot().state
}

// A port-forward started on the connection keeps it until that forward ends, also when the
// cluster is left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_forward_started_meanwhile_keeps_its_connection() {
    for left_out in [false, true] {
        let kept = Kept::start(&[("b", Static)]).await;
        let connection = kept.connect(&["b"]).await.unwrap();
        until_connected(&connection, &["b"]).await;
        let forward = forward(&kept, "b");
        assert_eq!(until_started(&forward).await, ForwardState::Listening);

        if left_out {
            connection.leave_out("b");
            until_state(&connection, "b", |s| *s == FleetSlotState::LeftOut).await;
        }
        drop(connection);
        tokio::time::sleep(QUIET).await;
        assert_eq!(forward.snapshot().state, ForwardState::Listening);
        drop(forward);
        eventually(async || !kept.writable("b").await).await;
    }
}

/// `b`, disconnected and still watched, connected for an action that has ended, its connection
/// left to a port-forward that started meanwhile, with a log tab open on it.
async fn left_to_a_forward() -> (Kept, PortForward, LogSession) {
    let kept = Kept::start(&[("b", Static)]).await;
    let server = kept.server("b");
    server.add_pod(FakePod::new("demo", "talker", &["app"]));
    kept.handle()
        .send(Command::DisconnectCluster("b".to_owned()));
    eventually(async || {
        let said = said(&kept.events).await;
        (said.iter())
            .any(|event| matches!(event, Event::WritesEnded { cluster, .. } if cluster == "b"))
    })
    .await;
    kept.until_watched("b").await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let forward = forward(&kept, "b");
    assert_eq!(until_started(&forward).await, ForwardState::Listening);
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: None,
    };
    let logs = kept.handle().open_logs("b", target, LogOptions::default());
    server.wait_for_log_streams(1, WAIT).await.unwrap();

    drop(connection);
    tokio::time::sleep(QUIET).await;
    assert_eq!(forward.snapshot().state, ForwardState::Listening);
    assert!(kept.writable("b").await, "the forward keeps the connection");
    (kept, forward, logs)
}

/// Breaks the log tab's stream on `b`, so that it looks its cluster's connection up again, and
/// waits for what comes of it: why it ended, or `None` once it streams again.
async fn logs_look_up_again(kept: &Kept, logs: &mut LogSession) -> Option<String> {
    let server = kept.server("b");
    let before = server.log_requests().len();
    let log = ContainerLog::new("demo", "talker");
    assert_eq!(server.drop_log_streams(&log), 1);
    tokio::time::timeout(WAIT, async {
        loop {
            if let LogState::Ended { error, .. } = &logs.latest().state {
                return Some(error.clone().unwrap_or_default());
            }
            if server.log_requests().len() > before {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the log tab looks its cluster up again")
}

// covers UP-103, UP-24: a cluster disconnected before the action is so again once the last
// port-forward that kept its connection ends: an open log tab does not connect it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_holds_again_once_a_port_forward_lets_go() {
    let (kept, first, mut logs) = left_to_a_forward().await;
    let last = forward(&kept, "b");
    assert_eq!(until_started(&last).await, ForwardState::Listening);

    drop(first);
    tokio::time::sleep(QUIET).await;
    assert_eq!(last.snapshot().state, ForwardState::Listening);
    assert!(kept.writable("b").await, "the last one still needs it");

    drop(last);
    eventually(async || !kept.writable("b").await).await;
    let why = logs_look_up_again(&kept, &mut logs).await;
    assert!(
        why.as_ref().is_some_and(|why| why.contains("disconnected")),
        "{why:?}"
    );
    tokio::time::sleep(QUIET).await;
    assert!(!kept.writable("b").await, "nothing connected it again");
    kept.until_watched("b").await;

    // Choosing it again does.
    kept.handle().send(Command::Activate("b".to_owned()));
    eventually(async || kept.writable("b").await).await;
}

/// Stops `forward` and waits until it says so, asking the core nothing.
async fn stopped(forward: &PortForward) {
    forward.stop();
    eventually(async || forward.snapshot().state == ForwardState::Stopped).await;
}

// A request right after the last port-forward ended does not get the connection it had, whether or
// not the core has been asked anything since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_forward_right_after_the_last_one_ends_is_refused() {
    let (kept, last, _logs) = left_to_a_forward().await;
    stopped(&last).await;
    let next = forward(&kept, "b");
    let ForwardState::Failed(failure) = until_started(&next).await else {
        panic!("{:?}", next.snapshot().state);
    };
    assert!(
        failure.message.contains("not connected"),
        "{}",
        failure.message
    );
}

// The connection goes when the last port-forward ends, on a core nobody asks anything, however
// that forward ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_connection_goes_by_itself_when_the_port_forward_ends() {
    for dropped in [false, true] {
        let (kept, forward, _logs) = left_to_a_forward().await;
        said(&kept.events).await;
        if dropped {
            drop(forward);
        } else {
            stopped(&forward).await;
        }
        // Shorter than the time until something else wakes an idle core.
        let gone = tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = kept.events.recv().await {
                if let Event::ConnectionChanged { cluster, state } = event
                    && cluster == "b"
                {
                    return state;
                }
            }
            panic!("the core stopped");
        });
        let state = gone.await.expect("the core notices by itself");
        assert_eq!(state, ConnectionState::Disconnected);
    }
}

// A second action on the cluster, while the port-forward still has its connection, changes none
// of that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_holds_again_after_a_second_action_too() {
    let (kept, forward, mut logs) = left_to_a_forward().await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    drop(forward);
    tokio::time::sleep(QUIET).await;
    assert!(kept.writable("b").await, "the second action goes on");

    drop(connection);
    eventually(async || !kept.writable("b").await).await;
    let why = logs_look_up_again(&kept, &mut logs).await;
    assert!(why.is_some_and(|why| why.contains("disconnected")));
}

// The person chose the cluster again while the port-forward ran: it is not disconnected later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_is_over_once_the_cluster_is_selected_meanwhile() {
    let (kept, forward, mut logs) = left_to_a_forward().await;
    for name in ["b", "a"] {
        kept.select(name).await;
    }
    assert_eq!(forward.snapshot().state, ForwardState::Listening);

    drop(forward);
    tokio::time::sleep(QUIET).await;
    assert_eq!(logs_look_up_again(&kept, &mut logs).await, None);
}

// The same for one opened in a cluster set that is closed before the port-forward ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_is_over_once_the_cluster_is_opened_in_a_set_meanwhile() {
    let (kept, forward, mut logs) = left_to_a_forward().await;
    let pins = ["a", "b"].map(|name| ClusterPin::new(name, kept.server(name).url()));
    let opened = kept.handle().open_running_set(pins.into()).await.unwrap();
    assert_eq!(opened.members.len(), 2);
    kept.handle().send(Command::SetRunningSet(Vec::new()));
    eventually(async || kept.handle().running_set().await.is_empty()).await;

    drop(forward);
    tokio::time::sleep(QUIET).await;
    assert_eq!(logs_look_up_again(&kept, &mut logs).await, None);
}

// covers UP-103, UP-24: no port-forward starts on a connection a click signed in for the action
// alone, which would end with it: it says why. Selected, the cluster takes one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_forward_is_refused_on_a_connection_signed_in_for_the_action() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;

    let refused = forward(&kept, "b");
    let ForwardState::Failed(failure) = until_started(&refused).await else {
        panic!("{:?}", refused.snapshot().state);
    };
    assert!(
        failure.message.contains("for a fleet action only"),
        "{}",
        failure.message
    );
    assert_eq!(refused.snapshot().local_port, None, "it never listened");
    assert!(kept.writable("b").await, "the action goes on");

    // Selecting it connects it again, as its own connection.
    kept.select("b").await;
    eventually(async || kept.writable("b").await).await;
    let forward = forward(&kept, "b");
    assert_eq!(until_started(&forward).await, ForwardState::Listening);
}

// covers UP-103: the watch ending while a cluster waits for its click refuses it, with why, and
// the click drawn before runs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_no_longer_watched_is_refused_with_why() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    let before = kept.runs().len();
    let connection = kept.connect(&["b"]).await.unwrap();
    let asks = sign_in(&connection, "b");
    kept.handle().send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: None,
    });
    until_state(&connection, "b", refused).await;
    let why = match state(&connection, "b") {
        FleetSlotState::Refused(why) => why,
        other => panic!("{other:?}"),
    };
    assert!(why.contains("no longer watched"), "{why}");
    let clicked = connection
        .sign_in(vec![asks.target], SignInClick::now())
        .await;
    assert!(clicked.is_err());
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), before);
}

// covers UP-103: a cluster left out while its command runs: that run is killed and never connects
// it, and the next one's turn comes. Taken back, it runs nothing until another click.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_cluster_out_ends_its_running_sign_in() {
    let kept = Kept::start(&[("b", Plugin("one")), ("c", Plugin("one"))]).await;
    let (runs, ends) = (kept.runs().len(), lines(&kept.path("plugin-ends")).len());
    std::fs::write(kept.path("plugin-waits"), "").unwrap();
    let connection = kept.connect(&["b", "c"]).await.unwrap();
    click(&connection, &["b", "c"]).await.unwrap();
    eventually(async || kept.runs().len() == runs + 1).await;

    connection.leave_out("b");
    until_state(&connection, "b", |s| *s == FleetSlotState::LeftOut).await;
    eventually(async || kept.runs().len() == runs + 2).await;
    std::fs::remove_file(kept.path("plugin-waits")).unwrap();
    until_connected(&connection, &["c"]).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(state(&connection, "b"), FleetSlotState::LeftOut);
    assert!(!kept.writable("b").await);
    assert_eq!(kept.status("b").await, KeepWatching::Watching);
    assert_eq!(
        lines(&kept.path("plugin-ends")).len(),
        ends + 1,
        "only c's run came to its end"
    );

    connection.take_back("b");
    until_state(&connection, "b", |s| {
        matches!(s, FleetSlotState::NeedsSignIn(_))
    })
    .await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), runs + 2, "nothing without a click");
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    assert_eq!(kept.runs().len(), runs + 3);
}

// covers UP-103: a cluster left out while it waits its turn behind another: its command never
// runs, though the click on it is still good, also once it is taken back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_cluster_out_withdraws_its_queued_sign_in() {
    let kept = Kept::start(&[("b", Plugin("one")), ("c", Plugin("one"))]).await;
    let runs = kept.runs().len();
    std::fs::write(kept.path("plugin-waits"), "").unwrap();
    let connection = kept.connect(&["b", "c"]).await.unwrap();
    click(&connection, &["b", "c"]).await.unwrap();
    eventually(async || kept.runs().len() == runs + 1).await;
    until_state(&connection, "c", |s| *s == FleetSlotState::SignInQueued).await;

    connection.leave_out("c");
    // At once, before the core has said it did.
    connection.take_back("c");
    connection.leave_out("c");
    std::fs::remove_file(kept.path("plugin-waits")).unwrap();
    until_connected(&connection, &["b"]).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(state(&connection, "c"), FleetSlotState::LeftOut);
    assert_eq!(kept.runs().len(), runs + 1, "c's command never ran");

    connection.take_back("c");
    until_state(&connection, "c", |s| {
        matches!(s, FleetSlotState::NeedsSignIn(_))
    })
    .await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(kept.runs().len(), runs + 1);
    assert!(!kept.writable("c").await);
}

// covers UP-103: a cluster that signs in with nothing is disconnected when left out, and connects
// again when taken back; the others stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_cluster_out_lets_go_of_it_alone() {
    let kept = Kept::start(&[("b", Static), ("c", Static)]).await;
    let connection = kept.connect(&["a", "b", "c"]).await.unwrap();
    until_connected(&connection, &["a", "b", "c"]).await;
    for name in ["a", "b"] {
        connection.leave_out(name);
        until_state(&connection, name, |s| *s == FleetSlotState::LeftOut).await;
    }
    eventually(async || !kept.writable("b").await).await;
    assert!(kept.writable("a").await, "selected: not the action's");
    assert_eq!(state(&connection, "c"), FleetSlotState::Connected);
    connection.take_back("b");
    until_connected(&connection, &["b"]).await;
    drop(connection);
    eventually(async || !kept.writable("b").await && !kept.writable("c").await).await;
}

// covers UP-103: while one action holds its clusters another is refused on any of them, though
// they show connected, and not on clusters connected apart from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_action_is_refused_on_the_clusters_the_first_holds() {
    let kept = Kept::start(&[("b", Static), ("c", Static)]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let (a, b) = (kept.target("a").await, kept.target("b").await);
    let refused = async |targets| kept.handle().connect_fleet(targets).await.unwrap_err();
    assert!(!refused(vec![b.clone()]).await.connected_apart);
    assert!(!refused(vec![a.clone(), b.clone()]).await.connected_apart);
    assert!(refused(vec![a.clone()]).await.connected_apart);
    let mut elsewhere = a;
    elsewhere.connection = b.connection;
    assert!(!refused(vec![elsewhere]).await.connected_apart);
}

/// `a` and `b` reviewed for one run, `b` signed in with a click for it.
async fn reviewed_with_a_sign_in() -> (Kept, FleetConnection, FleetPreview) {
    let kept = Kept::start(&[("b", Plugin("one")), ("c", Static)]).await;
    let connection = kept.connect(&["a", "b"]).await.unwrap();
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["a", "b"]).await;
    let review = kept.review(&["a", "b"]).await.unwrap();
    assert!(review.is_ready());
    (kept, connection, review)
}

// covers UP-103: a connection that ended after the review, though nothing about the cluster
// changed, stops the run before any write, also to the clusters before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_lost_after_the_review_stops_the_run_before_any_write() {
    let (kept, connection, review) = reviewed_with_a_sign_in().await;
    connection.leave_out("b");
    let report = kept.run(review, &connection, |_| {}).await;
    assert_eq!(replicas(kept.server("a")), 2, "{report:?}");
    assert_eq!(replicas(kept.server("b")), 2);
    let ended = connection_ended("b");
    assert!(report.results.iter().all(|r| r.status == ended));
}

// covers UP-103: the same once a cluster was written: that one ends, and no later one is tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_lost_during_the_run_stops_it_before_the_next_write() {
    let (kept, connection, review) = reviewed_with_a_sign_in().await;
    let connection = std::sync::Arc::new(connection);
    let lost = connection.clone();
    let heard = move |result: &FleetResult| {
        if result.status == FleetStatus::RolledOut {
            lost.leave_out("b");
        }
    };
    let report = kept.run(review, &connection, heard).await;
    let statuses: Vec<_> = report.results.into_iter().map(|r| r.status).collect();
    assert_eq!(statuses, [FleetStatus::RolledOut, connection_ended("b")]);
    assert_eq!(replicas(kept.server("a")), 5);
    assert_eq!(replicas(kept.server("b")), 2);
}

// covers UP-103: a write on its way when the action's connection is dropped still ends, sent once,
// though nothing asked after that gets the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_under_way_outlives_the_end_of_the_connection() {
    let kept = Kept::start(&[("b", Static), ("c", Static)]).await;
    let connection = kept.connect(&["a", "b"]).await.unwrap();
    until_connected(&connection, &["a", "b"]).await;
    let review = kept.review(&["a", "b"]).await.unwrap();
    assert!(review.is_ready());
    let (hold, held) = Fault::hold();
    let server = kept.server("b");
    server.inject(hold.on(&deployments()).verb(Verb::Other).named("web"));
    let run = kept.handle().run_fleet(
        review.on(connection.hold()),
        FleetCancel::new(),
        |_: &FleetResult| {},
    );
    let run = tokio::spawn(run);
    tokio::time::timeout(WAIT, held.reached())
        .await
        .expect("in time");
    let sent = || server.writes().iter().filter(|w| !w.is_dry_run()).count();
    assert_eq!((sent(), replicas(server)), (1, 2), "on its way");

    drop(connection);
    assert!(!kept.writable("b").await);
    held.release();
    let report = tokio::time::timeout(WAIT, run).await.expect("in time");
    let ended = &report.unwrap().results[1];
    // Written; its rollout can't be read on a connection that is gone.
    assert!(
        matches!(ended.status, FleetStatus::RolloutFailed(_)),
        "{ended:?}"
    );
    assert_eq!((sent(), replicas(server)), (1, 5));
}

// covers UP-103: a run writes only on the connection of its own action: not on a cluster that
// connection does not name, nor, holding none, on one another action connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_never_writes_on_another_actions_connection() {
    let kept = Kept::start(&[("b", Static), ("c", Static)]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let cases = [
        (&["b", "a"], connection.hold(), "a"),
        (&["a", "b"], kept.handle().connected_apart(), "b"),
    ];
    for (names, hold, stopped_by) in cases {
        let review = kept.review(names).await.unwrap();
        assert!(review.is_ready());
        let run = kept
            .handle()
            .run_fleet(review.on(hold), FleetCancel::new(), |_| {});
        let report = tokio::time::timeout(WAIT, run).await.expect("in time");
        let ended = connection_ended(stopped_by);
        assert!(report.results.iter().all(|r| r.status == ended));
    }
    for name in ["a", "b"] {
        assert_eq!(replicas(kept.server(name)), 2);
    }
    let review = kept.review(&["a"]).await.unwrap();
    let hold = kept.handle().connected_apart();
    let run = kept
        .handle()
        .run_fleet(review.on(hold), FleetCancel::new(), |_| {});
    run.await;
    assert_eq!(replicas(kept.server("a")), 5);
}

// covers UP-103: a cluster set opened meanwhile connects its member under its own saved consent,
// not on the action's one sign-in, and keeps it when the action ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_opened_meanwhile_keeps_its_member_after_the_action() {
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
    let connection = kept.connect(&["b"]).await.unwrap();
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let before = kept.runs().len();

    let pins = ["a", "b"].map(|name| ClusterPin::new(name, kept.server(name).url()));
    let opened = kept.handle().open_running_set(pins.into()).await.unwrap();
    assert_eq!(opened.members.len(), 2);
    eventually(async || kept.writable("b").await).await;
    assert_eq!(kept.runs().len(), before + 1, "a sign-in of its own");
    drop(connection);
    tokio::time::sleep(QUIET).await;
    assert!(kept.writable("b").await);
}

// The same without saved consent: the member waits for a sign-in of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_without_consent_does_not_take_over_the_sign_in() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    let connection = kept.connect(&["b"]).await.unwrap();
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    let before = kept.runs().len();
    let pins = ["a", "b"].map(|name| ClusterPin::new(name, kept.server(name).url()));
    kept.handle().open_running_set(pins.into()).await.unwrap();
    eventually(async || {
        let reports = kept.handle().running_set().await;
        reports
            .iter()
            .any(|r| r.cluster == "b" && matches!(r.status, MemberStatus::SignInNeeded { .. }))
    })
    .await;
    assert!(!kept.writable("b").await);
    assert_eq!(kept.runs().len(), before);
}

// covers UP-103: a plugin cluster selected earlier and switched away from signs in anew for the
// action, as the step says, and is disconnected when that ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_replaces_the_connection_a_selection_left() {
    let kept = Kept::start(&[("b", Plugin("one"))]).await;
    kept.select("b").await;
    eventually(async || kept.writable("b").await).await;
    // Until it is, `b` still has the selection's connection and needs no sign-in.
    kept.select("a").await;
    let before = kept.runs().len();
    let connection = kept.connect(&["b"]).await.unwrap();
    click(&connection, &["b"]).await.unwrap();
    until_connected(&connection, &["b"]).await;
    assert_eq!(kept.runs().len(), before + 1);
    drop(connection);
    eventually(async || last_state(&kept.events, "b").await == Some(ConnectionState::Disconnected))
        .await;
    assert_eq!(kept.status("b").await, KeepWatching::Watching);
}

// covers UP-103: a cluster that is selected when the action takes it is connected already. The
// selection moves on right after: one with a static credential stays connected, and one that signs
// in with a command asks for a click, since the selection's sign-in does not cover the background.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_selected_cluster_is_connected_until_the_selection_moves_on() {
    let kept = Kept::start(&[("b", Plugin("one")), ("c", Static)]).await;
    for name in ["c", "b"] {
        kept.select(name).await;
        eventually(async || kept.writable(name).await).await;
        let before = kept.runs().len();
        let connection = kept.connect(&[name]).await.unwrap();
        assert_eq!(state(&connection, name), FleetSlotState::Connected);

        kept.select("a").await;
        if name == "b" {
            until_state(&connection, name, |s| {
                matches!(s, FleetSlotState::NeedsSignIn(_))
            })
            .await;
            assert_eq!(kept.runs().len(), before, "nothing ran by itself");
            click(&connection, &[name]).await.unwrap();
            until_connected(&connection, &[name]).await;
            assert_eq!(kept.runs().len(), before + 1);
        } else {
            tokio::time::sleep(QUIET).await;
            assert_eq!(state(&connection, name), FleetSlotState::Connected);
        }
        assert!(kept.writable(name).await);
    }
}

// covers UP-103: the one cluster left of an action is admitted under the checks of a set's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_cluster_kept_is_admitted_only_as_drawn() {
    let kept = Kept::start(&[("b", Static)]).await;
    let pin = ClusterPin::new("b", kept.server("b").url());
    let drawn = kept.drawn("b").await;
    let ask = async || {
        let asked = kept
            .handle()
            .preview_drawn_member(pin.clone(), drawn.clone());
        asked.await.unwrap()
    };
    let admitted = ask().await;
    assert_eq!(admitted.members.len(), 1);
    assert_eq!(admitted.members[0].context(), "b");

    let elsewhere = server().await;
    kept.repoint("b", &elsewhere).await;
    kept.repoint("b", kept.server("b")).await;
    let changed = ask().await;
    assert!(changed.members.is_empty(), "the same URL, not as drawn");
    assert_eq!(changed.left_out.len(), 1);
}
