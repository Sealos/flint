//! UP-06, UP-54 for a folder in `kubeconfig_paths`: a file that appears, goes or breaks in it is
//! judged as a listed file is, by the write gate, open sessions and sign-in consent.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::oneshot;

use super::file_watch::{Watched, classify};
use super::keep_watching::tests::{allow, consent};
use super::{Changed, ClusterManager, FolderFile, Internal};
use crate::auth_plugin::tests::{FakePlugin, live};
use crate::connection::member::{MemberEvent, MemberState};
use crate::handle::{ConnectionState, CoreConfig};
use crate::keep_watching::KeepWatching;
use crate::protection::SessionUnlocks;
use crate::recheck::{ContextPin, Pinned};
use crate::settings::{load_settings, set_kubeconfig_paths};
use crate::watch::HubRegistry;
use crate::write::WriteError;

const DEV: &str = "https://dev";
const PROD: &str = "https://prod";

/// A kubeconfig giving `context` the server `server` and the user entry `user` (YAML).
fn config_as(context: &str, server: &str, user: &str) -> String {
    format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: {context}-c\n  cluster:\n    \
         server: {server}\nusers:\n- name: {context}-u\n  user:\n{user}\
         contexts:\n- name: {context}\n  context:\n    cluster: {context}-c\n    \
         user: {context}-u\n"
    )
}

fn config(context: &str, server: &str) -> String {
    config_as(context, server, "    token: t\n")
}

/// A folder of kubeconfig files, and a config directory naming it in `settings.toml`.
struct Setup {
    root: tempfile::TempDir,
}

impl Setup {
    fn with(files: &[(&str, &str)]) -> Self {
        let setup = Setup {
            root: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(setup.folder()).unwrap();
        for (name, body) in files {
            setup.put(name, body);
        }
        set_kubeconfig_paths(&setup.config(), &[setup.folder()]).unwrap();
        setup
    }

    /// Resolved, as file events name it.
    fn dir(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path()).unwrap()
    }

    fn folder(&self) -> PathBuf {
        self.dir().join("clusters")
    }

    fn config(&self) -> PathBuf {
        self.dir().join("flint")
    }

    /// Puts a whole file in the folder in one step.
    fn put(&self, name: &str, body: &str) {
        let next = self.dir().join("next");
        std::fs::write(&next, body).unwrap();
        std::fs::rename(&next, self.folder().join(name)).unwrap();
    }

    fn manager(&self, watch_files: bool) -> ClusterManager {
        self.manager_on(watch_files, vec![self.dir().join("no-default")])
    }

    fn manager_on(&self, watch_files: bool, kubeconfig_base: Vec<PathBuf>) -> ClusterManager {
        let (events, _rx) = crate::events::channel();
        let config = CoreConfig {
            config_dir: self.config(),
            settings: load_settings(&self.config()).unwrap(),
            settings_error: None,
            kubeconfig_base,
            home: None,
            watch_files,
            watch_timing: Default::default(),
        };
        ClusterManager::new(
            config,
            events,
            HubRegistry::default(),
            SessionUnlocks::default(),
        )
    }

    /// A manager that has loaded the folder, with `dev` unlocked on [`DEV`], and a pin on it.
    async fn loaded(&self) -> (ClusterManager, ContextPin) {
        let mut manager = self.manager(false);
        manager.reload_kubeconfig().await;
        manager.unlocks.unlock("dev", DEV);
        let pin = manager.contexts.pin_confirmed("dev");
        assert_eq!(write(&mut manager, &pin).await, Ok(()));
        (manager, pin)
    }
}

/// What the write gate answers a write to `dev` reviewed on `pin`, which reads the files.
async fn write(manager: &mut ClusterManager, pin: &ContextPin) -> Result<(), WriteError> {
    let (reply, mut answer) = oneshot::channel();
    manager.check_write_pin("dev".to_owned(), pin.clone(), reply);
    loop {
        if let Ok(answer) = answer.try_recv() {
            return answer;
        }
        let internal = manager.internal_rx.as_mut().unwrap();
        let message = tokio::time::timeout(Duration::from_secs(10), internal.recv())
            .await
            .expect("an answer in time")
            .expect("the channel is open");
        manager.handle_internal(message).await;
    }
}

/// What the watcher reports for a file written in the folder.
async fn files_changed(manager: &mut ClusterManager) {
    let changed = Changed {
        kubeconfig: true,
        kubeconfig_rewritten: true,
        ..Changed::default()
    };
    manager
        .handle_internal(Internal::FilesChanged(changed))
        .await;
}

fn server<'a>(manager: &'a ClusterManager, context: &str) -> Option<&'a str> {
    manager.cluster(context)?.info.server.as_deref()
}

// A file that sorts first takes a context over. A write reviewed before it is refused even
// before the change is noticed, and nothing agreed to for the old server holds for the new one.
#[tokio::test]
async fn a_new_file_that_takes_over_a_context_is_a_changed_definition() {
    let setup = Setup::with(&[("b.yaml", &config("dev", DEV))]);
    let (mut manager, pin) = setup.loaded().await;

    setup.put("a.yaml", &config("dev", PROD));
    assert_eq!(
        write(&mut manager, &pin).await,
        Err(WriteError::ConnectionChanged)
    );
    assert_eq!(server(&manager, "dev"), Some(PROD));
    let ended = manager.contexts.check(Pinned::Shell, "dev", &pin);
    assert!(ended.is_some_and(|why| why.contains("different API server")));
    assert!(manager.contexts.check(Pinned::Logs, "dev", &pin).is_some());
    assert!(manager.launch_gate("dev", &pin).is_err());
    assert!(manager.write_gate("dev").is_err(), "the unlock was for DEV");

    // Gone again, and back on the first server: what was pinned before stays refused.
    std::fs::remove_file(setup.folder().join("a.yaml")).unwrap();
    files_changed(&mut manager).await;
    assert_eq!(server(&manager, "dev"), Some(DEV));
    assert!(write(&mut manager, &pin).await.is_err());
}

// The same server with another user is another definition too.
#[tokio::test]
async fn a_new_file_with_another_user_refuses_the_reviewed_write() {
    let setup = Setup::with(&[("b.yaml", &config("dev", DEV))]);
    let (mut manager, pin) = setup.loaded().await;
    setup.put("a.yaml", &config_as("dev", DEV, "    token: other\n"));
    assert_eq!(
        write(&mut manager, &pin).await,
        Err(WriteError::ConnectionChanged)
    );
}

// One that sorts after the others changes nothing for them.
#[tokio::test]
async fn a_new_file_with_its_own_cluster_leaves_the_others_alone() {
    let setup = Setup::with(&[("b.yaml", &config("dev", DEV))]);
    let (mut manager, pin) = setup.loaded().await;
    setup.put("a.yaml", &config("new", PROD));
    setup.put("c.yaml", &config("dev", PROD));
    files_changed(&mut manager).await;
    assert_eq!(server(&manager, "new"), Some(PROD));
    assert_eq!(server(&manager, "dev"), Some(DEV));
    assert_eq!(write(&mut manager, &pin).await, Ok(()));
}

// Half written, a new file may be about to take `dev` over: writes wait, sessions go on.
#[tokio::test]
async fn a_half_written_file_before_a_cluster_holds_its_writes() {
    let setup = Setup::with(&[("b.yaml", &config("dev", DEV))]);
    let (mut manager, pin) = setup.loaded().await;
    setup.put(
        "a.yaml",
        "apiVersion: v1\nkind: Config\nclusters:\n- name: [\n\"cut",
    );
    assert_eq!(
        write(&mut manager, &pin).await,
        Err(WriteError::KubeconfigUnreadable)
    );
    assert_eq!(manager.contexts.check(Pinned::Shell, "dev", &pin), None);

    setup.put("a.yaml", &config("new", PROD));
    files_changed(&mut manager).await;
    assert_eq!(write(&mut manager, &pin).await, Ok(()));
}

// The first definition in a broken file, another behind it: the later one is a fallback, never
// taken for the definition.
#[tokio::test]
async fn a_broken_file_does_not_hand_its_cluster_to_a_later_file() {
    let setup = Setup::with(&[
        ("a.yaml", &config("dev", DEV)),
        ("b.yaml", &config("dev", PROD)),
    ]);
    let (mut manager, pin) = setup.loaded().await;
    for broken in ["clusters: [oops", "nothing of the kind"] {
        setup.put("a.yaml", broken);
        files_changed(&mut manager).await;
        assert!(manager.paused("dev"), "{broken}");
        assert!(write(&mut manager, &pin).await.is_err());
        let on_fallback = manager.session_pin("dev");
        assert!(write(&mut manager, &on_fallback).await.is_err(), "{broken}");
    }
}

#[tokio::test]
async fn a_deleted_file_removes_its_cluster_and_a_replaced_one_keeps_it() {
    let setup = Setup::with(&[
        ("a.yaml", &config("dev", DEV)),
        ("b.yaml", &config("other", PROD)),
    ]);
    let (mut manager, pin) = setup.loaded().await;
    setup.put("a.yaml", &config("dev", DEV));
    std::fs::remove_file(setup.folder().join("b.yaml")).unwrap();
    files_changed(&mut manager).await;
    assert_eq!(write(&mut manager, &pin).await, Ok(()));
    assert!(manager.cluster("other").is_none());
}

// A folder that goes away is not a folder without clusters: they stay, held, with the reason.
#[tokio::test]
async fn a_folder_that_goes_away_holds_its_clusters() {
    let setup = Setup::with(&[("a.yaml", &config("dev", DEV))]);
    let (mut manager, pin) = setup.loaded().await;
    let away = setup.dir().join("away");
    std::fs::rename(setup.folder(), &away).unwrap();
    assert_eq!(
        write(&mut manager, &pin).await,
        Err(WriteError::KubeconfigUnreadable)
    );
    files_changed(&mut manager).await;
    assert_eq!(server(&manager, "dev"), Some(DEV));
    assert!(manager.paused("dev"), "nothing new starts on it");
    assert_eq!(manager.kubeconfig.errors.len(), 1);
    assert_eq!(manager.kubeconfig.errors[0].0, setup.folder());

    std::fs::rename(&away, setup.folder()).unwrap();
    files_changed(&mut manager).await;
    assert_eq!(write(&mut manager, &pin).await, Ok(()), "back as it was");

    // Taken out of the settings, its clusters are gone for certain.
    std::fs::rename(setup.folder(), &away).unwrap();
    files_changed(&mut manager).await;
    set_kubeconfig_paths(&setup.config(), &[]).unwrap();
    manager.reload_settings().await;
    assert!(manager.cluster("dev").is_none());
}

/// A plugin that notes each start and fails.
fn failing_plugin() -> FakePlugin {
    FakePlugin::new("echo $$ >> \"$PLUGIN_DIR/starts\"\nexit 1\n")
}

fn starts(plugin: &FakePlugin) -> usize {
    std::fs::read_to_string(plugin.dir.path().join("starts"))
        .unwrap_or_default()
        .lines()
        .count()
}

// A sign-in allowed for `dev` does not carry over to what a new file makes of it: neither its
// command nor the old one runs, also in the moment before the change is noticed.
#[tokio::test]
async fn a_new_file_voids_the_sign_in_consent_it_takes_over() {
    let (old, new) = (failing_plugin(), failing_plugin());
    let local = "http://127.0.0.1:1";
    let setup = Setup::with(&[("b.yaml", &config_as("dev", local, &old.user_yaml()))]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    allow(&mut manager).await;
    let check = manager.launch_check("dev", consent(&manager).unwrap());
    assert!(check.refusal().await.is_ok());

    setup.put("a.yaml", &config_as("dev", local, &new.user_yaml()));
    assert!(check.refusal().await.is_err());
    files_changed(&mut manager).await;
    manager.sync_keep_watching();
    assert!(consent(&manager).is_none());
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!((starts(&old), starts(&new)), (0, 0));
}

// A launch check reads the folder by the same rules: a broken or vanished file confirms nothing,
// and does not end the consent.
#[tokio::test]
async fn a_launch_waits_for_a_folder_it_cannot_read_in_full() {
    let plugin = failing_plugin();
    let body = config_as("dev", "http://127.0.0.1:1", &plugin.user_yaml());
    // The same definition again in a later file would match, were the first one ignored.
    let setup = Setup::with(&[("a.yaml", &body), ("b.yaml", &body)]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    allow(&mut manager).await;
    let check = manager.launch_check("dev", consent(&manager).unwrap());

    for broken in ["clusters: [oops", "nothing of the kind"] {
        setup.put("a.yaml", broken);
        assert!(check.refusal().await.is_err(), "{broken}");
    }
    setup.put("a.yaml", &body);
    let away = setup.dir().join("away");
    std::fs::rename(setup.folder(), &away).unwrap();
    assert!(check.refusal().await.is_err(), "the folder is gone");
    std::fs::rename(&away, setup.folder()).unwrap();
    setup.put("0-notes.txt", "nothing of the kind");
    assert!(check.refusal().await.is_ok(), "the consent stands");
}

// A file with a sign-in command that appears is listed, and nothing runs.
#[tokio::test]
async fn no_sign_in_runs_because_a_file_appeared() {
    let plugin = failing_plugin();
    let setup = Setup::with(&[("a.yaml", &config("dev", DEV))]);
    let (mut manager, _) = setup.loaded().await;
    let body = config_as("new", "http://127.0.0.1:1", &plugin.user_yaml());
    setup.put("b.yaml", &body);
    files_changed(&mut manager).await;
    manager.sync_keep_watching();
    assert!(manager.cluster("new").is_some());
    let quiet = tokio::time::timeout(Duration::from_millis(400), async {
        let internal = manager.internal_rx.as_mut().unwrap();
        internal.recv().await
    });
    assert!(quiet.await.is_err(), "nothing was started");
    assert_eq!(starts(&plugin), 0);
}

#[test]
fn a_folder_takes_one_watch_and_ignores_leftovers() {
    let setup = Setup::with(&[("a.yaml", ""), ("b.yaml", "")]);
    let elsewhere = setup.dir().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let folder = setup.folder();
    let watched = |files_only: &[PathBuf]| {
        Watched::for_files(std::slice::from_ref(&folder), files_only, &setup.config())
    };
    let dirs = |watched: &Watched| {
        let mut dirs: Vec<PathBuf> = watched.dirs.iter().cloned().collect();
        dirs.sort();
        dirs
    };
    let plain = watched(&[]);
    assert_eq!(dirs(&plain), [folder.clone(), setup.config()]);
    let changed = |name: &str| {
        let changed = classify(&[folder.join(name)], false, &plain);
        assert!(!changed.kubeconfig, "told apart from a path of its own");
        changed
            .folder_files
            .iter()
            .any(|f| f.path == folder.join(name))
    };
    assert!(changed("a.yaml") && changed("new.yaml"));
    assert!(!changed(".new.yaml.swp") && !changed("new.yaml~"));
    assert!(classify(std::slice::from_ref(&folder), true, &plain).rearm);

    std::os::unix::fs::symlink(elsewhere.join("c"), folder.join("c.yaml")).unwrap();
    let linked = watched(&[]);
    assert_eq!(dirs(&linked), [folder.clone(), elsewhere, setup.config()]);

    // Named by `KUBECONFIG`, it is a path that is no file, watched where it is.
    assert!(watched(std::slice::from_ref(&folder)).folders.is_empty());
}

/// Handles the manager's messages until `context` shows `server` (`None`: is not listed).
async fn until(manager: &mut ClusterManager, context: &str, wanted: Option<&str>) {
    let mut internal = manager.internal_rx.take().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while server(manager, context) != wanted {
        match tokio::time::timeout_at(deadline, internal.recv()).await {
            Ok(Some(message)) => manager.handle_internal(message).await,
            _ => panic!("{context} never showed {wanted:?}"),
        }
    }
    manager.internal_rx = Some(internal);
}

/// Handles the manager's messages until the watches on `dir` started and were caught up.
async fn until_watching(manager: &mut ClusterManager, dir: &Path) {
    let mut internal = manager.internal_rx.take().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let message = tokio::time::timeout_at(deadline, internal.recv()).await;
        let message = message.expect("it is watched in time").expect("open");
        let started = matches!(&message, Internal::WatchesStarted(dirs) if dirs.contains(dir));
        manager.handle_internal(message).await;
        if started {
            break;
        }
    }
    manager.internal_rx = Some(internal);
}

// With the real watcher: files that appear, change and go in the folder, and a link's target.
#[tokio::test]
async fn files_in_a_watched_folder_appear_change_and_go() {
    let setup = Setup::with(&[("dev.yaml", &config("dev", DEV))]);
    let elsewhere = setup.dir().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let target = elsewhere.join("config");
    std::fs::write(&target, config("linked", DEV)).unwrap();
    let mut manager = setup.manager(true);
    manager.arm_watcher();
    until_watching(&mut manager, &setup.folder()).await;
    until(&mut manager, "dev", Some(DEV)).await;

    std::fs::write(setup.folder().join("new.yaml"), config("new", DEV)).unwrap();
    until(&mut manager, "new", Some(DEV)).await;
    std::fs::write(setup.folder().join("new.yaml"), config("new", PROD)).unwrap();
    until(&mut manager, "new", Some(PROD)).await;
    std::fs::remove_file(setup.folder().join("new.yaml")).unwrap();
    until(&mut manager, "new", None).await;

    std::os::unix::fs::symlink(&target, setup.folder().join("linked.yaml")).unwrap();
    until_watching(&mut manager, &elsewhere).await;
    until(&mut manager, "linked", Some(DEV)).await;
    std::fs::write(&target, config("linked", PROD)).unwrap();
    until(&mut manager, "linked", Some(PROD)).await;
}

// A folder that comes after the start, goes and comes back is followed each time.
#[tokio::test]
async fn a_folder_that_comes_and_goes_is_followed() {
    let setup = Setup::with(&[("dev.yaml", &config("dev", DEV))]);
    let away = setup.dir().join("away");
    std::fs::rename(setup.folder(), &away).unwrap();
    let mut manager = setup.manager(true);
    manager.arm_watcher();
    until_watching(&mut manager, &setup.dir()).await;
    assert!(manager.cluster("dev").is_none());

    std::fs::rename(&away, setup.folder()).unwrap();
    until_watching(&mut manager, &setup.folder()).await;
    until(&mut manager, "dev", Some(DEV)).await;

    std::fs::rename(setup.folder(), &away).unwrap();
    until_watching(&mut manager, &setup.dir()).await;
    assert!(manager.paused("dev"), "held, not gone");

    std::fs::write(away.join("dev.yaml"), config("dev", PROD)).unwrap();
    std::fs::rename(&away, setup.folder()).unwrap();
    until(&mut manager, "dev", Some(PROD)).await;
}

// Named by `KUBECONFIG`, a folder is refused by the manager's own reader too.
#[tokio::test]
async fn the_manager_does_not_read_a_folder_named_by_kubeconfig() {
    let setup = Setup::with(&[("dev.yaml", &config("dev", DEV))]);
    let mut manager = setup.manager_on(false, vec![setup.folder()]);
    manager.reload_kubeconfig().await;
    assert!(manager.clusters.is_empty());
    assert_eq!(manager.kubeconfig.errors[0].0, setup.folder());
}

/// A server nothing listens on.
const LOCAL: &str = "http://127.0.0.1:1";

fn waits(manager: &ClusterManager, id: &str) -> bool {
    match &manager.cluster(id).unwrap().state {
        ConnectionState::Failed(why) => why.waits_for_connect(),
        _ => false,
    }
}

/// Lets what was started run for a while, handling the manager's messages as its loop does.
async fn let_run(manager: &mut ClusterManager) {
    let mut internal = manager.internal_rx.take().unwrap();
    let until = tokio::time::Instant::now() + Duration::from_millis(400);
    manager.sync_keep_watching();
    while let Ok(Some(message)) = tokio::time::timeout_at(until, internal.recv()).await {
        manager.handle_internal(message).await;
        manager.sync_keep_watching();
    }
    manager.internal_rx = Some(internal);
}

// The selected cluster's definition moves to a new file with a sign-in command on the same
// server: nothing connects and nothing runs until the person connects it.
#[tokio::test]
async fn a_selected_cluster_whose_definition_moves_waits_to_be_connected() {
    let plugin = failing_plugin();
    let setup = Setup::with(&[("b.yaml", &config("dev", LOCAL))]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("dev".to_owned());
    manager.unlocks.unlock("dev", LOCAL);
    assert!(manager.write_gate("dev").is_ok());

    setup.put("a.yaml", &config_as("dev", LOCAL, &plugin.user_yaml()));
    files_changed(&mut manager).await;
    let_run(&mut manager).await;
    assert!(waits(&manager, "dev"));
    let ConnectionState::Failed(why) = &manager.cluster("dev").unwrap().state else {
        unreachable!()
    };
    assert!(why.as_str().contains("a.yaml"), "{}", why.as_str());
    let command = plugin.path().display().to_string();
    assert_eq!(why.command(), Some(&*command), "what Connect would run");
    assert_eq!(why.variables(), ["PLUGIN_DIR"], "and with what");
    assert_eq!(starts(&plugin), 0);
    assert!(
        manager.write_gate("dev").is_err(),
        "locked, on the same server"
    );

    // Another load changes nothing about that, and neither does a request for its client.
    files_changed(&mut manager).await;
    manager.ensure_connected("dev");
    let_run(&mut manager).await;
    assert!(waits(&manager, "dev"));
    assert_eq!(starts(&plugin), 0);

    manager.activate("dev".to_owned());
    let_run(&mut manager).await;
    assert_eq!(starts(&plugin), 1, "connected by hand");
    assert!(!waits(&manager, "dev"));
}

#[tokio::test]
async fn a_token_from_another_file_waits_too_and_so_does_the_way_back() {
    for server in [LOCAL, "http://127.0.0.1:2"] {
        let setup = Setup::with(&[("b.yaml", &config("dev", LOCAL))]);
        let mut manager = setup.manager(false);
        manager.reload_kubeconfig().await;
        manager.activate("dev".to_owned());
        manager.unlocks.unlock("dev", LOCAL);

        setup.put("a.yaml", &config_as("dev", server, "    token: other\n"));
        files_changed(&mut manager).await;
        assert!(waits(&manager, "dev"), "{server}");
        assert!(manager.write_gate("dev").is_err(), "{server}");

        manager.activate("dev".to_owned());
        assert!(!waits(&manager, "dev"));
        std::fs::remove_file(setup.folder().join("a.yaml")).unwrap();
        files_changed(&mut manager).await;
        assert!(waits(&manager, "dev"), "back in `b.yaml`");
    }
}

// The front end puts back a selection that waits, or opens something of it: no answer either.
#[tokio::test]
async fn a_moved_cluster_put_back_goes_on_waiting() {
    let plugin = failing_plugin();
    let setup = Setup::with(&[
        ("b.yaml", &config("dev", LOCAL)),
        ("c.yaml", &config("other", LOCAL)),
    ]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("dev".to_owned());
    setup.put("a.yaml", &config_as("dev", LOCAL, &plugin.user_yaml()));
    files_changed(&mut manager).await;
    let slot = manager.cluster("dev").unwrap();
    let pin = slot.summary(&manager.contexts, false, false).read_pin();
    let generation = slot.generation;

    for left in [false, true] {
        if left {
            manager.activate("other".to_owned());
        }
        let opened = manager.activate_pinned("dev".to_owned(), &pin, generation, 0);
        assert!(opened.is_ok());
        let_run(&mut manager).await;
        assert_eq!(manager.active.as_deref(), Some("dev"));
        assert!(waits(&manager, "dev"));
        assert_eq!(starts(&plugin), 0);
    }
    manager.activate("dev".to_owned());
    let_run(&mut manager).await;
    assert_eq!(starts(&plugin), 1);
}

// Selecting it while the file that took it over can't be read answers nothing either.
#[tokio::test]
async fn a_moved_cluster_picked_while_its_file_is_unreadable_goes_on_waiting() {
    let plugin = failing_plugin();
    let setup = Setup::with(&[
        ("b.yaml", &config("dev", LOCAL)),
        ("c.yaml", &config("other", LOCAL)),
    ]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("dev".to_owned());
    let moved = config_as("dev", LOCAL, &plugin.user_yaml());
    setup.put("a.yaml", &moved);
    files_changed(&mut manager).await;
    setup.put("a.yaml", "clusters: [oops");
    files_changed(&mut manager).await;
    manager.activate("other".to_owned());
    manager.activate("dev".to_owned());
    setup.put("a.yaml", &moved);
    files_changed(&mut manager).await;
    let_run(&mut manager).await;
    assert!(waits(&manager, "dev"));
    assert_eq!(starts(&plugin), 0);

    manager.activate("other".to_owned());
    manager.activate("dev".to_owned());
    let_run(&mut manager).await;
    assert_eq!(starts(&plugin), 1);
}

// The file that took it over goes again: back on exactly the definition that was connected, it
// connects by itself, as after any edit undone. Its unlock stays ended.
#[tokio::test]
async fn a_take_over_undone_connects_again_and_stays_locked() {
    let server = super::late_path_tests::api().await;
    let setup = Setup::with(&[("b.yaml", &config("dev", &server))]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("dev".to_owned());
    let connected = |manager: &ClusterManager| {
        let state = &manager.cluster("dev").unwrap().state;
        matches!(state, ConnectionState::Connected(_))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !connected(&manager) && std::time::Instant::now() < deadline {
        let_run(&mut manager).await;
    }
    assert!(connected(&manager));
    manager.unlocks.unlock("dev", &server);

    setup.put("a.yaml", &config_as("dev", &server, "    token: other\n"));
    files_changed(&mut manager).await;
    assert!(waits(&manager, "dev"));
    std::fs::remove_file(setup.folder().join("a.yaml")).unwrap();
    files_changed(&mut manager).await;
    assert!(!waits(&manager, "dev"));
    assert!(!manager.unlocks.is_unlocked("dev", &server));
}

// Only the user entry moves: its file has no context at all.
#[tokio::test]
async fn a_user_entry_from_another_file_makes_its_cluster_wait() {
    let plugin = failing_plugin();
    let setup = Setup::with(&[("b.yaml", &config("dev", LOCAL))]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("dev".to_owned());
    let user = format!("users:\n- name: dev-u\n  user:\n{}", plugin.user_yaml());
    setup.put("a.yaml", &user);
    files_changed(&mut manager).await;
    let_run(&mut manager).await;
    assert!(waits(&manager, "dev"));
    assert_eq!(starts(&plugin), 0);
}

// An edit within the file, and the same definition in another file, connect as before.
#[tokio::test]
async fn an_edit_in_place_and_a_renamed_file_do_not_wait() {
    let setup = Setup::with(&[("b.yaml", &config("dev", LOCAL))]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("dev".to_owned());
    manager.unlocks.unlock("dev", LOCAL);
    let connecting = |manager: &ClusterManager| {
        let state = &manager.cluster("dev").unwrap().state;
        matches!(state, ConnectionState::Connecting)
    };

    let folder = setup.folder();
    std::fs::rename(folder.join("b.yaml"), folder.join("a.yaml")).unwrap();
    files_changed(&mut manager).await;
    assert!(connecting(&manager) && manager.write_gate("dev").is_ok());

    setup.put("a.yaml", &config_as("dev", LOCAL, "    token: other\n"));
    files_changed(&mut manager).await;
    assert!(connecting(&manager) && manager.write_gate("dev").is_ok());
}

#[tokio::test]
async fn a_set_member_whose_definition_moves_waits_to_be_connected() {
    let plugin = failing_plugin();
    let setup = Setup::with(&[
        ("b.yaml", &config("dev", LOCAL)),
        ("c.yaml", &config("other", LOCAL)),
    ]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    manager.activate("other".to_owned());
    let both = || vec!["dev".to_owned(), "other".to_owned()];
    manager.set_running_set(both());

    setup.put("a.yaml", &config_as("dev", LOCAL, &plugin.user_yaml()));
    files_changed(&mut manager).await;
    let later = std::time::Instant::now() + Duration::from_secs(3600);
    let stays = |manager: &mut ClusterManager| {
        manager.apply_member("dev", MemberEvent::Tick, later);
        manager.pump_members(later);
        let state = manager.members["dev"].state().clone();
        assert!(matches!(state, MemberState::Failed { .. }), "{state:?}");
        assert_eq!(manager.cluster("dev").unwrap().attempt, 0);
    };
    stays(&mut manager);

    // Its connection asked for by anything but a person ends the same way.
    manager.apply_member("dev", MemberEvent::ConnectionLost, later);
    stays(&mut manager);
    let_run(&mut manager).await;
    assert!(waits(&manager, "dev"));
    assert_eq!(starts(&plugin), 0);

    manager.activate("dev".to_owned());
    let_run(&mut manager).await;
    assert_eq!(starts(&plugin), 1);
}

#[tokio::test]
async fn a_kept_cluster_whose_definition_moves_waits_to_be_confirmed() {
    let setup = Setup::with(&[("b.yaml", &config("dev", LOCAL))]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    let keep = async |manager: &mut ClusterManager| {
        let shown = manager.keep_watching_views()["dev"].definition;
        manager.set_keep_watching("dev".to_owned(), shown).await;
        manager.sync_keep_watching();
    };
    keep(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    assert!(manager.kept_attempt("dev").is_some());

    // The same server with another token: no sign-in command, and still not by itself.
    setup.put("a.yaml", &config_as("dev", LOCAL, "    token: other\n"));
    files_changed(&mut manager).await;
    manager.sync_keep_watching();
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert!(manager.kept_attempt("dev").is_none());

    keep(&mut manager).await;
    assert_eq!(manager.keep_status("dev"), KeepWatching::Watching);
    assert!(manager.kept_attempt("dev").is_some());
}

/// What the watcher reports for `name` written in the folder.
async fn folder_file_changed(manager: &mut ClusterManager, setup: &Setup, name: &str) {
    let changed = Changed {
        folder_files: vec![FolderFile {
            path: setup.folder().join(name),
            rewritten: true,
        }],
        ..Changed::default()
    };
    manager
        .handle_internal(Internal::FilesChanged(changed))
        .await;
}

// Saving a note ends nothing. A note that becomes a kubeconfig, or may be one, does, as any new
// file does.
#[tokio::test]
async fn only_a_file_that_may_give_something_ends_port_forwards() {
    let note = "nothing of the kind\n";
    for (body, ends) in [
        ("another note\n", false),
        ("", false),
        (&*config("new", DEV), true),
        ("clusters: [oops", true),
    ] {
        let setup = Setup::with(&[("a.yaml", &config("dev", DEV)), ("notes.txt", note)]);
        let (mut manager, pin) = setup.loaded().await;
        let ended = manager.forward_for_tests("dev");
        setup.put("notes.txt", body);
        folder_file_changed(&mut manager, &setup, "notes.txt").await;
        assert_eq!(ended.borrow().is_some(), ends, "{body:?}");
        if !ends {
            // Emptied and written again, it is still a file that gives nothing.
            setup.put("notes.txt", note);
            folder_file_changed(&mut manager, &setup, "notes.txt").await;
            assert!(ended.borrow().is_none(), "{body:?}");
            assert_eq!(write(&mut manager, &pin).await, Ok(()));
        }
    }

    let setup = Setup::with(&[("a.yaml", &config("dev", DEV))]);
    let (mut manager, _) = setup.loaded().await;
    let ended = manager.forward_for_tests("dev");
    setup.put("new.txt", note);
    folder_file_changed(&mut manager, &setup, "new.txt").await;
    assert!(ended.borrow().is_some(), "nothing was known of it");
}

// A sign-in command that writes a cache of its own in the folder is not ended by that, so it
// does not start over and write it again.
#[tokio::test]
async fn a_cache_written_in_the_folder_does_not_end_the_sign_in() {
    let plugin = FakePlugin::hanging();
    let cache = "{\"access_token\": \"1\"}";
    let setup = Setup::with(&[
        ("dev.yaml", &config_as("dev", LOCAL, &plugin.user_yaml())),
        ("cache", cache),
    ]);
    let mut manager = setup.manager(false);
    manager.reload_kubeconfig().await;
    allow(&mut manager).await;
    manager.sync_keep_watching();
    let (leader, _) = plugin.wait_started().await;

    for _ in 0..3 {
        setup.put("cache", cache);
        folder_file_changed(&mut manager, &setup, "cache").await;
        manager.sync_keep_watching();
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(live(leader));
    assert_eq!(starts(&plugin), 1);
}
