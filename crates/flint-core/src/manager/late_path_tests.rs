//! UP-05 while Flint's `PATH` is still being looked up (#1166): what runs a program waits for the
//! answer, runs the program found on it, and never one on the `PATH` Flint was started with.
//!
//! The `PATH` is the process's, and is answered once, so each test runs in a child process of its
//! own. A tool of the same name is on both `PATH`s; each notes which one ran.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::cluster::{self, ClusterError};
use crate::connection::policy::CredentialAccess;
use crate::env_path;
use crate::handle::{Command, ConnectionState, CoreConfig, CoreHandle, Event};
use crate::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use crate::settings::load_settings;

/// Set for the child process a test runs in, to the directory of its [`Tools`].
const CHILD: &str = "FLINT_TEST_LATE_PATH_CHILD";
/// How long something that must not happen is given to happen.
const QUIET: Duration = Duration::from_millis(400);
const LIMIT: Duration = Duration::from_secs(20);

/// Directories with a `flint-late-tool` each: `inherited`, on the `PATH` a child starts with,
/// and `shell`, on the one its login shell would report.
struct Tools(PathBuf);

impl Tools {
    fn make(dir: &Path) -> Tools {
        for name in ["inherited", "shell"] {
            let bin = dir.join(name);
            std::fs::create_dir(&bin).unwrap();
            let tool = bin.join("flint-late-tool");
            let script = format!(
                "#!/bin/sh\necho \"{name} $PATH\" >> '{}'\n\
                 printf '%s' '{{\"status\":{{\"token\":\"t\"}},\"token\":\"t\",\
                 \"expiry\":\"2020-01-01T00:00:00Z\"}}'\n",
                dir.join("runs").display()
            );
            std::fs::write(&tool, script).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::create_dir(dir.join("config")).unwrap();
        Tools(dir.to_owned())
    }

    /// The `PATH` with the tool of `name` on it.
    fn path(&self, name: &str) -> String {
        format!("{}:/usr/bin:/bin", self.0.join(name).display())
    }

    /// What ran so far: which tool, and the `PATH` it had.
    fn runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.0.join("runs"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Checks that something ran, and only the login shell's tool with the login shell's `PATH`.
    fn only_the_shells_ran(&self) {
        let runs = self.runs();
        assert!(!runs.is_empty(), "nothing ran");
        let expected = format!("shell {}", self.path("shell"));
        assert!(runs.iter().all(|run| *run == expected), "{runs:?}");
    }

    /// The server that outlives a child, for a test of several.
    fn kept_server(&self) -> String {
        std::fs::read_to_string(self.0.join("server")).unwrap()
    }

    fn config_dir(&self) -> PathBuf {
        self.0.join("config")
    }

    /// The login shell answers.
    fn answer(&self) {
        env_path::answer_for_tests(&self.path("shell"));
    }

    /// Writes a kubeconfig for `server`: `dev` signs in with the tool, `provider` with the tool
    /// as a `gcp` provider's command, and `plain` with a token.
    fn kubeconfig(&self, server: &str) -> PathBuf {
        let path = self.0.join("kubeconfig");
        let yaml = format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: {server}\n\
             users:\n- name: plugin\n  user:\n    exec:\n      apiVersion: \
             client.authentication.k8s.io/v1\n      command: flint-late-tool\n      \
             interactiveMode: Never\n- name: gcp\n  user:\n    auth-provider:\n      name: gcp\n      \
             config:\n        cmd-path: flint-late-tool\n        cmd-args: config\n        \
             token-key: '{{.token}}'\n        expiry-key: '{{.expiry}}'\n- name: token\n  user:\n    \
             token: t\ncontexts:\n- name: dev\n  context:\n    cluster: c\n    user: plugin\n\
             - name: provider\n  context:\n    cluster: c\n    user: gcp\n- name: plain\n  \
             context:\n    cluster: c\n    user: token\n"
        );
        std::fs::write(&path, yaml).unwrap();
        path
    }

    /// The core on a kubeconfig for `server`, with the settings saved so far.
    fn core(&self, server: &str) -> CoreHandle {
        self.core_watching(server, false)
    }

    /// [`Tools::core`], reading changed files again if `watch_files`.
    fn core_watching(&self, server: &str, watch_files: bool) -> CoreHandle {
        let config_dir = self.config_dir();
        CoreHandle::start(CoreConfig {
            settings: load_settings(&config_dir).unwrap(),
            config_dir,
            settings_error: None,
            kubeconfig_base: vec![self.kubeconfig(server)],
            home: None,
            watch_files,
            watch_timing: Default::default(),
        })
        .unwrap()
    }
}

/// The child's tools, or `None` in the parent.
fn child() -> Option<Tools> {
    std::env::var_os(CHILD).map(|dir| Tools(dir.into()))
}

/// Runs `test` of this module in a child process started with the `PATH` `inherited` names.
fn in_child(test: &str, tools: &Tools, inherited: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            format!("manager::late_path_tests::{test}").as_str(),
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, &tools.0)
        .env("PATH", tools.path(inherited))
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its child process");
}

/// An API server that answers every request with a version.
pub(super) async fn api() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let body = r#"{"major":"1","minor":"34","gitVersion":"v1.34.0","gitCommit":"","gitTreeState":"","buildDate":"","goVersion":"","compiler":"","platform":"linux/arm64"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\
                     content-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    url
}

/// Waits for an event `wanted` gives something for.
async fn event<T>(core: &CoreHandle, what: &str, wanted: impl Fn(&Event) -> Option<T>) -> T {
    event_on(&core.events(), what, wanted).await
}

/// [`event`], on `events`.
async fn event_on<T>(
    events: &crate::events::Events,
    what: &str,
    wanted: impl Fn(&Event) -> Option<T>,
) -> T {
    tokio::time::timeout(LIMIT, async {
        loop {
            let event = events.recv().await.expect("the core runs");
            if let Some(found) = wanted(&event) {
                return found;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn state(core: &CoreHandle, id: &str, what: &str, wanted: fn(&ConnectionState) -> bool) {
    event(core, what, |event| {
        matches!(event, Event::ConnectionChanged { cluster, state }
            if cluster == id && wanted(state))
        .then_some(())
    })
    .await;
}

async fn clusters_listed(core: &CoreHandle) {
    event(core, "the clusters", |event| {
        matches!(event, Event::ClustersChanged(_)).then_some(())
    })
    .await;
}

/// `dev`'s toggles, once `wanted` accepts them.
async fn view(core: &CoreHandle, wanted: impl Fn(&KeepWatchView) -> bool) -> KeepWatchView {
    let mut last = None;
    let found = tokio::time::timeout(LIMIT, async {
        loop {
            last = core.keep_watching().await.remove("dev");
            if let Some(view) = last.take_if(|view| wanted(view)) {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("dev's toggles stay {last:?}"))
}

/// Keeps `dev` watched and turns its background sign-in on, as the two toggles do.
async fn allow(core: &CoreHandle) {
    let shown = view(core, |_| true).await;
    core.send(Command::SetKeepWatching {
        cluster: "dev".to_owned(),
        definition: shown.definition,
    });
    let shown = view(core, |view| view.saved).await;
    let offer = core
        .offer_keep_watching("dev", shown.shown_sign_in.unwrap())
        .await
        .unwrap();
    core.send(Command::ApproveKeepWatching(offer.approve()));
    view(core, |view| view.sign_in == BackgroundSignIn::On).await;
}

// covers UP-05: the clusters are listed and one whose sign-in runs nothing connects while the
// login shell is asked; one with a plugin says it connects, and runs the shell's once it answers.
#[test]
fn a_selected_cluster_runs_the_plugin_on_the_shells_path() {
    let dir = tempfile::tempdir().unwrap();
    in_child("selected_child", &Tools::make(dir.path()), "inherited");
}

#[tokio::test(flavor = "multi_thread")]
async fn selected_child() {
    let Some(tools) = child() else { return };
    env_path::expect_for_tests();
    let core = tools.core(&api().await);
    clusters_listed(&core).await;
    let connected = |state: &ConnectionState| matches!(state, ConnectionState::Connected(_));
    core.send(Command::Activate("plain".to_owned()));
    state(&core, "plain", "a connection that runs nothing", connected).await;

    core.send(Command::Activate("dev".to_owned()));
    state(&core, "dev", "connecting", |state| {
        matches!(state, ConnectionState::Connecting)
    })
    .await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(tools.runs(), [""; 0], "it waits for the PATH");

    tools.answer();
    state(&core, "dev", "the connection", connected).await;
    tools.only_the_shells_ran();
}

// covers UP-05: a wait for the login shell takes nothing from the time a connection has.
#[test]
fn waiting_for_the_path_is_no_part_of_the_connect_timeout() {
    let dir = tempfile::tempdir().unwrap();
    in_child("timeout_child", &Tools::make(dir.path()), "inherited");
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_child() {
    let Some(tools) = child() else { return };
    env_path::expect_for_tests();
    let path = tools.kubeconfig(&api().await);
    let kubeconfig = kube::config::Kubeconfig::read_from(path).unwrap();
    let access = CredentialAccess::always();
    let timeout = Duration::from_secs(5);
    let connecting =
        cluster::connect_gated_and_check_with_policy(&kubeconfig, "dev", timeout, &access);
    let answering = async {
        tokio::time::sleep(timeout + Duration::from_secs(1)).await;
        assert_eq!(tools.runs(), [""; 0]);
        tools.answer();
    };
    let (connected, ()) = tokio::join!(connecting, answering);
    if let Err(error) = connected {
        panic!("{error}");
    }
    tools.only_the_shells_ran();
}

// covers UP-05: an auth provider's command, which kube starts itself, at each refresh too.
#[test]
fn an_auth_provider_runs_its_command_on_the_shells_path() {
    let dir = tempfile::tempdir().unwrap();
    in_child("provider_child", &Tools::make(dir.path()), "inherited");
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_child() {
    let Some(tools) = child() else { return };
    env_path::expect_for_tests();
    let path = tools.kubeconfig(&api().await);
    let kubeconfig = kube::config::Kubeconfig::read_from(path).unwrap();
    let access = CredentialAccess::always();
    let connecting =
        cluster::connect_gated_and_check_with_policy(&kubeconfig, "provider", LIMIT, &access);
    let answering = async {
        tokio::time::sleep(QUIET).await;
        assert_eq!(tools.runs(), [""; 0], "it waits for the PATH");
        tools.answer();
    };
    let (connected, ()) = tokio::join!(connecting, answering);
    let (connection, _) = connected.unwrap_or_else(|error| panic!("{error}"));
    tools.only_the_shells_ran();
    // The token it printed is old, so the next request runs the command again.
    let ran = tools.runs().len();
    cluster::server_version(&connection.clients.read)
        .await
        .unwrap();
    assert!(tools.runs().len() > ran);
    tools.only_the_shells_ran();
}

// covers UP-05: the shell's PATH has no such program, so nothing runs and the error says where
// the PATH came from, although the inherited PATH has one.
#[test]
fn a_program_only_on_the_inherited_path_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    in_child("missing_child", &Tools::make(dir.path()), "inherited");
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_child() {
    let Some(tools) = child() else { return };
    env_path::expect_for_tests();
    let path = tools.kubeconfig(&api().await);
    let kubeconfig = kube::config::Kubeconfig::read_from(path).unwrap();
    env_path::answer_for_tests("/usr/bin:/bin");
    let failed = cluster::connect_and_check(&kubeconfig, "dev", LIMIT).await;
    let Err(error @ ClusterError::ExecPluginNotFound { .. }) = failed else {
        panic!("the program must be missing");
    };
    assert!(
        error.to_string().contains("PATH from login shell"),
        "{error}"
    );
    assert_eq!(tools.runs(), [""; 0]);
}

// covers UP-05: turning the background sign-in on before the PATH is known binds the shell's
// program, the one that then runs.
#[test]
fn consent_given_early_is_bound_to_the_program_on_the_shells_path() {
    let dir = tempfile::tempdir().unwrap();
    in_child("consent_child", &Tools::make(dir.path()), "inherited");
}

#[tokio::test(flavor = "multi_thread")]
async fn consent_child() {
    let Some(tools) = child() else { return };
    env_path::expect_for_tests();
    let core = tools.core(&api().await);
    let allowing = allow(&core);
    let answering = async {
        tokio::time::sleep(QUIET).await;
        let saved = load_settings(&tools.config_dir()).unwrap();
        let entry = saved.watched_cluster("dev").expect("kept watching");
        assert_eq!(entry.sign_in, None, "no consent before the PATH is known");
        assert_eq!(tools.runs(), [""; 0]);
        tools.answer();
    };
    tokio::join!(allowing, answering);
    view(&core, |view| view.feed_up).await;
    tools.only_the_shells_ran();
    tokio::time::timeout(LIMIT, async {
        loop {
            let saved = load_settings(&tools.config_dir()).unwrap();
            if let Some(sign_in) = &saved.watched_cluster("dev").unwrap().sign_in {
                break assert!(sign_in.program.contains("/shell/"), "{}", sign_in.program);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the consent is saved");
}

// covers UP-05: a background sign-in allowed in an earlier run is kept and used once the PATH is
// known, and until then nothing says the cluster needs a sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_consent_is_read_back_once_the_path_is_known() {
    let dir = tempfile::tempdir().unwrap();
    let tools = Tools::make(dir.path());
    // Both runs use this server: the consent binds its address.
    std::fs::write(dir.path().join("server"), api().await).unwrap();
    in_child("earlier_run_child", &tools, "shell");
    tools.only_the_shells_ran();
    std::fs::remove_file(dir.path().join("runs")).unwrap();
    in_child("restored_child", &tools, "inherited");
}

/// The earlier run: no lookup, and the `PATH` it was started with has the shell's tool.
#[tokio::test(flavor = "multi_thread")]
async fn earlier_run_child() {
    let Some(tools) = child() else { return };
    let core = tools.core(&tools.kept_server());
    allow(&core).await;
    view(&core, |view| view.feed_up).await;
    tokio::time::timeout(LIMIT, async {
        while load_settings(&tools.config_dir())
            .unwrap()
            .watched_cluster("dev")
            .is_none_or(|entry| entry.sign_in.is_none())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the consent is saved");
    core.stop_keep_watching().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_child() {
    let Some(tools) = child() else { return };
    let saved = |tools: &Tools| {
        load_settings(&tools.config_dir())
            .unwrap()
            .watched_cluster("dev")
            .and_then(|entry| entry.sign_in.clone())
    };
    let before = saved(&tools);
    assert!(before.is_some());
    env_path::expect_for_tests();
    let core = tools.core(&tools.kept_server());
    clusters_listed(&core).await;

    let events = core.events();
    let early = tokio::time::timeout(QUIET, async {
        loop {
            if let Ok(Event::KeepWatchingChanged(views)) = events.recv().await {
                return views["dev"].status;
            }
        }
    })
    .await;
    assert_eq!(early.ok(), None, "nothing is said before the PATH is known");
    assert_eq!(tools.runs(), [""; 0]);
    assert_eq!(saved(&tools), before);

    tools.answer();
    // Up by itself: the plugin ran under the saved consent.
    let view = view(&core, |view| view.feed_up).await;
    assert_eq!(view.status, KeepWatching::Watching);
    assert_eq!(view.sign_in, BackgroundSignIn::On);
    tools.only_the_shells_ran();
    assert_eq!(saved(&tools), before);
}

// #1166: a saved background sign-in that comes with a settings change while the PATH is looked up
// is read back once the PATH is known, though nothing else happens to wake the core then.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_consent_that_comes_while_the_path_is_looked_up_is_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let tools = Tools::make(dir.path());
    std::fs::write(dir.path().join("server"), api().await).unwrap();
    in_child("earlier_run_child", &tools, "shell");
    std::fs::remove_file(dir.path().join("runs")).unwrap();
    let settings = tools.config_dir().join("settings.toml");
    std::fs::rename(&settings, dir.path().join("saved.toml")).unwrap();
    in_child("settings_while_pending_child", &tools, "inherited");
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_while_pending_child() {
    let Some(tools) = child() else { return };
    env_path::expect_for_tests();
    let core = tools.core_watching(&tools.kept_server(), true);
    // Only events from here on: a request would wake the core by itself.
    let events = core.events();
    clusters_listed(&core).await;
    std::fs::rename(
        tools.0.join("saved.toml"),
        tools.config_dir().join("settings.toml"),
    )
    .unwrap();
    let kept = event_on(&events, "the saved entry", |event| {
        dev_view(event).filter(|view| view.saved)
    })
    .await;
    assert_ne!(
        kept.status,
        KeepWatching::Watching,
        "not before the PATH is known"
    );
    assert_eq!(tools.runs(), [""; 0]);
    // Until the core has nothing left to do: the file watcher can follow a change with more.
    loop {
        match tokio::time::timeout(Duration::from_millis(1500), events.recv()).await {
            Ok(Ok(Event::KeepWatchingChanged(views))) => {
                let view = views.get("dev");
                assert!(view.is_none_or(|view| !view.feed_up), "{view:?}");
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) => panic!("the core stopped"),
            Err(_) => break,
        }
    }
    let ran = tools.runs();
    assert!(ran.is_empty(), "ran before the PATH is known: {ran:?}");

    tools.answer();
    event_on(&events, "the feed up under the saved consent", |event| {
        dev_view(event).filter(|view| view.feed_up)
    })
    .await;
    tools.only_the_shells_ran();
}

/// `dev`'s toggles, if `event` gives them.
fn dev_view(event: &Event) -> Option<KeepWatchView> {
    match event {
        Event::KeepWatchingChanged(views) => views.get("dev").cloned(),
        _ => None,
    }
}
