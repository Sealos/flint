//! Tests of putting a new proxy setting in use. A test that replaces the setting runs in a child
//! process of its own, since the setting in use is the process's.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{Pending, ProxyChange};
use crate::auth_plugin::tests::FakePlugin;
use crate::cluster::{GatedConnection, connect_gated_with_policy};
use crate::cluster::{SafeErrorText, ServerVersion};
use crate::connection::member::{Member, ServerIdentity};
use crate::connection::policy::CredentialAccess;
use crate::connection::proxy;
use crate::credential::{CredentialSource, WriteCredential};
use crate::fleet_connect::FleetConnectTarget;
use crate::handle::{ConnectionState, CoreConfig, ForwardReconnect, ProxyReconnectReport};
use crate::manager::ClusterManager;
use crate::manager::Internal;
use crate::manager::keep_watching::tests::{land, land_kept};
use crate::port_forward::{DialError, ForwardGrant, ForwardState};
use crate::protection::SessionUnlocks;
use crate::recheck::Pinned;
use crate::settings::{ProxySetting, Settings};
use crate::watch::HubRegistry;

/// Set for the child process a test runs in.
const CHILD: &str = "FLINT_TEST_PROXY_CHANGE_CHILD";

/// Runs `test` of this module in a child process with no proxy in its environment.
fn in_child(test: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            format!("manager::proxy_change::tests::{test}").as_str(),
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its child process");
}

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// `dev` takes the proxy setting; `own` has a `proxy-url` of its own, which always wins.
const KUBECONFIG: &str = "apiVersion: v1\nkind: Config\nclusters:\n- name: d\n  cluster:\n    \
     server: https://dev\n- name: o\n  cluster:\n    server: https://own\n    proxy-url: \
     http://own.example:3128\nusers:\n- name: u\n  user: {}\ncontexts:\n- name: dev\n  \
     context:\n    cluster: d\n    user: u\n- name: own\n  context:\n    cluster: o\n    user: u\n";

/// A manager that has read [`KUBECONFIG`], with its settings in `dir`. Nothing connects.
async fn manager_in(dir: &Path) -> ClusterManager {
    manager_on(dir, KUBECONFIG).await
}

/// [`manager_in`] on the kubeconfig `yaml`, which defines `dev` and `own`.
async fn manager_on(dir: &Path, yaml: &str) -> ClusterManager {
    let path = dir.join("kubeconfig");
    std::fs::write(&path, yaml).unwrap();
    let (events, _rx) = crate::events::channel();
    let config = CoreConfig {
        config_dir: dir.to_path_buf(),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: vec![path],
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    };
    let mut manager = ClusterManager::new(
        config,
        events,
        HubRegistry::default(),
        SessionUnlocks::default(),
    );
    manager.reload_kubeconfig().await;
    for id in ["dev", "own"] {
        manager.cluster_mut(id).expect("loaded").state =
            ConnectionState::Failed(SafeErrorText::fixed("offline"));
    }
    manager
}

fn setting(url: &str) -> ProxySetting {
    ProxySetting {
        url: Some(url.to_owned()),
        no_proxy: Vec::new(),
    }
}

fn settings_file(dir: &Path) -> PathBuf {
    dir.join("settings.toml")
}

// covers UP-125: a proxy Flint could not use is refused before anything is saved or changes,
// and the refusal holds none of its credentials.
#[tokio::test]
async fn a_setting_that_does_not_check_out_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    let generation = proxy::generation();
    let before = manager.cluster("dev").unwrap().generation;

    for refused in [
        setting("ftp://user:hunter2@proxy.example:21"),
        setting("http://user:hunter2@[::1]junk:3128"),
        ProxySetting {
            url: None,
            no_proxy: vec!["a.example, b.example".into()],
        },
        // A URL pasted where a no-proxy entry goes is refused without being quoted.
        ProxySetting {
            url: None,
            no_proxy: vec!["localhost, http://user:hunter2@proxy.example:3128".into()],
        },
    ] {
        let error = manager
            .apply_proxy(refused, ProxySetting::default())
            .await
            .unwrap_err();
        assert!(!error.contains("hunter2"), "{error}");
    }
    assert!(!settings_file(dir.path()).exists(), "nothing was saved");
    assert_eq!(proxy::generation(), generation);
    assert_eq!(manager.cluster("dev").unwrap().generation, before);
}

#[test]
fn a_supported_setting_checks_out() {
    for url in [
        "http://proxy.example:3128",
        "http://user:pa%40ss@proxy.example:3128",
        "socks5://proxy.example",
        "SOCKS5H://proxy.example:1080",
    ] {
        assert_eq!(setting(url).check(), Ok(()), "{url}");
    }
    let unsupported = setting("https://user:hunter2@proxy.example:443")
        .check()
        .unwrap_err();
    assert!(unsupported.contains("https"), "{unsupported}");
    assert!(!unsupported.contains("hunter2"), "{unsupported}");
    let exempt = ProxySetting {
        url: None,
        no_proxy: vec![".example.com".into(), " 10.0.0.0/8 ".into(), "*".into()],
    };
    assert_eq!(exempt.check(), Ok(()));
}

#[test]
fn saving_a_setting_replaces_its_keys_and_keeps_the_file_to_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        settings_file(dir.path()),
        "appearance = \"dark\"\n[proxy]\nurl = \"http://old.example:3128\"\nlater = 1\n",
    )
    .unwrap();
    let saved = crate::settings::set_proxy(
        dir.path(),
        &ProxySetting {
            url: Some(" socks5h://new.example:1080 ".into()),
            no_proxy: vec!["internal.example".into(), " ".into()],
        },
        // Reviewed over the saved one, as written by hand: the same once trimmed.
        &setting(" http://old.example:3128"),
    )
    .unwrap();
    assert_eq!(
        saved.proxy.url.as_deref(),
        Some("socks5h://new.example:1080")
    );
    assert_eq!(saved.proxy.no_proxy, ["internal.example"]);
    assert_eq!(saved.appearance, crate::settings::Appearance::Dark);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(settings_file(dir.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "{mode:o}: it can hold the proxy's password"
        );
    }

    let cleared = crate::settings::set_proxy(
        dir.path(),
        &ProxySetting::default(),
        &ProxySetting {
            url: Some("socks5h://new.example:1080".into()),
            no_proxy: vec!["internal.example".into()],
        },
    )
    .unwrap();
    assert!(cleared.proxy.is_empty());
    let text = std::fs::read_to_string(settings_file(dir.path())).unwrap();
    assert!(
        !text.contains("url") && !text.contains("no_proxy"),
        "{text}"
    );
    assert!(
        text.contains("later = 1"),
        "a key of a later version survives: {text}"
    );

    std::fs::write(
        settings_file(dir.path()),
        "[proxy]\nurl = \"http://a.example:1\"\n",
    )
    .unwrap();
    crate::settings::set_proxy(
        dir.path(),
        &ProxySetting::default(),
        &setting("http://a.example:1"),
    )
    .unwrap();
    let text = std::fs::read_to_string(settings_file(dir.path())).unwrap();
    assert!(!text.contains("proxy"), "an empty table goes: {text}");
}

// covers UP-125: a proxy reviewed over a saved one the file no longer holds is not written.
#[test]
fn saving_a_setting_reviewed_over_another_saved_one_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let text = "[proxy]\nurl = \"http://newer.example:3128\"\n";
    std::fs::write(settings_file(dir.path()), text).unwrap();
    for reviewed_over in [ProxySetting::default(), setting("http://old.example:3128")] {
        let refused = crate::settings::set_proxy(
            dir.path(),
            &setting("http://mine.example:3128"),
            &reviewed_over,
        );
        assert!(
            matches!(
                refused,
                Err(crate::settings::SettingsError::ProxyChangedSinceReview)
            ),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_to_string(settings_file(dir.path())).unwrap(),
            text
        );
    }
}

// covers UP-125: Apply over a saved proxy changed on disk since it was reviewed (and not yet
// reported) writes nothing and reconnects nothing, and reports what the file holds.
#[tokio::test]
async fn applying_over_a_proxy_changed_on_disk_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    let generation = proxy::generation();
    let before = manager.cluster("dev").unwrap().generation;
    let text = "[proxy]\nurl = \"http://user:hunter2@newer.example:3128\"\n";
    std::fs::write(settings_file(dir.path()), text).unwrap();

    let error = manager
        .apply_proxy(setting("http://mine.example:3128"), ProxySetting::default())
        .await
        .unwrap_err();

    assert!(
        error.contains(crate::settings::PROXY_CHANGED_SINCE_REVIEW),
        "{error}"
    );
    assert!(!error.contains("hunter2"), "{error}");
    assert_eq!(
        std::fs::read_to_string(settings_file(dir.path())).unwrap(),
        text
    );
    assert_eq!(proxy::generation(), generation);
    assert_eq!(manager.cluster("dev").unwrap().generation, before);
    assert!(!manager.held("dev"));
    assert_eq!(
        manager.settings.proxy.url.as_deref(),
        Some("http://user:hunter2@newer.example:3128"),
        "the file was read again"
    );
}

// covers UP-125: a connection attempt started before a change goes on under the setting its
// load had, from its first request to its credential plugin.
#[test]
fn an_attempt_keeps_the_setting_it_started_under() {
    in_child("child_an_attempt_keeps_the_setting_it_started_under");
}

#[tokio::test]
async fn child_an_attempt_keeps_the_setting_it_started_under() {
    if !is_child() {
        return;
    }
    proxy::use_setting(&setting("http://old.example:3128"));
    proxy::replace_setting(&setting("http://new.example:3128")).unwrap();
    let chosen = |environment: proxy::ProxyEnvironment| environment.https_proxy;

    assert_eq!(
        chosen(proxy::ProxyEnvironment::current()).as_deref(),
        Some("http://new.example:3128")
    );
    let (generation, old) = proxy::pinned_to(0, async {
        proxy::ProxyEnvironment::current_with_generation()
    })
    .await;
    assert_eq!(generation, 0);
    assert_eq!(chosen(old).as_deref(), Some("http://old.example:3128"));
    let variables = proxy::pinned_to(0, async { proxy::plugin_setting_variables(None) }).await;
    assert!(
        variables
            .iter()
            .any(|(_, value)| value.as_deref() == Some("http://old.example:3128")),
        "the plugin is told the old proxy too"
    );
    // A generation this process never had takes no route through the setting.
    let unknown = proxy::pinned_to(7, async { proxy::ProxyEnvironment::current() }).await;
    let unknown = chosen(unknown).unwrap();
    assert!(proxy::ProxyTarget::parse(&unknown).is_err());
}

// covers UP-125: a proxy change saves the setting, rebuilds every slot on it, and leaves none
// held once a load under it is in. Only a context the setting reaches another way loses what
// was pinned to its old route.
#[test]
fn every_slot_is_rebuilt_on_the_new_setting() {
    in_child("child_every_slot_is_rebuilt_on_the_new_setting");
}

#[tokio::test]
async fn child_every_slot_is_rebuilt_on_the_new_setting() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    let generations: Vec<u64> = ["dev", "own"]
        .map(|id| manager.cluster(id).unwrap().generation)
        .to_vec();
    let dev_pin = manager.session_pin("dev");
    let own_pin = manager.session_pin("own");
    assert_eq!(dev_pin.proxy(), None, "dev starts direct");

    let applied = manager
        .apply_proxy(
            setting("http://user:hunter2@proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap();

    assert!(applied.loaded);
    assert_eq!(applied.rerouted, ["dev"]);
    assert_eq!(applied.forwards, 0);
    assert!(!format!("{applied:?}").contains("hunter2"));
    assert_eq!(proxy::generation(), 1);
    for (id, before) in ["dev", "own"].into_iter().zip(generations) {
        let slot = manager.cluster(id).unwrap();
        assert_ne!(slot.generation, before, "{id} has a new slot");
        assert_eq!(
            slot.proxy_generation, 1,
            "{id} was loaded under the new setting"
        );
        assert!(
            slot.client.is_none(),
            "{id} kept no client of the old setting"
        );
        assert!(!manager.held(id), "{id} is not held once loaded");
    }
    let route = manager.cluster("dev").unwrap().info.proxy_url.clone();
    let route = route.expect("dev goes through the setting now");
    assert!(route.starts_with("http://proxy.example:3128#"), "{route}");
    assert!(
        !route.contains("hunter2") && !route.contains("user"),
        "{route}"
    );

    // A log stream on dev was pinned to its old route: it ends, saying why. One on own, whose
    // route did not move, goes on with the new slot's client.
    let ended = manager.contexts.check(Pinned::Logs, "dev", &dev_pin);
    assert!(
        ended
            .as_deref()
            .is_some_and(|why| why.contains("another proxy")),
        "{ended:?}"
    );
    assert_eq!(manager.contexts.check(Pinned::Logs, "own", &own_pin), None);

    let saved = std::fs::read_to_string(settings_file(dir.path())).unwrap();
    assert!(saved.contains("proxy.example:3128"), "{saved}");
    assert_eq!(
        manager.settings.proxy.shown_url().as_deref(),
        Some("http://proxy.example:3128")
    );
}

// covers UP-125: a slot loaded under the old setting starts nothing until a load under the new
// one replaces it, so no connection takes a route its slot does not show.
#[test]
fn a_slot_of_the_old_setting_is_held_until_a_load_replaces_it() {
    in_child("child_a_slot_of_the_old_setting_is_held_until_a_load_replaces_it");
}

#[tokio::test]
async fn child_a_slot_of_the_old_setting_is_held_until_a_load_replaces_it() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    let pin = manager.session_pin("own");
    assert!(!manager.held("own"));

    proxy::replace_setting(&setting("http://proxy.example:3128")).unwrap();
    for id in ["dev", "own"] {
        assert!(manager.held(id), "{id} is held");
        assert!(manager.paused(id), "{id} starts nothing");
        assert!(manager.unsettled(id), "{id} takes no write");
    }
    assert!(manager.log_client("own", &pin).is_err(), "no log client");

    manager.reload_kubeconfig().await;
    for id in ["dev", "own"] {
        assert!(!manager.held(id), "{id} is loaded under the setting in use");
    }
}

// covers UP-125: a port-forward whose cluster does not come back on the new setting ends,
// saying why, and the report lists it.
#[test]
fn a_forward_whose_cluster_is_not_back_ends_saying_why() {
    in_child("child_a_forward_whose_cluster_is_not_back_ends_saying_why");
}

#[tokio::test]
async fn child_a_forward_whose_cluster_is_not_back_ends_saying_why() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    // Neither was connected, so nothing connects them again.
    for id in ["dev", "own"] {
        manager.cluster_mut(id).unwrap().state = ConnectionState::Disconnected;
    }
    let dev = manager.forward_for_tests("dev");
    let own = manager.forward_for_tests("own");

    let applied = manager
        .apply_proxy(
            setting("socks5h://proxy.example:1080"),
            ProxySetting::default(),
        )
        .await
        .unwrap();
    assert_eq!(applied.forwards, 2);
    manager.sync_forwards();
    manager.sync_proxy_report();

    for ended in [dev, own] {
        let state = ended.borrow().clone();
        let Some(ForwardState::Failed(failure)) = state else {
            panic!("the forward did not end: {state:?}");
        };
        assert!(
            failure
                .message
                .contains("did not reconnect on the new proxy setting"),
            "{}",
            failure.message
        );
    }
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards.len(), 2, "{report:?}");
    assert!(
        report.forwards.iter().all(|f| f
            .ended
            .as_deref()
            .is_some_and(|why| why.contains("not connected"))),
        "{report:?}"
    );
}

/// Gives `id`'s slot a connection with a credential of its own, as a connection attempt does.
fn connect(manager: &mut ClusterManager, id: &str) {
    let slot = manager.cluster_mut(id).expect("loaded");
    slot.state = ConnectionState::Connected(version());
    slot.write_credential = Some(WriteCredential::new(
        Vec::new(),
        CredentialSource::Definition,
        None,
        None,
    ));
}

/// A manager with `own` selected, connected and unlocked, and a forward on it at port 8080.
async fn forwarding_on_own(dir: &Path) -> (ClusterManager, ForwardGrant) {
    let mut manager = manager_in(dir).await;
    manager.active = Some("own".to_owned());
    manager.sync_forwards();
    connect(&mut manager, "own");
    let route = manager.cluster("own").unwrap().info.grant_server().unwrap();
    manager.unlocks.unlock("own", &route);
    let grant = manager.bound_forward_for_tests("own", 8080);
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "the forward runs");
    assert!(manager.check_forward(grant.id).is_ok());
    (manager, grant)
}

// covers UP-125: a port-forward waits on its port through a proxy change and goes on with the
// new connection once its cluster is back, the same definition on the same server.
#[test]
fn a_forward_reconnects_on_its_port_once_its_cluster_is_back() {
    in_child("child_a_forward_reconnects_on_its_port_once_its_cluster_is_back");
}

#[tokio::test]
async fn child_a_forward_reconnects_on_its_port_once_its_cluster_is_back() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = forwarding_on_own(dir.path()).await;

    let applied = manager
        .apply_proxy(
            setting("http://proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap();
    assert_eq!(applied.forwards, 1);
    assert!(grant.binding.borrow().rebinding, "it waits");
    assert!(matches!(
        manager.check_forward(grant.id),
        Err(DialError::Dropped(_))
    ));

    // Not back yet: it waits on.
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none());
    assert!(grant.binding.borrow().rebinding);

    connect(&mut manager, "own");
    manager.sync_forwards();
    manager.sync_proxy_report();

    let binding = grant.binding.borrow().clone();
    assert!(!binding.rebinding, "bound again");
    let connection = manager
        .cluster("own")
        .unwrap()
        .write_credential
        .as_ref()
        .unwrap()
        .id();
    assert!(binding.connection.is(&connection), "to the new connection");
    assert!(grant.ended.borrow().is_none());
    assert!(manager.check_forward(grant.id).is_ok());
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.reconnected, ["own"]);
    assert_eq!(
        report.forwards,
        [ForwardReconnect {
            cluster: "own".into(),
            target: "pod/web port 80 in demo".into(),
            local_port: Some(8080),
            ended: None,
        }]
    );
}

// covers UP-125: a forward is bound again only to the definition it started on: one changed
// while its cluster reconnected ends, saying why.
#[test]
fn a_forward_whose_definition_changed_ends_saying_why() {
    in_child("child_a_forward_whose_definition_changed_ends_saying_why");
}

#[tokio::test]
async fn child_a_forward_whose_definition_changed_ends_saying_why() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = forwarding_on_own(dir.path()).await;

    let applied = manager
        .apply_proxy(
            setting("http://proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap();
    // Another user for both contexts, on the same servers.
    let edited = KUBECONFIG.replace("user: {}", "user: {token: other}");
    std::fs::write(dir.path().join("kubeconfig"), edited).unwrap();
    manager.reload_kubeconfig().await;
    connect(&mut manager, "own");
    manager.sync_forwards();
    manager.sync_proxy_report();

    let state = grant.ended.borrow().clone();
    let Some(ForwardState::Failed(failure)) = state else {
        panic!("the forward did not end: {state:?}");
    };
    assert!(
        failure.message.contains("connection changed"),
        "{}",
        failure.message
    );
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards.len(), 1, "{report:?}");
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&failure.message));
}

// covers UP-125: a forward still waiting when the report is due ends, saying why.
#[test]
fn a_forward_still_waiting_when_the_report_is_due_ends() {
    in_child("child_a_forward_still_waiting_when_the_report_is_due_ends");
}

#[tokio::test]
async fn child_a_forward_still_waiting_when_the_report_is_due_ends() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = forwarding_on_own(dir.path()).await;

    let applied = manager
        .apply_proxy(
            setting("http://proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap();
    manager.sync_forwards();
    manager.proxy_report_due(manager.proxy_change.seq);

    let state = grant.ended.borrow().clone();
    let Some(ForwardState::Failed(failure)) = state else {
        panic!("the forward did not end: {state:?}");
    };
    assert!(failure.message.contains("in time"), "{}", failure.message);
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards.len(), 1, "{report:?}");
    assert!(report.forwards[0].ended.is_some(), "{report:?}");
}

// covers UP-125: a proxy change refused at startup's unreadable settings.toml changes nothing.
#[test]
fn an_unreadable_start_keeps_the_setting_until_a_restart() {
    in_child("child_an_unreadable_start_keeps_the_setting_until_a_restart");
}

#[tokio::test]
async fn child_an_unreadable_start_keeps_the_setting_until_a_restart() {
    if !is_child() {
        return;
    }
    proxy::use_unreadable_setting();
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;

    let error = manager
        .apply_proxy(
            setting("http://proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap_err();

    assert!(error.contains("restart"), "{error}");
    assert!(!settings_file(dir.path()).exists());
    assert!(proxy::setting_unreadable_at_startup());
    assert_eq!(proxy::generation(), 0);

    // A file still broken is that, and a fixed one only waits for the restart. Neither is trusted.
    let fixed = Settings {
        protect_local_clusters: false,
        ..Settings::default()
    };
    for (read, waits) in [(Err("bad".to_owned()), false), (Ok(fixed), true)] {
        manager.apply_settings(read).await;
        assert!(manager.settings_error.is_some());
        assert_eq!(manager.settings_restart_needed, waits);
        assert!(manager.settings.protect_local_clusters);
    }
}

fn version() -> ServerVersion {
    ServerVersion {
        git_version: "v1.30.0".into(),
        platform: "linux/arm64".into(),
    }
}

fn waiting_on(
    manager: &mut ClusterManager,
    ids: &[&str],
) -> tokio::sync::oneshot::Receiver<ProxyReconnectReport> {
    let (settled, rx) = tokio::sync::oneshot::channel();
    manager.proxy_change = ProxyChange {
        seq: 1,
        pending: Some(Pending {
            seq: 1,
            generation: proxy::generation(),
            routes: Default::default(),
            waiting: ids
                .iter()
                .map(|id| (*id).to_owned())
                .collect::<BTreeSet<_>>(),
            report: ProxyReconnectReport::default(),
            settled,
        }),
    };
    rx
}

// covers UP-125: the report names each cluster that came back and each that failed, with why,
// once none is still connecting.
#[tokio::test]
async fn the_report_waits_for_each_reconnection() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    manager.cluster_mut("dev").unwrap().state = ConnectionState::Connecting;
    let mut settled = waiting_on(&mut manager, &["dev", "own"]);

    manager.sync_proxy_report();
    assert!(settled.try_recv().is_err(), "dev is still connecting");

    manager.cluster_mut("dev").unwrap().state = ConnectionState::Connected(version());
    manager.sync_proxy_report();
    let report = settled.try_recv().expect("reported");
    assert_eq!(report.reconnected, ["dev"]);
    assert_eq!(report.failed, [("own".to_owned(), "offline".to_owned())]);
}

#[tokio::test]
async fn a_report_that_runs_out_of_time_counts_the_rest_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    manager.cluster_mut("dev").unwrap().state = ConnectionState::Connecting;
    let mut settled = waiting_on(&mut manager, &["dev"]);

    manager.proxy_report_due(0);
    assert!(
        settled.try_recv().is_err(),
        "an earlier change's timer does nothing"
    );
    manager.proxy_report_due(1);
    let report = settled.try_recv().expect("reported");
    assert!(report.reconnected.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].1.contains("in time"), "{report:?}");
}

// covers UP-125: helm takes the route Flint shows, so a URL saved with spaces around it is used
// trimmed, as it is saved.
#[test]
fn a_setting_is_used_as_it_is_saved() {
    let padded = setting("  http://proxy.example:3128 \n");
    let used = proxy::ProxyEnvironment::default().under(Some(&padded));
    assert_eq!(
        used.https_proxy.as_deref(),
        Some("http://proxy.example:3128")
    );
    let normalized = ProxySetting {
        url: Some(" ".into()),
        no_proxy: vec![" .example.com ".into(), "  ".into()],
    }
    .normalized();
    assert_eq!(normalized.url, None);
    assert_eq!(normalized.no_proxy, [".example.com"]);
}

// covers UP-125: with nothing to reconnect, the report still waits for the load under the new
// setting, so the routes it reports are the new ones.
#[tokio::test]
async fn the_report_waits_for_the_load_under_the_new_setting() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    let mut settled = waiting_on(&mut manager, &[]);
    let next = proxy::generation() + 1;
    if let Some(pending) = &mut manager.proxy_change.pending {
        pending.generation = next;
    }

    manager.sync_proxy_report();
    assert!(
        settled.try_recv().is_err(),
        "no slot is loaded under it yet"
    );

    for id in ["dev", "own"] {
        manager.cluster_mut(id).unwrap().proxy_generation = next;
    }
    manager.sync_proxy_report();
    let report = settled.try_recv().expect("reported once loaded");
    assert!(report.failed.is_empty(), "{report:?}");
}

// covers UP-125: a second change sends the first one's report against the routes the first one
// loaded, with what it still waited for as replaced.
#[test]
fn a_newer_change_finishes_the_earlier_report_first() {
    in_child("child_a_newer_change_finishes_the_earlier_report_first");
}

#[tokio::test]
async fn child_a_newer_change_finishes_the_earlier_report_first() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    manager.active = Some("dev".to_owned());

    let first = manager
        .apply_proxy(
            setting("http://proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap();
    assert_eq!(first.reconnecting, ["dev"]);
    let mut first_settled = first.settled;
    assert!(first_settled.try_recv().is_err(), "dev has not connected");

    manager
        .apply_proxy(
            ProxySetting::default(),
            setting("http://proxy.example:3128"),
        )
        .await
        .unwrap();
    let report = first_settled.try_recv().expect("the first report went out");
    assert_eq!(
        report.rerouted,
        ["dev"],
        "against the first change's routes"
    );
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].1.contains("newer"), "{report:?}");
}

/// The other context of [`KUBECONFIG`].
fn other_than(id: &str) -> &'static str {
    if id == "own" { "dev" } else { "own" }
}

/// Turns keep watching on for `id`, with background sign-in consent if it runs a plugin, then
/// selects the other context: the forward on `id` goes on in the background.
async fn keep_and_leave(manager: &mut ClusterManager, id: &str, grant: &ForwardGrant) {
    let view = manager.keep_watching_views()[id].clone();
    manager
        .set_keep_watching(id.to_owned(), view.definition)
        .await;
    if let Some(shown) = view.shown_sign_in {
        let offer = manager.offer_keep_watching(id, shown).unwrap();
        manager.approve_keep_watching(offer.approve()).await;
    }
    assert!(manager.keep_watching(id));
    manager.active = Some(other_than(id).to_owned());
    manager.sync_roles();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "kept watching, it goes on");
}

/// A manager on `yaml` with `id` connected, unlocked and kept watching, a forward on it at port
/// 8080, and the other context selected.
async fn kept_forward_on(dir: &Path, yaml: &str, id: &str) -> (ClusterManager, ForwardGrant) {
    let mut manager = manager_on(dir, yaml).await;
    manager.active = Some(id.to_owned());
    manager.sync_forwards();
    connect(&mut manager, id);
    let route = manager.cluster(id).unwrap().info.grant_server().unwrap();
    manager.unlocks.unlock(id, &route);
    let grant = manager.bound_forward_for_tests(id, 8080);
    keep_and_leave(&mut manager, id, &grant).await;
    (manager, grant)
}

/// Applies a proxy setting while one forward runs.
async fn apply(manager: &mut ClusterManager) -> crate::handle::ProxyApplied {
    let applied = manager
        .apply_proxy(
            setting("http://proxy.example:3128"),
            ProxySetting::default(),
        )
        .await
        .unwrap();
    assert_eq!(applied.forwards, 1);
    applied
}

/// Ends `id`'s connection attempt in flight, so a test lands it by hand.
fn stop_attempt(manager: &mut ClusterManager, id: &str) {
    let slot = manager.cluster_mut(id).unwrap();
    assert!(
        matches!(slot.state, ConnectionState::Connecting),
        "{:?}",
        slot.state
    );
    if let Some(task) = slot.connect_task.take() {
        task.abort();
    }
}

/// Lands the selected `id` on the new setting, so the report waits only for the forward.
fn settle(manager: &mut ClusterManager, id: &str) {
    connect(manager, id);
    manager.sync_proxy_report();
}

/// The forward's failure message, once it ended.
fn failure_of(grant: &ForwardGrant) -> String {
    let state = grant.ended.borrow().clone();
    let Some(ForwardState::Failed(failure)) = state else {
        panic!("the forward did not end: {state:?}");
    };
    failure.message
}

// covers UP-125: a forward on a cluster kept watching but not selected waits on its port through
// a proxy change, its slot connects again in the background, and it goes on with that new
// connection.
#[test]
fn a_kept_forward_reconnects_on_its_port_when_its_cluster_is_not_selected() {
    in_child("child_a_kept_forward_reconnects_on_its_port_when_its_cluster_is_not_selected");
}

#[tokio::test]
async fn child_a_kept_forward_reconnects_on_its_port_when_its_cluster_is_not_selected() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = kept_forward_on(dir.path(), KUBECONFIG, "own").await;

    let applied = apply(&mut manager).await;
    manager.sync_forwards();
    stop_attempt(&mut manager, "own");
    assert!(
        !manager.cluster("own").unwrap().access.unattended(),
        "no sign-in program"
    );
    assert!(grant.ended.borrow().is_none());
    assert!(grant.binding.borrow().rebinding, "it waits for the slot");

    connect(&mut manager, "own");
    manager.sync_forwards();
    settle(&mut manager, "dev");

    let binding = grant.binding.borrow().clone();
    assert!(!binding.rebinding, "bound again");
    let connection = manager
        .cluster("own")
        .unwrap()
        .write_credential
        .as_ref()
        .unwrap()
        .id();
    assert!(binding.connection.is(&connection), "to the new connection");
    assert!(manager.check_forward(grant.id).is_ok());
    assert_eq!(manager.active.as_deref(), Some("dev"), "still not selected");
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(
        report.forwards,
        [ForwardReconnect {
            cluster: "own".into(),
            target: "pod/web port 80 in demo".into(),
            local_port: Some(8080),
            ended: None,
        }]
    );
}

// covers UP-103, UP-125: a cluster disconnected before a fleet action connected it, with a forward
// started meanwhile. A proxy change replaces its connection: the disconnect waits for the forward,
// which goes on with the new one, and holds again once that ends.
#[test]
fn a_disconnect_waits_for_a_forward_through_a_proxy_change() {
    in_child("child_a_disconnect_waits_for_a_forward_through_a_proxy_change");
}

#[tokio::test]
async fn child_a_disconnect_waits_for_a_forward_through_a_proxy_change() {
    if is_child() {
        forward_through_a_proxy_change(false).await;
    }
}

// The same when the action ends before its connection was seen replaced.
#[test]
fn a_disconnect_waits_for_a_forward_when_the_action_ends_at_a_proxy_change() {
    in_child("child_a_disconnect_waits_for_a_forward_when_the_action_ends_at_a_proxy_change");
}

#[tokio::test]
async fn child_a_disconnect_waits_for_a_forward_when_the_action_ends_at_a_proxy_change() {
    if is_child() {
        forward_through_a_proxy_change(true).await;
    }
}

async fn forward_through_a_proxy_change(action_ends: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    manager.active = Some("dev".to_owned());
    let route = manager.cluster("own").unwrap().info.grant_server().unwrap();
    manager.unlocks.unlock("own", &route);
    let definition = manager.keep_watching_views()["own"].definition;
    manager
        .set_keep_watching("own".to_owned(), definition)
        .await;
    manager.sync_keep_watching();
    land_kept(&mut manager, "own").await;
    manager.disconnect_cluster("own".to_owned()).await;
    manager.sync_keep_watching();
    let target = FleetConnectTarget {
        cluster: "own".to_owned(),
        connection: manager.connection_of("own").unwrap(),
    };
    let asked = manager.disconnect_count().of("own");
    let opened = manager.connect_fleet(vec![(target, asked)]);
    let opened = opened.map_err(|refused| refused.why).unwrap();
    manager.sync_keep_watching();
    land(&mut manager, "own").await;
    manager.sync_keep_watching();
    let grant = manager.bound_forward_for_tests("own", 8080);
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "the forward runs");

    apply(&mut manager).await;
    if action_ends {
        drop(opened);
    }
    manager.sync_keep_watching();
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "it waits for the slot");
    stop_attempt(&mut manager, "own");
    connect(&mut manager, "own");
    manager.sync_keep_watching();
    manager.sync_forwards();
    assert!(!grant.binding.borrow().rebinding, "bound again");
    assert!(manager.check_forward(grant.id).is_ok());
    assert!(manager.disconnected_logs("own").is_none());

    drop(grant);
    manager.sync_forwards();
    assert_no_connection(&manager, "own");
    assert!(manager.disconnected_logs("own").is_some(), "so again");
}

// covers UP-125: a kept forward whose cluster's definition changed while it reconnected in the
// background ends, saying why.
#[test]
fn a_kept_forward_whose_definition_changed_ends_saying_why() {
    in_child("child_a_kept_forward_whose_definition_changed_ends_saying_why");
}

#[tokio::test]
async fn child_a_kept_forward_whose_definition_changed_ends_saying_why() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = kept_forward_on(dir.path(), KUBECONFIG, "own").await;

    let applied = apply(&mut manager).await;
    manager.sync_forwards();
    stop_attempt(&mut manager, "own");
    // Another user for both contexts, on the same servers.
    let edited = KUBECONFIG.replace("user: {}", "user: {token: other}");
    std::fs::write(dir.path().join("kubeconfig"), edited).unwrap();
    manager.reload_kubeconfig().await;
    manager.sync_forwards();
    if matches!(
        manager.cluster("own").unwrap().state,
        ConnectionState::Connecting
    ) {
        stop_attempt(&mut manager, "own");
    }
    connect(&mut manager, "own");
    manager.sync_forwards();
    settle(&mut manager, "dev");

    let message = failure_of(&grant);
    assert!(message.contains("connection changed"), "{message}");
    assert_no_connection(&manager, "own");
    // No kept feed runs in this test, so the report waits for its timer.
    manager.proxy_report_due(manager.proxy_change.seq);
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&message));
}

// covers UP-125: once no forward waits for the slot's background attempt, the attempt ends.
#[test]
fn a_background_attempt_no_forward_waits_for_ends() {
    in_child("child_a_background_attempt_no_forward_waits_for_ends");
}

#[tokio::test]
async fn child_a_background_attempt_no_forward_waits_for_ends() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = kept_forward_on(dir.path(), KUBECONFIG, "own").await;

    apply(&mut manager).await;
    manager.sync_forwards();
    stop_attempt(&mut manager, "own");
    let attempt = manager.cluster("own").unwrap().attempt;

    // The only forward stops while the attempt is in flight, and the manager reads the
    // attempt's success before it hears of that.
    drop(grant);
    let result = Ok((bounded(built_connection(&manager, "own")).await, version()));
    bounded(manager.handle_internal(Internal::Connected {
        cluster: "own".into(),
        attempt,
        result,
    }))
    .await;

    let slot = manager.cluster("own").unwrap();
    assert!(
        matches!(slot.state, ConnectionState::Disconnected),
        "{:?}",
        slot.state
    );
    assert!(slot.client.is_none(), "no client kept");
    assert!(slot.write_credential.is_none(), "no write credential kept");
    assert!(!slot.discovering, "no discovery");
    manager.sync_forwards();
    assert!(
        matches!(
            manager.cluster("own").unwrap().state,
            ConnectionState::Disconnected
        ),
        "nothing connects again"
    );
    assert!(manager.keep_watching("own"), "keep watching goes on");
}

/// `future`'s output, failing the test if it takes over five seconds.
async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(5), future)
        .await
        .expect("timed out")
}

/// A connection for `id`, built without contacting anything.
async fn built_connection(manager: &ClusterManager, id: &str) -> GatedConnection {
    let access = CredentialAccess::always();
    connect_gated_with_policy(&manager.kubeconfig.merged, id, &access)
        .await
        .unwrap_or_else(|_| panic!("building a client contacts nothing"))
}

// covers UP-125: a forward started from the running set keeps that admission for good, so once
// its cluster left the set it is not bound to another route, which its listener would refuse:
// it ends, saying why.
#[test]
fn a_set_forward_whose_cluster_left_the_set_ends_on_a_new_route() {
    in_child("child_a_set_forward_whose_cluster_left_the_set_ends_on_a_new_route");
}

#[tokio::test]
async fn child_a_set_forward_whose_cluster_left_the_set_ends_on_a_new_route() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    manager.active = Some("dev".to_owned());
    manager.sync_forwards();
    connect(&mut manager, "dev");
    let route = manager.cluster("dev").unwrap().info.grant_server().unwrap();
    manager.unlocks.unlock("dev", &route);
    let server = manager.cluster("dev").unwrap().info.server.clone().unwrap();
    let (member, _) = Member::join(ServerIdentity::new(server), None, None);
    manager.members.insert("dev".to_owned(), member);
    let grant = manager.set_forward_for_tests("dev", 8080);
    // It leaves the set and stays selected.
    manager.members.remove("dev");
    manager.sync_forwards();
    assert!(grant.ended.borrow().is_none(), "selected, it goes on");

    // `dev` takes the proxy setting: it comes back on another route, unlocked there too.
    let applied = apply(&mut manager).await;
    let moved = manager.cluster("dev").unwrap().info.grant_server().unwrap();
    assert_ne!(moved, route, "the route moved");
    manager.unlocks.unlock("dev", &moved);
    connect(&mut manager, "dev");
    manager.sync_forwards();
    manager.sync_proxy_report();

    let message = failure_of(&grant);
    assert!(message.contains("left the running set"), "{message}");
    assert!(!message.contains("select it"), "it is selected: {message}");
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&message));
}

/// Asserts `id`'s slot keeps no connection: no client, no write credential, no discovery.
fn assert_no_connection(manager: &ClusterManager, id: &str) {
    let slot = manager.cluster(id).unwrap();
    assert!(
        matches!(slot.state, ConnectionState::Disconnected),
        "{:?}",
        slot.state
    );
    assert!(slot.client.is_none(), "no client kept");
    assert!(slot.write_credential.is_none(), "no write credential kept");
    assert!(!slot.discovering, "no discovery");
}

// covers UP-125: a forward started from the running set whose cluster left the set and is not
// selected ends at once on a proxy change, and nothing connects its slot in the background.
#[test]
fn a_set_forward_on_a_kept_cluster_that_left_the_set_ends_at_once() {
    in_child("child_a_set_forward_on_a_kept_cluster_that_left_the_set_ends_at_once");
}

#[tokio::test]
async fn child_a_set_forward_on_a_kept_cluster_that_left_the_set_ends_at_once() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut manager = manager_in(dir.path()).await;
    manager.active = Some("own".to_owned());
    manager.sync_forwards();
    connect(&mut manager, "own");
    let route = manager.cluster("own").unwrap().info.grant_server().unwrap();
    manager.unlocks.unlock("own", &route);
    let server = manager.cluster("own").unwrap().info.server.clone().unwrap();
    let (member, _) = Member::join(ServerIdentity::new(server), None, None);
    manager.members.insert("own".to_owned(), member);
    let grant = manager.set_forward_for_tests("own", 8080);
    manager.members.remove("own");
    keep_and_leave(&mut manager, "own", &grant).await;

    let applied = bounded(apply(&mut manager)).await;
    manager.sync_forwards();

    let message = failure_of(&grant);
    assert!(message.contains("left the running set"), "{message}");
    assert!(message.contains("select it"), "not selected: {message}");
    assert_no_connection(&manager, "own");
    settle(&mut manager, "dev");
    manager.proxy_report_due(manager.proxy_change.seq);
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&message));
}

// covers UP-125: keep watching turned off after the background slot connected for a held forward
// ends the forward and drops that connection.
#[test]
fn keep_watching_off_drops_the_background_connection() {
    in_child("child_keep_watching_off_drops_the_background_connection");
}

#[tokio::test]
async fn child_keep_watching_off_drops_the_background_connection() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = kept_forward_on(dir.path(), KUBECONFIG, "own").await;
    bounded(apply(&mut manager)).await;
    manager.sync_forwards();
    stop_attempt(&mut manager, "own");
    let attempt = manager.cluster("own").unwrap().attempt;

    // The connection lands while the forward still waits, before the queued command.
    let result = Ok((bounded(built_connection(&manager, "own")).await, version()));
    bounded(manager.handle_internal(Internal::Connected {
        cluster: "own".into(),
        attempt,
        result,
    }))
    .await;
    assert!(
        manager.cluster("own").unwrap().write_credential.is_some(),
        "the forward still waited"
    );
    manager.cluster_mut("own").unwrap().discovering = false;

    bounded(manager.set_keep_watching("own".to_owned(), None)).await;
    manager.sync_keep_watching();
    manager.sync_forwards();

    assert!(
        failure_of(&grant).contains("no longer"),
        "{:?}",
        grant.ended
    );
    assert_no_connection(&manager, "own");
}

// covers UP-125: a rebind refused after the background slot connected drops that connection.
#[test]
fn a_refused_rebind_drops_the_background_connection() {
    in_child("child_a_refused_rebind_drops_the_background_connection");
}

#[tokio::test]
async fn child_a_refused_rebind_drops_the_background_connection() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, grant) = kept_forward_on(dir.path(), KUBECONFIG, "own").await;
    bounded(apply(&mut manager)).await;
    manager.sync_forwards();
    stop_attempt(&mut manager, "own");
    // Locked meanwhile: the gate refuses the forward on the new connection.
    manager.unlocks.lock("own");
    connect(&mut manager, "own");
    manager.sync_forwards();

    let message = failure_of(&grant);
    assert!(!message.is_empty());
    assert_no_connection(&manager, "own");
}

// covers UP-125: the report says a kept cluster came back once its kept feed did, while its slot
// still connects for a forward in the background.
#[test]
fn the_report_takes_a_kept_cluster_back_on_its_feed() {
    in_child("child_the_report_takes_a_kept_cluster_back_on_its_feed");
}

#[tokio::test]
async fn child_the_report_takes_a_kept_cluster_back_on_its_feed() {
    if !is_child() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, _grant) = kept_forward_on(dir.path(), KUBECONFIG, "own").await;
    bounded(apply(&mut manager)).await;
    manager.sync_keep_watching();
    manager.sync_forwards();
    assert!(matches!(
        manager.cluster("own").unwrap().state,
        ConnectionState::Connecting
    ));
    bounded(crate::manager::keep_watching::tests::land_kept(
        &mut manager,
        "own",
    ))
    .await;
    manager.sync_proxy_report();

    let pending = manager
        .proxy_change
        .pending
        .as_ref()
        .expect("still pending");
    assert!(
        pending.report.reconnected.iter().any(|id| id == "own"),
        "{:?}",
        pending.report
    );
    stop_attempt(&mut manager, "own");
}

/// [`KUBECONFIG`] with `id` signing in through `plugin`.
fn plugin_kubeconfig(plugin: &FakePlugin, id: &str) -> String {
    let from = format!("- name: {id}\n  context:\n    cluster: ");
    let start = KUBECONFIG.find(&from).unwrap();
    let user = start + KUBECONFIG[start..].find("user: u").unwrap();
    let mut yaml = KUBECONFIG.to_owned();
    yaml.replace_range(user..user + "user: u".len(), "user: p");
    yaml.replace(
        "users:\n",
        &format!("users:\n- name: p\n  user:\n{}", plugin.user_yaml()),
    )
}

/// A plugin that notes each start and fails.
fn noting_plugin() -> FakePlugin {
    FakePlugin::new("echo $$ >> \"$PLUGIN_DIR/starts\"\nexit 1\n")
}

/// Lets anything started run, then checks `plugin` never did.
async fn assert_never_ran(plugin: &FakePlugin) {
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(plugin.starts().is_empty(), "the plugin ran");
}

// covers UP-125: a kept cluster that signs in through a command, background sign-in consent
// given, runs nothing for a forward when it is not selected: the forward ends, saying to select
// it.
#[test]
fn a_kept_forward_with_consent_runs_no_plugin() {
    in_child("child_a_kept_forward_with_consent_runs_no_plugin");
}

#[tokio::test]
async fn child_a_kept_forward_with_consent_runs_no_plugin() {
    if !is_child() {
        return;
    }
    let plugin = noting_plugin();
    let dir = tempfile::tempdir().unwrap();
    let yaml = plugin_kubeconfig(&plugin, "own");
    let (mut manager, grant) = kept_forward_on(dir.path(), &yaml, "own").await;

    let applied = apply(&mut manager).await;
    assert!(manager.keep_watching("own"), "consent holds on its route");
    manager.sync_forwards();
    settle(&mut manager, "dev");

    let slot = manager.cluster("own").unwrap();
    assert!(
        matches!(slot.state, ConnectionState::Disconnected),
        "nothing connects: {:?}",
        slot.state
    );
    let message = failure_of(&grant);
    assert!(message.contains("select it"), "{message}");
    assert_never_ran(&plugin).await;
    // No kept feed runs in this test, so the report waits for its timer.
    manager.proxy_report_due(manager.proxy_change.seq);
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&message));
}

// covers UP-125: without that consent, nothing runs either, and the forward ends saying why.
#[test]
fn a_kept_forward_without_consent_runs_no_plugin() {
    in_child("child_a_kept_forward_without_consent_runs_no_plugin");
}

#[tokio::test]
async fn child_a_kept_forward_without_consent_runs_no_plugin() {
    if !is_child() {
        return;
    }
    let plugin = noting_plugin();
    let dir = tempfile::tempdir().unwrap();
    let yaml = plugin_kubeconfig(&plugin, "own");
    let (mut manager, grant) = kept_forward_on(dir.path(), &yaml, "own").await;

    let applied = apply(&mut manager).await;
    manager.kept_grants().revoke("own");
    manager.sync_keep_watching();
    manager.sync_forwards();
    settle(&mut manager, "dev");

    let slot = manager.cluster("own").unwrap();
    assert!(
        matches!(slot.state, ConnectionState::Disconnected),
        "nothing connects: {:?}",
        slot.state
    );
    let message = failure_of(&grant);
    assert!(message.contains("confirmed again"), "{message}");
    assert_never_ran(&plugin).await;
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&message));
}

// covers UP-125: a proxy change that moves a kept cluster's route needs keep watching confirmed
// again: its forward ends, saying so, and its plugin never runs.
#[test]
fn a_kept_forward_whose_route_moved_ends_saying_why() {
    in_child("child_a_kept_forward_whose_route_moved_ends_saying_why");
}

#[tokio::test]
async fn child_a_kept_forward_whose_route_moved_ends_saying_why() {
    if !is_child() {
        return;
    }
    let plugin = noting_plugin();
    let dir = tempfile::tempdir().unwrap();
    // `dev` takes the proxy setting, so the change moves its route.
    let yaml = plugin_kubeconfig(&plugin, "dev");
    let (mut manager, grant) = kept_forward_on(dir.path(), &yaml, "dev").await;
    let route = manager.cluster("dev").unwrap().info.grant_server();

    let applied = apply(&mut manager).await;
    manager.sync_keep_watching();
    manager.sync_forwards();
    settle(&mut manager, "own");

    assert_ne!(
        manager.cluster("dev").unwrap().info.grant_server(),
        route,
        "the route moved"
    );
    let message = failure_of(&grant);
    assert!(message.contains("confirmed again"), "{message}");
    assert_never_ran(&plugin).await;
    let report = bounded(applied.settled).await.unwrap();
    assert_eq!(report.forwards[0].ended.as_ref(), Some(&message));
}
