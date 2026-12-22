//! The overview's problem list: grouping, showing every row, and what is suppressed.

use flint_core::problems::{
    Problem, ProblemId, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Focusable as _, TestAppContext, VisualTestContext,
    WindowOptions, px, size,
};
use jiff::Timestamp;

use super::super::DashboardView;
use super::super::tests::full_model;
use super::{MAX_PROBLEM_ROWS, OpenScope, ProblemsPanel, problems_panel, with_suppressed};

fn problem(kind: ProblemKind, subject: ProblemSubject, owner: Option<&str>) -> Problem {
    Problem {
        id: ProblemId {
            cluster: "one".into(),
            kind,
            subject,
        },
        owner: owner.map(|name| ProblemOwner::workload(WorkloadKind::Deployment, name)),
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

fn crash(pod: usize, owner: Option<&str>) -> Problem {
    let subject = ProblemSubject::Container {
        namespace: "shop".into(),
        pod: format!("web-{pod}"),
        pod_uid: None,
        container: "app".into(),
    };
    problem(ProblemKind::CrashLoop, subject, owner)
}

fn node() -> Problem {
    let subject = ProblemSubject::Node {
        name: "n1".into(),
        uid: None,
    };
    problem(ProblemKind::NodeNotReady, subject, None)
}

fn panel(problems: &[Problem], suppressed: usize) -> ProblemsPanel {
    let scope = OpenScope {
        cluster: "one".into(),
        server: Some("https://one".into()),
    };
    problems_panel(
        problems,
        0,
        suppressed,
        true,
        false,
        &scope,
        Timestamp::UNIX_EPOCH,
    )
}

#[test]
fn the_pods_of_one_deployment_are_one_row_beside_a_failing_node() {
    let mut problems: Vec<_> = (0..25).map(|pod| crash(pod, Some("web"))).collect();
    problems.push(node());
    let ProblemsPanel::Rows { rows, .. } = panel(&problems, 0) else {
        panic!("it was read")
    };
    let mut labels: Vec<_> = rows.iter().map(super::ProblemRow::label).collect();
    labels.sort();
    assert_eq!(
        labels,
        [
            "Critical: Container keeps crashing and restarting (25 problems) on Deployment \
             shop/web",
            "Critical: Node is not ready on Node n1",
        ]
    );
    let group = rows.iter().find(|row| row.problems == 25).unwrap();
    assert_eq!(group.open.kind, "Deployment.apps");
    assert_eq!(group.open.name, "web");
}

fn open(cx: &mut TestAppContext, panel: ProblemsPanel) -> AnyWindowHandle {
    let mut model = full_model();
    model.problems = panel;
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::registry::init(cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let view = cx.new(|cx| DashboardView::new(model, cx));
            window.focus(&view.focus_handle(cx), cx);
            view
        })
        .unwrap()
        .0
    })
}

// covers UP-65
#[gpui_kit::test]
fn every_row_can_be_shown_from_the_keyboard_and_folded_again(cx: &mut TestAppContext) {
    const TOTAL: usize = MAX_PROBLEM_ROWS + 5;
    let problems: Vec<_> = (0..TOTAL).map(|pod| crash(pod, None)).collect();
    let window = open(cx, panel(&problems, 0));
    VisualTestContext::from_window(window, cx).simulate_resize(size(px(900.), px(800.)));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let last = ("dashboard-problem", TOTAL - 1);
        assert!(window.try_find(last).is_none());
        assert_eq!(
            window.find("dashboard-problems-more").label(),
            Some("Showing 20 of 25 problem rows.")
        );
        for _ in 0..200 {
            if window.find("dashboard-problems-view-all").focused() == Some(true) {
                break;
            }
            window.press("down", cx);
        }
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find(last).is_some());
        assert!(window.try_find("dashboard-problems-more").is_none());
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find(last).is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn suppressed_problems_are_never_an_all_clear(cx: &mut TestAppContext) {
    let window = open(cx, panel(&[], 1));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("dashboard-problems-empty").label(),
            Some("No problems found (1 suppressed).")
        );
        assert!(
            window
                .try_find("dashboard-problems-show-suppressed")
                .is_some()
        );
    })
    .unwrap();

    let window = open(cx, panel(&[node()], 2));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("dashboard-problems-suppressed").label(),
            Some("2 suppressed.")
        );
    })
    .unwrap();

    let window = open(cx, panel(&[], 0));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("dashboard-problems-empty").label(),
            Some("No problems found.")
        );
        assert!(
            window
                .try_find("dashboard-problems-show-suppressed")
                .is_none()
        );
    })
    .unwrap();
    assert_eq!(with_suppressed("2 problem rows.", 0), "2 problem rows.");
}
