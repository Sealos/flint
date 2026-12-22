//! UP-06, UP-54 for a folder in `kubeconfig_paths`: a file that appears, goes or breaks in it is
//! judged as a listed file is, by the write gate, open sessions and sign-in consent.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::oneshot;

use super::file_watch::{Watched, classify};
use super::keep_watching::tests::allow;
use super::{Changed, ClusterManager, Internal};
use crate::auth_plugin::tests::FakePlugin;
use crate::handle::CoreConfig;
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
        let (events, _rx) = crate::events::channel();
        let config = CoreConfig {
            config_dir: self.config(),
            settings: load_settings(&self.config()).unwrap(),
            settings_error: None,
            kubeconfig_base: vec![self.dir().join("no-default")],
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
    let consent = manager.keep.consents["dev"].clone();
    let check = manager.launch_check("dev", consent);
    assert!(check.refusal().await.is_ok());

    setup.put("a.yaml", &config_as("dev", local, &new.user_yaml()));
    assert!(check.refusal().await.is_err());
    files_changed(&mut manager).await;
    manager.sync_keep_watching();
    assert!(!manager.keep.consents.contains_key("dev"));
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
    let check = manager.launch_check("dev", manager.keep.consents["dev"].clone());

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
    let changed = |name: &str| classify(&[folder.join(name)], false, &plain).kubeconfig;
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
