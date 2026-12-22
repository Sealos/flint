//! Several clusters signing in through exec plugins at once (#443, ADR-0022), against fake API
//! servers and one fake plugin shared by all of them, as one `aws` or `kubelogin` binary serves
//! every context of its cloud. Its tokens fall due ten seconds after they are issued, so
//! refreshes come quickly.
//!
//! The plugin notes every run (cluster, terminal, `interactive`), and whether another run held
//! its shared cache lock at the time: the hazard of real plugins that share one cache file. It
//! reads no stdin (a foreground run inherits the test's, which may never end); the
//! keep_watching tests check that an unattended run's stdin is empty. Each test prints what it
//! observed, for the ADR, and asserts only what must hold: no unattended run prompts, a failure
//! in the background stops that cluster alone with no retry, and selecting it is what runs it
//! again. Unattended runs queue (follow-ups 1 and 3): no run meets another run of the same
//! program, at most two go at once, and one still running at its 20 s deadline ends with a
//! sign-in that may need a browser, while one still waiting for its turn is tried again.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use flint_core::Settings;
use flint_core::handle::{Command, ConnectionState, Event, MemberStatus};
use flint_core::keep_watching::{
    BACKGROUND_SIGN_IN_DEADLINE, KeepWatching, SignInQueueView, SignInResult, SignInTarget,
};
use flint_core::settings::ClusterPin;
use flint_core::sign_in_click::SignInClick;
use flint_e2e::fake_api::{FakeApiServer, Gvr, WatchStep};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

/// The plugin clusters. `home` signs in with a static token and is selected at start.
const CLUSTERS: [&str; 4] = ["c1", "c2", "c3", "c4"];
/// Seconds a token lives. Flint refreshes one a minute before it expires, so this one is due
/// about ten seconds after it was issued: a slow start adds no refresh before a test measures.
const LIFETIME: u32 = 70;
/// Long enough for every token issued at the start to be due.
const PAST_DUE: Duration = Duration::from_secs(11);
/// How long each run takes, holding the shared cache lock: a token request to a cloud API.
const RUN_TIME: &str = "0.3";
/// Longer than a run, so a run that has just started is seen.
const QUIET: Duration = Duration::from_secs(2);

/// The plugin shared by every cluster: `plugin.sh <cluster>`. It fails while `fail-<cluster>`
/// exists, as a refresh does once the cloud session behind it has ended, and waits for a person
/// who never comes while `hang-<cluster>` exists, as a browser sign-in does. Every run of any
/// copy of it marks itself in `running/` while it runs, and notes how many runs it found there.
/// Each copy has a cache lock of its own, next to it, as each program has its own cache.
fn plugin(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("plugin-log");
    let script = dir.join("plugin.sh");
    std::fs::create_dir(dir.join("running")).unwrap();
    let text = format!(
        r#"#!/bin/sh
dir='{dir}'
log='{log}'
if [ -t 0 ]; then tty=tty; else tty=no-tty; fi
case "$KUBERNETES_EXEC_INFO" in *'"interactive":true'*) interactive=yes ;; *) interactive=no ;; esac
if [ -e "$dir/hang-$1" ]; then
  echo "run $1 $tty interactive=$interactive lock=none at-once=0 hang" >> "$log"
  sleep 600 &
  wait
fi
touch "$dir/running/$1.$$"
at_once=$(ls "$dir/running" | wc -l | tr -d ' ')
if mkdir "$0.lock" 2>/dev/null; then held=1; lock=free; else held=0; lock=contended; fi
echo "run $1 $tty interactive=$interactive lock=$lock at-once=$at_once" >> "$log"
sleep {RUN_TIME}
[ "$held" = 1 ] && rmdir "$0.lock"
rm -f "$dir/running/$1.$$"
if [ -e "$dir/fail-$1" ]; then
  echo "fail $1" >> "$log"
  echo "the session behind $1 has ended: sign in again" >&2
  exit 1
fi
at=$(( $(date +%s) + {LIFETIME} ))
expires=$(date -u -d "@$at" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$at" +%Y-%m-%dT%H:%M:%SZ)
printf '{{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{{"token":"t-%s","expirationTimestamp":"%s"}}}}' "$1" "$expires"
"#,
        dir = dir.display(),
        log = log.display(),
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

/// The plugin's log, one line per run or failure.
fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// What the log says, for a report.
#[derive(Debug, Default)]
struct Measured {
    runs: BTreeMap<String, usize>,
    failures: BTreeMap<String, usize>,
    contended: usize,
    with_tty: usize,
    interactive: usize,
    /// The most runs of any copy of the plugin going at once.
    at_once: usize,
}

fn measure(log: &Path) -> Measured {
    let mut measured = Measured::default();
    for line in log_lines(log) {
        let mut words = line.split(' ');
        let kind = words.next().unwrap_or_default();
        let cluster = words.next().unwrap_or_default().to_owned();
        if kind == "fail" {
            *measured.failures.entry(cluster).or_default() += 1;
            continue;
        }
        *measured.runs.entry(cluster).or_default() += 1;
        measured.contended += usize::from(line.contains("lock=contended"));
        measured.with_tty += usize::from(line.contains(" tty "));
        measured.interactive += usize::from(line.contains("interactive=yes"));
        let at_once = line
            .split(' ')
            .find_map(|word| word.strip_prefix("at-once="))
            .and_then(|n| n.parse().ok())
            .unwrap_or_default();
        measured.at_once = measured.at_once.max(at_once);
    }
    measured
}

impl Measured {
    fn runs_of(&self, cluster: &str) -> usize {
        self.runs.get(cluster).copied().unwrap_or(0)
    }
}

struct Fixture {
    core: Core,
    servers: Vec<FakeApiServer>,
    dir: PathBuf,
    log: PathBuf,
}

/// Which program each plugin cluster runs.
#[derive(Clone, Copy, PartialEq)]
enum Programs {
    /// One program for all, as one cloud's binary serves all of its contexts.
    Shared,
    /// A copy of its own for each: different programs, which do not wait for each other.
    OwnEach,
}

/// A core on `home` (static token) with `c1`..`c4` signing in through the shared plugin.
async fn fixture() -> Fixture {
    fixture_with(Programs::Shared).await
}

/// [`fixture`], with `programs` deciding which program each plugin cluster runs.
async fn fixture_with(programs: Programs) -> Fixture {
    let home = FakeApiServer::start().await.unwrap();
    let mut servers = Vec::new();
    for _ in CLUSTERS {
        servers.push(FakeApiServer::start().await.unwrap());
    }
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = plugin(dir.path());
    let mut merged = serde_json::to_value(home.kubeconfig_named("home", Some("demo"))).unwrap();
    for (name, server) in CLUSTERS.iter().zip(&servers) {
        let command = match programs {
            Programs::Shared => script.clone(),
            Programs::OwnEach => {
                let copy = dir.path().join(format!("plugin-{name}.sh"));
                std::fs::copy(&script, &copy).unwrap();
                copy
            }
        };
        let mut one = serde_json::to_value(server.kubeconfig_named(name, Some("demo"))).unwrap();
        one["users"][0]["user"] = serde_json::json!({ "exec": {
            "apiVersion": "client.authentication.k8s.io/v1",
            "command": command.to_str().unwrap(),
            "args": [name],
            "interactiveMode": "IfAvailable",
        }});
        for key in ["users", "clusters", "contexts"] {
            let entry = one[key][0].clone();
            merged[key].as_array_mut().unwrap().push(entry);
        }
    }
    let file = dir.path().join("kubeconfig");
    std::fs::write(&file, merged.to_string()).unwrap();
    let path = dir.path().to_owned();
    servers.insert(0, home);
    let core = Core::start_on_context(dir, vec![file], Settings::default(), "home").await;
    Fixture {
        core,
        servers,
        dir: path,
        log,
    }
}

impl Fixture {
    fn server(&self, cluster: &str) -> &FakeApiServer {
        let at = CLUSTERS.iter().position(|c| *c == cluster).unwrap();
        &self.servers[at + 1]
    }

    async fn status(&self, cluster: &str) -> KeepWatching {
        self.core.handle.keep_watching().await[cluster].status
    }

    async fn until_status(&self, cluster: &str, wanted: KeepWatching) {
        tokio::time::timeout(WAIT, async {
            while self.status(cluster).await != wanted {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{cluster} never reached {wanted:?}"));
    }

    /// Keep watching and the background sign-in toggle, one cluster at a time, as each takes a
    /// click of its own. Returns once each has signed in and its feed holds a Pods watch.
    async fn keep_watching(&self, clusters: &[&str]) {
        self.turn_on(clusters).await;
        for cluster in clusters {
            self.until_status(cluster, KeepWatching::Watching).await;
            self.until_runs(cluster, 1).await;
            self.server(cluster)
                .wait_for_watches(&Gvr::core("pods"), 1, WAIT)
                .await
                .unwrap();
        }
    }

    /// Keep watching and the background sign-in toggle of each of `clusters`, without waiting
    /// for their sign-ins.
    async fn turn_on(&self, clusters: &[&str]) {
        for cluster in clusters {
            let definition = self.core.handle.keep_watching().await[*cluster].definition;
            self.core.handle.send(Command::SetKeepWatching {
                cluster: (*cluster).to_owned(),
                definition,
            });
            tokio::time::timeout(WAIT, async {
                while self.status(cluster).await == KeepWatching::Off {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("keep watching should turn on");
            let shown = self.core.handle.keep_watching().await[*cluster]
                .shown_sign_in
                .expect("a plugin definition");
            let offer = self
                .core
                .handle
                .offer_keep_watching(cluster, shown)
                .await
                .expect("the toggle can be turned on");
            self.core
                .handle
                .send(Command::ApproveKeepWatching(offer.approve()));
        }
    }

    /// Whether `cluster` needs a sign-in because its background sign-in ran out of time.
    async fn may_need_browser(&self, cluster: &str) -> bool {
        self.core.handle.keep_watching().await[cluster].may_need_browser
    }

    /// Ends the open Pods watch of each of `clusters`, as a server's timeout does: the feed
    /// watches again, which is a request that needs a token.
    fn end_watches(&self, clusters: &[&str]) {
        for cluster in clusters {
            self.server(cluster)
                .send_watch(&Gvr::core("pods"), WatchStep::End);
        }
    }

    async fn until_runs(&self, cluster: &str, count: usize) {
        tokio::time::timeout(WAIT, async {
            while measure(&self.log).runs_of(cluster) < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{cluster}'s plugin never ran {count} times"));
    }

    /// Selects `cluster` and waits until it is connected as the selected cluster.
    async fn select(&self, cluster: &str) {
        let events = self.core.handle.events();
        self.core.handle.send(Command::Activate(cluster.to_owned()));
        tokio::time::timeout(WAIT, async {
            loop {
                if let Event::ConnectionChanged {
                    cluster: changed,
                    state: ConnectionState::Connected(_),
                } = events.recv().await.expect("core running")
                    && changed == cluster
                {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{cluster} never became the connected selection"));
    }
}

/// No unattended run prompts (no terminal, `interactive: false`), none met another run of the
/// same program at its shared cache, and at most two went at once.
fn assert_unattended(measured: &Measured) {
    assert_eq!(measured.with_tty, 0, "{measured:?}");
    assert_eq!(measured.interactive, 0, "{measured:?}");
    assert_eq!(measured.contended, 0, "a run met another: {measured:?}");
    assert!(measured.at_once <= 2, "{measured:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_watched_clusters_refresh_their_tokens_in_the_background() {
    let f = fixture().await;
    f.keep_watching(&CLUSTERS).await;
    let started = measure(&f.log);
    for cluster in CLUSTERS {
        assert_eq!(started.runs_of(cluster), 1, "no refresh yet: {started:?}");
    }
    // At launch the four sign-ins of one program took turns.
    assert_unattended(&started);
    assert_eq!(started.at_once, 1, "{started:?}");
    tokio::time::sleep(PAST_DUE).await;
    // All four watches end at once, as after a network change: each feed watches again. A
    // usage poll may refresh a token first; either way each cluster refreshes once.
    f.end_watches(&CLUSTERS);
    for cluster in CLUSTERS {
        f.until_runs(cluster, 2).await;
    }
    tokio::time::sleep(QUIET).await;
    let refreshed = measure(&f.log);
    eprintln!("several_logins: signed in {started:?}\nrefreshed after due: {refreshed:?}");
    assert_unattended(&refreshed);
    for cluster in CLUSTERS {
        assert_eq!(f.status(cluster).await, KeepWatching::Watching);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ended_session_off_screen_stops_only_its_cluster() {
    let f = fixture().await;
    f.keep_watching(&CLUSTERS).await;
    // The cloud session behind c2 ends: its next refresh fails.
    std::fs::write(f.dir.join("fail-c2"), "").unwrap();
    tokio::time::sleep(PAST_DUE).await;
    f.end_watches(&CLUSTERS);
    f.until_status("c2", KeepWatching::SignInNeeded).await;
    for cluster in ["c1", "c3", "c4"] {
        f.until_runs(cluster, 2).await;
    }
    // Nothing retries c2, even when its server ends a watch again; the session stays ended.
    let failed = measure(&f.log);
    f.end_watches(&CLUSTERS);
    tokio::time::sleep(QUIET).await;
    let after = measure(&f.log);
    eprintln!("several_logins: c2's refresh failed {failed:?}\nlater {after:?}");
    assert_unattended(&after);
    assert_eq!(after.runs_of("c2"), 2, "sign-in and one failed refresh");
    assert_eq!(after.failures.get("c2"), Some(&1), "no retry: {after:?}");
    for cluster in ["c1", "c3", "c4"] {
        assert_eq!(f.status(cluster).await, KeepWatching::Watching, "{cluster}");
    }
    assert_eq!(f.status("c2").await, KeepWatching::SignInNeeded);

    // Selecting it is what runs it again, in the foreground.
    std::fs::remove_file(f.dir.join("fail-c2")).unwrap();
    f.select("c2").await;
    let selected = measure(&f.log);
    eprintln!("several_logins: c2 selected: {selected:?}");
    assert!(selected.runs_of("c2") > after.runs_of("c2"), "{selected:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_set_of_watched_clusters_signs_in_once_per_connection() {
    let f = fixture().await;
    let members = ["c1", "c2", "c3"];
    f.keep_watching(&members).await;
    let watched = measure(&f.log);
    let mut pins = vec![ClusterPin::new("home", f.servers[0].url())];
    pins.extend(
        members
            .iter()
            .map(|c| ClusterPin::new(*c, f.server(c).url())),
    );
    f.core
        .handle
        .open_running_set(pins)
        .await
        .expect("the set opens");
    tokio::time::timeout(WAIT, async {
        loop {
            let reports = f.core.handle.running_set().await;
            let live = reports
                .iter()
                .filter(|r| members.contains(&r.cluster.as_str()))
                .filter(|r| r.status == MemberStatus::Live)
                .count();
            if live == members.len() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("every member connects under its consent");
    tokio::time::sleep(QUIET).await;
    let in_set = measure(&f.log);
    // Switching to a member keeps its connection.
    f.select("c1").await;
    tokio::time::sleep(QUIET).await;
    let switched = measure(&f.log);
    eprintln!(
        "several_logins: watched only {watched:?}\nset open {in_set:?}\nc1 selected {switched:?}"
    );
    assert_unattended(&switched);
    for cluster in members {
        assert!(
            in_set.runs_of(cluster) > watched.runs_of(cluster),
            "opening the set signs each member in again: {in_set:?}"
        );
    }
    assert_eq!(
        switched.runs, in_set.runs,
        "a switch to a member signs nothing in"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_of_different_programs_go_at_most_two_at_once() {
    let f = fixture_with(Programs::OwnEach).await;
    f.keep_watching(&CLUSTERS).await;
    let started = measure(&f.log);
    tokio::time::sleep(PAST_DUE).await;
    // A network change: every feed asks for a token at once.
    f.end_watches(&CLUSTERS);
    for cluster in CLUSTERS {
        f.until_runs(cluster, 2).await;
    }
    tokio::time::sleep(QUIET).await;
    let refreshed = measure(&f.log);
    eprintln!("several_logins: own programs, signed in {started:?}\nrefreshed {refreshed:?}");
    assert_unattended(&refreshed);
    for cluster in CLUSTERS {
        assert_eq!(f.status(cluster).await, KeepWatching::Watching);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_sign_ins_end_at_their_deadline_and_an_ended_one_leaves_the_queue() {
    let f = fixture().await;
    // c1 and c2 wait for a browser sign-in nobody does; c3 queues behind them.
    for cluster in ["c1", "c2"] {
        std::fs::write(f.dir.join(format!("hang-{cluster}")), "").unwrap();
    }
    // Each sign-in asks for its turn once its approval has been checked, which may finish in any
    // order: c1 is running before c2 and c3 ask. Each deadline counts from its own ask, which
    // comes after these instants.
    let c1_asked = tokio::time::Instant::now();
    f.turn_on(&["c1"]).await;
    f.until_runs("c1", 1).await;
    let c2_asked = tokio::time::Instant::now();
    f.turn_on(&["c2", "c3"]).await;
    // c2 and c3 wait for their turns behind c1.
    until_queue(&f, |(running, waiting)| running == 1 && waiting == 2).await;
    // c3's sign-in is turned off while it waits: it leaves the queue and never runs.
    f.core
        .handle
        .send(Command::RevokeBackgroundSignIn("c3".to_owned()));
    tokio::time::timeout(WAIT, async {
        while f.status("c3").await == KeepWatching::Watching {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("turning the sign-in off stops the watch");
    until_queue(&f, |(_, waiting)| waiting <= 1).await;

    // c2 waited behind c1 for c1's whole run: its queued time counts, so it ends by its own
    // deadline from when it asked, not a whole deadline after its wait.
    f.until_status("c1", KeepWatching::SignInNeeded).await;
    let c1_ended = c1_asked.elapsed();
    // c2's turn came as c1 ended, close to c2's own deadline. The app says how c2's sign-in
    // ended, and the log is read then. One that only waited is queued again at once, so the
    // queue is not watched for its end here.
    let c2_started = sign_in_end(&f, "c2").await;
    let c2_ended = c2_asked.elapsed();
    let c2_noted = measure(&f.log).runs_of("c2");
    if !c2_started {
        // It never ran, so nothing of the cluster was tried: it takes its turn again as soon as
        // the queue frees, not a minute later, and its plugin runs under the same consent.
        f.until_runs("c2", 1).await;
    }
    tokio::time::sleep(QUIET).await;
    let measured = measure(&f.log);
    eprintln!(
        "several_logins: c1 out of time after {c1_ended:?}, c2 after {c2_ended:?}, c2 started: \
         {c2_started}: {measured:?}"
    );
    assert!(c1_ended >= BACKGROUND_SIGN_IN_DEADLINE, "{c1_ended:?}");
    assert!(c2_ended >= BACKGROUND_SIGN_IN_DEADLINE, "{c2_ended:?}");
    assert!(
        c2_ended < BACKGROUND_SIGN_IN_DEADLINE + Duration::from_secs(8),
        "the queued sign-in had a deadline of its own after its wait: {c2_ended:?}"
    );
    assert_unattended(&measured);
    // A c2 that ran was not run again while the test watched; one that only waited ran once.
    let c2_runs = if c2_started { c2_noted } else { 1 };
    assert_eq!(measured.runs_of("c2"), c2_runs, "{measured:?}");
    assert_eq!(measured.runs_of("c1"), 1, "{measured:?}");
    assert_eq!(
        measured.runs_of("c3"),
        0,
        "an ended sign-in never runs: {measured:?}"
    );
    assert!(f.may_need_browser("c1").await);
    // Started before its deadline, c2 ran out of time and may need a browser. Its program counts
    // as started once it is spawned, a moment before the plugin notes its run: killed at the
    // deadline right after its start, it may not have noted it. Still waiting at its deadline,
    // c2 never ran, so it says nothing of a browser and is tried again rather than stopped: its
    // second try, running now, has the queue to itself.
    if c2_started {
        assert!(c2_noted <= 1, "{measured:?}");
        assert!(f.may_need_browser("c2").await);
    } else {
        // Its retry starts at once and may have noted its run by the time the log was read.
        assert!(
            c2_noted <= 1,
            "a sign-in that ran was said to wait: {measured:?}"
        );
        assert_eq!(f.status("c2").await, KeepWatching::Watching);
        assert!(!f.may_need_browser("c2").await);
    }
    assert_ne!(f.status("c3").await, KeepWatching::SignInNeeded);
    assert!(!f.may_need_browser("c3").await);
}

/// Waits until the app has handled the end of `cluster`'s background sign-in at its deadline, and
/// returns whether its plugin had started: it ran out of time and the cluster needs a sign-in
/// (`true`), or it waited behind others and never started (`false`).
async fn sign_in_end(f: &Fixture, cluster: &str) -> bool {
    tokio::time::timeout(WAIT, async {
        loop {
            if f.status(cluster).await == KeepWatching::SignInNeeded {
                return true;
            }
            if f.core.handle.sign_in_waited_out_for_tests(cluster) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{cluster}'s sign-in never ended"))
}

/// Waits until the app's queue of unattended runs (running, waiting) is as `wanted` says.
async fn until_queue(f: &Fixture, wanted: impl Fn((usize, usize)) -> bool) {
    tokio::time::timeout(WAIT, async {
        while !wanted(f.core.handle.plugin_queue_for_tests()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the queue never got there: {:?}",
            f.core.handle.plugin_queue_for_tests()
        )
    });
}

/// What the Sign in of `clusters` sends, for several at once.
async fn sign_in_targets(f: &Fixture, clusters: &[&str]) -> Vec<SignInTarget> {
    let views = f.core.handle.keep_watching().await;
    clusters
        .iter()
        .map(|cluster| SignInTarget {
            cluster: (*cluster).to_owned(),
            server: f.server(cluster).url(),
            definition: views[*cluster].definition,
            shown: views[*cluster].shown_sign_in,
        })
        .collect()
}

/// Waits until the sign-in queue is as `wanted`.
async fn until_sign_ins(
    events: &flint_core::events::Events,
    wanted: impl Fn(&SignInQueueView) -> bool,
) -> SignInQueueView {
    let mut last = None;
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::SignInQueueChanged(Some(queue)) = events.recv().await.expect("running") {
                if wanted(&queue) {
                    return (*queue).clone();
                }
                last = Some(queue);
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the queue stayed at {last:?}"))
}

// Several watched clusters signed in from Home as one queue (#1306), with no background consent:
// each command runs only on a click that named it, and an edit of the files while the queue waits
// ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_queue_asks_for_each_different_run_and_stops_on_a_change() {
    let f = fixture().await;
    for cluster in ["c1", "c2", "c3"] {
        let definition = f.core.handle.keep_watching().await[cluster].definition;
        f.core.handle.send(Command::SetKeepWatching {
            cluster: cluster.to_owned(),
            definition,
        });
        f.until_status(cluster, KeepWatching::NeedsConfirming).await;
    }
    let events = f.core.handle.events();
    let targets = sign_in_targets(&f, &["c1", "c2", "c3"]).await;

    f.core
        .handle
        .start_sign_ins(targets.clone(), SignInClick::now())
        .await
        .expect("the queue starts");
    // Each runs the plugin with its own argument: the click covered c1 alone.
    let queue = until_sign_ins(&events, |queue| queue.asks.is_some()).await;
    assert_eq!(queue.finished, [("c1".to_owned(), SignInResult::SignedIn)]);
    let ask = queue.asks.expect("asked").targets;
    assert_eq!(ask, targets[1..2]);
    tokio::time::sleep(QUIET).await;
    let ran = measure(&f.log);
    assert_eq!((ran.runs_of("c1"), ran.runs_of("c2")), (1, 0), "{ran:?}");

    f.core
        .handle
        .allow_sign_ins(queue.id, ask, SignInClick::now())
        .await
        .expect("c2 is agreed to");
    let queue = until_sign_ins(&events, |queue| {
        queue
            .asks
            .as_ref()
            .is_some_and(|ask| ask.targets == targets[2..])
    })
    .await;
    assert_eq!(queue.finished.len(), 2);

    // The files now give c3 another identity. The click on what was shown runs nothing.
    let file = f.dir.join("kubeconfig");
    let edited = std::fs::read_to_string(&file)
        .unwrap()
        .replace(r#"["c3"]"#, r#"["c3","--as-admin"]"#);
    std::fs::write(&file, &edited).unwrap();
    assert!(edited.contains("--as-admin"));
    let _ = f
        .core
        .handle
        .allow_sign_ins(queue.id, targets[2..].to_vec(), SignInClick::now())
        .await;
    let queue = until_sign_ins(&events, |queue| queue.stopped.is_some() && !queue.live()).await;
    assert!(queue.stopped.unwrap().contains("c3"));
    assert_eq!(measure(&f.log).runs_of("c3"), 0);
    for cluster in ["c1", "c2", "c3"] {
        assert!(f.server(cluster).writes().is_empty());
    }
}
