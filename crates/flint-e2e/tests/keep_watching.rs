//! Keeping a cluster watched in the background, against fake API servers and fake exec plugins:
//! a plugin runs only with consent bound to its definition, without a prompt, stops at its first
//! failure and dies with its watch, and a background cluster sends no write. A running-set
//! member with that consent connects under it, and writes only once unlocked.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use flint_core::cluster_status::{FeedSource, Presence};
use flint_core::compare::{CompareTarget, ReadThrough};
use flint_core::handle::{Command, Event, MemberStatus};
use flint_core::keep_watching::{
    BackgroundSignIn, KeepWatching, MAX_WATCHED_CLUSTERS, PluginOffer, WatchedCluster,
};
use flint_core::metrics_trend::{TrendResource, TrendScope};
use flint_core::problems::ProblemKind;
use flint_core::telemetry::{Availability, FeedDiscovery};
use flint_core::write::{WriteError, WriteProposal, WriteTarget};
use flint_core::{ConnectionState, KindId, Settings, WriteRefusal, settings};
use flint_e2e::fake_api::{FakeApiServer, Fault, Gvr, MetricsTarget, Verb, WatchStep};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

const TOKEN: &str = "printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
                     \"kind\":\"ExecCredential\",\"status\":{\"token\":\"t\"}}'\n";

/// A fake plugin running `body`, which records each run and what it was given.
fn plugin(dir: &Path, body: &str) -> (PathBuf, PathBuf) {
    let runs = dir.join("plugin-runs");
    let script = dir.join("plugin.sh");
    let text = format!(
        "#!/bin/sh\n\
         if [ -t 0 ]; then tty=tty; else tty=no-tty; fi\n\
         input=$(cat)\n\
         echo \"$$ $tty [$input] $KUBERNETES_EXEC_INFO\" >> '{}'\n{body}",
        runs.display()
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, runs)
}

fn run_lines(runs: &Path) -> Vec<String> {
    std::fs::read_to_string(runs)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn exec_user(script: &Path, args: &[&str]) -> serde_json::Value {
    serde_json::json!({ "exec": {
        "apiVersion": "client.authentication.k8s.io/v1",
        "command": script.to_str().unwrap(),
        "args": args,
        "interactiveMode": "IfAvailable",
    }})
}

/// A kubeconfig with context `a` on `a` and context `b` on `b` with `user`.
fn config(a: &FakeApiServer, b: &FakeApiServer, user: serde_json::Value) -> String {
    let mut merged = serde_json::to_value(a.kubeconfig_named("a", Some("demo"))).unwrap();
    let mut other = serde_json::to_value(b.kubeconfig_named("b", Some("demo"))).unwrap();
    other["users"][0]["name"] = "b-user".into();
    other["users"][0]["user"] = user;
    other["clusters"][0]["name"] = "b-cluster".into();
    other["contexts"][0]["context"]["user"] = "b-user".into();
    other["contexts"][0]["context"]["cluster"] = "b-cluster".into();
    for key in ["users", "clusters", "contexts"] {
        let entry = other[key][0].clone();
        merged[key].as_array_mut().unwrap().push(entry);
    }
    merged.to_string()
}

struct Fixture {
    core: Core,
    a: FakeApiServer,
    b: FakeApiServer,
    file: PathBuf,
    earlier: PathBuf,
    script: PathBuf,
    runs: PathBuf,
}

async fn fixture(body: &str, settings: Settings) -> Fixture {
    let a = FakeApiServer::start().await.unwrap();
    let b = FakeApiServer::start().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (script, runs) = plugin(dir.path(), body);
    let file = dir.path().join("kubeconfig");
    std::fs::write(&file, config(&a, &b, exec_user(&script, &["get-token"]))).unwrap();
    let earlier = dir.path().join("earlier");
    std::fs::write(&earlier, "apiVersion: v1\nkind: Config\n").unwrap();
    let paths = vec![earlier.clone(), file.clone()];
    let core = Core::start_on_context(dir, paths, settings, "a").await;
    Fixture {
        core,
        a,
        b,
        file,
        earlier,
        script,
        runs,
    }
}

impl Fixture {
    async fn status(&self) -> KeepWatching {
        self.core.handle.keep_watching().await["b"].status
    }

    async fn until_status(&self, wanted: KeepWatching) {
        tokio::time::timeout(WAIT, async {
            while self.status().await != wanted {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never reached {wanted:?}"));
    }

    /// Turns on keep watching, and waits until the core has it.
    async fn keep(&self) {
        let definition = self.core.handle.keep_watching().await["b"].definition;
        self.core.handle.send(Command::SetKeepWatching {
            cluster: "b".to_owned(),
            definition,
        });
        tokio::time::timeout(WAIT, async {
            while self.status().await == KeepWatching::Off {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("keep watching should turn on");
    }

    /// What the background sign-in toggle's click does.
    async fn offer(&self) -> Result<PluginOffer, String> {
        let shown = self.core.handle.keep_watching().await["b"]
            .shown_sign_in
            .expect("a plugin definition");
        self.core.handle.offer_keep_watching("b", shown).await
    }

    /// Turns on keep watching and the background sign-in toggle.
    async fn turn_on(&self) {
        self.keep().await;
        let offer = self.offer().await.expect("the toggle can be turned on");
        self.core
            .handle
            .send(Command::ApproveKeepWatching(offer.approve()));
    }

    async fn until_runs(&self, count: usize) {
        tokio::time::timeout(WAIT, async {
            while run_lines(&self.runs).len() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the plugin should have run");
    }

    async fn until_feed(&self) {
        tokio::time::timeout(WAIT, async {
            while self.core.handle.telemetry("b").is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a feed should have started");
    }

    /// Waits until `b`'s feed has read the cluster: only values read are kept when it stops.
    async fn until_read(&self) {
        tokio::time::timeout(WAIT, async {
            loop {
                let read = self.core.handle.telemetry("b").map(|t| t.snapshot);
                if read.is_some_and(|s| {
                    matches!(
                        s.availability,
                        Availability::Checked | Availability::Partial
                    )
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the feed should have read the cluster");
    }

    async fn rewrite(&self, user: serde_json::Value) {
        std::fs::write(&self.file, config(&self.a, &self.b, user)).unwrap();
        self.core.handle.reload_kubeconfig().await.unwrap();
    }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_plugin_runs_without_consent() {
    let f = fixture(TOKEN, Settings::default()).await;
    settle().await;
    assert_eq!(f.status().await, KeepWatching::Off);
    assert!(run_lines(&f.runs).is_empty());
    assert!(f.core.handle.telemetry("b").is_none());
    assert!(f.b.requests().is_empty(), "nothing reached the cluster");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consented_plugin_runs_without_a_prompt_and_sends_no_write() {
    let f = fixture(TOKEN, Settings::default()).await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    let command = view.command.expect("the command to name");
    assert!(command.contains("plugin.sh get-token"), "{command}");

    f.turn_on().await;
    f.until_status(KeepWatching::Watching).await;
    f.until_runs(1).await;
    f.until_feed().await;

    let run = &run_lines(&f.runs)[0];
    assert!(run.contains("no-tty []"), "no terminal, empty stdin: {run}");
    assert!(run.contains("\"interactive\":false"), "{run}");
    settle().await;
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
    assert_eq!(run_lines(&f.runs).len(), 1, "one run for one token");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_definition_change_voids_consent() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    let runs = run_lines(&f.runs).len();

    let mut changed_env = exec_user(&f.script, &["get-token"]);
    changed_env["exec"]["env"] = serde_json::json!([{"name": "AWS_PROFILE", "value": "other"}]);
    let mut changed_command = exec_user(&f.script, &["get-token"]);
    changed_command["exec"]["command"] = "/bin/echo".into();
    for user in [
        exec_user(&f.script, &["get-token", "--other"]),
        changed_env,
        changed_command,
    ] {
        f.rewrite(user).await;
        f.until_status(KeepWatching::NeedsConfirming).await;
        settle().await;
        assert!(f.core.handle.telemetry("b").is_none(), "its feed stopped");
        assert_eq!(run_lines(&f.runs).len(), runs, "the plugin did not run");
    }

    // Undoing the change does not bring the consent back: it has to be given again.
    f.rewrite(exec_user(&f.script, &["get-token"])).await;
    settle().await;
    assert_eq!(f.status().await, KeepWatching::NeedsConfirming);
    assert_eq!(run_lines(&f.runs).len(), runs);

    f.turn_on().await;
    f.until_status(KeepWatching::Watching).await;
    f.until_runs(runs + 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_confirmation_is_refused() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.keep().await;
    let offer = f.offer().await.unwrap();
    f.rewrite(exec_user(&f.script, &["get-token", "--moved"]))
        .await;
    f.core
        .handle
        .send(Command::ApproveKeepWatching(offer.approve()));
    settle().await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.sign_in, BackgroundSignIn::Off);
    assert_eq!(view.status, KeepWatching::NeedsConfirming);
    assert!(run_lines(&f.runs).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_plugin_stops_until_the_person_acts() {
    let f = fixture("exit 1\n", Settings::default()).await;
    f.turn_on().await;
    f.until_status(KeepWatching::SignInNeeded).await;
    settle().await;
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), 1, "no retry");

    // Selecting it is acting on it: the next time it is in the background it may run once more.
    f.core.handle.send(Command::Activate("b".to_owned()));
    f.until_runs(2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_token_refresh_stops_without_a_retry() {
    // The first token is already due, so the next request runs the plugin again, which fails.
    let body = "if [ \"$(wc -l < \"$0.runs\" 2>/dev/null || echo 0)\" -gt 0 ]; then exit 1; fi\n\
                echo run > \"$0.runs\"\n\
                printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
                \"kind\":\"ExecCredential\",\"status\":{\"token\":\"t\",\
                \"expirationTimestamp\":\"2020-01-01T00:00:00Z\"}}'\n";
    let f = fixture(body, Settings::default()).await;
    f.turn_on().await;
    f.until_status(KeepWatching::SignInNeeded).await;
    settle().await;
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), 2, "one refresh, and no retry");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_login_keeps_the_last_values_with_their_age() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    f.until_read().await;
    f.b.wait_for_watches(&Gvr::core("pods"), 1, WAIT)
        .await
        .unwrap();
    // Past the feed's event: what it published is what is kept.
    settle().await;

    f.b.inject(Fault::status(401));
    f.b.send_watch(&Gvr::core("pods"), WatchStep::End);
    f.until_status(KeepWatching::SignInNeeded).await;

    let held = f.core.handle.telemetry("b").expect("the last values stay");
    assert!(held.stopped, "held values must not read as polled");
    let Availability::CannotBeChecked(Some(failure)) = &held.snapshot.availability else {
        panic!("not marked: {:?}", held.snapshot.availability);
    };
    let said = failure.detail.to_string();
    assert!(said.contains("sign-in needed"), "{said}");
    assert!(said.contains("last values"), "{said}");
    assert!(said.contains("old"), "{said}");
    assert_eq!(run_lines(&f.runs).len(), 1, "a refusal runs nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_the_context_kills_a_running_plugin() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid: i32 = run_lines(&f.runs)[0]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "it is running");

    let only_a = serde_json::to_string(&f.a.kubeconfig_named("a", Some("demo"))).unwrap();
    std::fs::write(&f.file, only_a).unwrap();
    f.core.handle.reload_kubeconfig().await.unwrap();

    tokio::time::timeout(WAIT, async {
        while unsafe { libc::kill(pid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the plugin should have been killed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_it_off_kills_a_running_plugin() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid: i32 = run_lines(&f.runs)[0]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: None,
    });
    tokio::time::timeout(WAIT, async {
        while unsafe { libc::kill(pid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the plugin should have been killed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provisional_context_runs_no_plugin() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    let runs = run_lines(&f.runs).len();

    std::fs::write(&f.earlier, "not: [valid").unwrap();
    f.core.handle.reload_kubeconfig().await.unwrap();
    f.until_status(KeepWatching::Paused).await;
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), runs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_thirty_third_cluster_is_refused() {
    let watched = (0..MAX_WATCHED_CLUSTERS)
        .map(|at| WatchedCluster::new(format!("other-{at}"), "https://other.example".to_owned()))
        .collect();
    let f = fixture(
        TOKEN,
        Settings {
            watched_clusters: watched,
            ..Settings::default()
        },
    )
    .await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert!(view.refusal.as_deref().unwrap().contains("at most 32"));

    let refused = f.offer().await.unwrap_err();
    assert!(refused.contains("at most 32"), "{refused}");
    let events = f.core.handle.events();
    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: view.definition,
    });
    let said = tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(Event::Error(text)) = events.recv().await
                && text.contains("at most 32")
            {
                return text;
            }
        }
    })
    .await
    .expect("the refusal should be reported");
    assert!(said.contains("Turn one off"), "{said}");
    assert_eq!(f.status().await, KeepWatching::Off);
    assert!(run_lines(&f.runs).is_empty());
}

/// A token already past its expiry: every request runs the plugin again.
const EXPIRED: &str = "printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
                       \"kind\":\"ExecCredential\",\"status\":{\"token\":\"t\",\
                       \"expirationTimestamp\":\"2020-01-01T00:00:00Z\"}}'\n";

/// The background sign-in consent saved with `b`'s entry in the settings in `config`, once
/// written.
async fn saved_sign_in(config: &Path) -> settings::Settings {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(saved) = settings::load_settings(config)
                && saved
                    .watched_cluster("b")
                    .is_some_and(|entry| entry.sign_in.is_some())
            {
                return saved;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the consent should have been saved with the entry")
}

/// Starts the app again on `earlier` and `file`, with the settings file the last run left in
/// `config`.
async fn relaunch(config: &Path, earlier: &Path, file: &Path) -> Core {
    let next = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(next.path().join("config")).unwrap();
    std::fs::copy(
        config.join("settings.toml"),
        next.path().join("config").join("settings.toml"),
    )
    .unwrap();
    let saved = settings::load_settings(config).unwrap();
    let paths = vec![earlier.to_owned(), file.to_owned()];
    Core::start_on_context(next, paths, saved, "a").await
}

// covers UP-123 (#1016): a consent given for the saved choice is saved with it. After a restart
// the kept cluster signs in unattended and connects with no click; once its program's digest
// changes, nothing runs, it asks again, and the saved consent is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_survives_a_restart_until_its_program_changes() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    let config = f.core.dir.path().join("config");
    saved_sign_in(&config).await;
    let Core { handle, dir: first } = f.core;
    drop(handle);
    let runs = run_lines(&f.runs).len();

    let core = relaunch(&config, &f.earlier, &f.file).await;
    tokio::time::timeout(WAIT, async {
        while core.handle.telemetry("b").is_none()
            || core.handle.keep_watching().await["b"].status != KeepWatching::Watching
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the kept cluster should connect after a restart, with no click");
    let lines = run_lines(&f.runs);
    assert_eq!(lines.len(), runs + 1, "one unattended run: {lines:?}");
    let run = lines.last().unwrap();
    assert!(run.contains("no-tty []"), "no terminal, empty stdin: {run}");
    assert!(run.contains("\"interactive\":false"), "{run}");
    let view = core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.sign_in, BackgroundSignIn::On);
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
    let config = core.dir.path().join("config");
    saved_sign_in(&config).await;
    let Core {
        handle,
        dir: second,
    } = core;
    drop(handle);
    settle().await;
    let runs = run_lines(&f.runs).len();

    // A CLI upgrade: the same path, other contents.
    let script = std::fs::read_to_string(&f.script).unwrap();
    std::fs::write(&f.script, format!("{script}# upgraded\n")).unwrap();
    let core = relaunch(&config, &f.earlier, &f.file).await;
    tokio::time::timeout(WAIT, async {
        loop {
            let removed =
                settings::load_settings(&core.dir.path().join("config")).is_ok_and(|saved| {
                    saved
                        .watched_cluster("b")
                        .is_some_and(|entry| entry.sign_in.is_none())
                });
            if removed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the voided consent should be removed, keep watching kept");
    settle().await;
    let view = core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.status, KeepWatching::NeedsConfirming);
    assert_eq!(view.sign_in, BackgroundSignIn::Off);
    assert_eq!(run_lines(&f.runs).len(), runs, "nothing ran");
    assert!(core.handle.telemetry("b").is_none());
    drop((first, second));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_definition_alone_is_not_consent() {
    let f = fixture(TOKEN, Settings::default()).await;
    let definition = f.core.handle.keep_watching().await["b"].definition;
    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition,
    });
    settle().await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.status, KeepWatching::NeedsConfirming);
    assert_eq!(view.sign_in, BackgroundSignIn::Off, "off by default");
    assert!(
        run_lines(&f.runs).is_empty(),
        "no plugin without the toggle"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_sign_in_off_stops_the_watch_and_undoing_an_edit_keeps_it_off() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    f.core
        .handle
        .send(Command::RevokeBackgroundSignIn("b".to_owned()));
    f.until_status(KeepWatching::NeedsConfirming).await;
    settle().await;
    assert!(f.core.handle.telemetry("b").is_none(), "its watch stopped");
    let runs = run_lines(&f.runs).len();

    let offer = f.offer().await.unwrap();
    f.core
        .handle
        .send(Command::ApproveKeepWatching(offer.approve()));
    f.until_status(KeepWatching::Watching).await;
    f.until_runs(runs + 1).await;
    let runs = run_lines(&f.runs).len();
    f.rewrite(exec_user(&f.script, &["get-token", "--moved"]))
        .await;
    f.until_status(KeepWatching::NeedsConfirming).await;
    f.rewrite(exec_user(&f.script, &["get-token"])).await;
    settle().await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.sign_in, BackgroundSignIn::Off);
    assert_eq!(run_lines(&f.runs).len(), runs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_auth_provider_has_its_toggle_disabled() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.rewrite(serde_json::json!({
        "auth-provider": {"name": "oidc", "config": {}}
    }))
    .await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.sign_in, BackgroundSignIn::Unavailable);
    assert_eq!(view.shown_sign_in, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_change_voids_consent() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    let runs = run_lines(&f.runs).len();

    let mut edited: serde_json::Value =
        serde_json::from_str(&config(&f.a, &f.b, exec_user(&f.script, &["get-token"]))).unwrap();
    edited["contexts"][1]["context"]["namespace"] = "elsewhere".into();
    std::fs::write(&f.file, edited.to_string()).unwrap();
    f.core.handle.reload_kubeconfig().await.unwrap();

    f.until_status(KeepWatching::NeedsConfirming).await;
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), runs);
}

/// A token good for years: nothing needs to run the plugin again.
const LASTING: &str = "printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
                       \"kind\":\"ExecCredential\",\"status\":{\"token\":\"t\",\
                       \"expirationTimestamp\":\"2099-01-01T00:00:00Z\"}}'\n";

fn kept_discovery(f: &Fixture) -> Option<FeedDiscovery> {
    f.core.handle.telemetry("b").map(|feed| feed.discovery)
}

fn vouches_for_all(f: &Fixture) -> bool {
    matches!(
        kept_discovery(f),
        Some(FeedDiscovery::Kept(found)) if found.unchecked().is_empty()
    )
}

fn vouches_for_none(f: &Fixture) -> bool {
    matches!(
        kept_discovery(f),
        Some(FeedDiscovery::Kept(found)) if found.unchecked().len() == ProblemKind::ALL.len()
    )
}

fn discovery_requests(server: &FakeApiServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| matches!(request.path.as_str(), "/api" | "/apis"))
        .count()
}

/// The number of discovery requests once it has not changed for a second.
async fn discovery_settled(server: &FakeApiServer) -> usize {
    let mut seen = discovery_requests(server);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = discovery_requests(server);
        if now == seen {
            return seen;
        }
        seen = now;
    }
}

// covers #210
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_connection_discovers_on_the_token_it_holds() {
    let f = fixture(LASTING, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    tokio::time::timeout(WAIT, async {
        while !vouches_for_all(&f) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("discovery should have confirmed its resources");
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), 1, "discovery ran no plugin");
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
}

// covers UP-141
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_141_a_due_token_is_not_refreshed_for_kept_discovery() {
    let f = fixture(EXPIRED, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    f.b.wait_for_watches(&Gvr::core("pods"), 1, WAIT)
        .await
        .unwrap();
    // The feed's own first reads each take a new token, under the consent. Node metrics waits
    // for the node list, up to 5 seconds, so it can come last; its next read is 15 seconds away.
    f.b.wait_for_request(WAIT, |request| {
        request.path == "/apis/metrics.k8s.io/v1beta1/nodes"
    })
    .await
    .unwrap();
    // Each add-on feed (KEDA, Karpenter, ...) asks discovery whether the cluster serves its kinds,
    // on a new token like its other first reads; none is served, so each asks again only ten
    // minutes later. How many ask is not this test's business: that each carried a token is.
    f.b.wait_for_request(WAIT, |request| request.path == "/apis")
        .await
        .unwrap();
    let runs = runs_once_settled(&f).await;
    let asked = discovery_settled(&f.b).await;
    // Past kept discovery's first retries: each would need a new token, so none is sent.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(run_lines(&f.runs).len(), runs, "discovery ran the plugin");
    assert_eq!(
        discovery_requests(&f.b),
        asked,
        "kept discovery sent a request"
    );
    let tokenless: Vec<_> =
        f.b.requests()
            .into_iter()
            .filter(|request| matches!(request.path.as_str(), "/api" | "/apis"))
            .filter(|request| {
                !request
                    .authorization
                    .as_deref()
                    .is_some_and(|value| value.starts_with("Bearer ") && value.len() > 7)
            })
            .map(|request| request.path)
            .collect();
    assert!(tokenless.is_empty(), "sent without a token: {tokenless:?}");
    // Kept discovery starts at the core group, which no add-on feed asks for: on a token that
    // is due it sends nothing at all, not even at startup before the quiet period above.
    assert!(
        f.b.requests().iter().all(|request| request.path != "/api"),
        "kept discovery sent a request on a due token"
    );
    assert!(vouches_for_none(&f));
    assert_eq!(
        f.status().await,
        KeepWatching::Watching,
        "not a sign-in failure"
    );
}

// covers #210
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_it_off_ends_kept_discovery() {
    let f = fixture(LASTING, Settings::default()).await;
    // Every discovery fails, so it keeps retrying until its feed ends.
    f.b.inject(Fault::status(500).verb(Verb::Discovery));
    f.turn_on().await;
    f.until_feed().await;
    tokio::time::timeout(WAIT, async {
        while discovery_requests(&f.b) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("discovery should have started");
    assert!(vouches_for_none(&f));
    f.core
        .handle
        .send(Command::RevokeBackgroundSignIn("b".to_owned()));
    f.until_status(KeepWatching::NeedsConfirming).await;
    settle().await;
    let sent = discovery_requests(&f.b);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(discovery_requests(&f.b), sent, "discovery went on");
    assert!(f.core.handle.telemetry("b").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_503_from_version_does_not_run_the_plugin_again() {
    let f = fixture(EXPIRED, Settings::default()).await;
    f.b.inject(Fault::status(503));
    f.turn_on().await;
    f.until_status(KeepWatching::SignInNeeded).await;
    settle().await;
    // One to connect, and one for the token already due on the single probe.
    assert_eq!(run_lines(&f.runs).len(), 2, "the probe is sent once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_refreshed_token_stops_the_watch() {
    // Two good runs connect; from the third on the token can't be a header.
    let body = "n=$(cat \"$0.n\" 2>/dev/null || echo 0)\necho $((n+1)) > \"$0.n\"\n\
                if [ \"$n\" -ge 2 ]; then token='bad\\\\nvalue'; else token=t; fi\n\
                printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
                \"kind\":\"ExecCredential\",\"status\":{\"token\":\"'\"$token\"'\",\
                \"expirationTimestamp\":\"2020-01-01T00:00:00Z\"}}'\n";
    let f = fixture(body, Settings::default()).await;
    f.turn_on().await;
    f.until_status(KeepWatching::SignInNeeded).await;
    settle().await;
    let runs = run_lines(&f.runs).len();
    settle().await;
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), runs, "no further launches");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_holds_when_the_settings_cannot_be_written() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid: i32 = run_lines(&f.runs)[0]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let config_dir = f.core.dir.path().join("config");
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: None,
    });
    let stopped = tokio::time::timeout(Duration::from_secs(5), async {
        while unsafe { libc::kill(pid, 0) } == 0 || f.status().await != KeepWatching::Off {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    stopped.expect("Stop should hold without a settings write");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_not_yet_loaded_launches_nothing() {
    let f = fixture(EXPIRED, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    f.b.wait_for_watches(&Gvr::core("pods"), 1, WAIT)
        .await
        .unwrap();

    // On disk only: this core has no file watcher, so nothing reloads it.
    let edited = config(&f.a, &f.b, exec_user(&f.script, &["get-token", "--moved"]));
    std::fs::write(&f.file, edited).unwrap();
    settle().await;
    let runs = run_lines(&f.runs).len();

    // The watch comes back after the feed's backoff, and its request needs a new token.
    f.b.send_watch(&Gvr::core("pods"), WatchStep::End);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(run_lines(&f.runs).len(), runs, "the old definition ran");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_works_once() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.keep().await;
    let approval = f.offer().await.unwrap().approve();
    f.core
        .handle
        .send(Command::ApproveKeepWatching(approval.clone()));
    f.until_status(KeepWatching::Watching).await;
    f.until_runs(1).await;
    // Used again while its offer would still be there, if approving did not use it up.
    let events = f.core.handle.events();
    f.core
        .handle
        .send(Command::ApproveKeepWatching(approval.clone()));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::Error(text)) = events.recv().await
                && text.contains("turn its background sign-in on again")
            {
                return;
            }
        }
    })
    .await
    .expect("a used approval is refused");

    f.core
        .handle
        .send(Command::RevokeBackgroundSignIn("b".to_owned()));
    f.until_status(KeepWatching::NeedsConfirming).await;
    let runs = run_lines(&f.runs).len();
    f.core.handle.send(Command::ApproveKeepWatching(approval));
    settle().await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.sign_in, BackgroundSignIn::Off);
    assert_eq!(run_lines(&f.runs).len(), runs);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_offer_gives_nothing_to_approve_once_the_refusal_clears() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.keep().await;
    let earlier_approval = f.offer().await.unwrap().approve();
    std::fs::write(&f.earlier, "not: [valid").unwrap();
    f.core.handle.reload_kubeconfig().await.unwrap();
    assert!(f.offer().await.is_err());

    std::fs::write(&f.earlier, "apiVersion: v1\nkind: Config\n").unwrap();
    f.core.handle.reload_kubeconfig().await.unwrap();
    let events = f.core.handle.events();
    f.core
        .handle
        .send(Command::ApproveKeepWatching(earlier_approval));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Event::Error(text)) = events.recv().await
                && text.contains("turn its background sign-in on again")
            {
                return;
            }
        }
    })
    .await
    .expect("the approval from before the refusal is rejected");
    settle().await;
    let view = f.core.handle.keep_watching().await["b"].clone();
    assert_eq!(view.sign_in, BackgroundSignIn::Off);
    assert!(run_lines(&f.runs).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_kills_a_running_plugin_and_starts_nothing() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid: i32 = run_lines(&f.runs)[0]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    tokio::time::timeout(Duration::from_secs(2), f.core.handle.stop_keep_watching())
        .await
        .expect("the wait is bounded");
    tokio::time::timeout(Duration::from_secs(2), async {
        while unsafe { libc::kill(pid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the plugin should be gone");
    settle().await;
    assert_eq!(run_lines(&f.runs).len(), 1, "nothing started after");
}

/// Holds the settings file's save lock until dropped, and starts a save that waits for it, so the
/// manager's queue is stuck behind a contended write.
///
/// The lock is taken blocking: right after an approval the manager may still be saving the
/// background sign-in consent with the entry (#1016), which holds the lock for that one save. The
/// wait ends when that save lets go; a save not started yet waits for this lock instead.
async fn stall_the_manager_on_a_save(f: &Fixture) -> std::fs::File {
    use std::os::fd::AsRawFd as _;
    let config_dir = f.core.dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let lock = std::fs::File::create(config_dir.join("settings.toml.lock")).unwrap();
    let lock = tokio::time::timeout(
        WAIT,
        tokio::task::spawn_blocking(move || {
            // SAFETY: flock on a descriptor `lock` owns.
            let taken = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
            assert_eq!(taken, 0, "{}", std::io::Error::last_os_error());
            lock
        }),
    )
    .await
    .expect("an in-flight save lets go of the lock")
    .unwrap();
    let definition = f.core.handle.keep_watching().await["a"].definition;
    f.core.handle.send(Command::SetKeepWatching {
        cluster: "a".to_owned(),
        definition,
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    lock
}

fn first_pid(runs: &Path) -> i32 {
    run_lines(runs)[0]
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

async fn until_gone(pid: i32, within: Duration) {
    tokio::time::timeout(within, async {
        while unsafe { libc::kill(pid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the plugin should be gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_sign_in_off_does_not_wait_for_a_settings_save() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid = first_pid(&f.runs);
    let _lock = stall_the_manager_on_a_save(&f).await;

    f.core
        .handle
        .send(Command::RevokeBackgroundSignIn("b".to_owned()));
    until_gone(pid, Duration::from_secs(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_watch_does_not_wait_for_a_settings_save() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid = first_pid(&f.runs);
    let _lock = stall_the_manager_on_a_save(&f).await;

    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: None,
    });
    until_gone(pid, Duration::from_secs(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_does_not_wait_for_a_settings_save() {
    let f = fixture("sleep 60\n", Settings::default()).await;
    f.turn_on().await;
    f.until_runs(1).await;
    let pid = first_pid(&f.runs);
    let _lock = stall_the_manager_on_a_save(&f).await;

    tokio::time::timeout(
        Duration::from_millis(500),
        f.core.handle.stop_keep_watching(),
    )
    .await
    .expect("the wait is bounded with the manager busy");
    until_gone(pid, Duration::from_secs(1)).await;
}

/// How many times the plugin has run, once that has stopped changing.
async fn runs_once_settled(f: &Fixture) -> usize {
    let mut runs = run_lines(&f.runs).len();
    loop {
        tokio::time::sleep(Duration::from_millis(600)).await;
        let now = run_lines(&f.runs).len();
        if now == runs {
            return runs;
        }
        runs = now;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lasting_503s_after_the_version_check_stop_the_plugin() {
    let f = fixture(EXPIRED, Settings::default()).await;
    f.b.inject(Fault::status(503).verb(Verb::List).verb(Verb::Watch));
    f.turn_on().await;
    f.until_status(KeepWatching::SignInNeeded).await;
    let runs = runs_once_settled(&f).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(run_lines(&f.runs).len(), runs, "no further launches");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lasting_503s_on_an_established_feed_stop_the_plugin() {
    let f = fixture(EXPIRED, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    // A feed stopped before it read anything keeps no values.
    f.until_read().await;
    f.b.wait_for_watches(&Gvr::core("pods"), 1, WAIT)
        .await
        .unwrap();
    // Past the feed's event: what it published is what is kept.
    settle().await;
    f.b.inject(Fault::status(503));
    f.b.send_watch(&Gvr::core("pods"), WatchStep::End);
    f.until_status(KeepWatching::SignInNeeded).await;
    let runs = runs_once_settled(&f).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(run_lines(&f.runs).len(), runs, "no further launches");
    assert!(f.core.handle.telemetry("b").is_some(), "last values stay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_plugin_gets_no_display_or_browser() {
    let body = format!("echo \"[$DISPLAY][$WAYLAND_DISPLAY][$BROWSER]\" > \"$0.env\"\n{TOKEN}");
    let f = fixture(&body, Settings::default()).await;
    let mut user = exec_user(&f.script, &["get-token"]);
    user["exec"]["env"] = serde_json::json!([
        {"name": "DISPLAY", "value": ":0"},
        {"name": "WAYLAND_DISPLAY", "value": "wayland-0"},
        {"name": "BROWSER", "value": "firefox"},
    ]);
    f.rewrite(user).await;
    f.turn_on().await;
    f.until_runs(1).await;
    f.until_feed().await;
    let seen = std::fs::read_to_string(format!("{}.env", f.script.display())).unwrap();
    assert_eq!(seen.trim(), "[][][false]");
}

/// A deployment `act` in `demo` on `server`, with `replicas`.
fn workload(server: &FakeApiServer, replicas: u32) {
    server.set_object(
        &Gvr::new("apps", "v1", "deployments"),
        serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "act", "namespace": "demo", "uid": "uid-act",
                         "resourceVersion": "5000"},
            "spec": {"replicas": replicas, "template": {"metadata": {}}},
        }),
    );
}

// A running-set member with background sign-in consent connects while another cluster is
// selected, and stays read-only until it is unlocked; then its writes use the token its plugin
// got in the background, with no prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consented_set_member_writes_only_once_unlocked() {
    let f = fixture(TOKEN, Settings::default()).await;
    f.b.set_identity("member");
    workload(&f.b, 2);
    f.turn_on().await;
    f.until_status(KeepWatching::Watching).await;
    f.core
        .handle
        .send(Command::SetRunningSet(vec!["a".to_owned(), "b".to_owned()]));
    tokio::time::timeout(WAIT, async {
        loop {
            let reports = f.core.handle.running_set().await;
            if reports
                .iter()
                .any(|r| r.cluster == "b" && r.status == MemberStatus::Live)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("b should be live in the background");

    let target = WriteTarget {
        cluster: "b".into(),
        server: Some(f.b.url()),
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "act".to_owned(),
        uid: None,
        resource_version: None,
    };
    let locked = f
        .core
        .handle
        .review_write(target.clone(), WriteProposal::Scale { to: 5 })
        .await;
    assert_eq!(
        locked.unwrap_err(),
        WriteError::Refused(WriteRefusal::Protected {
            cluster: "b".to_owned()
        })
    );
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());

    f.core.handle.unlock("b", &f.b.url());
    // The member is live before its discovery is back, and a kind it has not served yet is
    // refused before anything is sent.
    let review = tokio::time::timeout(WAIT, async {
        loop {
            match f
                .core
                .handle
                .review_write(target.clone(), WriteProposal::Scale { to: 5 })
                .await
            {
                Err(WriteError::NotServed(_)) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => return other,
            }
        }
    })
    .await
    .expect("b's discovery should come back")
    .expect("an unlocked member can be reviewed");
    f.core
        .handle
        .run_write(review.into_intent())
        .await
        .expect("an unlocked member can be written");
    let live =
        f.b.object(&Gvr::new("apps", "v1", "deployments"), Some("demo"), "act")
            .unwrap();
    assert_eq!(live["spec"]["replicas"], 5);
    let runs = run_lines(&f.runs);
    assert!(!runs.is_empty());
    for run in &runs {
        assert!(run.contains("no-tty []"), "no terminal, empty stdin: {run}");
        assert!(run.contains("\"interactive\":false"), "{run}");
    }
}

/// How many lists of pods `server` has answered.
fn pod_lists(server: &FakeApiServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.verb == Verb::List && request.path.ends_with("/pods"))
        .count()
}

/// Selects `context` and waits until its slot is connected.
async fn switch_to(f: &Fixture, context: &str) {
    let events = f.core.handle.events();
    f.core.handle.send(Command::Activate(context.to_owned()));
    tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(Event::ConnectionChanged { cluster, state }) = events.recv().await
                && cluster == context
                && matches!(state, flint_core::handle::ConnectionState::Connected(_))
            {
                return;
            }
        }
    })
    .await
    .expect("the switch should connect");
}

/// Whether `b`'s overview reads the kept connection's feed.
fn kept_feed_serves(f: &Fixture) -> bool {
    matches!(kept_discovery(f), Some(FeedDiscovery::Kept(_)))
}

// Switching to a watched cluster hands its warm feed over, so its overview shows at once and its
// pods are not listed again; switching away keeps the same feed running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_hands_the_warm_feed_over_and_back() {
    let f = fixture(LASTING, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    tokio::time::timeout(WAIT, async {
        while pod_lists(&f.b) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the kept feed should list pods");
    settle().await;
    let listed = pod_lists(&f.b);

    switch_to(&f, "b").await;
    assert!(kept_feed_serves(&f), "the overview reads the warm feed");
    settle().await;
    assert!(kept_feed_serves(&f), "the slot started no feed of its own");
    assert_eq!(pod_lists(&f.b), listed, "nothing listed again");

    switch_to(&f, "a").await;
    settle().await;
    assert!(kept_feed_serves(&f), "the feed stays warm");
    assert_eq!(pod_lists(&f.b), listed, "nothing listed on leaving");
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
}

/// Runs `clusters` as the set, waits until `b` is live in it (or it is empty), and then a little
/// longer. Every state `b` was shown in meanwhile that is not watching.
async fn states_through_set(f: &Fixture, clusters: &[&str]) -> Vec<Presence> {
    let shown = || {
        f.core
            .handle
            .cluster_status("b")
            .expect("b's slot")
            .presence
    };
    let events = f.core.handle.events();
    let ids = clusters.iter().map(|id| (*id).to_owned()).collect();
    f.core.handle.send(Command::SetRunningSet(ids));
    let mut other = Vec::new();
    let mut settled_at = None;
    tokio::time::timeout(WAIT, async {
        while settled_at.is_none_or(|at: tokio::time::Instant| at.elapsed().as_millis() < 400) {
            // The state right after each event, and between events.
            let _ = tokio::time::timeout(Duration::from_millis(2), events.recv()).await;
            let presence = shown();
            if !presence.watching() && other.last() != Some(&presence) {
                other.push(presence);
            }
            if settled_at.is_none() {
                let reports = f.core.handle.running_set().await;
                let live = |r: &flint_core::handle::MemberReport| {
                    r.cluster == "b" && r.status == MemberStatus::Live
                };
                if reports.len() == clusters.len()
                    && (clusters.is_empty() || reports.iter().any(live))
                {
                    settled_at = Some(tokio::time::Instant::now());
                }
            }
        }
    })
    .await
    .expect("the set should settle");
    other
}

// Opening a set with a watched cluster and leaving it never shows it connecting, and the same
// feed reads it throughout. The member's own connection signs in once when the set opens; leaving
// connects nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watched_cluster_stays_watched_through_a_set() {
    let f = fixture(LASTING, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    f.until_read().await;
    let feed = || f.core.handle.telemetry("b").expect("a feed").snapshot;
    let first = feed();

    for opened in 1..=2 {
        assert_eq!(states_through_set(&f, &["a", "b"]).await, [], "opening");
        assert_eq!(run_lines(&f.runs).len(), 1 + opened, "the member's own");
        assert!(std::sync::Arc::ptr_eq(&first.cluster, &feed().cluster));
        assert!(kept_feed_serves(&f), "no feed on the slot");

        assert_eq!(states_through_set(&f, &[]).await, [], "leaving");
        assert_eq!(run_lines(&f.runs).len(), 1 + opened, "connects nothing");
        assert!(std::sync::Arc::ptr_eq(&first.cluster, &feed().cluster));
    }
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
}

/// How many times `server` was asked for the deployments' rows from the start: a list, or a
/// watch that streams them first.
fn deployment_lists(server: &FakeApiServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.path.ends_with("/deployments"))
        .filter(|request| {
            request.verb == Verb::List
                || (request.verb == Verb::Watch && request.query.contains("sendInitialEvents=true"))
        })
        .count()
}

/// How many deployments watches `server` was asked for that stream the rows first: what the
/// selected cluster's resource list opens with. The kept feed's own reads are lists.
fn deployment_watch_lists(server: &FakeApiServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.path.ends_with("/deployments"))
        .filter(|request| {
            request.verb == Verb::Watch && request.query.contains("sendInitialEvents=true")
        })
        .count()
}

// A watched cluster's core resource lists stay warm across switches: leaving it and selecting it
// again lists none of them anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_back_lists_nothing_again() {
    let f = fixture(LASTING, Settings::default()).await;
    f.turn_on().await;
    f.until_feed().await;
    switch_to(&f, "b").await;
    // The kept feed lists the deployments in the background too, so a list alone may not be the
    // selected cluster's: wait for its own watch.
    tokio::time::timeout(WAIT, async {
        while deployment_watch_lists(&f.b) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the selected cluster should list its deployments");
    settle().await;
    let listed = deployment_lists(&f.b);

    switch_to(&f, "a").await;
    settle().await;
    switch_to(&f, "b").await;
    settle().await;

    assert_eq!(deployment_lists(&f.b), listed, "nothing listed again");
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
}

/// The node every fake API server reports.
const NODE: &str = "flint-dev-control-plane";

/// The CPU samples of `b`'s node in the history its feed shows now, oldest first, without gaps.
fn b_cpu_samples(f: &Fixture) -> Vec<u64> {
    let Some(feed) = f.core.handle.telemetry("b") else {
        return Vec::new();
    };
    // Up to the newest sample: a time before it still reads every step up to it.
    let at = feed.snapshot.at;
    feed.with_trends(|store| {
        store
            .series("b", TrendScope::Node(NODE), TrendResource::Cpu, at)
            .map(|series| series.flatten().collect())
            .unwrap_or_default()
    })
}

/// [`fixture`] with a plugin that never prompts, so selecting `b` from a test run in a terminal
/// does not wait for the terminal.
async fn never_prompting(body: &str) -> Fixture {
    let f = fixture(body, Settings::default()).await;
    let mut user = exec_user(&f.script, &["get-token"]);
    user["exec"]["interactiveMode"] = "Never".into();
    f.rewrite(user).await;
    f
}

/// When the oldest step of `b`'s history its feed shows now was polled.
fn b_first_poll(f: &Fixture) -> Option<String> {
    let feed = f.core.handle.telemetry("b")?;
    let at = feed.snapshot.at;
    feed.with_trends(|store| Some(store.sample_times("b", at)?.flatten().next()?.to_string()))
}

/// Waits until `done` holds.
async fn until_b_feed(f: &Fixture, what: &str, done: impl Fn(&Fixture) -> bool) {
    tokio::time::timeout(WAIT, async {
        while !done(f) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never reached: {what}"));
}

/// Whether `b`'s feed read metrics in its latest pass.
fn b_metrics_read(f: &Fixture) -> bool {
    f.core.handle.telemetry("b").is_some_and(|feed| {
        matches!(
            feed.snapshot.metrics,
            flint_core::telemetry::MetricsCheck::Current { .. }
        )
    })
}

// Opened before keep watching was on, `b`'s history is recorded by its slot's feed. Leaving it
// stops that feed, and the kept feed that takes over shows the same history rather than one of
// its own: the sample from before the switch is still the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_cluster_hands_its_history_to_the_kept_feed() {
    let f = never_prompting(LASTING).await;
    f.b.set_metrics(&MetricsTarget::node(NODE), "250m", "1Gi");
    switch_to(&f, "b").await;
    until_b_feed(&f, "a sample on the slot's feed", |f| {
        !b_cpu_samples(f).is_empty()
    })
    .await;
    assert!(!kept_feed_serves(&f), "the slot's own feed");
    assert_eq!(b_cpu_samples(&f), [250_000_000]);
    let first = b_first_poll(&f).expect("a polled step");

    f.b.set_metrics(&MetricsTarget::node(NODE), "750m", "1Gi");
    f.turn_on().await;
    switch_to(&f, "a").await;
    until_b_feed(&f, "the kept feed reading metrics", |f| {
        kept_feed_serves(f) && b_metrics_read(f)
    })
    .await;

    assert_eq!(b_first_poll(&f), Some(first), "the history goes on");
    let samples = b_cpu_samples(&f);
    assert_eq!(
        samples.last(),
        Some(&750_000_000),
        "the newest values are the kept feed's: {samples:?}"
    );
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
}

// Turning keep watching off while the cluster is in the background drops its history: selecting
// it again starts an empty one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_keep_watching_off_drops_the_history() {
    let f = never_prompting(LASTING).await;
    f.b.set_metrics(&MetricsTarget::node(NODE), "250m", "1Gi");
    f.turn_on().await;
    f.until_feed().await;
    until_b_feed(&f, "a sample on the kept feed", |f| {
        !b_cpu_samples(f).is_empty()
    })
    .await;

    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: None,
    });
    f.until_status(KeepWatching::Off).await;
    f.b.set_metrics(&MetricsTarget::node(NODE), "750m", "1Gi");
    switch_to(&f, "b").await;
    until_b_feed(&f, "a sample on the slot's feed", |f| {
        b_metrics_read(f) && !b_cpu_samples(f).is_empty()
    })
    .await;

    assert_eq!(b_cpu_samples(&f), [750_000_000], "nothing carried over");
}

#[test]
fn the_setting_is_typed_and_capped_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let entry = |at: usize| WatchedCluster::new(format!("c{at}"), "https://a.example".to_owned());
    for at in 0..MAX_WATCHED_CLUSTERS {
        settings::set_watched_cluster(dir.path(), &format!("c{at}"), Some(entry(at))).unwrap();
    }
    let refused = settings::set_watched_cluster(dir.path(), "extra", Some(entry(99)));
    assert!(refused.unwrap_err().to_string().contains("at most 32"));
    let kept = settings::set_watched_cluster(dir.path(), "c0", Some(entry(0))).unwrap();
    assert_eq!(kept.watched_clusters.len(), MAX_WATCHED_CLUSTERS);
    let removed = settings::set_watched_cluster(dir.path(), "c0", None).unwrap();
    assert_eq!(removed.watched_clusters.len(), MAX_WATCHED_CLUSTERS - 1);
}

/// A token that expires in 15 minutes, as `aws eks get-token` gives, after a second's work.
const FIFTEEN_MINUTES: &str = "sleep 1\n\
                               at=$(date -u -d '+15 minutes' +%Y-%m-%dT%H:%M:%SZ 2>/dev/null \
                               || date -u -v+15M +%Y-%m-%dT%H:%M:%SZ)\n\
                               printf '{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
                               \"kind\":\"ExecCredential\",\"status\":{\"token\":\"t\",\
                               \"expirationTimestamp\":\"%s\"}}' \"$at\"\n";

// covers UP-123: after a restart with saved consent and the files watched, as in the app, a kept
// cluster nobody opened is read at once. The watcher's first read of the files ends the plugin
// run it overlaps; that is no failed sign-in, so the run starts again as soon as the files are
// read, not a minute later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_consent_reads_the_cluster_at_once_after_a_restart_with_files_watched() {
    let f = fixture(FIFTEEN_MINUTES, Settings::default()).await;
    f.turn_on().await;
    f.until_read().await;
    let config = f.core.dir.path().join("config");
    saved_sign_in(&config).await;
    let Core { handle, dir: first } = f.core;
    drop(handle);
    settle().await;

    let next = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(next.path().join("config")).unwrap();
    std::fs::copy(
        config.join("settings.toml"),
        next.path().join("config").join("settings.toml"),
    )
    .unwrap();
    let saved = settings::load_settings(&config).unwrap();
    let paths = vec![f.earlier.clone(), f.file.clone()];
    let before = run_lines(&f.runs).len();
    let core = Core::start_watching_files_with(next, paths, saved, "a").await;
    let read = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if core.handle.telemetry("b").is_some_and(|t| {
                matches!(t.snapshot.availability, Availability::Checked)
                    && t.snapshot.inventory.nodes.is_some()
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    let status = core.handle.keep_watching().await["b"].status;
    assert!(
        read.is_ok(),
        "status {status:?}, runs {:?}",
        run_lines(&f.runs)
    );
    assert_eq!(status, KeepWatching::Watching);
    // The run the watcher's read ended, and the one after it: no more.
    let runs = run_lines(&f.runs).len() - before;
    assert!((1..=2).contains(&runs), "{runs} runs");
    assert!(f.b.writes().is_empty(), "{:?}", f.b.writes());
    drop((first, core));
}

// A kept cluster whose server can't be reached says so: its view carries the failure as safe
// text, when it is tried again, and it stays watched, waiting for no turn. Nothing is stopped and
// nothing reached the other cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_kept_cluster_says_why_and_when_it_tries_again() {
    let f = fixture(TOKEN, Settings::default()).await;
    // `b` signs in with a static token, on a port nothing listens on.
    let mut config: serde_json::Value = serde_json::from_str(&config(
        &f.a,
        &f.b,
        serde_json::json!({ "token": "secret-token" }),
    ))
    .unwrap();
    config["clusters"][1]["cluster"]["server"] = "https://127.0.0.1:1".into();
    std::fs::write(&f.file, config.to_string()).unwrap();
    f.core.handle.reload_kubeconfig().await.unwrap();
    f.keep().await;
    let asked = std::time::Instant::now();

    let view = tokio::time::timeout(WAIT, async {
        loop {
            let view = f.core.handle.keep_watching().await["b"].clone();
            if view.connect_failure.is_some() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the failure reaches the view");
    assert_eq!(view.status, KeepWatching::Watching);
    assert!(!view.waiting_turn);
    let why = view.connect_failure.unwrap();
    let why = why.as_str();
    assert!(!why.is_empty());
    assert!(!why.contains("secret-token"), "{why}");
    assert!(why.len() <= 300, "one short reason: {why}");
    let retry_at = view.retry_at.expect("a time it is tried again");
    let wait = retry_at.duration_since(asked);
    assert!(
        wait > Duration::from_secs(50) && wait <= Duration::from_secs(61),
        "{wait:?}"
    );
    assert!(f.core.handle.telemetry("b").is_none());
    assert!(run_lines(&f.runs).is_empty(), "a static token runs nothing");
    assert!(f.a.writes().is_empty());
}

// covers #1309: comparing a problem with a kept cluster reads it through its kept feed's
// connection alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_problem_comparison_reads_a_kept_cluster_without_connecting_it() {
    const OBJECT: &str = "/apis/apps/v1/namespaces/demo/deployments/web";
    let f = fixture(TOKEN, Settings::default()).await;
    f.turn_on().await;
    f.until_read().await;
    let events = f.core.handle.events();
    f.core.handle.send(Command::ReloadKubeconfig);
    let pin = tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                && let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == "b")
            {
                assert!(matches!(cluster.state, ConnectionState::Disconnected));
                break cluster.read_pin();
            }
        }
    })
    .await
    .expect("the cluster list");
    let runs = run_lines(&f.runs).len();
    let read = |kind: KindId, name: &str, through| {
        let target = CompareTarget {
            kind,
            namespace: Some("demo".to_owned()),
            name: name.to_owned(),
        };
        f.core
            .handle
            .fetch_compare_object("b", &pin, target, through)
    };
    let web = || KindId::new("apps", "deployments");

    let detail = read(web(), "web", ReadThrough::Kept).await.unwrap();
    assert_eq!(detail.object["kind"], "Deployment");
    let refused = read(web(), "web", ReadThrough::Slot).await.unwrap_err();
    assert!(refused.contains("not connected"), "{refused}");
    let refused = read(KindId::new("", "secrets"), "web", ReadThrough::Kept)
        .await
        .unwrap_err();
    assert!(refused.contains("not kept watching"), "{refused}");

    let state = f.core.handle.cluster_presence("b");
    assert!(
        matches!(
            state,
            Some((
                _,
                Presence::Watching {
                    source: FeedSource::Kept
                }
            ))
        ),
        "{state:?}"
    );

    // Once it is no longer kept, nothing is left to read it through.
    f.core.handle.send(Command::SetKeepWatching {
        cluster: "b".to_owned(),
        definition: None,
    });
    f.until_status(KeepWatching::Off).await;
    let refused = read(web(), "web", ReadThrough::Kept).await.unwrap_err();
    assert!(refused.contains("not kept watching"), "{refused}");

    settle().await;
    let requests = f.b.requests();
    assert_eq!(requests.iter().filter(|r| r.path == OBJECT).count(), 1);
    assert!(
        !requests
            .iter()
            .any(|r| r.path.contains("/namespaces/demo/secrets/"))
    );
    assert_eq!(run_lines(&f.runs).len(), runs, "no new sign-in");
}
