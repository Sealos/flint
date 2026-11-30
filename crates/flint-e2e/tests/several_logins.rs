//! Several clusters signing in through exec plugins at once (#443, ADR-0022), against fake API
//! servers and one fake plugin shared by all of them, as one `aws` or `kubelogin` binary serves
//! every context of its cloud. Its tokens live a couple of seconds, so refreshes come quickly.
//!
//! The plugin notes every run (cluster, terminal, input, `interactive`), and whether another run
//! held its shared cache lock at the time: the hazard of real plugins that share one cache file.
//! Each test prints what it measured, for the ADR, and asserts only what must hold: no run
//! prompts, a failure in the background stops that cluster alone with no retry, and selecting it
//! is what runs it again.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use flint_core::Settings;
use flint_core::handle::{Command, MemberStatus};
use flint_core::keep_watching::KeepWatching;
use flint_core::settings::ClusterPin;
use flint_e2e::fake_api::{FakeApiServer, Gvr, WatchStep};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

/// The plugin clusters. `home` signs in with a static token and is selected at start.
const CLUSTERS: [&str; 4] = ["c1", "c2", "c3", "c4"];
/// Seconds a token lives. Flint refreshes one a minute before it expires, so this one is due
/// about two seconds after it was issued.
const LIFETIME: u32 = 62;
/// How long each run takes, holding the shared cache lock: a token request to a cloud API.
const RUN_TIME: &str = "0.3";

/// The plugin shared by every cluster: `plugin.sh <cluster>`. It fails while `fail-<cluster>`
/// exists, as a refresh does once the cloud session behind it has ended.
fn plugin(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("plugin-log");
    let script = dir.join("plugin.sh");
    let text = format!(
        r#"#!/bin/sh
dir='{dir}'
log='{log}'
if [ -t 0 ]; then tty=tty; else tty=no-tty; fi
input=$(cat)
case "$KUBERNETES_EXEC_INFO" in *'"interactive":true'*) interactive=yes ;; *) interactive=no ;; esac
if mkdir "$dir/cache.lock" 2>/dev/null; then held=1; lock=free; else held=0; lock=contended; fi
echo "run $1 $tty input=[$input] interactive=$interactive lock=$lock" >> "$log"
sleep {RUN_TIME}
[ "$held" = 1 ] && rmdir "$dir/cache.lock"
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
    with_input: usize,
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
        measured.with_input += usize::from(!line.contains("input=[]"));
    }
    measured
}

struct Fixture {
    core: Core,
    servers: Vec<FakeApiServer>,
    dir: PathBuf,
    log: PathBuf,
}

/// A core on `home` (static token) with `c1`..`c4` signing in through the shared plugin.
async fn fixture() -> Fixture {
    let home = FakeApiServer::start().await.unwrap();
    let mut servers = Vec::new();
    for _ in CLUSTERS {
        servers.push(FakeApiServer::start().await.unwrap());
    }
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = plugin(dir.path());
    let mut merged = serde_json::to_value(home.kubeconfig_named("home", Some("demo"))).unwrap();
    for (name, server) in CLUSTERS.iter().zip(&servers) {
        let mut one = serde_json::to_value(server.kubeconfig_named(name, Some("demo"))).unwrap();
        one["users"][0]["user"] = serde_json::json!({ "exec": {
            "apiVersion": "client.authentication.k8s.io/v1",
            "command": script.to_str().unwrap(),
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
    /// click of its own.
    async fn keep_watching(&self, clusters: &[&str]) {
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
        for cluster in clusters {
            self.until_status(cluster, KeepWatching::Watching).await;
        }
        tokio::time::timeout(WAIT, async {
            loop {
                let runs = measure(&self.log).runs;
                let started = clusters.iter().all(|c| {
                    runs.get(*c).is_some_and(|n| *n >= 1) && self.core.handle.telemetry(c).is_some()
                });
                if started {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every watched cluster signs in and starts its feed");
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
            while measure(&self.log).runs.get(cluster).copied().unwrap_or(0) < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{cluster}'s plugin never ran {count} times"));
    }

    /// Requests each server answered: how much a background cluster still reads.
    fn requests(&self) -> BTreeMap<&'static str, usize> {
        CLUSTERS
            .iter()
            .map(|c| (*c, self.server(c).requests().len()))
            .collect()
    }
}

/// Nothing prompts: no terminal, no input, `interactive: false`.
fn assert_unattended(measured: &Measured) {
    assert_eq!(measured.with_tty, 0, "{measured:?}");
    assert_eq!(measured.interactive, 0, "{measured:?}");
    assert_eq!(measured.with_input, 0, "{measured:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_watched_clusters_refresh_only_when_a_request_needs_a_token() {
    let f = fixture().await;
    f.keep_watching(&CLUSTERS).await;
    let started = measure(&f.log);
    let requests = f.requests();
    // Every token is due two seconds after it was issued. Idle feeds hold their watches open.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let idle = measure(&f.log);
    let idle_requests = f.requests();
    // All four watches end at once, as after a network change: each feed watches again.
    f.end_watches(&CLUSTERS);
    for cluster in CLUSTERS {
        f.until_runs(cluster, 2).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let refreshed = measure(&f.log);
    eprintln!(
        "several_logins: signed in {started:?}, requests {requests:?}\n\
         6 s idle with every token due: {idle:?}, requests {idle_requests:?}\n\
         after every watch ended at once: {refreshed:?}, requests {:?}",
        f.requests()
    );
    assert_unattended(&refreshed);
    assert_eq!(
        idle.runs, started.runs,
        "nothing refreshes without a request"
    );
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
    let before = measure(&f.log);
    tokio::time::sleep(Duration::from_secs(3)).await;
    f.end_watches(&CLUSTERS);
    f.until_status("c2", KeepWatching::SignInNeeded).await;
    for cluster in ["c1", "c3", "c4"] {
        f.until_runs(cluster, 2).await;
    }
    // Later watch ends on c2 find its feed stopped: nothing retries.
    tokio::time::sleep(Duration::from_secs(3)).await;
    f.end_watches(&CLUSTERS);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = measure(&f.log);
    eprintln!("several_logins: before {before:?}\nafter c2's session ended: {after:?}");
    assert_unattended(&after);
    assert_eq!(
        after.failures.get("c2"),
        Some(&1),
        "one failed run, no retry"
    );
    for cluster in ["c1", "c3", "c4"] {
        assert_eq!(f.status(cluster).await, KeepWatching::Watching, "{cluster}");
    }

    // Selecting it is what runs it again, in the foreground.
    std::fs::remove_file(f.dir.join("fail-c2")).unwrap();
    f.core.handle.send(Command::Activate("c2".to_owned()));
    f.until_runs("c2", after.runs["c2"] + 1).await;
    eprintln!("several_logins: c2 selected: {:?}", measure(&f.log));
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
    tokio::time::sleep(Duration::from_millis(500)).await;
    let in_set = measure(&f.log);
    // Switching to a member keeps its connection.
    f.core.handle.send(Command::Activate("c1".to_owned()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let switched = measure(&f.log);
    eprintln!(
        "several_logins: watched only {watched:?}\nset open {in_set:?}\nc1 selected {switched:?}"
    );
    assert_unattended(&switched);
    for cluster in members {
        assert!(
            in_set.runs[cluster] > watched.runs[cluster],
            "the member's own connection signs in apart from its feed: {in_set:?}"
        );
    }
    assert_eq!(
        switched.runs, in_set.runs,
        "a switch to a member signs nothing in"
    );
}
