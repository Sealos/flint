//! UP-06: an edited definition runs its sign-in program only once the person agrees. The programs
//! are fakes that note each start, so "did not run" is counted.

use std::path::PathBuf;
use std::time::Duration;

use super::keep_watching::tests::{allow, consent, open_set, token_plugin};
use super::late_path_tests::api;
use super::{Changed, ClusterManager, Internal};
use crate::auth_plugin::tests::FakePlugin;
use crate::cluster::SafeErrorText;
use crate::connection::member::MemberState;
use crate::connection::policy::Role;
use crate::handle::{Command, ConnectionState, CoreConfig};
use crate::keep_watching::{KeepWatching, SignIn};
use crate::protection::SessionUnlocks;
use crate::settings::Settings;
use crate::watch::HubRegistry;

const TOKEN: &str = "    token: t\n";
const LIMIT: Duration = Duration::from_secs(30);

/// One kubeconfig file with the contexts `dev` and `other` on an API server that answers.
struct Setup {
    dir: tempfile::TempDir,
    server: String,
}

impl Setup {
    async fn new() -> Self {
        Setup {
            dir: tempfile::tempdir().unwrap(),
            server: api().await,
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("kubeconfig")
    }

    /// The file with `user` (YAML) as `dev`'s user entry.
    fn yaml(&self, user: &str) -> String {
        let server = &self.server;
        format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    server: {server}\n\
             users:\n- name: u\n  user:\n{user}- name: s\n  user:\n{TOKEN}\
             contexts:\n- name: dev\n  context:\n    cluster: c\n    user: u\n\
             - name: other\n  context:\n    cluster: c\n    user: s\n"
        )
    }

    /// A manager on the file with `user`, with nothing selected.
    async fn manager(&self, user: &str) -> ClusterManager {
        std::fs::write(self.path(), self.yaml(user)).unwrap();
        let (events, _rx) = crate::events::channel();
        let config = CoreConfig {
            config_dir: self.dir.path().join("flint"),
            settings: Settings::default(),
            settings_error: None,
            kubeconfig_base: vec![self.path()],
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
        manager
    }

    /// [`Self::manager`] with `dev` selected and connected.
    async fn connected(&self, user: &str) -> ClusterManager {
        let mut manager = self.manager(user).await;
        manager.activate("dev".to_owned());
        run_until(&mut manager, "connected", connected).await;
        manager
    }

    /// Writes `text` to the file, as the watcher reports it.
    async fn write(&self, manager: &mut ClusterManager, text: &str) {
        std::fs::write(self.path(), text).unwrap();
        let changed = Changed {
            kubeconfig: true,
            kubeconfig_rewritten: true,
            ..Changed::default()
        };
        manager
            .handle_internal(Internal::FilesChanged(changed))
            .await;
        sync(manager);
    }

    /// Gives `dev` the user entry `user`.
    async fn edit(&self, manager: &mut ClusterManager, user: &str) {
        self.write(manager, &self.yaml(user)).await;
    }
}

fn sync(manager: &mut ClusterManager) {
    manager.sync_keep_watching();
    manager.sync_selected_retry();
}

/// Handles the manager's messages as its loop does, until `done`.
async fn run_until(
    manager: &mut ClusterManager,
    what: &str,
    done: impl Fn(&ClusterManager) -> bool,
) {
    let mut internal = manager.internal_rx.take().unwrap();
    let deadline = tokio::time::Instant::now() + LIMIT;
    sync(manager);
    while !done(manager) {
        let message = tokio::time::timeout_at(deadline, internal.recv()).await;
        let Ok(Some(message)) = message else {
            panic!("not {what} in time: {:?}", state(manager));
        };
        manager.handle_internal(message).await;
        sync(manager);
    }
    manager.internal_rx = Some(internal);
}

/// Long enough for a program started by mistake to note its start, on a busy machine too: one that
/// is meant to run takes a small part of it ([`run_until`]).
const LATE: Duration = Duration::from_secs(2);

/// Lets anything that was started run for a while.
async fn let_run(manager: &mut ClusterManager) {
    let mut internal = manager.internal_rx.take().unwrap();
    let until = tokio::time::Instant::now() + LATE;
    while let Ok(Some(message)) = tokio::time::timeout_at(until, internal.recv()).await {
        manager.handle_internal(message).await;
        sync(manager);
    }
    manager.internal_rx = Some(internal);
}

fn state(manager: &ClusterManager) -> &ConnectionState {
    &manager.cluster("dev").unwrap().state
}

fn connected(manager: &ClusterManager) -> bool {
    matches!(state(manager), ConnectionState::Connected(_))
}

/// What `dev` asks, if it does.
fn question(manager: &ClusterManager) -> Option<&SafeErrorText> {
    match state(manager) {
        ConnectionState::Failed(why) if why.waits_for_connect() => Some(why),
        _ => None,
    }
}

/// The command `dev`'s question names.
fn asked_command(manager: &ClusterManager) -> Option<&str> {
    question(manager)?.command()
}

/// A click on Connect under the question on show now.
fn answer(manager: &ClusterManager) -> Command {
    let slot = manager.cluster("dev").unwrap();
    Command::ActivateShown {
        cluster: "dev".to_owned(),
        generation: slot.generation,
        fingerprint: slot.fingerprint,
    }
}

fn command_of(plugin: &FakePlugin) -> String {
    plugin.path().display().to_string()
}

/// A plugin that notes each start and gives no credential.
fn failing_plugin() -> FakePlugin {
    FakePlugin::new("echo $$ >> \"$PLUGIN_DIR/starts\"\nexit 1\n")
}

// Whatever `dev` signed in with before, a program its new definition names runs on the click alone.
#[tokio::test]
async fn an_edit_to_a_program_asks_and_runs_nothing_until_the_click() {
    let old = token_plugin();
    for before in [TOKEN.to_owned(), old.user_yaml()] {
        let new = token_plugin();
        let setup = Setup::new().await;
        let mut manager = setup.connected(&before).await;
        let ran = old.starts().len();

        setup.edit(&mut manager, &new.user_yaml()).await;
        assert!(manager.cluster("dev").unwrap().client.is_none(), "ended");
        assert_eq!(asked_command(&manager), Some(&*command_of(&new)));
        let text = question(&manager).unwrap().to_string();
        assert!(text.contains("runs plugin to sign in"), "{text}");

        // Nothing but a selection is an answer: not more loads, nor a request for its client.
        setup.edit(&mut manager, &new.user_yaml()).await;
        manager.ensure_connected("dev");
        manager.reconnect_active("dev");
        let slot = manager.cluster("dev").unwrap();
        let (shown, generation) = (
            slot.summary(&manager.contexts, false, false),
            slot.generation,
        );
        let opened = manager.activate_pinned("dev".to_owned(), &shown.read_pin(), generation, 0);
        assert!(opened.is_ok(), "what it lists can be opened");
        let_run(&mut manager).await;
        assert!(question(&manager).is_some());
        assert_eq!((new.starts().len(), old.starts().len()), (0, ran));

        let click = answer(&manager);
        manager.handle_command(click).await;
        run_until(&mut manager, "connected", connected).await;
        assert_eq!((new.starts().len(), old.starts().len()), (1, ran));
    }
}

// A click answers for the definition it was made on. Another edit first, and it runs nothing.
#[tokio::test]
async fn a_click_on_an_older_question_is_refused() {
    let (second, third) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    setup.edit(&mut manager, &second.user_yaml()).await;
    let old_click = answer(&manager);

    setup.edit(&mut manager, &third.user_yaml()).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&third)));
    manager.handle_command(old_click.clone()).await;
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&third)));

    // Back on the definition the click was made on: it is another question, asked again.
    setup.edit(&mut manager, &second.user_yaml()).await;
    manager.handle_command(old_click).await;
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&second)));
    assert_eq!((second.starts().len(), third.starts().len()), (0, 0));
}

// The same program with other arguments, environment or server is another definition.
#[tokio::test]
async fn any_change_of_the_definition_asks() {
    let plugin = token_plugin();
    let user = plugin.user_yaml();
    let setup = Setup::new().await;
    let more = [
        setup.yaml(&format!("{user}      args: [\"login\"]\n")),
        setup.yaml(&format!("{user}      - name: MORE\n        value: x\n")),
        setup.yaml(&user).replace(&setup.server, &api().await),
    ];
    for text in more {
        let mut manager = setup.connected(&user).await;
        let ran = plugin.starts().len();
        setup.write(&mut manager, &text).await;
        let_run(&mut manager).await;
        assert!(question(&manager).is_some(), "{text}");
        assert_eq!(plugin.starts().len(), ran);
    }
}

// Back on exactly the definition that was connected, it connects by itself, as its program ran on
// it already.
#[tokio::test]
async fn an_edit_undone_connects_again_by_itself() {
    let (first, second, third) = (token_plugin(), token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(&first.user_yaml()).await;
    setup.edit(&mut manager, &second.user_yaml()).await;
    setup.edit(&mut manager, &third.user_yaml()).await;
    assert!(question(&manager).is_some());

    setup.edit(&mut manager, &first.user_yaml()).await;
    assert!(question(&manager).is_none());
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(first.starts().len(), 2);
    assert_eq!((second.starts().len(), third.starts().len()), (0, 0));
}

// One that never signed in is asked about when an edit brings it back.
#[tokio::test]
async fn an_edit_undone_to_a_definition_that_never_connected_asks() {
    let (first, second) = (failing_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.manager(&first.user_yaml()).await;
    manager.activate("dev".to_owned());
    let failed = |m: &ClusterManager| matches!(state(m), ConnectionState::Failed(_));
    run_until(&mut manager, "failed", failed).await;
    setup.edit(&mut manager, &second.user_yaml()).await;
    assert!(question(&manager).is_some());

    setup.edit(&mut manager, &first.user_yaml()).await;
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&first)));
    assert_eq!((first.starts().len(), second.starts().len()), (1, 0));
}

// A definition that runs nothing connects by itself, also when it ends a question. From there, the
// program before is a changed definition like any other.
#[tokio::test]
async fn a_definition_without_a_program_connects_by_itself() {
    let (first, second) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(&first.user_yaml()).await;
    setup.edit(&mut manager, TOKEN).await;
    run_until(&mut manager, "connected", connected).await;

    setup.edit(&mut manager, &second.user_yaml()).await;
    assert!(question(&manager).is_some());
    setup.edit(&mut manager, "    token: another\n").await;
    run_until(&mut manager, "connected", connected).await;

    setup.edit(&mut manager, &first.user_yaml()).await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    assert_eq!((first.starts().len(), second.starts().len()), (1, 0));
}

#[tokio::test]
async fn an_edit_elsewhere_in_the_file_changes_nothing() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(&plugin.user_yaml()).await;
    let generation = manager.cluster("dev").unwrap().generation;
    let yaml = setup.yaml(&plugin.user_yaml());
    for text in [
        format!("# a comment\n{yaml}"),
        format!("{yaml}current-context: other\n"),
        yaml.replace(TOKEN, "    token: another\n"),
        format!("{yaml}- name: third\n  context:\n    cluster: c\n    user: s\n"),
    ] {
        setup.write(&mut manager, &text).await;
        let_run(&mut manager).await;
        assert!(connected(&manager), "{text}");
        assert_eq!(manager.cluster("dev").unwrap().generation, generation);
    }
    assert_eq!(plugin.starts().len(), 1);
}

// A slot made under another proxy setting is replaced by the next load, on the same definition.
#[tokio::test]
async fn a_changed_proxy_setting_does_not_ask() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(&plugin.user_yaml()).await;
    let slot = manager.cluster_mut("dev").unwrap();
    let generation = slot.generation;
    slot.proxy_generation = slot.proxy_generation.wrapping_add(1);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    assert_ne!(manager.cluster("dev").unwrap().generation, generation);
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(plugin.starts().len(), 2);
}

// A question is not a definition's change under another proxy: both at once still ask.
#[tokio::test]
async fn a_changed_proxy_setting_ends_no_question() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    let old_click = answer(&manager);
    let slot = manager.cluster_mut("dev").unwrap();
    slot.proxy_generation = slot.proxy_generation.wrapping_add(1);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    manager.handle_command(old_click).await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    assert_eq!(plugin.starts().len(), 0);
}

// While the file can't be read nothing is judged, and what it says once it can is.
#[tokio::test]
async fn a_program_that_shows_up_after_an_unreadable_file_asks() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    for broken in ["clusters: [oops", "clusters:\n- name: [\n\"cut"] {
        setup.write(&mut manager, broken).await;
        assert!(connected(&manager), "{broken}: reading goes on");
    }
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    let click = answer(&manager);

    // Unreadable again under the question: the click connects nothing until it can be read.
    setup.write(&mut manager, "clusters: [oops").await;
    manager.handle_command(click).await;
    let_run(&mut manager).await;
    assert_eq!(plugin.starts().len(), 0);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    assert_eq!(plugin.starts().len(), 0);
}

// A definition a later file gives while the first can't be read is no answer to anything, and one
// chosen in that time is the one last confirmed.
#[tokio::test]
async fn selecting_during_a_pause_agrees_to_the_confirmed_definition_only() {
    let (first, fallback) = (token_plugin(), token_plugin());
    for removed in [false, true] {
        let setup = Setup::new().await;
        let later = setup.dir.path().join("later");
        std::fs::write(&later, setup.yaml(&fallback.user_yaml())).unwrap();
        let mut manager = setup.manager(&first.user_yaml()).await;
        manager.kubeconfig_paths.push(later);
        manager.reload_kubeconfig().await;
        let ran = first.starts().len();

        setup.write(&mut manager, "clusters: [oops").await;
        assert!(manager.paused("dev"));
        manager.activate("dev".to_owned());
        let paused_click = answer(&manager);
        let_run(&mut manager).await;
        assert_eq!((first.starts().len(), fallback.starts().len()), (ran, 0));

        if removed {
            // Now the later file's definition is the only one, which nobody chose.
            let none = "apiVersion: v1\nkind: Config\n";
            setup.write(&mut manager, none).await;
            let_run(&mut manager).await;
            assert_eq!(asked_command(&manager), Some(&*command_of(&fallback)));
            // Made before the question came up, on the same definition: no answer to it.
            manager.handle_command(paused_click).await;
            let_run(&mut manager).await;
            assert!(question(&manager).is_some());
        } else {
            setup.edit(&mut manager, &first.user_yaml()).await;
            run_until(&mut manager, "connected", connected).await;
        }
        assert_eq!(fallback.starts().len(), 0);
    }
}

// Selecting another cluster leaves the question, and selecting this one again connects it, as
// selecting any cluster does.
#[tokio::test]
async fn selecting_from_another_cluster_connects() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    manager.activate("other".to_owned());
    assert!(matches!(state(&manager), ConnectionState::Disconnected));
    let_run(&mut manager).await;
    assert_eq!(manager.active.as_deref(), Some("other"));
    assert_eq!(plugin.starts().len(), 0);

    manager.activate("dev".to_owned());
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(plugin.starts().len(), 1);
}

// A cluster whose retries an edit ended waits to be selected. A question that comes and goes in
// between does not connect it.
#[tokio::test]
async fn a_cluster_that_waited_already_waits_on_after_a_question() {
    let second = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected("    token: before\n").await;
    manager.retry_replaced("dev");

    setup.edit(&mut manager, &second.user_yaml()).await;
    assert!(question(&manager).is_some());
    setup.edit(&mut manager, TOKEN).await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_none());
    assert!(matches!(state(&manager), ConnectionState::Failed(_)));
    assert_eq!(second.starts().len(), 0);
}

// So does the open set's member of it, which names no program once the question is gone.
#[tokio::test]
async fn a_member_that_waited_already_names_no_program_after_a_question() {
    let second = token_plugin();
    for left in [false, true] {
        let setup = Setup::new().await;
        let mut manager = setup.connected("    token: before\n").await;
        open_set(&mut manager);
        manager.retry_replaced("dev");
        setup.edit(&mut manager, &second.user_yaml()).await;
        assert!(question(&manager).is_some() && manager.member_asks("dev"));

        if left {
            manager.activate("other".to_owned());
        } else {
            setup.edit(&mut manager, TOKEN).await;
        }
        let_run(&mut manager).await;
        let ConnectionState::Failed(why) = state(&manager) else {
            panic!("it waits on: {:?}", state(&manager));
        };
        assert!(!why.waits_for_connect() && why.command().is_none());
        let member = manager.members["dev"].state();
        assert!(
            matches!(member, MemberState::Failed { error, .. } if error == why),
            "left: {left}, {member:?}"
        );
        assert_eq!(second.starts().len(), 0);
    }
}

// Its consent ends with the definition, as before, and that is asked for where it always is. The
// one question here is the selected cluster's.
#[tokio::test]
async fn a_kept_cluster_asks_once_and_keeps_its_consent_apart() {
    let (first, second) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(&first.user_yaml()).await;
    allow(&mut manager).await;
    sync(&mut manager);
    assert!(consent(&manager).is_some());

    setup.edit(&mut manager, &second.user_yaml()).await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    assert!(consent(&manager).is_none());
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(second.starts().len(), 0);

    let click = answer(&manager);
    manager.handle_command(click).await;
    run_until(&mut manager, "connected", connected).await;
    assert!(consent(&manager).is_none(), "the click allows one sign-in");
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
}

// In the background a changed definition runs nothing and asks nothing new: its consent is void.
#[tokio::test]
async fn a_kept_cluster_in_the_background_only_needs_confirming() {
    let (first, second) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.manager(&first.user_yaml()).await;
    manager.activate("other".to_owned());
    allow(&mut manager).await;
    let_run(&mut manager).await;
    assert_eq!(first.starts().len(), 1, "watched under its consent");

    setup.edit(&mut manager, &second.user_yaml()).await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_none());
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    assert_eq!(second.starts().len(), 0);
}

// The selected member of an open set asks too, whatever the set does, and one left with its
// question waits for a sign-in as any member in the background.
#[tokio::test]
async fn a_set_member_asks_while_selected() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    open_set(&mut manager);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    let later = std::time::Instant::now() + Duration::from_secs(3600);
    manager.tick_members(later);
    manager.request_member_attempt("dev");
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    let member = manager.members["dev"].state();
    assert!(matches!(member, MemberState::Failed { .. }), "{member:?}");

    manager.activate("other".to_owned());
    manager.pump_members(later);
    let_run(&mut manager).await;
    let member = manager.members["dev"].state();
    assert!(
        matches!(member, MemberState::SignInNeeded { .. }),
        "{member:?}"
    );
    assert_eq!(plugin.starts().len(), 0);

    manager.activate("dev".to_owned());
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(plugin.starts().len(), 1);
    assert_eq!(*manager.members["dev"].state(), MemberState::Live);
}

#[tokio::test]
async fn an_answered_member_is_live_again() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    open_set(&mut manager);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    assert!(question(&manager).is_some());
    let click = answer(&manager);
    manager.handle_command(click).await;
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(*manager.members["dev"].state(), MemberState::Live);
    assert_eq!(plugin.starts().len(), 1);
}

// An auth provider's command is a program too, and a secret in it is hidden.
#[tokio::test]
async fn the_question_names_the_command_and_hides_secrets() {
    let exec = "    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      command: \
                /opt/tools/login\n      interactiveMode: Never\n      args: [\"--account\", \"a\\nb\", \
                \"--token\", \"hunter2\", \"--password=hunter2\"]\n";
    let provider = "    auth-provider:\n      name: gcp\n      config:\n        cmd-path: \
                    /opt/tools/login\n        cmd-args: get --secret hunter2\n";
    for (user, command) in [
        (
            exec,
            "/opt/tools/login --account a\\u{a}b --token [hidden] --password=[hidden]",
        ),
        (provider, "/opt/tools/login get --secret [hidden]"),
    ] {
        let setup = Setup::new().await;
        let mut manager = setup.connected(TOKEN).await;
        setup.edit(&mut manager, user).await;
        let_run(&mut manager).await;
        assert_eq!(asked_command(&manager), Some(command));
        let text = question(&manager).unwrap().to_string();
        assert!(text.contains("runs login to sign in"), "{text}");
    }
}

/// Selects `id` as the front end does for something it lists, or to put a selection back: pinned
/// to the slot shown at `generation`.
fn activate_as_shown(manager: &mut ClusterManager, id: &str, generation: u64) -> bool {
    let slot = manager.cluster(id).unwrap();
    let pin = slot.summary(&manager.contexts, false, false).read_pin();
    manager
        .activate_pinned(id.to_owned(), &pin, generation, 0)
        .is_ok()
}

// The front end selects another cluster and puts the selection back. That is no choice of the
// person: the cluster is selected again with its question, however often that happens.
#[tokio::test]
async fn a_selection_put_back_is_no_answer() {
    for before in [TOKEN.to_owned(), token_plugin().user_yaml()] {
        let plugin = token_plugin();
        let setup = Setup::new().await;
        let mut manager = setup.connected(&before).await;
        setup.edit(&mut manager, &plugin.user_yaml()).await;
        let shown = manager.cluster("dev").unwrap().generation;
        let other = manager.cluster("other").unwrap().generation;

        for _ in 0..2 {
            assert!(activate_as_shown(&mut manager, "other", other));
            assert!(question(&manager).is_none(), "not selected");
            assert!(activate_as_shown(&mut manager, "dev", shown));
            let_run(&mut manager).await;
            assert_eq!(manager.active.as_deref(), Some("dev"));
            assert_eq!(asked_command(&manager), Some(&*command_of(&plugin)));
            assert_eq!(plugin.starts().len(), 0);
        }

        let click = answer(&manager);
        manager.handle_command(click).await;
        run_until(&mut manager, "connected", connected).await;
        assert_eq!(plugin.starts().len(), 1);

        // Answered, it is a cluster like any other: put back, it stays connected or connects.
        assert!(activate_as_shown(&mut manager, "other", other));
        assert!(activate_as_shown(&mut manager, "dev", shown));
        run_until(&mut manager, "connected", connected).await;
    }
}

// The same through a member of an open set, whose own attempts must not answer either.
#[tokio::test]
async fn a_member_put_back_is_no_answer() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    open_set(&mut manager);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    let shown = manager.cluster("dev").unwrap().generation;
    let other = manager.cluster("other").unwrap().generation;
    assert!(activate_as_shown(&mut manager, "other", other));
    let_run(&mut manager).await;
    assert!(activate_as_shown(&mut manager, "dev", shown));
    manager.tick_members(std::time::Instant::now() + Duration::from_secs(3600));
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    assert_eq!(plugin.starts().len(), 0);
}

// An edit undone while another cluster was selected still connects by itself once it is back.
#[tokio::test]
async fn a_selection_put_back_on_the_definition_that_ran_connects() {
    let (first, second) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(&first.user_yaml()).await;
    setup.edit(&mut manager, &second.user_yaml()).await;
    manager.activate("other".to_owned());
    setup.edit(&mut manager, &first.user_yaml()).await;
    let shown = manager.cluster("dev").unwrap().generation;
    assert!(activate_as_shown(&mut manager, "dev", shown));
    run_until(&mut manager, "connected", connected).await;
    assert_eq!((first.starts().len(), second.starts().len()), (2, 0));
}

/// An auth provider `name` with `config`, as a user entry.
fn provider(name: &str, config: &[(&str, &str)]) -> String {
    let config: String = config
        .iter()
        .map(|(key, value)| format!("        {key}: '{value}'\n"))
        .collect();
    format!("    auth-provider:\n      name: {name}\n      config:\n{config}")
}

// Only an entry whose sign-in runs a program asks. A provider that uses its own token and a missing
// user connect, one Flint can't use fails with its error, all as before, and a token rewritten in the entry, as
// `kubectl` does at each refresh, interrupts nothing.
#[tokio::test]
async fn an_entry_that_runs_no_program_does_not_ask() {
    let setup = Setup::new().await;
    let missing = setup
        .yaml(TOKEN)
        .replace("    user: u\n", "    user: gone\n");
    let expired = ("expiry", "2020-01-01T00:00:00Z");
    let command = ("cmd-path", "/opt/tools/login");
    for (text, connects) in [
        (setup.yaml(&provider("oidc", &[("id-token", "b")])), true),
        (
            setup.yaml(&provider("oidc", &[("id-token", "b"), command])),
            true,
        ),
        (
            setup.yaml(&provider("gcp", &[("id-token", "b"), command])),
            true,
        ),
        (setup.yaml(&provider("oidc", &[("client-id", "b")])), false),
        (setup.yaml(&provider("azure", &[command])), false),
        (setup.yaml(&provider("gcp", &[("scopes", "b")])), false),
        (
            setup.yaml(&provider(
                "gcp",
                &[("access-token", "b"), ("expiry", "soon"), command],
            )),
            false,
        ),
        // kube goes on without a credential, as `kubectl` does.
        (missing, true),
    ] {
        let mut manager = setup
            .connected(&provider("oidc", &[("id-token", "a")]))
            .await;
        setup.write(&mut manager, &text).await;
        assert!(question(&manager).is_none(), "{text}");
        if connects {
            run_until(&mut manager, "connected", connected).await;
        } else {
            let failed = |m: &ClusterManager| matches!(state(m), ConnectionState::Failed(_));
            run_until(&mut manager, "failed", failed).await;
            assert!(question(&manager).is_none(), "{text}");
        }
    }
    // A cached token is used only until it expires, and then the command runs.
    for config in [
        &[command][..],
        &[("access-token", "b"), expired, command],
        &[
            ("access-token", "b"),
            ("expiry", "2999-01-01T00:00:00Z"),
            command,
        ],
    ] {
        let mut manager = setup.connected(TOKEN).await;
        setup.edit(&mut manager, &provider("gcp", config)).await;
        assert_eq!(asked_command(&manager), Some("/opt/tools/login"));
    }
}

// What the entry sets for its program is named, never quoted.
#[tokio::test]
async fn the_question_names_the_variables_the_entry_sets() {
    let plugin = token_plugin();
    let user = plugin.user_yaml();
    let more = "      - name: \"AWS\\nPROFILE\"\n        value: hunter2\n      \
                - name: SECRET=hunter2\n        value: hunter2\n";
    let setup = Setup::new().await;
    let mut manager = setup.connected(&user).await;
    setup.edit(&mut manager, &format!("{user}{more}")).await;
    let asked = question(&manager).unwrap();
    assert_eq!(
        asked.variables(),
        ["PLUGIN_DIR", "AWS\\u{a}PROFILE", "SECRET"]
    );
    assert_eq!(asked.command(), Some(&*command_of(&plugin)), "unchanged");
    assert!(!format!("{asked:?}").contains("hunter2"));
}

// The definition and the proxy setting change in one load: the definition is asked about.
#[tokio::test]
async fn a_definition_changed_with_the_proxy_setting_asks() {
    let (first, second) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(&first.user_yaml()).await;
    let slot = manager.cluster_mut("dev").unwrap();
    slot.proxy_generation = slot.proxy_generation.wrapping_add(1);
    setup.edit(&mut manager, &second.user_yaml()).await;
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&second)));
    assert_eq!((first.starts().len(), second.starts().len()), (1, 0));
}

// While the file that asks can't be read, the cluster shows that and no question, also where a
// later file gives it another server. No click or selection in that time is an answer, and the
// question is back with the file, for the definition then in it.
#[tokio::test]
async fn an_unreadable_file_hides_the_question_until_it_is_back() {
    let (second, third, fallback) = (token_plugin(), token_plugin(), token_plugin());
    for later_file in [false, true] {
        let setup = Setup::new().await;
        let mut manager = setup.manager(TOKEN).await;
        if later_file {
            let later = setup.dir.path().join("later");
            let elsewhere = setup
                .yaml(&fallback.user_yaml())
                .replace(&setup.server, &api().await);
            std::fs::write(&later, elsewhere).unwrap();
            manager.kubeconfig_paths.push(later);
            manager.reload_kubeconfig().await;
        }
        manager.activate("dev".to_owned());
        run_until(&mut manager, "connected", connected).await;
        setup.edit(&mut manager, &second.user_yaml()).await;
        let asked = answer(&manager);

        let hidden = |manager: &ClusterManager| {
            assert!(manager.paused("dev"));
            assert_eq!(*state(manager), ConnectionState::AwaitingConfirmation);
        };
        setup.write(&mut manager, "clusters: [oops").await;
        hidden(&manager);
        for click in [asked, answer(&manager), Command::Activate("dev".to_owned())] {
            manager.handle_command(click).await;
            hidden(&manager);
        }
        manager.activate("other".to_owned());
        manager.activate("dev".to_owned());
        hidden(&manager);
        // Another load that changes nothing about that.
        setup.write(&mut manager, "clusters: [oops, again").await;
        let_run(&mut manager).await;
        hidden(&manager);

        setup.edit(&mut manager, &second.user_yaml()).await;
        assert_eq!(asked_command(&manager), Some(&*command_of(&second)));
        setup.write(&mut manager, "clusters: [oops").await;
        hidden(&manager);
        setup.edit(&mut manager, &third.user_yaml()).await;
        let_run(&mut manager).await;
        assert_eq!(asked_command(&manager), Some(&*command_of(&third)));

        // Back without a program, it ends as any question does.
        setup.write(&mut manager, "clusters: [oops").await;
        setup.edit(&mut manager, TOKEN).await;
        run_until(&mut manager, "connected", connected).await;
        for plugin in [&second, &third, &fallback] {
            assert_eq!(plugin.starts().len(), 0);
        }
    }
}

const BROKEN: &str = "clusters: [oops";

/// [`activate_as_shown`] as the front end asks for it now, after any disconnect.
fn put_back(manager: &mut ClusterManager, id: &str) -> bool {
    let slot = manager.cluster(id).unwrap();
    let (generation, asked) = (slot.generation, manager.disconnects.count.of(id));
    let pin = slot.summary(&manager.contexts, false, false).read_pin();
    manager
        .activate_pinned(id.to_owned(), &pin, generation, asked)
        .is_ok()
}

// Going over another cluster while the file can't be read, however often, answers nothing: the
// question is back with the file.
#[tokio::test]
async fn a_detour_while_the_file_is_unreadable_is_no_answer() {
    for clicks in [
        &["other", "dev", "dev"][..],
        &["other", "dev", "other", "dev"],
    ] {
        let plugin = token_plugin();
        let setup = Setup::new().await;
        let mut manager = setup.connected(TOKEN).await;
        setup.edit(&mut manager, &plugin.user_yaml()).await;
        setup.write(&mut manager, BROKEN).await;
        for id in clicks {
            let click = Command::Activate((*id).to_owned());
            manager.handle_command(click).await;
        }
        setup.edit(&mut manager, &plugin.user_yaml()).await;
        let_run(&mut manager).await;
        assert_eq!(asked_command(&manager), Some(&*command_of(&plugin)));
        assert_eq!(plugin.starts().len(), 0, "{clicks:?}");

        // Now that it can be read, it is one.
        manager.activate("other".to_owned());
        manager.activate("dev".to_owned());
        run_until(&mut manager, "connected", connected).await;
        assert_eq!(plugin.starts().len(), 1);
    }
}

// A cluster disconnected or gone while it asked still asks, whatever was selected since.
#[tokio::test]
async fn neither_a_disconnect_nor_a_removal_answers() {
    for removed in [false, true] {
        let plugin = token_plugin();
        let setup = Setup::new().await;
        let mut manager = setup.connected(TOKEN).await;
        setup.edit(&mut manager, &plugin.user_yaml()).await;
        if removed {
            let whole = setup.yaml(&plugin.user_yaml());
            let without =
                whole.replace("- name: dev\n  context:\n    cluster: c\n    user: u\n", "");
            assert_ne!(whole, without);
            setup.write(&mut manager, &without).await;
            assert!(manager.cluster("dev").is_none());
        } else {
            manager.disconnect_cluster("dev".to_owned()).await;
        }
        for _ in 0..2 {
            manager.activate("other".to_owned());
        }
        setup.edit(&mut manager, &plugin.user_yaml()).await;
        assert!(put_back(&mut manager, "dev"));
        let_run(&mut manager).await;
        assert_eq!(asked_command(&manager), Some(&*command_of(&plugin)));
        assert_eq!(plugin.starts().len(), 0, "removed: {removed}");
    }
}

// A cluster edited while another one was selected was never asked about. An alert or a problem
// opened on it is no answer all the same.
#[tokio::test]
async fn an_edit_in_the_background_asks_once_it_is_opened() {
    let (first, second) = (token_plugin(), token_plugin());
    let setup = Setup::new().await;
    let mut manager = setup.connected(&first.user_yaml()).await;
    manager.activate("other".to_owned());
    setup.edit(&mut manager, &second.user_yaml()).await;
    assert!(put_back(&mut manager, "dev"));
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&second)));

    // Nor is the second click of two that selected it before the edit.
    manager
        .handle_command(Command::Activate("dev".to_owned()))
        .await;
    let_run(&mut manager).await;
    assert!(question(&manager).is_some());
    assert_eq!((first.starts().len(), second.starts().len()), (1, 0));
}

// Only an empty name runs nothing. One of spaces alone is a program like any other.
#[tokio::test]
async fn a_program_named_with_spaces_alone_asks() {
    let exec = |name: &str| {
        format!(
            "    exec:\n      apiVersion: client.authentication.k8s.io/v1\n      command: \"{name}\"\n      \
             interactiveMode: Never\n      args: [\"login\"]\n"
        )
    };
    let path = |name| provider("gcp", &[("cmd-path", name), ("cmd-args", "login")]);
    let setup = Setup::new().await;
    for (user, shown) in [
        (exec(" "), Some("\" \" login")),
        (path(" "), Some("\" \" login")),
        (exec("tool "), Some("\"tool \" login")),
        (exec(""), None),
        (path(""), None),
    ] {
        let mut manager = setup.connected(TOKEN).await;
        setup.edit(&mut manager, &user).await;
        assert_eq!(asked_command(&manager), shown, "{user}");
        if user.contains("\" \"") {
            let text = question(&manager).unwrap().to_string();
            assert!(text.contains("runs a program to sign in"), "{text}");
            // The background goes on refusing it.
            let background = manager.sign_in("dev");
            assert!(!matches!(*background, SignIn::Plugin(_) | SignIn::Static));
        }
    }
}

// Put back while its own attempt in the background is still on its way to the program: that attempt
// does not become the selected cluster's.
#[tokio::test]
async fn an_attempt_under_way_when_a_member_is_put_back_runs_nothing() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    open_set(&mut manager);
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    assert!(put_back(&mut manager, "other"));
    manager.pump_members(std::time::Instant::now() + Duration::from_secs(3600));
    assert!(matches!(state(&manager), ConnectionState::Connecting));

    assert!(put_back(&mut manager, "dev"));
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&plugin)));
    assert_eq!(plugin.starts().len(), 0);

    let click = answer(&manager);
    manager.handle_command(click).await;
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(plugin.starts().len(), 1);
    assert_eq!(*manager.members["dev"].state(), MemberState::Live);
}

// The same for the attempt an open log tab starts for a cluster edited in the background.
#[tokio::test]
async fn an_attempt_a_log_tab_started_runs_nothing_once_its_cluster_is_put_back() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    manager.activate("other".to_owned());
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    let pin = manager.session_pin("dev");
    assert!(manager.log_client("dev", &pin).is_err());
    assert!(matches!(state(&manager), ConnectionState::Connecting));

    assert!(put_back(&mut manager, "dev"));
    let_run(&mut manager).await;
    assert_eq!(asked_command(&manager), Some(&*command_of(&plugin)));
    assert_eq!(plugin.starts().len(), 0);
}

// A background attempt under consent for exactly the new definition is one the person agreed to. Its
// program runs already, so it goes on, and once it is up the cluster is selected like any other.
#[tokio::test]
async fn a_consented_attempt_under_way_goes_on_when_its_cluster_is_selected() {
    let plugin = token_plugin();
    let setup = Setup::new().await;
    let mut manager = setup.connected(TOKEN).await;
    manager.activate("other".to_owned());
    setup.edit(&mut manager, &plugin.user_yaml()).await;
    allow(&mut manager).await;
    open_set(&mut manager);
    manager.pump_members(std::time::Instant::now() + Duration::from_secs(3600));
    let launched = |manager: &ClusterManager| {
        let access = &manager.cluster("dev").unwrap().access;
        access.unattended() && access.launched()
    };
    run_until(&mut manager, "started", launched).await;
    assert!(put_back(&mut manager, "dev"));
    run_until(&mut manager, "connected", connected).await;
    assert_eq!(plugin.starts().len(), 1);
    assert_eq!(manager.connection_role("dev"), Role::Foreground);
}
