use std::cell::Cell;
use std::rc::Rc;

use flint_core::alerts::{Alert, AlertEvent, AlertKey, AlertSubject, AlertSummary};
use flint_core::handle::ReadPin;
use flint_core::problems::{ProblemKind, ProblemSeverity};
use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::test::{ElementSnapshot, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    Anchor, AnyWindowHandle, AppContext as _, Bounds, Context, IntoElement, ParentElement as _,
    Point, Render, Styled as _, TestAppContext, Window, WindowBounds, WindowOptions, div, px, size,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::super::AlertOrigin;
use super::{Group, Level, Row, SHOWN_OPEN, Source, add_groups, group, heading, raised_label};
use crate::ui::menu_fit;

fn raised(kind: ProblemKind) -> AlertEvent {
    AlertEvent::Raised(Alert {
        cluster: "c".into(),
        key: AlertKey {
            kind,
            subject: AlertSubject::Node { name: "n".into() },
        },
        affected: 1,
        summary: "s",
    })
}

fn row(tag: &str, level: Level) -> Row {
    Row {
        tag: tag.to_owned(),
        text: format!("alert {tag}"),
        level,
        acknowledged: false,
        snoozed: false,
        when: "Raised 10:00".to_owned(),
        unsent: None,
        investigate: Ok(()),
    }
}

fn on(context: &str) -> Source {
    Source::Cluster(context.into())
}

/// An identity of `context` it no longer has, told apart by `definition`.
fn changed(context: &str, definition: u64) -> Source {
    Source::Changed {
        context: context.into(),
        origin: AlertOrigin {
            pin: ReadPin {
                definition,
                server: Some("https://a.example".to_owned()),
            },
            generation: 1,
        },
    }
}

fn label(source: &Source) -> String {
    match source {
        Source::Fleet => "fleet".to_owned(),
        Source::Cluster(context) => context.to_string(),
        Source::Changed { context, .. } => format!("{context} (changed)"),
    }
}

fn tags(group: &Group) -> Vec<&str> {
    group.rows.iter().map(|r| r.tag.as_str()).collect()
}

#[test]
fn levels_follow_the_problem_severity_and_recoveries_need_nothing() {
    assert_eq!(Level::of(&raised(ProblemKind::CrashLoop)), Level::Critical);
    assert_eq!(Level::of(&raised(ProblemKind::JobFailed)), Level::Warning);
    let AlertEvent::Raised(alert) = raised(ProblemKind::CrashLoop) else {
        unreachable!()
    };
    assert_eq!(Level::of(&AlertEvent::Resolved(alert)), Level::Other);
    let unavailable = AlertEvent::ClusterUnavailable {
        reason: None,
        cluster: "c".into(),
        open: 2,
    };
    assert_eq!(Level::of(&unavailable), Level::Warning);
    let available = AlertEvent::ClusterAvailable {
        cluster: "c".into(),
    };
    assert_eq!(Level::of(&available), Level::Other);
    let summary = |new, resolved, highest| {
        AlertEvent::Summary(AlertSummary {
            cluster: "c".into(),
            new,
            resolved,
            untracked: 0,
            highest,
        })
    };
    assert_eq!(
        Level::of(&summary(2, 0, Some(ProblemSeverity::Critical))),
        Level::Critical
    );
    assert_eq!(Level::of(&summary(2, 0, None)), Level::Warning);
    assert_eq!(Level::of(&summary(0, 3, None)), Level::Other);
    assert!(Level::Warning.needs_attention() && !Level::Other.needs_attention());
}

#[test]
fn alerts_group_by_cluster_most_urgent_first_then_newest() {
    // Newest first: c's warning, a's recovery, b's critical, a's warning.
    let groups = group(
        [
            (on("c"), row("c1", Level::Warning)),
            (on("a"), row("a1", Level::Other)),
            (on("b"), row("b1", Level::Critical)),
            (on("a"), row("a2", Level::Warning)),
        ],
        label,
    );
    let order: Vec<Vec<&str>> = groups.iter().map(tags).collect();
    assert_eq!(order, [vec!["b1"], vec!["c1"], vec!["a1", "a2"]]);
    assert_eq!(groups[0].label, "b");
}

#[test]
fn a_changed_identity_and_several_clusters_get_entries_of_their_own() {
    // Newest first. a went A, then B, then A again: its first A alerts are not its current ones.
    let groups = group(
        [
            (on("a"), row("now", Level::Warning)),
            (Source::Fleet, row("fleet", Level::Critical)),
            (changed("a", 2), row("on-b", Level::Critical)),
            (changed("a", 1), row("first-a", Level::Critical)),
            (changed("b", 1), row("b-old", Level::Other)),
        ],
        label,
    );
    let entries: Vec<(&str, Vec<&str>)> =
        groups.iter().map(|g| (g.label.as_str(), tags(g))).collect();
    assert_eq!(
        entries,
        [
            ("fleet", vec!["fleet"]),
            ("a (changed) #1", vec!["on-b"]),
            ("a (changed) #2", vec!["first-a"]),
            ("a", vec!["now"]),
            ("b (changed)", vec!["b-old"]),
        ],
        "the critical alerts count against none of a's current entry"
    );
}

#[test]
fn a_long_cluster_name_is_cut_in_its_middle_and_keeps_its_counts() {
    let group = Group {
        label: format!("{} (changed) #2", "x".repeat(80)),
        rows: vec![row("c", Level::Critical)],
    };
    let title = group.title(50);
    assert!(title.chars().count() <= 50, "{title}");
    assert!(title.ends_with("#2: 1 critical (1 alert)"), "{title}");
    assert!(title.contains('…'), "{title}");
}

#[test]
fn a_cluster_entry_counts_what_is_new_and_all_it_holds() {
    let mut snoozed = row("s", Level::Critical);
    snoozed.snoozed = true;
    let mut acknowledged = row("k", Level::Warning);
    acknowledged.acknowledged = true;
    let group = Group {
        label: "prod".to_owned(),
        rows: vec![
            row("c1", Level::Critical),
            row("c2", Level::Critical),
            row("w", Level::Warning),
            row("r", Level::Other),
            snoozed,
            acknowledged,
        ],
    };
    assert_eq!(
        group.title(usize::MAX),
        "prod: 2 critical, 1 warning (6 alerts)"
    );

    let quiet = Group {
        label: "dev".to_owned(),
        rows: vec![row("r", Level::Other)],
    };
    assert_eq!(quiet.title(usize::MAX), "dev: nothing new (1 alert)");
    assert_eq!(heading(3, 40), "Alerts: 3 new of 40");
}

#[test]
fn a_cluster_shows_its_newest_open_alerts_and_all_of_them_behind_one_entry() {
    let mut rows: Vec<Row> = (0..SHOWN_OPEN + 2)
        .map(|i| row(&format!("r{i}"), Level::Warning))
        .collect();
    rows[0].acknowledged = true;
    let group = Group {
        label: "prod".to_owned(),
        rows,
    };
    let shown: Vec<&str> = group.shown().iter().map(|r| r.tag.as_str()).collect();
    assert_eq!(shown.len(), SHOWN_OPEN);
    assert_eq!(shown[0], "r1", "acknowledged ones wait under All");
    assert!(group.has_more());

    let few = Group {
        label: "dev".to_owned(),
        rows: vec![row("a", Level::Warning), row("b", Level::Critical)],
    };
    assert!(!few.has_more(), "nothing left out, so no All entry");
}

#[test]
fn a_cluster_shows_an_older_critical_alert_before_newer_warnings() {
    let mut rows: Vec<Row> = (0..9)
        .map(|i| row(&format!("w{i}"), Level::Warning))
        .collect();
    rows.push(row("critical", Level::Critical));
    let group = Group {
        label: "prod".to_owned(),
        rows,
    };
    let shown: Vec<&str> = group.shown().iter().map(|r| r.tag.as_str()).collect();
    assert_eq!(
        shown,
        ["critical", "w0", "w1", "w2", "w3", "w4", "w5", "w6"]
    );
    assert!(group.has_more());
}

#[test]
fn a_cluster_shows_snoozed_alerts_after_unsnoozed_ones() {
    let mut snoozed = row("s", Level::Critical);
    snoozed.snoozed = true;
    let mut acknowledged = row("a", Level::Critical);
    acknowledged.acknowledged = true;
    let group = Group {
        label: "prod".to_owned(),
        rows: vec![snoozed, acknowledged, row("w", Level::Warning)],
    };
    let shown: Vec<&str> = group.shown().iter().map(|r| r.tag.as_str()).collect();
    assert_eq!(shown, ["w", "s"]);
    assert!(group.has_more(), "the acknowledged alert waits under All");
}

#[test]
fn an_alert_submenu_is_named_by_its_state_and_text() {
    let mut r = row("x", Level::Warning);
    assert_eq!(r.label(), "alert x");
    r.snoozed = true;
    assert_eq!(r.label(), "Snoozed: alert x");
    r.acknowledged = true;
    assert_eq!(r.label(), "Acknowledged: alert x");
}

#[test]
fn raised_says_the_day_only_when_it_is_not_today() {
    let zone = TimeZone::UTC;
    let now: Timestamp = "2026-12-07T15:00:00Z".parse().unwrap();
    let today: Timestamp = "2026-12-07T09:05:00Z".parse().unwrap();
    let before: Timestamp = "2026-12-06T23:30:00Z".parse().unwrap();
    let last_year: Timestamp = "2025-12-31T08:00:00Z".parse().unwrap();
    assert_eq!(raised_label(today, now, &zone), "Raised 09:05");
    assert_eq!(raised_label(before, now, &zone), "Raised Dec 6, 23:30");
    assert_eq!(
        raised_label(last_year, now, &zone),
        "Raised Dec 31 2025, 08:00"
    );
}

/// Top-right Alerts button opening `groups` anchored `TopRight`, as the header does.
struct Host {
    groups: Vec<Group>,
    toggle_clicks: Rc<Cell<usize>>,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let groups = self.groups.clone();
        let clicks = Rc::clone(&self.toggle_clicks);
        div().size_full().flex().justify_end().items_start().child(
            Button::new("alerts-menu")
                .label("Alerts")
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                    let clicks = Rc::clone(&clicks);
                    let menu = menu_fit::fit_menu(menu, window)
                        // Full menu width so the cluster submenu opens left while the alert
                        // submenu fits and opens right, matching the header's Alerts menu.
                        .min_w(px(500.))
                        .item(
                            PopupMenuItem::new("Desktop notifications")
                                .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                        )
                        .separator();
                    add_groups(menu, groups.clone(), window, cx)
                }),
        )
    }
}

fn open_inbox(cx: &mut TestAppContext, groups: Vec<Group>) -> (AnyWindowHandle, Rc<Cell<usize>>) {
    cx.update(gpui_kit::init);
    open_inbox_window(cx, groups)
}

fn open_inbox_window(
    cx: &mut TestAppContext,
    groups: Vec<Group>,
) -> (AnyWindowHandle, Rc<Cell<usize>>) {
    let clicks = Rc::new(Cell::new(0));
    let seen = Rc::clone(&clicks);
    let window = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1200.), px(600.)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|_| Host {
                        groups,
                        toggle_clicks: seen,
                    })
                },
            )
        })
        .unwrap()
        .0;
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("alerts-menu", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    (window, clicks)
}

fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| {
        window.press(key, cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn menu_labeled(window: &Window, label: Option<&str>) -> Option<ElementSnapshot> {
    window
        .find_all("popup-menu")
        .into_iter()
        .find(|menu| menu.label() == label)
}

#[gpui_kit::test]
async fn alert_actions_follow_kubeconfig_changes_while_the_menu_is_open(cx: &mut TestAppContext) {
    use super::super::{AlertCenter, Alerts};
    use crate::notifications::FreedesktopSender;
    use crate::ui::support_tests::open_workspace;
    use flint_core::{ClustersSnapshot, Event};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        let center =
            cx.new(|cx| AlertCenter::new(t.model.clone(), Arc::new(FreedesktopSender), cx));
        cx.set_global(Alerts(center.clone()));
        center
    });
    center.update(cx, |center, cx| {
        center.summary_alert_for_test("kind-alpha", cx);
    });
    let mut clusters = t.model.read_with(cx, |model, _| model.clusters.clone());
    let mut pause = |cx: &mut TestAppContext, paused| {
        clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha")
            .unwrap()
            .paused = paused;
        t.feed(
            cx,
            Event::ClustersChanged(Arc::new(ClustersSnapshot {
                clusters: clusters.clone(),
                ..Default::default()
            })),
        );
    };

    // Capture a real prompt refusal at root construction, then recover before entering.
    pause(cx, true);
    let groups = center.read_with(cx, |center, cx| center.inbox(cx));
    let (window, _) = open_inbox_window(cx, groups);
    pause(cx, false);
    for key in ["down", "down", "right"] {
        press(cx, window, key);
    }
    cx.update_window(window, |_, window, _| {
        for label in ["Open", "Investigate with agent (copies a prompt)"] {
            assert_ne!(
                window.find_by_label(label).disabled(),
                Some(true),
                "{label}"
            );
        }
    })
    .unwrap();

    // The same visible leaf must also stop offering both actions immediately.
    pause(cx, true);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for action in ["Open", "Investigate"] {
            let label = format!(
                "{action} unavailable: cluster is paused until its kubeconfig is confirmed"
            );
            assert_eq!(
                window.find_by_label(&label).disabled(),
                Some(true),
                "{label}"
            );
        }
    })
    .unwrap();
}

// covers #1177: anchored top right, the cluster submenu opens left while the alert submenu opens
// right; Right Arrow enters and Left Arrow leaves every level without bouncing back to the parent.
#[gpui_kit::test]
async fn right_and_left_arrows_move_through_an_opposite_side_inbox(cx: &mut TestAppContext) {
    let cluster_label = "prod: 1 critical (1 alert)";
    let alert_label = "alert a1";
    let (window, clicks) = open_inbox(
        cx,
        vec![Group {
            label: "prod".to_owned(),
            rows: vec![row("a1", Level::Critical)],
        }],
    );

    // Right Arrow on a regular item does not activate it.
    press(cx, window, "down");
    press(cx, window, "right");
    assert_eq!(clicks.get(), 0, "Right Arrow must not trigger a leaf item");

    // Highlight the cluster submenu, then enter it with Right Arrow.
    press(cx, window, "down");
    press(cx, window, "right");
    cx.update_window(window, |_, window, _| {
        let root = menu_labeled(window, None).expect("root menu");
        let cluster = menu_labeled(window, Some(cluster_label)).expect("cluster submenu");
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert!(
            cluster.bounds().right() <= root.bounds().left(),
            "cluster opens left of root: cluster={:?}, root={:?}",
            cluster.bounds(),
            root.bounds()
        );
        assert!(
            alert.bounds().origin.x > cluster.bounds().origin.x
                && alert.bounds().right() > cluster.bounds().right(),
            "alert opens right of cluster: alert={:?}, cluster={:?}",
            alert.bounds(),
            cluster.bounds()
        );
        assert_eq!(cluster.focused(), Some(true));
        assert_eq!(alert.focused(), Some(false));
    })
    .unwrap();

    // Right Arrow enters the alert's actions instead of bouncing back to the root menu.
    press(cx, window, "right");
    cx.update_window(window, |_, window, _| {
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert_eq!(alert.focused(), Some(true));
    })
    .unwrap();

    // A further Right Arrow inside the leaf action menu stays there.
    press(cx, window, "right");
    cx.update_window(window, |_, window, _| {
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert_eq!(alert.focused(), Some(true));
    })
    .unwrap();

    // Left Arrow steps back out: alert -> cluster -> root, and stays at root.
    press(cx, window, "left");
    cx.update_window(window, |_, window, _| {
        let cluster = menu_labeled(window, Some(cluster_label)).expect("cluster submenu");
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert_eq!(cluster.focused(), Some(true));
        assert_eq!(alert.focused(), Some(false));
    })
    .unwrap();

    press(cx, window, "left");
    cx.update_window(window, |_, window, _| {
        let root = menu_labeled(window, None).expect("root menu");
        let cluster = menu_labeled(window, Some(cluster_label)).expect("cluster submenu");
        assert_eq!(root.focused(), Some(true));
        assert_eq!(cluster.focused(), Some(false));
        assert!(
            menu_labeled(window, Some(alert_label)).is_none(),
            "leaving the cluster closes the alert submenu"
        );
    })
    .unwrap();

    press(cx, window, "left");
    cx.update_window(window, |_, window, _| {
        let root = menu_labeled(window, None).expect("root menu");
        let cluster = menu_labeled(window, Some(cluster_label)).expect("cluster submenu");
        assert_eq!(root.focused(), Some(true));
        assert_eq!(cluster.focused(), Some(false));
    })
    .unwrap();

    // Re-entering with Right Arrow reaches the alert actions cleanly again.
    press(cx, window, "right");
    press(cx, window, "right");
    cx.update_window(window, |_, window, _| {
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert_eq!(alert.focused(), Some(true));
    })
    .unwrap();
}

// covers #1177: Right and Left Arrow also move into and out of the "All N alerts" level.
#[gpui_kit::test]
async fn right_and_left_arrows_reach_all_alerts_and_return(cx: &mut TestAppContext) {
    let total = SHOWN_OPEN + 1;
    let rows: Vec<Row> = (0..total)
        .map(|i| row(&format!("r{i}"), Level::Warning))
        .collect();
    let cluster_label = format!("prod: {total} warning ({total} alerts)");
    let all_label = format!("All {total} alerts");
    let alert_label = "alert r0";
    let (window, _) = open_inbox(
        cx,
        vec![Group {
            label: "prod".to_owned(),
            rows,
        }],
    );

    // Root -> cluster -> "All N alerts" -> alert actions.
    press(cx, window, "down");
    press(cx, window, "down");
    press(cx, window, "right");
    press(cx, window, "up");
    press(cx, window, "right");
    cx.update_window(window, |_, window, _| {
        let all = menu_labeled(window, Some(&all_label)).expect("All N alerts submenu");
        assert_eq!(all.focused(), Some(true));
    })
    .unwrap();

    press(cx, window, "right");
    cx.update_window(window, |_, window, _| {
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert_eq!(alert.focused(), Some(true));
    })
    .unwrap();

    // Step back out through every level to the root menu.
    press(cx, window, "left");
    cx.update_window(window, |_, window, _| {
        let all = menu_labeled(window, Some(&all_label)).expect("All N alerts submenu");
        let alert = menu_labeled(window, Some(alert_label)).expect("alert submenu");
        assert_eq!(all.focused(), Some(true));
        assert_eq!(alert.focused(), Some(false));
    })
    .unwrap();

    press(cx, window, "left");
    cx.update_window(window, |_, window, _| {
        let cluster = menu_labeled(window, Some(&cluster_label)).expect("cluster submenu");
        let all = menu_labeled(window, Some(&all_label)).expect("All N alerts submenu");
        assert_eq!(cluster.focused(), Some(true));
        assert_eq!(all.focused(), Some(false));
    })
    .unwrap();

    press(cx, window, "left");
    cx.update_window(window, |_, window, _| {
        let root = menu_labeled(window, None).expect("root menu");
        let cluster = menu_labeled(window, Some(&cluster_label)).expect("cluster submenu");
        assert_eq!(root.focused(), Some(true));
        assert_eq!(cluster.focused(), Some(false));
    })
    .unwrap();
}
