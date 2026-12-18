//! Several watched clusters signing in as one queue: what one click runs, and what ends it.

use std::time::{Duration, Instant};

use super::super::ClusterManager;
use super::super::keep_watching::KeptConnectError;
use super::super::keep_watching::tests::{land_kept_through, manager_on_users, sync};
use crate::auth_plugin::tests::FakePlugin;
use crate::cluster::SafeErrorText;
use crate::handle::Command;
use crate::keep_watching::{
    BackgroundSignIn, KeepWatching, SignInQueueView, SignInResult, SignInTarget,
};

const SERVER: &str = "http://127.0.0.1:1";

/// `dev` and `two` sign in with one exec definition, `three` with the same program run another
/// way. All are kept watching and wait for a sign-in; `other` is selected. The plugin never
/// answers, so a run lasts until the test lands or fails its connection.
async fn waiting_three(plugin: &FakePlugin, config_dir: std::path::PathBuf) -> ClusterManager {
    let context = |name: &str, user: &str| {
        format!("- name: {name}\n  context:\n    cluster: c\n    user: {user}\n")
    };
    let another = format!(
        "- name: v\n  user:\n{}      args: [another]\n",
        plugin.user_yaml()
    );
    let more = [
        context("two", "u"),
        context("three", "v"),
        context("other", "s"),
    ]
    .concat();
    let (mut manager, _) = manager_on_users(plugin, config_dir, &another, &more);
    manager.active = Some("other".to_owned());
    manager.sync_roles();
    for id in ["dev", "two", "three"] {
        let definition = manager.keep_watching_views()[id].definition;
        manager.set_keep_watching(id.to_owned(), definition).await;
        sync(&mut manager);
        assert_eq!(manager.keep_status(id), KeepWatching::NeedsConfirming);
    }
    manager
}

fn target(manager: &ClusterManager, id: &str) -> SignInTarget {
    let view = &manager.keep_watching_views()[id];
    SignInTarget {
        cluster: id.to_owned(),
        server: SERVER.to_owned(),
        definition: view.definition,
        shown: view.shown_sign_in,
    }
}

fn start(manager: &mut ClusterManager, ids: &[&str]) -> Result<(), String> {
    let targets = ids
        .iter()
        .map(|id| (target(manager, id), manager.kept_grants().revocations(id)))
        .collect();
    let started = manager.start_sign_ins(targets, Instant::now());
    sync(manager);
    started
}

fn view(manager: &ClusterManager) -> SignInQueueView {
    manager.sign_in_queue_view().expect("a queue")
}

fn asked(manager: &ClusterManager) -> Vec<String> {
    let asks = view(manager).asks;
    asks.map(|ask| ask.targets.into_iter().map(|t| t.cluster).collect())
        .unwrap_or_default()
}

async fn land(manager: &mut ClusterManager, id: &str) {
    land_kept_through(manager, id, "other").await;
    sync(manager);
}

fn fail(manager: &mut ClusterManager, id: &str) {
    let (attempt, _) = manager.kept_attempt(id).expect("a connection");
    manager.kept_failed(id, attempt);
    sync(manager);
}

fn runs(manager: &ClusterManager, id: &str) -> bool {
    manager.kept_attempt(id).is_some()
}

async fn wait_for_starts(plugin: &FakePlugin, count: usize) {
    for _ in 0..250 {
        if plugin.starts().len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the plugin did not start {count} times");
}

// One click runs the sign-ins of the clusters sharing one exec definition, one at a time. The
// one with another definition waits for a click of its own.
#[tokio::test]
async fn one_click_covers_one_definition_and_the_next_asks_again() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;

    // Given in another order: those one click covers still come together.
    start(&mut manager, &["dev", "three", "two"]).unwrap();

    assert_eq!(view(&manager).running.as_deref(), Some("dev"));
    assert_eq!(view(&manager).waiting, ["two", "three"]);
    assert_eq!(asked(&manager), [""; 0], "nothing is asked while one runs");
    assert!(!runs(&manager, "two"), "one at a time");
    wait_for_starts(&plugin, 1).await;

    land(&mut manager, "dev").await;
    assert_eq!(view(&manager).running.as_deref(), Some("two"));
    wait_for_starts(&plugin, 2).await;
    land(&mut manager, "two").await;

    assert_eq!(view(&manager).running, None);
    assert_eq!(asked(&manager), ["three"]);
    assert!(!view(&manager).asks.unwrap().again);
    assert!(!runs(&manager, "three"), "no click asked for it");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(plugin.starts().len(), 2);

    let queue = view(&manager).id;
    let ask = view(&manager).asks.unwrap().targets;
    manager.allow_sign_ins(queue, &ask, Instant::now()).unwrap();
    assert_eq!(view(&manager).running.as_deref(), Some("three"));
    wait_for_starts(&plugin, 3).await;
    land(&mut manager, "three").await;

    let done = view(&manager);
    assert!(!done.live());
    assert_eq!(done.stopped, None);
    let signed = |id: &str| (id.to_owned(), SignInResult::SignedIn);
    assert_eq!(
        done.finished,
        [signed("dev"), signed("two"), signed("three")]
    );
    for id in ["dev", "two", "three"] {
        let view = &manager.keep_watching_views()[id];
        assert_eq!(view.status, KeepWatching::Watching);
        assert_eq!(view.sign_in, BackgroundSignIn::Off, "nothing is kept");
    }
}

// A click on anything but exactly what the queue asks now gives no consent.
#[tokio::test]
async fn a_click_on_another_ask_is_refused() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "three"]).unwrap();
    let queue = view(&manager).id;
    let three = target(&manager, "three");
    let now = Instant::now();

    assert!(
        manager
            .allow_sign_ins(queue, std::slice::from_ref(&three), now)
            .is_err(),
        "not asked yet"
    );
    land(&mut manager, "dev").await;
    let mut moved = three.clone();
    moved.shown = moved.shown.map(|shown| shown ^ 1);
    let wider = [three.clone(), target(&manager, "two")];
    for (queue, targets) in [
        (queue + 1, std::slice::from_ref(&three)),
        (queue, std::slice::from_ref(&moved)),
        (queue, &wider[..]),
    ] {
        assert!(manager.allow_sign_ins(queue, targets, now).is_err());
    }
    let old = now.checked_sub(Duration::from_secs(61)).unwrap();
    let late = manager.allow_sign_ins(queue, std::slice::from_ref(&three), old);
    assert!(late.unwrap_err().contains("too long ago"));

    assert!(!runs(&manager, "three"));
    assert_eq!(asked(&manager), ["three"], "it still asks");
}

// A definition that changes while the queue runs ends all of it, whichever cluster it is:
// nothing more starts, not even one whose own definition is the one agreed to.
#[tokio::test]
async fn a_changed_definition_stops_the_queue() {
    // `dev` is the one signing in: its feed goes with its definition, which is no mere failure.
    for moved in ["dev", "two", "three"] {
        let plugin = FakePlugin::hanging();
        let config = tempfile::tempdir().unwrap();
        let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
        start(&mut manager, &["dev", "two", "three"]).unwrap();
        wait_for_starts(&plugin, 1).await;

        let slot = manager.cluster_mut(moved).unwrap();
        slot.fingerprint = slot.fingerprint.map(|print| print ^ 1);
        sync(&mut manager);

        let stopped = view(&manager);
        assert!(stopped.stopped.unwrap().contains(moved));
        assert!(stopped.waiting.is_empty());
        if moved != "dev" {
            assert_eq!(stopped.running.as_deref(), Some("dev"), "already started");
            land(&mut manager, "dev").await;
        }
        assert!(!view(&manager).live());
        assert!(!runs(&manager, "two") && !runs(&manager, "three"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(plugin.starts().len(), 1);
    }
}

// One that signed in already counts too: the rest of the queue was asked for together with it.
#[tokio::test]
async fn a_changed_definition_of_a_finished_cluster_stops_the_queue() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two", "three"]).unwrap();
    wait_for_starts(&plugin, 1).await;
    land(&mut manager, "dev").await;
    wait_for_starts(&plugin, 2).await;
    assert_eq!(view(&manager).stopped, None, "signing in is no change");

    let slot = manager.cluster_mut("dev").unwrap();
    slot.fingerprint = slot.fingerprint.map(|print| print ^ 1);
    sync(&mut manager);

    assert!(view(&manager).stopped.unwrap().contains("dev"));
    land(&mut manager, "two").await;
    assert!(!view(&manager).live());
    assert!(!runs(&manager, "three"));
}

// The seal is made at the click, not at the cluster's turn: a program that changed while another
// cluster signed in ends the queue.
#[tokio::test]
async fn a_program_changed_while_waiting_stops_the_queue() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    wait_for_starts(&plugin, 1).await;

    let path = plugin.path();
    let mut body = std::fs::read_to_string(&path).unwrap();
    body.push_str("# another program\n");
    std::fs::write(&path, body).unwrap();
    land(&mut manager, "dev").await;
    // Noticed by a look at the file, or at the latest by the check right before the start.
    for _ in 0..250 {
        if view(&manager).stopped.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        sync(&mut manager);
    }

    assert!(view(&manager).stopped.is_some());
    assert_eq!(plugin.starts().len(), 1, "two ran nothing");
}

// So does one that changed while the queue waits for a click: the click after it runs neither
// program.
#[tokio::test]
async fn a_program_changed_before_its_ask_is_answered_stops_the_queue() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "three"]).unwrap();
    wait_for_starts(&plugin, 1).await;
    land(&mut manager, "dev").await;
    let asks = view(&manager).asks.unwrap().targets;

    let path = plugin.path();
    let mut body = std::fs::read_to_string(&path).unwrap();
    body.push_str("# another program\n");
    std::fs::write(&path, body).unwrap();
    let _ = manager.allow_sign_ins(view(&manager).id, &asks, Instant::now());
    for _ in 0..250 {
        if view(&manager).stopped.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        sync(&mut manager);
    }

    assert!(view(&manager).stopped.is_some());
    assert_eq!(plugin.starts().len(), 1, "three ran nothing");
}

// The click covers the run of the first cluster it named, also when that cluster no longer needs
// a sign-in by the time it arrives: it never covers another run instead.
#[tokio::test]
async fn a_click_never_moves_on_to_another_run() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    let targets = vec![(target(&manager, "dev"), 0), (target(&manager, "three"), 0)];
    manager.active = Some("dev".to_owned());

    manager.start_sign_ins(targets, Instant::now()).unwrap();
    sync(&mut manager);

    assert_eq!(view(&manager).running, None);
    assert_eq!(asked(&manager), ["three"]);
    assert!(!runs(&manager, "three"));
    assert!(plugin.starts().is_empty());
}

// The sign-in window runs from the click and is not stretched by the queue: a cluster whose turn
// comes after it waits for another click.
#[tokio::test]
async fn a_turn_after_the_window_asks_again() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();

    let queue = manager.sign_in_queue.current.as_mut().unwrap();
    let clicked = queue.waiting[0].clicked.as_mut().unwrap();
    *clicked = clicked.checked_sub(Duration::from_secs(61)).unwrap();
    land(&mut manager, "dev").await;

    assert!(!runs(&manager, "two"));
    assert_eq!(asked(&manager), ["two"]);
    assert!(view(&manager).asks.unwrap().again);
}

// So does one whose click ran out behind another sign-in, before its program started: nothing
// ran, so nothing failed.
#[tokio::test]
async fn a_click_that_runs_out_behind_another_sign_in_is_asked_again() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    let runs_queue = manager.kept_grants().runs().queue().clone();
    let held = runs_queue.sign_in("elsewhere".to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    assert_eq!(view(&manager).running.as_deref(), Some("dev"));

    let queue = manager.sign_in_queue.current.as_mut().unwrap();
    let running = queue.running.as_mut().unwrap();
    let clicked = running.queued.clicked.as_mut().unwrap();
    *clicked = clicked.checked_sub(Duration::from_secs(61)).unwrap();
    queue.waiting[0].clicked = running.queued.clicked;
    fail(&mut manager, "dev");

    let queue = view(&manager);
    assert_eq!(queue.running, None);
    assert_eq!(queue.finished, []);
    assert_eq!(asked(&manager), ["dev", "two"]);
    assert!(queue.asks.unwrap().again);
    assert!(plugin.starts().is_empty());
    drop(held);
}

// A failed sign-in, or one withdrawn before it started, is that cluster's alone. One stopped
// since the click, or selected, is passed over.
#[tokio::test]
async fn the_queue_goes_on_past_a_cluster_that_does_not_sign_in() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    fail(&mut manager, "dev");
    assert_eq!(
        view(&manager).finished,
        [("dev".to_owned(), SignInResult::Failed)]
    );
    assert_eq!(view(&manager).running.as_deref(), Some("two"));
    let queue = view(&manager).id;
    manager.close_sign_in_queue(queue);
    sync(&mut manager);

    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    manager.active = Some("two".to_owned());
    fail(&mut manager, "dev");
    assert!(!view(&manager).live());
    assert!(!runs(&manager, "two"));
    assert!(matches!(
        &view(&manager).finished[1],
        (id, SignInResult::Skipped(why)) if id == "two" && why.contains("selected")
    ));

    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    manager.set_keep_watching("two".to_owned(), None).await;
    fail(&mut manager, "dev");
    assert!(!runs(&manager, "two"));
    assert!(matches!(
        &view(&manager).finished[1],
        (id, SignInResult::Skipped(_)) if id == "two"
    ));
}

// Cancel on a waiting cluster's own card withdraws the queue's click for it too.
#[tokio::test]
async fn a_cancel_on_a_waiting_clusters_card_takes_it_out_of_the_queue() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    wait_for_starts(&plugin, 1).await;
    let two = target(&manager, "two");
    let revoked = manager.kept_grants().revocations("two");
    manager
        .sign_in_watched(
            "two",
            SERVER,
            two.definition,
            two.shown,
            revoked,
            Instant::now(),
        )
        .unwrap();
    assert!(runs(&manager, "two"), "behind dev's");

    manager.cancel_sign_in("two");
    sync(&mut manager);
    land(&mut manager, "dev").await;

    assert!(!view(&manager).live());
    assert!(!runs(&manager, "two"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(plugin.starts().len(), 1, "two ran nothing");
}

// A cluster that can't be read after its program ran, one whose plugin a kubeconfig read ended,
// and one no longer kept watching did not fail to sign in.
#[tokio::test]
async fn a_connection_that_fails_otherwise_is_no_failed_sign_in() {
    let refused = || SafeErrorText::fixed("forbidden");
    for (interrupted, sign_in) in [(false, false), (false, true), (true, false)] {
        let plugin = FakePlugin::hanging();
        let config = tempfile::tempdir().unwrap();
        let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
        start(&mut manager, &["dev"]).unwrap();
        wait_for_starts(&plugin, 1).await;
        if interrupted {
            manager.suspend_kept_plugins();
        }
        let (attempt, _) = manager.kept_attempt("dev").unwrap();
        let reason = refused();
        manager.kept_connected("dev", attempt, Err(KeptConnectError { sign_in, reason }));
        sync(&mut manager);

        let finished = view(&manager).finished;
        let result = &finished[0].1;
        match (interrupted, sign_in) {
            (true, _) => assert!(matches!(result, SignInResult::Skipped(_)), "{result:?}"),
            (_, true) => assert_eq!(*result, SignInResult::Failed),
            _ => assert_eq!(*result, SignInResult::Unread(refused())),
        }
    }

    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev"]).unwrap();
    manager.set_keep_watching("dev".to_owned(), None).await;
    sync(&mut manager);
    assert!(matches!(
        &view(&manager).finished[0].1,
        SignInResult::Skipped(_)
    ));
}

// Stop starts nothing more and forgets the queue; one meant for another queue does nothing.
#[tokio::test]
async fn stop_ends_the_queue() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two", "three"]).unwrap();
    wait_for_starts(&plugin, 1).await;
    assert!(
        start(&mut manager, &["two"]).is_err(),
        "one queue at a time"
    );
    let queue = view(&manager).id;

    manager
        .handle_command(Command::StopSignInQueue(queue + 1))
        .await;
    assert!(view(&manager).live());
    manager
        .handle_command(Command::StopSignInQueue(queue))
        .await;
    sync(&mut manager);

    assert_eq!(manager.sign_in_queue_view(), None);
    fail(&mut manager, "dev");
    assert!(!runs(&manager, "two") && !runs(&manager, "three"));
    start(&mut manager, &["two"]).expect("another can start");
}

// New kubeconfig files or a proxy change end it, as they drop a single Sign in not started yet.
#[tokio::test]
async fn retired_grants_end_the_queue() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    start(&mut manager, &["dev", "two"]).unwrap();
    wait_for_starts(&plugin, 1).await;

    manager.retire_plugin_grants();
    sync(&mut manager);

    assert!(!view(&manager).live());
    assert!(view(&manager).stopped.is_some());
    assert!(!runs(&manager, "two"));
}

// Nothing runs for any of them when one was drawn on a definition it no longer has.
#[tokio::test]
async fn a_stale_click_starts_nothing() {
    let plugin = FakePlugin::hanging();
    let config = tempfile::tempdir().unwrap();
    let mut manager = waiting_three(&plugin, config.path().to_owned()).await;
    let stale = |change: fn(&mut SignInTarget)| {
        let mut two = target(&manager, "two");
        change(&mut two);
        vec![(target(&manager, "dev"), 0), (two, 0)]
    };
    let clicks = [
        stale(|t| t.server = "https://elsewhere".to_owned()),
        stale(|t| t.definition = t.definition.map(|d| d ^ 1)),
        stale(|t| t.shown = t.shown.map(|s| s ^ 1)),
        stale(|t| t.shown = None),
    ];
    for targets in clicks {
        let refused = manager.start_sign_ins(targets, Instant::now());
        assert!(refused.unwrap_err().contains("changed"));
        assert_eq!(manager.sign_in_queue_view(), None);
    }
    assert!(!runs(&manager, "dev"));
    assert!(plugin.starts().is_empty());
}
