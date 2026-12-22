//! The fleet action's plan and results (#705, UP-100): who acts, who is left out and why, the one
//! confirmation naming the members, and each member's result, a partial failure included. The
//! whole flow against two local API servers is in `workspace_sets_tests.rs`.

use flint_core::KindId;
use flint_core::fleet::{
    FleetAction, FleetCancel, FleetObject, FleetResult, FleetSkip, FleetStatus, RolloutFailure,
};
use flint_core::protection::WriteRefusal;
use flint_core::write::WriteError;
use gpui_kit::{AppContext as _, TestAppContext};

use super::*;
use crate::ui::fleet_view::FleetRunView;

fn object() -> FleetObject {
    FleetObject {
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
    }
}

fn acts(cluster: &str, change: &str) -> PlanLine {
    PlanLine {
        cluster: cluster.to_owned(),
        shown: cluster.to_owned(),
        verdict: Verdict::Acts {
            blast: Vec::new(),
            change: vec![change.to_owned()],
            warnings: Vec::new(),
            diff: Vec::new(),
            unscaled: None,
        },
    }
}

fn left_out(cluster: &str, why: &str) -> PlanLine {
    PlanLine {
        cluster: cluster.to_owned(),
        shown: cluster.to_owned(),
        verdict: Verdict::Refused(why.to_owned()),
    }
}

fn order(clusters: &[&str]) -> Vec<String> {
    clusters.iter().map(|c| (*c).to_owned()).collect()
}

// covers UP-100: a member left out before the preview is refused with its reason, and one the
// preview did not answer for is refused too: nothing is sent for what was not reviewed.
#[test]
fn members_left_out_or_not_reviewed_are_refused() {
    let refused = vec![(
        "prod".to_owned(),
        "prod is protected (read-only in Flint) until you unlock it".to_owned(),
    )];
    let lines = plan_lines(&order(&["prod", "dev"]), &refused, None, |c| {
        format!("{c} (shown)")
    });
    assert_eq!(
        lines,
        [
            PlanLine {
                cluster: "prod".into(),
                shown: "prod (shown)".into(),
                verdict: Verdict::Refused(
                    "prod is protected (read-only in Flint) until you unlock it".into()
                ),
            },
            PlanLine {
                cluster: "dev".into(),
                shown: "dev (shown)".into(),
                verdict: Verdict::Refused("it was not reviewed".into()),
            },
        ]
    );
    assert!(lines.iter().all(|l| !l.acts()));
}

// covers UP-100: the one confirmation lists every member, says why one is left out, and keeps
// the members it runs on and the object on show.
#[test]
fn the_confirmation_names_the_members_it_runs_on() {
    let lines = [
        acts("alpha", "Replicas: 2 to 5."),
        left_out(
            "prod",
            "prod is protected (read-only in Flint) until you unlock it",
        ),
        acts("beta", "Replicas: 3 to 5."),
    ];
    let (dialog, pinned) = plan_dialog(&FleetAction::Scale { to: 5 }, &object(), &lines);
    assert_eq!(dialog.title, "Scale web to 5 on 2 of 3 clusters?");
    assert_eq!(dialog.ok, "Scale on 2 Clusters");
    assert_eq!(dialog.cancel, "Cancel");
    let text: Vec<&str> = dialog.text.lines().collect();
    assert!(text.contains(&"alpha: Replicas: 2 to 5."), "{text:?}");
    assert!(
        text.contains(
            &"prod: left out: prod is protected (read-only in Flint) until you unlock it"
        ),
        "{text:?}"
    );
    assert_eq!(pinned, 3);
    assert_eq!(
        text[text.len() - pinned..],
        [
            "Runs on: alpha, beta",
            "Namespace: demo",
            "Object: deployments.apps web",
        ]
    );
}

#[test]
fn one_member_is_named_in_the_singular() {
    let lines = [acts("alpha", "Replaces its pods.")];
    let (dialog, _) = plan_dialog(&FleetAction::RolloutRestart, &object(), &lines);
    assert_eq!(dialog.title, "Restart web on 1 of 1 cluster?");
    assert_eq!(dialog.ok, "Restart on 1 Cluster");
}

// covers UP-100: with every member refused there is nothing to confirm: only why, and Close.
#[test]
fn with_no_member_to_act_on_there_is_nothing_to_confirm() {
    let lines = [left_out("prod", "locked"), left_out("dev", "not connected")];
    let (dialog, pinned) = plan_dialog(&FleetAction::RolloutRestart, &object(), &lines);
    assert_eq!(dialog.title, "Nothing to restart for web");
    assert_eq!(dialog.ok, "Close");
    assert!(dialog.cancel.is_empty());
    assert_eq!(pinned, 0);
    assert!(
        dialog.text.contains("prod: left out: locked"),
        "{}",
        dialog.text
    );
    assert!(!dialog.text.contains("Runs on"), "{}", dialog.text);
}

fn result(cluster: &str, status: FleetStatus) -> FleetResult {
    FleetResult {
        cluster: cluster.to_owned(),
        status,
    }
}

fn texts(lines: &[ResultLine], finished: bool) -> Vec<String> {
    let now = current(lines, finished);
    lines
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}: {}", l.shown, outcome_text(&l.outcome, now == Some(i))))
        .collect()
}

// covers UP-100: a partial failure says which member was done, which failed and why, which was
// not tried, and which was left out from the start.
#[test]
fn a_partial_failure_reports_each_member() {
    let plan = [
        acts("a", "x"),
        left_out("locked", "locked is protected"),
        acts("b", "x"),
        acts("c", "x"),
    ];
    let mut lines = result_lines(&plan);
    assert_eq!(
        texts(&lines, false),
        [
            "a: running…",
            "locked: left out: locked is protected",
            "b: waiting",
            "c: waiting",
        ]
    );
    record(&mut lines, &result("a", FleetStatus::Done));
    record(
        &mut lines,
        &result("locked", FleetStatus::Skipped(FleetSkip::Dropped)),
    );
    assert_eq!(texts(&lines, false)[2], "b: running…");
    record(
        &mut lines,
        &result("b", FleetStatus::Failed(WriteError::Conflict)),
    );
    record(
        &mut lines,
        &result("c", FleetStatus::Skipped(FleetSkip::AfterFailure)),
    );
    assert_eq!(
        texts(&lines, true),
        [
            "a: done",
            "locked: left out: locked is protected",
            "b: failed: the object changed since it was opened; reload it and review again",
            "c: not tried: an earlier cluster failed",
        ]
    );
    assert_eq!(
        summary(&lines, None),
        "Finished: 1 done, 1 failed, 1 not tried, 1 left out."
    );
}

// covers #871: a member is shown waiting for its rollout, then rolled out or failed with why,
// and the next member's turn comes only after.
#[test]
fn each_member_says_where_its_rollout_stands() {
    let mut lines = result_lines(&[acts("a", "x"), acts("b", "x"), acts("c", "x")]);
    record(&mut lines, &result("a", FleetStatus::WaitingForRollout));
    assert_eq!(
        texts(&lines, false),
        ["a: waiting for rollout…", "b: waiting", "c: waiting"]
    );
    record(&mut lines, &result("a", FleetStatus::RolledOut));
    assert_eq!(texts(&lines, false)[..2], ["a: rolled out", "b: running…"]);
    let stalled = RolloutFailure::Failed("ReplicaSet \"web-1\" has timed out\nprogressing.".into());
    record(
        &mut lines,
        &result("b", FleetStatus::RolloutFailed(stalled)),
    );
    record(
        &mut lines,
        &result("c", FleetStatus::Skipped(FleetSkip::AfterFailure)),
    );
    let said = texts(&lines, true);
    assert_eq!(said[0], "a: rolled out");
    assert!(
        said[1].starts_with("b: failed: the rollout failed: ReplicaSet \"web-1\" has timed out"),
        "{said:?}"
    );
    assert!(!said[1].contains('\n'), "{said:?}");
    assert_eq!(
        summary(&lines, None),
        "Finished: 1 done, 1 failed, 1 not tried."
    );

    let mut lines = result_lines(&[acts("a", "x"), acts("b", "x")]);
    let timed_out = RolloutFailure::TimedOut(std::time::Duration::from_secs(600));
    record(
        &mut lines,
        &result("a", FleetStatus::RolloutFailed(timed_out)),
    );
    assert_eq!(
        texts(&lines, true)[0],
        "a: failed: the rollout did not finish within 10 minutes"
    );
    record(&mut lines, &result("a", FleetStatus::RolloutNotAwaited));
    assert_eq!(
        texts(&lines, true)[0],
        "a: changed; the run was stopped before its rollout finished"
    );
    // covers #904: a write the cluster altered says what it altered, as a failure.
    let altered =
        "the cluster stored the change but altered annotation note (an admission webhook?)";
    record(
        &mut lines,
        &result("a", FleetStatus::Altered(altered.to_owned())),
    );
    assert_eq!(texts(&lines, true)[0], format!("a: failed: {altered}"));
}

#[test]
fn a_refused_turn_and_a_stopped_run_say_so() {
    let mut lines = result_lines(&[acts("a", "x"), acts("b", "x")]);
    let refusal = WriteError::Refused(WriteRefusal::Protected {
        cluster: "a".to_owned(),
    });
    record(&mut lines, &result("a", FleetStatus::Failed(refusal)));
    record(
        &mut lines,
        &result("b", FleetStatus::Skipped(FleetSkip::Cancelled)),
    );
    let said = texts(&lines, true);
    assert!(said[0].starts_with("a: failed: "), "{said:?}");
    assert_eq!(said[1], "b: not tried: the run was stopped");
    // A result for a cluster the plan does not have changes nothing.
    let before = lines.clone();
    record(&mut lines, &result("elsewhere", FleetStatus::Done));
    assert_eq!(lines, before);
}

// covers UP-100, UP-101: a fleet action's target list shows each member's dry run; a member
// whose dry run failed cannot be chosen, and every other starts chosen and can be left out.
#[test]
fn the_target_list_offers_only_members_whose_dry_run_passed() {
    let lines = [
        left_out(
            "prod",
            "the edit changes the object's name, which cannot be changed here",
        ),
        acts("dev", "Creates it."),
        acts("stage", "No change."),
    ];
    let mut rows = target_rows(&lines);
    assert_eq!(
        rows.iter()
            .map(|r| (r.choosable, r.chosen))
            .collect::<Vec<_>>(),
        [(false, false), (true, true), (true, true)]
    );
    assert!(rows[0].says.starts_with("left out: the edit changes"));
    assert_eq!(rows[1].says, "Creates it.");
    assert_eq!(
        targets_state(&rows),
        ("Runs on 2 of 3 clusters.".to_owned(), false)
    );
    rows[1].chosen = false;
    rows[2].chosen = false;
    assert_eq!(
        targets_state(&rows),
        ("Choose a cluster to run on.".to_owned(), true)
    );
}

// covers #1153: the target list is worded for the action asked for.
#[test]
fn the_target_list_names_its_action() {
    let apply = FleetAction::ApplyYaml {
        manifest: flint_core::fleet::FleetManifest::new("kind: Deployment".to_owned()),
    };
    for (action, title) in [
        (
            FleetAction::RolloutRestart,
            "Restart web: choose the clusters",
        ),
        (
            FleetAction::Scale { to: 5 },
            "Scale web to 5: choose the clusters",
        ),
        (apply, "Apply YAML to web: choose the clusters"),
        (FleetAction::Delete, "Delete web: choose the clusters"),
    ] {
        assert_eq!(targets_dialog(&action, &object()).title, title);
    }
}

// #1072: in a fleet action's target list, each member's colour tag and protection is
// beside its own row, not in a list of its own above them; a member with no mark shows none.
#[gpui_kit::test]
async fn each_target_row_shows_its_members_mark(cx: &mut TestAppContext) {
    use flint_core::protection::Protection;
    use flint_core::settings::ClusterTag;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Bounds, Point, WindowBounds, WindowOptions, px, size};

    use crate::ui::cluster_tag::ClusterMark;
    use crate::ui::fleet_view::FleetTargets;
    use crate::ui::write_binding::ConnectionGuard;

    let mark = |cluster: &str, tag, protection| ClusterMark {
        cluster: cluster.to_owned(),
        shown: cluster.to_owned(),
        tag,
        protection,
        writes_paused: false,
        session: None,
    };
    let marks = ConnectionGuard::all(vec![
        ConnectionGuard::always().showing(vec![mark(
            "stage",
            Some(ClusterTag::Yellow),
            Protection::Trusted,
        )]),
        ConnectionGuard::always().showing(vec![mark(
            "prod",
            Some(ClusterTag::Red),
            Protection::Unlocked,
        )]),
    ]);
    let rows = target_rows(&[
        acts("prod", "Creates it."),
        acts("dev", "No change."),
        left_out("stage", "the dry run failed"),
    ]);
    let window = cx
        .update(|cx| {
            gpui_kit::init(cx);
            crate::ui::registry::init(cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(600.), px(400.)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| cx.new(|cx| FleetTargets::new(rows, None, marks, cx)),
            )
        })
        .unwrap()
        .0;
    cx.run_until_parked();
    let shown = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            (0..3usize)
                .map(|i| {
                    window
                        .try_find(("fleet-target-mark", i))
                        .and_then(|e| e.label().map(str::to_owned))
                })
                .collect::<Vec<_>>()
        })
        .unwrap();
    assert_eq!(
        shown,
        [
            Some("prod: colour tag Red, unlocked until Flint quits".to_owned()),
            None,
            Some("stage: colour tag Yellow, trusted".to_owned()),
        ]
    );
}

// covers UP-101: the plan shows each member's dry-run diff under its line.
#[test]
fn the_plan_shows_each_members_diff() {
    let line = PlanLine {
        cluster: "dev".to_owned(),
        shown: "dev".to_owned(),
        verdict: Verdict::Acts {
            blast: Vec::new(),
            change: vec!["Changes it: 1 line added, 1 line removed.".to_owned()],
            warnings: Vec::new(),
            diff: vec![
                "@@ -1 +1 @@".to_owned(),
                "-a: 1".to_owned(),
                "+a: 2".to_owned(),
            ],
            unscaled: None,
        },
    };
    let apply = FleetAction::ApplyYaml {
        manifest: flint_core::fleet::FleetManifest::new("a: 2"),
    };
    let (dialog, _) = plan_dialog(&apply, &object(), &[line]);
    assert!(
        dialog.text.contains(
            "dev: Changes it: 1 line added, 1 line removed.\n    @@ -1 +1 @@\n    -a: 1\n    +a: 2"
        ),
        "{}",
        dialog.text
    );
}

// covers UP-101: an apply's and a delete's confirmation and results say what they do.
#[test]
fn apply_and_delete_are_worded_as_such() {
    let lines = [acts("dev", "Changes it: 1 line added, 2 lines removed.")];
    let apply = FleetAction::ApplyYaml {
        manifest: flint_core::fleet::FleetManifest::new("kind: Deployment"),
    };
    let (dialog, _) = plan_dialog(&apply, &object(), &lines);
    assert_eq!(dialog.title, "Apply YAML to web on 1 of 1 cluster?");
    assert_eq!(dialog.ok, "Apply on 1 Cluster");
    let (dialog, _) = plan_dialog(&FleetAction::Delete, &object(), &lines);
    assert_eq!(dialog.title, "Delete web on 1 of 1 cluster?");
    assert_eq!(dialog.ok, "Delete on 1 Cluster");
    assert!(dialog.default_cancel, "Enter cancels a delete");
    assert_eq!(
        run_dialog(&FleetAction::Delete, &object(), 2).title,
        "Deleting web on 2 clusters"
    );
    assert_eq!(running_write(&apply), RunningWrite::YamlEdit);
    assert_eq!(
        running_write(&FleetAction::Delete),
        RunningWrite::Action(ResourceAction::Delete)
    );
}

// covers #891: the run dialog only promises a rollout wait where the run waits for one.
#[test]
fn the_run_dialog_names_a_rollout_wait_only_where_there_is_one() {
    let waits = "each waiting for its rollout";
    let apply = FleetAction::ApplyYaml {
        manifest: flint_core::fleet::FleetManifest::new("kind: Deployment"),
    };
    assert!(
        run_dialog(&FleetAction::Scale { to: 2 }, &object(), 2)
            .text
            .contains(waits)
    );
    assert!(run_dialog(&apply, &object(), 2).text.contains(waits));
    assert!(
        !run_dialog(&FleetAction::Delete, &object(), 2)
            .text
            .contains(waits)
    );
    let config_map = FleetObject {
        kind: KindId::new("", "configmaps"),
        ..object()
    };
    assert!(!run_dialog(&apply, &config_map, 2).text.contains(waits));
    assert!(
        run_dialog(&apply, &config_map, 2)
            .text
            .contains("the first failure stops the rest")
    );
}

#[test]
fn an_apply_says_how_much_it_changes() {
    assert_eq!(diff_lines("a: 1\n", "a: 1\n"), ["No change."]);
    assert_eq!(
        diff_lines("a: 1\nb: 2\n", "a: 3\n"),
        ["Changes it: 1 line added, 2 lines removed."]
    );
}

#[test]
fn a_run_that_did_not_start_says_why() {
    let mut lines = result_lines(&[acts("a", "x")]);
    record(
        &mut lines,
        &result("a", FleetStatus::Skipped(FleetSkip::NotStarted)),
    );
    assert_eq!(
        texts(&lines, true),
        ["a: not tried: a failed cluster was not left out"]
    );
}

// covers UP-100, UP-102: the results show each member as it ends, and dropping them (their window
// closing) stops the run before its next member.
#[gpui_kit::test]
async fn dropping_the_results_stops_the_run(cx: &mut TestAppContext) {
    let cancel = FleetCancel::new();
    let lines = result_lines(&[acts("a", "x"), acts("b", "x")]);
    let view = cx.new(|_| FleetRunView::new(lines, cancel.clone()));
    view.update(cx, |view, cx| {
        view.heard(&result("a", FleetStatus::Done), cx)
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.texts(), ["a: done", "b: running…"]);
    });
    assert!(!cancel.is_cancelled());
    drop(view);
    // Released at the end of the next update.
    cx.update(|_| {});
    assert!(cancel.is_cancelled());
}

// covers UP-102: a stopped run says why before its counts; a member the run never told the end
// of is unknown, not done or not tried; only the members never tried remain for Continue.
#[test]
fn an_ended_run_is_honest_about_stopped_and_unknown_members() {
    let mut lines = result_lines(&[
        acts("a", "x"),
        acts("b", "x"),
        acts("c", "x"),
        left_out("d", "d is protected"),
    ]);
    record(&mut lines, &result("a", FleetStatus::RolledOut));
    record(&mut lines, &result("b", FleetStatus::WaitingForRollout));
    ended(&mut lines);
    assert_eq!(
        texts(&lines, true),
        [
            "a: rolled out",
            "b: changed; Flint can't tell whether its rollout finished",
            "c: Flint can't tell whether this cluster was changed",
            "d: left out: d is protected",
        ]
    );
    assert_eq!(
        summary(&lines, Some("the connection of b changed")),
        "Stopped: the connection of b changed. 1 done, 2 unknown, 1 left out."
    );
    assert!(ended_badly(&lines, false));
    assert!(
        remaining(&lines).is_empty(),
        "an unknown member is not tried again"
    );

    let mut lines = result_lines(&[acts("a", "x"), acts("b", "x"), acts("c", "x")]);
    record(&mut lines, &result("a", FleetStatus::Done));
    record(
        &mut lines,
        &result("b", FleetStatus::Skipped(FleetSkip::Cancelled)),
    );
    record(
        &mut lines,
        &result("c", FleetStatus::Skipped(FleetSkip::Cancelled)),
    );
    ended(&mut lines);
    assert_eq!(remaining(&lines), ["b", "c"]);
    assert_eq!(
        summary(&lines, Some("you stopped it")),
        "Stopped: you stopped it. 1 done, 2 not tried."
    );
    assert!(!ended_badly(&lines[..1], false));
}

// covers UP-102: the strip says where a run is while it goes, that it is stopping, and how it
// ended.
#[test]
fn the_strip_says_where_a_run_stands() {
    let title = "Restarting web on 2 clusters";
    let mut lines = result_lines(&[acts("a", "x"), acts("b", "x"), left_out("c", "why")]);
    assert_eq!(
        strip_text(title, &lines, false, None),
        "Restarting web on 2 clusters: 0 of 2 ended, now on a…"
    );
    record(&mut lines, &result("a", FleetStatus::Done));
    assert_eq!(
        strip_text(title, &lines, false, None),
        "Restarting web on 2 clusters: 1 of 2 ended, now on b…"
    );
    assert_eq!(
        strip_text(title, &lines, false, Some("you stopped it")),
        "Restarting web on 2 clusters: stopping after the current cluster (you stopped it)…"
    );
    record(&mut lines, &result("b", FleetStatus::Done));
    assert_eq!(
        strip_text(title, &lines, true, None),
        "Restarting web on 2 clusters: Finished: 2 done, 1 left out."
    );
}

// covers UP-102: closing the results only hides them, and the run dialog says how it stops.
#[test]
fn the_run_dialog_says_closing_hides_it() {
    let text = run_dialog(&FleetAction::RolloutRestart, &object(), 2).text;
    assert!(text.contains("Closing this only hides it"), "{text}");
    assert!(text.contains("Show Fleet Run Report"), "{text}");
    assert!(text.contains("a cluster's connection changes"), "{text}");
}

// covers UP-102: a run stops once an acting member's connection is not the one it was reviewed
// on, and says which; a later stop keeps that first reason.
#[gpui_kit::test]
fn a_changed_connection_stops_the_run(cx: &mut TestAppContext) {
    use std::cell::Cell;
    use std::rc::Rc;

    use crate::ui::write_binding::ConnectionGuard;

    let cancel = FleetCancel::new();
    let lines = result_lines(&[acts("a", "x"), acts("b", "x")]);
    let held = Rc::new(Cell::new(true));
    let check = held.clone();
    let guards = vec![
        ("a".to_owned(), ConnectionGuard::always()),
        (
            "b".to_owned(),
            ConnectionGuard::from_check(move || check.get()),
        ),
    ];
    let view = cx.new(|_| FleetRunView::new(lines, cancel.clone()).with_guards(guards));
    view.update(cx, |view, cx| view.check_connections(cx));
    assert!(!cancel.is_cancelled());
    held.set(false);
    view.update(cx, |view, cx| {
        view.check_connections(cx);
        view.stop("you stopped it".to_owned(), cx);
        view.heard(&result("a", FleetStatus::Done), cx);
        view.heard(&result("b", FleetStatus::Skipped(FleetSkip::Cancelled)), cx);
        view.finish(cx);
    });
    assert!(cancel.is_cancelled());
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.texts(),
            ["a: done", "b: not tried: the run was stopped"]
        );
        assert_eq!(
            view.summary_text(),
            "Stopped: the connection of b changed. 1 done, 1 not tried."
        );
    });
}

// covers UP-102: the core's own check before a member's turn stops the run and says which
// member's connection changed, though this window's guards still hold.
#[gpui_kit::test]
fn the_cores_connection_check_says_why_the_run_stopped(cx: &mut TestAppContext) {
    let cancel = FleetCancel::new();
    let lines = result_lines(&[acts("a", "x"), acts("b", "x")]);
    let view = cx.new(|_| FleetRunView::new(lines, cancel.clone()));
    let changed = FleetStatus::Skipped(FleetSkip::ConnectionChanged("b".to_owned()));
    view.update(cx, |view, cx| {
        view.heard(&result("a", FleetStatus::Done), cx);
        view.heard(&result("b", changed), cx);
        view.finish(cx);
    });
    assert!(cancel.is_cancelled());
    let lines = result_lines(&[acts("a", "x"), acts("b", "x")]);
    let lost = cx.new(|_| FleetRunView::new(lines, FleetCancel::new()));
    let ended = FleetStatus::Skipped(FleetSkip::ConnectionEnded("b".to_owned()));
    lost.update(cx, |view, cx| {
        view.heard(&result("a", ended.clone()), cx);
        view.heard(&result("b", ended), cx);
        view.finish(cx);
        assert_eq!(
            view.summary_text(),
            "Stopped: the connection of b ended. 2 not tried."
        );
    });
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.texts(),
            ["a: done", "b: not tried: the run was stopped"]
        );
        assert_eq!(
            view.summary_text(),
            "Stopped: the connection of b changed. 1 done, 1 not tried."
        );
    });
}

// covers UP-102: a stop asked for while the last member ran, which then ended with nothing
// skipped and no rollout cut, is reported as finished; one that cut a rollout wait is a stop.
#[gpui_kit::test]
fn a_stop_that_changed_nothing_reads_as_finished(cx: &mut TestAppContext) {
    let view = cx.new(|_| {
        FleetRunView::new(
            result_lines(&[acts("a", "x"), acts("b", "x")]),
            FleetCancel::new(),
        )
    });
    view.update(cx, |view, cx| {
        view.heard(&result("a", FleetStatus::Done), cx);
        view.stop("you stopped it".to_owned(), cx);
        view.heard(&result("b", FleetStatus::Done), cx);
        view.finish(cx);
    });
    view.read_with(cx, |view, _| {
        assert_eq!(view.summary_text(), "Finished: 2 done.");
    });

    let view = cx.new(|_| FleetRunView::new(result_lines(&[acts("a", "x")]), FleetCancel::new()));
    view.update(cx, |view, cx| {
        view.stop("you stopped it".to_owned(), cx);
        view.heard(&result("a", FleetStatus::RolloutNotAwaited), cx);
        view.finish(cx);
    });
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.summary_text(),
            "Stopped: you stopped it. 1 not awaited."
        );
    });
}

// covers UP-101: a member's large dry-run diff is cut in the plan, which says how much is left
// out, and the whole diff stays reachable for that member.
#[test]
fn the_plan_cuts_a_large_diff_and_keeps_it_reachable() {
    let diff: Vec<String> = (0..5_000).map(|i| format!("+line {i}")).collect();
    let big = PlanLine {
        cluster: "a".to_owned(),
        shown: "a".to_owned(),
        verdict: Verdict::Acts {
            blast: Vec::new(),
            change: vec!["Changes it: 5000 lines added, 0 lines removed.".to_owned()],
            warnings: Vec::new(),
            diff: diff.clone(),
            unscaled: None,
        },
    };
    let lines = [big, acts("b", "Restarts it.")];
    let manifest = flint_core::fleet::FleetManifest::new("kind: Deployment\n");
    let (text, _) = plan_dialog(&FleetAction::ApplyYaml { manifest }, &object(), &lines);
    let laid_out = text.text.lines().count();
    assert!(
        laid_out < DIFF_SHOWN + 20,
        "{laid_out} lines laid out for a 5000-line diff"
    );
    assert!(text.text.contains("    +line 39\n"), "{}", text.text);
    assert!(!text.text.contains("+line 40\n"), "{}", text.text);
    assert!(
        text.text
            .contains("    … 4960 lines not shown here. View Full Diff below shows them all."),
        "{}",
        text.text
    );
    assert_eq!(
        cut_diffs(&lines),
        [("a".to_owned(), "a".to_owned(), diff)],
        "only the cut member, with its whole diff"
    );
}

// covers #1153: a fleet delete's target list and plan say, under each member, what it takes
// with it there, as a delete of one object says it, and which counts could not be read.
#[test]
fn a_fleet_delete_says_what_each_member_takes_with_it() {
    let with_blast = |cluster: &str, blast: &[&str]| {
        let mut line = acts(cluster, "Deletes it. This cannot be undone.");
        if let Verdict::Acts { blast: lines, .. } = &mut line.verdict {
            *lines = blast.iter().map(|b| (*b).to_owned()).collect();
        }
        line
    };
    let lines = [
        with_blast("a", &["Deletes everything in it, now: 7 Pods."]),
        with_blast(
            "b",
            &[
                "Deletes everything in it, now: 2 Pods.",
                "Could not count ConfigMaps (forbidden): what it holds is not fully known.",
            ],
        ),
    ];
    let (text, _) = plan_dialog(&FleetAction::Delete, &object(), &lines);
    let plan: Vec<&str> = text.text.lines().collect();
    let a = plan.iter().position(|l| l.starts_with("a: ")).unwrap();
    let b = plan.iter().position(|l| l.starts_with("b: ")).unwrap();
    assert_eq!(plan[a + 1], "  Deletes everything in it, now: 7 Pods.");
    assert_eq!(plan[b + 1], "  Deletes everything in it, now: 2 Pods.");
    assert!(
        plan[b + 2].contains("Could not count ConfigMaps"),
        "{}",
        plan[b + 2]
    );
    let rows = target_rows(&lines);
    assert!(rows[0].says.ends_with("now: 7 Pods."), "{}", rows[0].says);
    assert!(
        rows[1].says.contains("Could not count ConfigMaps"),
        "{}",
        rows[1].says
    );
}

// covers #1404: Enter cancels every fleet plan, whatever it does: it runs on several clusters and
// opens by itself. With nothing to run there is only Close.
#[test]
fn enter_cancels_every_fleet_plan() {
    let lines = [
        acts("dev", "Changes it."),
        left_out("prod", "not connected"),
    ];
    let manifest = || flint_core::fleet::FleetManifest::new("kind: Deployment");
    for action in [
        FleetAction::RolloutRestart,
        FleetAction::Scale { to: 0 },
        FleetAction::Scale { to: 2 },
        FleetAction::ApplyYaml {
            manifest: manifest(),
        },
        FleetAction::Delete,
    ] {
        let (dialog, _) = plan_dialog(&action, &object(), &lines);
        assert!(dialog.default_cancel, "{action:?}");
        let (nothing, _) = plan_dialog(&action, &object(), &lines[1..]);
        assert!(!nothing.default_cancel && nothing.cancel.is_empty());
    }
}

// covers #1405: a fleet scale's plan says an autoscaler, or one that could not be read, under its
// member alone, and says once which members have none.
#[test]
fn a_fleet_scale_says_which_members_have_an_autoscaler() {
    const NONE: &str = "No HorizontalPodAutoscaler or KEDA ScaledObject targets it.";
    let member = |cluster: &str, blast: &[&str], none: Option<&'static str>| {
        let mut line = acts(cluster, "Replicas: 2 to 5.");
        if let Verdict::Acts {
            blast: lines,
            unscaled,
            ..
        } = &mut line.verdict
        {
            *lines = blast.iter().map(|b| (*b).to_owned()).collect();
            *unscaled = none;
        }
        line
    };
    let hpa = "HorizontalPodAutoscaler demo/web scales it between 2 to 6 replicas: it will \
               override this count.";
    let unread = "Could not read its HorizontalPodAutoscalers (forbidden): one may override this \
                  count.";
    let lines = [
        member("a", &[], Some(NONE)),
        member("b", &[hpa], None),
        member("c", &[unread], None),
        member("d", &[], Some(NONE)),
        member("e", &[], Some("No HorizontalPodAutoscaler targets it.")),
    ];
    let (text, _) = plan_dialog(&FleetAction::Scale { to: 5 }, &object(), &lines);
    let plan: Vec<&str> = text.text.lines().skip(2).take(9).collect();
    assert_eq!(
        plan,
        [
            "a: Replicas: 2 to 5.",
            "b: Replicas: 2 to 5.",
            &format!("  {hpa}"),
            "c: Replicas: 2 to 5.",
            &format!("  {unread}"),
            "d: Replicas: 2 to 5.",
            "e: Replicas: 2 to 5.",
            "No HorizontalPodAutoscaler or KEDA ScaledObject targets it on a, d.",
            "No HorizontalPodAutoscaler targets it on e.",
        ]
    );
}

// covers #1152: with nothing to run, the dialog says the action asked for, never another's.
#[test]
fn nothing_to_run_says_the_action_asked_for() {
    let lines = [left_out("prod", "not connected")];
    for (choice, title) in [
        (FleetChoice::RolloutRestart, "Nothing to restart for web"),
        (FleetChoice::Scale, "Nothing to scale for web"),
        (FleetChoice::ApplyYaml, "Nothing to apply for web"),
        (FleetChoice::Delete, "Nothing to delete for web"),
    ] {
        let dialog = nothing_to_run(choice, &object(), &lines);
        assert_eq!(dialog.title, title);
        assert!(
            dialog.text.contains("prod: left out: not connected"),
            "{}",
            dialog.text
        );
        assert_eq!(dialog.ok, "Close");
    }
}
