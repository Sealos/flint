//! The sidebar and the set bar say the same about a cluster, and the close note names only what
//! closing the set stops checking.

use std::collections::BTreeMap;

use flint_core::SafeErrorText;
use flint_core::handle::{MemberReport, MemberStatus};
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use gpui_kit::TestAppContext;

use super::{connect, open_both, open_quiet_workspace};
use crate::ui::clusters::Coverage;
use crate::ui::support_tests::TestWorkspace;

fn kept_view() -> KeepWatchView {
    KeepWatchView {
        status: KeepWatching::Watching,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: true,
        connect_failure: None,
        retry_at: None,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn present(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, coverage: Coverage) {
    t.model.update(cx, |m, cx| {
        m.set_presence_for_test(cluster, coverage);
        m.publish_first_read_for_test(cluster);
        cx.notify();
    });
    cx.run_until_parked();
}

async fn open_set(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_quiet_workspace(cx, dir).await;
    connect(cx, &t, "kind-alpha");
    connect(cx, &t, "kind-beta");
    open_both(cx, &t).await;
    t
}

#[gpui_kit::test]
async fn a_kept_cluster_that_reconnects_says_both_everywhere(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_set(cx, dir.path()).await;
    t.model.update(cx, |m, _| {
        m.set_keep_watching_for_test(BTreeMap::from([("kind-beta".to_owned(), kept_view())]));
    });
    present(
        cx,
        &t,
        "kind-beta",
        Coverage::Reconnecting {
            error: "refused".into(),
        },
    );
    t.wait_for_label(cx, "cluster-watching-kind-beta", "watching · reconnecting…")
        .await;
    let bar = t.label(cx, "set-member-watch-kind-beta").unwrap();
    assert!(
        bar.starts_with("kind-beta: watching · reconnecting… · "),
        "{bar}"
    );
}

#[gpui_kit::test]
async fn the_close_note_names_only_what_closing_stops_checking(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_set(cx, dir.path()).await;
    let selected = t.workspace.read_with(cx, |ws, _| ws.cluster.clone());
    let selected = selected.as_deref();
    let other = if selected == Some("kind-alpha") {
        "kind-beta"
    } else {
        "kind-alpha"
    };
    let slot = Coverage::Watching {
        source: flint_core::cluster_status::FeedSource::Slot,
    };
    present(cx, &t, "kind-alpha", slot.clone());
    present(cx, &t, "kind-beta", slot.clone());
    // The selected cluster stays checked after the set closes.
    let named = match selected {
        Some(_) => other.to_owned(),
        None => "2 members".to_owned(),
    };
    let note = t.label(cx, "set-close-note").expect("a note");
    assert!(
        note.starts_with(&format!("Closing the set stops checking {named}")),
        "{note}"
    );
    // Nothing reads a failed member, so closing stops no check of it.
    present(
        cx,
        &t,
        other,
        Coverage::Failed(SafeErrorText::reduced("refused")),
    );
    let note = t.label(cx, "set-close-note");
    assert!(
        note.as_deref()
            .is_none_or(|note| !note.contains(other) && !note.contains("2 members")),
        "{note:?}"
    );
}

// The set's list offers Sign In for this member, so the bar says it needs a sign-in too.
#[gpui_kit::test]
async fn a_signed_out_member_reads_the_same_in_the_bar_as_in_the_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_set(cx, dir.path()).await;
    t.workspace.update(cx, |ws, cx| {
        ws.sets.running.as_mut().unwrap().reports = vec![MemberReport {
            cluster: "kind-beta".into(),
            status: MemberStatus::SignInNeeded {
                reason: SafeErrorText::reduced("expired"),
            },
            paused: false,
        }];
        cx.notify();
    });
    present(
        cx,
        &t,
        "kind-beta",
        Coverage::Failed(SafeErrorText::reduced("expired")),
    );
    let bar = t.label(cx, "set-member-watch-kind-beta").unwrap();
    // Nothing watches it, so it says nothing of alerts.
    assert_eq!(bar, "kind-beta: sign-in needed");
}
