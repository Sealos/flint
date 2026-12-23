//! What the compare view says about each cluster and field.

use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::ObjectDetail;
use flint_core::read::KindId;
use gpui_kit::test::TestWindowExt as _;

use super::super::support_tests::{TestWorkspace, kubeconfig_yaml, open_workspace_with};
use serde_json::{Value, json};

use super::*;
use core::prelude::v1::test;
use std::time::Duration;

const EU: &str = "arn:aws:eks:eu-west-1:123456789012:cluster/payments";
const US: &str = "arn:aws:eks:us-east-1:123456789012:cluster/payments";

fn present(object: Value) -> SideRead {
    SideRead::Present(Arc::new(ObjectDetail {
        object,
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }))
}

fn target(kind: KindId) -> CompareTarget {
    CompareTarget {
        kind,
        namespace: Some("demo".into()),
        name: "web".into(),
    }
}

fn config(value: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": "web", "namespace": "demo"},
        "data": {"mode": value, "same": "1"},
    })
}

fn model(target: &CompareTarget, reads: &[SideRead], show_same: bool) -> CompareModel {
    let clusters = [EU.to_owned(), US.to_owned()];
    let names = ClusterNames::new([EU, US], &BTreeMap::new());
    let comparison = compare(target, reads, CompareOptions::default());
    CompareModel::new(
        target,
        &clusters[..reads.len()],
        &names,
        &comparison,
        show_same,
    )
}

#[test]
fn each_side_names_its_exact_cluster() {
    let target = target(KindId::new("", "configmaps"));
    let shown = model(
        &target,
        &[present(config("a")), present(config("b"))],
        false,
    );
    let names = ClusterNames::new([EU, US], &BTreeMap::new());
    assert_eq!(shown.headers[0].name, names.exact(EU));
    assert_eq!(shown.headers[1].name, names.exact(US));
    assert_ne!(shown.headers[0].name, shown.headers[1].name);
    assert_eq!(shown.title, "configmaps demo/web");
}

#[test]
fn a_cluster_name_wraps_instead_of_clipping() {
    let mut name = side_name(EU);
    let style = name.style();
    assert_eq!(style.text.white_space, Some(WhiteSpace::Normal));
    assert_eq!(style.text.text_overflow, None);
}

#[test]
fn only_differences_show_until_asked_for_the_rest() {
    let target = target(KindId::new("", "configmaps"));
    let reads = [present(config("a")), present(config("b"))];
    let shown = model(&target, &reads, false);
    assert_eq!(shown.verdict, "1 configuration field differs.");
    assert_eq!(shown.rows.len(), 1);
    assert_eq!(shown.rows[0].path, "data.mode");
    assert_eq!(shown.rows[0].cells, ["a", "b"]);
    assert!(model(&target, &reads, true).rows.len() > 1);
}

#[test]
fn secret_values_draw_as_the_mask() {
    let target = target(KindId::new("", "secrets"));
    let secret = |value: &str| {
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "web", "namespace": "demo"},
            "data": {"password": value},
        })
    };
    let reads = [present(secret("b25l")), present(secret("dHdv"))];
    let shown = model(&target, &reads, false);
    assert_eq!(
        shown.verdict,
        "No configuration differences found. 1 hidden value was not compared. \
         A Secret's status is never compared."
    );
    assert_eq!(shown.rows[0].cells, [MASK, MASK]);
    let text = format!("{shown:?}");
    assert!(!text.contains("b25l") && !text.contains("dHdv"));
}

#[test]
fn an_unreadable_side_says_so_and_is_not_called_missing() {
    let target = target(KindId::new("", "configmaps"));
    let reads = [
        present(config("a")),
        SideRead::Unavailable(format!("\"{US}\" is not connected")),
    ];
    let shown = model(&target, &reads, true);
    assert!(shown.headers[1].problem);
    assert!(shown.headers[1].status.starts_with(UNAVAILABLE));
    assert!(shown.headers[1].status.contains("is not connected"));
    assert_eq!(
        shown.verdict,
        "Fewer than two clusters have a readable object · 0 of 2 clusters compared · 1 unavailable"
    );
    assert!(shown.rows.iter().all(|row| row.cells[1] == UNAVAILABLE));
}

#[test]
fn a_side_still_reading_is_not_called_unavailable() {
    let target = target(KindId::new("", "configmaps"));
    let shown = model(&target, &[present(config("a")), SideRead::Reading], true);
    assert_eq!(shown.verdict, READING);
    assert_eq!(shown.headers[1].status, READING);
    assert!(shown.rows.iter().all(|row| row.cells[1] == READING));
}

#[test]
fn a_side_without_the_object_is_missing() {
    let target = target(KindId::new("", "configmaps"));
    let shown = model(&target, &[present(config("a")), SideRead::Missing], true);
    assert_eq!(shown.headers[1].status, MISSING);
    assert!(shown.rows.iter().all(|row| row.cells[1] == MISSING));
}

#[test]
fn cluster_text_stays_on_one_bounded_line() {
    let target = target(KindId::new("", "configmaps"));
    let long = "x".repeat(MAX_VALUE_CHARS + 1);
    let reads = [present(config("a\nb\u{202e}c")), present(config(&long))];
    let shown = model(&target, &reads, false);
    let cells = &shown.rows[0].cells;
    assert!(!cells[0].contains('\n') && !cells[0].contains('\u{202e}'));
    assert!(cells[1].ends_with(&format!("… ({} characters)", MAX_VALUE_CHARS + 1)));
}

#[test]
fn a_cluster_listed_twice_gets_one_column() {
    let clusters = distinct(vec![EU.to_owned(), US.to_owned(), EU.to_owned()]);
    assert_eq!(clusters, [EU, US]);
}

fn summary(name: &str, state: ConnectionState, paused: bool) -> ClusterSummary {
    ClusterSummary {
        info: flint_core::kubeconfig::ContextInfo {
            name: name.into(),
            cluster: None,
            user: None,
            namespace: None,
            server: None,
            proxy_url: None,
            proxy_source: None,
            source: "/k".into(),
        },
        state,
        generation: 1,
        definition: 1,
        endpoint: 1,
        fingerprint: Some(1),
        write_epoch: 0,
        confirmed: true,
        provisional: false,
        paused,
    }
}

fn connected(name: &str) -> ClusterSummary {
    let version = flint_core::ServerVersion {
        git_version: "v1".into(),
        platform: "linux/arm64".into(),
    };
    summary(name, ConnectionState::Connected(version), false)
}

fn paused(name: &str) -> ClusterSummary {
    summary(name, ConnectionState::AwaitingConfirmation, true)
}

#[test]
fn columns_are_the_origin_then_connected_and_paused_clusters() {
    let clusters = [
        summary("idle", ConnectionState::Disconnected, false),
        connected("other"),
        paused("held"),
        connected("origin"),
    ];
    assert_eq!(
        compare_clusters("origin", &clusters),
        ["origin", "other", "held"]
    );
}

#[test]
fn a_comparison_needs_another_readable_cluster() {
    let alone = [connected("origin"), paused("held")];
    assert_eq!(
        candidates(&alone, None).can_compare("origin").unwrap_err(),
        NO_OTHER_CLUSTER
    );
    let two = [connected("origin"), connected("other")];
    assert_eq!(candidates(&two, None).can_compare("origin"), Ok(()));
    let origin_paused = [paused("origin"), connected("other")];
    assert!(
        candidates(&origin_paused, None)
            .can_compare("origin")
            .unwrap_err()
            .contains(PAUSED)
    );
}

#[test]
fn set_candidates_keep_only_current_members_with_origin_first() {
    let clusters = [
        connected("outside"),
        connected("left"),
        connected("member"),
        paused("held-outside"),
        connected("origin"),
    ];
    let scoped = candidates(&clusters, Some(&["origin", "member"]));
    assert!(scoped.scope.is_some());
    assert!(scoped.has_other("origin"));
    assert_eq!(scoped.can_compare("origin"), Ok(()));
    assert_eq!(scoped.columns("origin"), ["origin", "member"]);
}

#[test]
fn set_candidates_refuse_with_set_reason_when_no_other_member_is_connected() {
    let clusters = [
        connected("outside"),
        paused("held-member"),
        summary("disconnected-member", ConnectionState::Disconnected, false),
        connected("origin"),
    ];
    // Another cluster outside the set is connected, and a set member is paused or disconnected.
    let paused_other = candidates(&clusters, Some(&["origin", "held-member"]));
    assert!(paused_other.scope.is_some());
    assert!(!paused_other.has_other("origin"));
    assert_eq!(
        paused_other.can_compare("origin").unwrap_err(),
        NO_OTHER_SET_MEMBER
    );

    // Every other member left the set, leaving only origin in current_members.
    let alone = candidates(&clusters, Some(&["origin"]));
    assert!(alone.scope.is_some());
    assert!(!alone.has_other("origin"));
    assert_eq!(
        alone.can_compare("origin").unwrap_err(),
        NO_OTHER_SET_MEMBER
    );
}

#[test]
fn candidates_stay_unfiltered_outside_a_set() {
    let clusters = [
        connected("outside"),
        connected("member"),
        connected("origin"),
    ];
    let no_set = candidates(&clusters, None);
    assert_eq!(no_set.scope, None);
    assert_eq!(no_set.columns("origin"), ["origin", "outside", "member"]);
}

#[test]
fn a_member_that_left_the_set_is_not_compared() {
    // Connected again, perhaps on another server, with two members still there to compare with.
    let clusters = [connected("origin"), connected("a"), connected("b")];
    let left = candidates(&clusters, Some(&["a", "b"]));
    assert_eq!(left.can_compare("origin").unwrap_err(), LEFT_SET);
}

#[test]
fn paused_and_removed_clusters_are_held_back() {
    let clusters = [connected("live"), paused("held")];
    assert_eq!(held_back("live", &clusters), None);
    assert_eq!(held_back("held", &clusters), Some(PAUSED));
    assert_eq!(held_back("gone", &clusters), Some(REMOVED));
}

#[test]
fn a_refusal_is_one_sentence() {
    assert_eq!(
        refused("alpha is not connected."),
        "Can't compare this object: alpha is not connected."
    );
}

#[test]
fn every_compare_action_is_bound() {
    use crate::ui::registry::{Scope, tests::assert_binds_scope};
    assert_binds_scope(Scope::Compare, CompareView::bind_actions);
}

fn at(mut cluster: ClusterSummary, server: &str, definition: u64) -> ClusterSummary {
    cluster.info.server = Some(server.to_owned());
    cluster.definition = definition;
    cluster
}

// covers #449: a column stays on the definition it opened on, also through a move back.
#[test]
fn a_column_is_held_once_its_cluster_changes() {
    let opened = at(connected(EU), "https://a.example", 1);
    let pin = opened.read_pin();
    assert_eq!(
        column_held(EU, Some(&pin), std::slice::from_ref(&opened)),
        None
    );
    for moved in [
        at(connected(EU), "https://b.example", 2),
        at(connected(EU), "https://a.example", 2),
    ] {
        assert_eq!(column_held(EU, Some(&pin), &[moved]), Some(CHANGED));
    }
    let mut held = at(connected(EU), "https://b.example", 2);
    held.paused = true;
    assert_eq!(column_held(EU, Some(&pin), &[held]), Some(PAUSED));
    assert_eq!(column_held(EU, Some(&pin), &[]), Some(REMOVED));
}

// covers #449: removing `team` must not leave two columns both called `team`.
#[test]
fn retained_columns_keep_names_told_apart() {
    const PLAIN: &str = "team";
    const ARN: &str = "arn:aws:eks:eu-west-1:123456789012:cluster/team";
    let columns = [PLAIN.to_owned(), ARN.to_owned()];
    let names = column_names(&columns, &[connected(ARN)], &BTreeMap::new());
    assert_ne!(names.exact(PLAIN), names.exact(ARN));
}

#[test]
fn a_menu_object_names_its_kind_exactly() {
    let object = CompareObject {
        problem: None,
        cluster: EU.to_owned(),
        kind: "deployments.apps".to_owned(),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
    };
    assert_eq!(object.target().kind, KindId::new("apps", "deployments"));
}

// The core would answer "not connected" for this cluster, so the paused reason shows no request
// was made. The toggles change what is shown without reading again.
#[gpui_kit::test]
fn a_paused_cluster_is_not_read_and_the_controls_work(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let core = flint_core::CoreHandle::start(flint_core::CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: flint_core::Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    let source = cx.new(|cx| ClustersModel::new(core, flint_core::Settings::default(), None, cx));
    let view = cx.new(|cx| {
        source.update(cx, |model, _| {
            model.clusters = vec![connected(EU), paused(US)];
        });
        CompareView::new(
            source.clone(),
            EU.to_owned(),
            target(KindId::new("", "configmaps")),
            vec![EU.to_owned(), US.to_owned()],
            false,
            cx,
        )
    });
    cx.run_until_parked();
    let held = format!("{UNAVAILABLE}: {PAUSED}");
    view.read_with(cx, |view, _| {
        let side = &view.model().headers[1];
        assert_eq!(side.status, held);
        assert!(side.problem);
        assert!(!view.show_same() && !view.include_volatile());
    });
    view.update(cx, |view, cx| {
        view.set_show_same(true, cx);
        view.set_include_volatile(true, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(view.show_same() && view.include_volatile());
        assert_eq!(view.model().headers[1].status, held);
    });
}

const C: &str = "gamma";
const D: &str = "delta";
const E: &str = "epsilon";

fn detail_of(object: Value) -> Arc<ObjectDetail> {
    let SideRead::Present(detail) = present(object) else {
        unreachable!()
    };
    detail
}

/// The comparison of `values`, one `data.mode` per cluster.
fn model_of(reads: &[SideRead]) -> CompareModel {
    let target = target(KindId::new("", "configmaps"));
    let clusters: Vec<String> = [EU, US, C, D, E]
        .iter()
        .take(reads.len())
        .map(|c| (*c).to_owned())
        .collect();
    let names = ClusterNames::new(clusters.iter().map(String::as_str), &BTreeMap::new());
    let comparison = compare(&target, reads, CompareOptions::default());
    CompareModel::new(&target, &clusters, &names, &comparison, false)
}

#[test]
fn an_incomplete_comparison_says_what_it_covers() {
    let gone = || SideRead::Unavailable("timed out".to_owned());
    let differs = model_of(&[
        present(config("a")),
        present(config("b")),
        SideRead::Missing,
        gone(),
        gone(),
    ]);
    assert_eq!(
        differs.verdict,
        "1 configuration field differs · 2 of 5 clusters compared · 1 missing · 2 unavailable"
    );
    let matching = model_of(&[present(config("a")), present(config("a")), gone()]);
    assert_eq!(
        matching.verdict,
        "No configuration differences between those read · 2 of 3 clusters compared · 1 unavailable"
    );
    let alone = model_of(&[present(config("a")), SideRead::Missing]);
    assert_eq!(
        alone.verdict,
        "Fewer than two clusters have a readable object · 0 of 2 clusters compared · 1 missing"
    );
    let complete = model_of(&[present(config("a")), present(config("a"))]);
    assert_eq!(complete.verdict, "No configuration differences.");
}

#[test]
fn a_match_beside_an_unread_cluster_still_says_hidden_values_were_not_compared() {
    let target = target(KindId::new("", "secrets"));
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "web", "namespace": "demo"},
        "data": {"password": "b25l"},
    });
    let comparison = compare(
        &target,
        &[present(secret.clone()), present(secret), SideRead::Missing],
        CompareOptions::default(),
    );
    assert_eq!(
        text::verdict_text(&comparison),
        "No configuration differences found between those read. 1 hidden value was not compared. \
         A Secret's status is never compared · 2 of 3 clusters compared · 1 missing"
    );
}

#[test]
fn clusters_outside_the_columns_are_counted_in_words() {
    assert_eq!(text::left_out_text(0), None);
    assert_eq!(
        text::left_out_text(1).unwrap(),
        "1 connected cluster is not in this comparison. \
         Choose Compare Across Clusters again to add it."
    );
    assert!(
        text::left_out_text(2)
            .unwrap()
            .starts_with("2 connected clusters are")
    );
}

fn detail_model(reads: &[SideRead], target: &CompareTarget, path: &str) -> DetailModel {
    let comparison = compare(target, reads, CompareOptions::default());
    let shown = CompareModel::new(
        target,
        &[EU.to_owned(), US.to_owned()],
        &ClusterNames::new([EU, US], &BTreeMap::new()),
        &comparison,
        true,
    );
    let row = comparison.rows.iter().find(|row| row.path == path).unwrap();
    detail::detail(row, &shown.headers, &comparison.sides)
}

// Alike for more than a cell draws, and of equal length: the opened field tells them apart.
#[test]
fn long_values_alike_at_the_start_are_told_apart_when_opened() {
    let target = target(KindId::new("", "configmaps"));
    let start = "x".repeat(MAX_VALUE_CHARS + 50);
    let reads = [
        present(config(&format!("{start}:v1"))),
        present(config(&format!("{start}:v2"))),
    ];
    let opened = detail_model(&reads, &target, "data.mode");
    let at = start.len() + 2;
    assert_eq!(
        opened.note.as_deref(),
        Some(format!("First difference at character {}.", at + 1).as_str())
    );
    for (side, end) in opened.sides.iter().zip(["v1", "v2"]) {
        let [line] = side.lines.as_slice() else {
            panic!("{side:?}")
        };
        assert_eq!(line.text, format!("{start}:{end}"));
        assert_eq!(line.mark, Some(at));
        assert!(side.copy);
    }
}

#[test]
fn a_value_is_opened_line_by_line_with_a_trailing_newline_shown() {
    let target = target(KindId::new("", "configmaps"));
    let reads = [
        present(config("a: 1\nb: 2")),
        present(config("a: 1\nb: 2\n")),
    ];
    let opened = detail_model(&reads, &target, "data.mode");
    let texts = |side: usize| -> Vec<&str> {
        opened.sides[side]
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect()
    };
    assert_eq!(texts(0), ["a: 1⏎", "b: 2"]);
    assert_eq!(texts(1), ["a: 1⏎", "b: 2⏎"]);
    assert_eq!(opened.sides[1].lines[1].mark, Some("b: 2".len()));
}

#[test]
fn a_value_past_the_drawn_length_starts_near_its_first_difference() {
    let target = target(KindId::new("", "configmaps"));
    let start = "x".repeat(detail::EXPANDED_CHARS);
    let reads = [
        present(config(&format!("{start}a"))),
        present(config(&format!("{start}b"))),
    ];
    let opened = detail_model(&reads, &target, "data.mode");
    let side = &opened.sides[0];
    assert!(side.before > 0 && side.after == 0, "{}", side.before);
    assert!(side.lines[0].text.ends_with('a'));
}

#[test]
fn text_and_a_number_that_read_alike_are_told_apart() {
    let target = target(KindId::new("", "configmaps"));
    let other = |value: Value| {
        let mut object = config("unused");
        object["data"]["mode"] = value;
        present(object)
    };
    let opened = detail_model(&[other(json!("1")), other(json!(1))], &target, "data.mode");
    assert_eq!(
        opened.note.as_deref(),
        Some("These values read alike but differ in type, such as text and a number.")
    );
}

fn secret_reads() -> [SideRead; 2] {
    let secret = |value: &str| {
        present(json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "web", "namespace": "demo",
                         "annotations": {"copy": value}},
            "data": {"password": value},
            "stringData": {"token": value},
        }))
    };
    [secret("b25lb25l"), secret("dHdvdHdv")]
}

#[test]
fn a_secret_stays_masked_in_the_opened_field_and_tooltip() {
    let target = target(KindId::new("", "secrets"));
    let comparison = compare(&target, &secret_reads(), CompareOptions::default());
    assert!(
        comparison
            .rows
            .iter()
            .any(|row| row.path == "stringData.token")
    );
    for (ix, row) in comparison.rows.iter().enumerate() {
        let opened = detail_model(&secret_reads(), &target, &row.path);
        let tips: String = (0..2)
            .map(|side| detail::tooltip_text(&comparison, ix, side, "cluster"))
            .collect();
        let text = format!("{opened:?}{tips}{:?}", opened.spoken());
        assert!(!text.contains("b25l") && !text.contains("dHdv"), "{text}");
        let hidden = ["data", "stringData", "metadata.annotations"];
        if hidden.iter().any(|field| row.path.starts_with(field)) {
            assert!(opened.sides.iter().all(|side| !side.copy));
            assert_eq!(opened.sides[0].lines[0].text, MASK);
            assert!(tips.contains(MASK));
        }
    }
}

fn core(dir: &std::path::Path) -> CoreHandle {
    CoreHandle::start(flint_core::CoreConfig {
        config_dir: dir.to_owned(),
        settings: flint_core::Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap()
}

/// A compare view of `columns` alone in a window at the smallest width, its reads held for the
/// test to answer.
fn open_view(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    kind: KindId,
    known: &[&str],
    columns: &[&str],
) -> (AnyWindowHandle, Entity<ClustersModel>, Entity<CompareView>) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::text_size::use_default_for_test(cx);
        registry::init(cx);
    });
    let core = core(dir);
    let source = cx.new(|cx| ClustersModel::new(core, flint_core::Settings::default(), None, cx));
    // The core's first load would replace the clusters below, were it still on its way.
    for _ in 0..500 {
        cx.run_until_parked();
        if source.read_with(cx, |model, _| model.loaded) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    source.update(cx, |model, _| {
        assert!(model.loaded, "the core did not load");
        model.clusters = known.iter().map(|name| connected(name)).collect();
    });
    let columns: Vec<String> = columns.iter().map(|c| (*c).to_owned()).collect();
    let origin = columns[0].clone();
    let model = source.clone();
    let (window, view) = cx.update(|cx| {
        let mut opened = None;
        let (window, _) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(760.), px(480.)),
                })),
                ..Default::default()
            },
            cx,
            |_, cx| {
                let view = cx.new(|cx| {
                    let mut view =
                        CompareView::new(model, origin, target(kind), columns, false, cx);
                    drop_reads(&mut view);
                    view
                });
                opened = Some(view.clone());
                view
            },
        )
        .unwrap();
        (window, opened.unwrap())
    });
    cx.run_until_parked();
    (window, source, view)
}

/// Drops the reads the view started, for the test to answer in their place.
fn drop_reads(view: &mut CompareView) {
    view.fetches = view.clusters.iter().map(|_| Task::ready(())).collect();
}

fn answer(cx: &mut TestAppContext, view: &Entity<CompareView>, values: &[&str]) {
    for (side, value) in values.iter().enumerate() {
        view.update(cx, |view, cx| {
            view.answered(side, Ok(detail_of(config(value))), cx)
        });
    }
    cx.run_until_parked();
}

fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| {
        window.press(key, cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn wait(cx: &mut TestAppContext, seconds: u64) {
    cx.executor().advance_clock(Duration::from_secs(seconds));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn the_tab_is_reading_then_read_with_an_age(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    view.read_with(cx, |view, _| {
        assert_eq!(view.tab_status(), TabStatus::Starting);
        assert_eq!(view.tab_status_text(), "reading");
        assert_eq!(view.model().read, None);
    });

    answer(cx, &view, &["a", "a"]);
    view.read_with(cx, |view, _| {
        assert_eq!(view.tab_status(), TabStatus::Read);
        assert_eq!(view.tab_status_text(), "read");
        assert_eq!(view.model().read.as_deref(), Some("Read just now"));
    });
    wait(cx, 185);
    view.read_with(cx, |view, _| {
        assert_eq!(view.model().read.as_deref(), Some("Read 3 min ago"));
    });
    // Opening the same comparison again shows this tab.
    assert!(super::super::dock_model::reopens(TabStatus::Read, false));
    assert!(!super::super::dock_model::ends_a_session(
        TabStatus::Read,
        false
    ));
}

#[gpui_kit::test]
fn a_column_read_before_a_pause_or_removal_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "a"]);

    source.update(cx, |model, cx| {
        model.clusters[1].paused = true;
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        let side = &view.model().headers[1];
        assert_eq!(side.status, "Read before its cluster was paused");
        assert!(side.problem);
        assert_eq!(view.model().headers[0].status, "Read");
        assert_eq!(
            view.model().read.as_deref(),
            Some("Read just now · 1 cluster paused, disconnected or removed since")
        );
    });

    source.update(cx, |model, cx| {
        model.clusters.truncate(1);
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.model().headers[1].status,
            "Read before its cluster left kubeconfig"
        );
    });
}

#[gpui_kit::test]
fn opening_again_adds_a_cluster_connected_since(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "a"]);
    let offered = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();

    source.update(cx, |model, cx| {
        model.clusters.push(connected(C));
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(
            view.model()
                .left_out
                .as_deref()
                .unwrap()
                .starts_with("1 connected")
        );
    });

    // The same clusters, listed in another order: nothing is read again.
    view.update(cx, |view, cx| {
        view.reopen(offered(&[EU, US]), None, false, cx);
        view.reopen(offered(&[US, EU]), None, false, cx);
    });
    view.read_with(cx, |view, _| assert_eq!(view.tab_status(), TabStatus::Read));

    view.update(cx, |view, cx| {
        view.reopen(offered(&[EU, US, C]), None, false, cx);
        drop_reads(view);
        assert_eq!(view.tab_status(), TabStatus::Starting);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.model().headers.len(), 3);
        assert_eq!(view.model().left_out, None);
    });
}

#[gpui_kit::test]
fn a_field_opens_from_the_keyboard_and_copies_in_full(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (window, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    let long = "y".repeat(MAX_VALUE_CHARS * 2);
    answer(cx, &view, &[&long, "b"]);
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        window.render_frame(cx);
        let focus = view.read(cx).focus.clone();
        focus.focus(window, cx);
        window.render_frame(cx);
    })
    .unwrap();

    press(cx, window, "down");
    press(cx, window, "enter");
    view.read_with(cx, |view, _| {
        let opened = view.detail().expect("opened by Enter");
        assert_eq!(opened.path, "data.mode");
        assert_eq!(opened.sides[0].lines[0].text, long);
    });
    // The opened field takes the table's place, with room for more than the first value.
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let opened = window.find("compare-detail").bounds();
        assert!(opened.size.height > px(200.), "{opened:?}");
    })
    .unwrap();
    view.update(cx, |view, cx| view.copy_value(EU, cx));
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(long.clone())
    );
    view.update(cx, |view, cx| view.copy_path(cx));
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("data.mode".to_owned())
    );
    press(cx, window, "escape");
    view.read_with(cx, |view, _| assert!(view.detail().is_none()));
}

#[gpui_kit::test]
fn a_secret_value_cannot_be_copied(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "secrets");
    let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    for (side, read) in secret_reads().into_iter().enumerate() {
        let SideRead::Present(detail) = read else {
            unreachable!()
        };
        view.update(cx, |view, cx| view.answered(side, Ok(detail), cx));
    }
    cx.run_until_parked();
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
    view.update(cx, |view, cx| {
        view.select_row("data.password", cx);
        assert!(view.detail().is_some());
        view.copy_value(EU, cx);
        view.copy_value(US, cx);
    });
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("before".to_owned())
    );
}

// At the smallest window width five columns keep their width and scroll, headers with rows.
#[gpui_kit::test]
fn five_clusters_scroll_sideways_at_a_usable_width(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let all = [EU, US, C, D, E];
    let (window, _, view) = open_view(cx, dir.path(), kind, &all, &all);
    answer(cx, &view, &["a", "b", "c", "d", "e"]);
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let header = |ix: usize| window.find(("compare-side", ix)).bounds();
            let cell = window.find(("compare-cell", 4usize)).bounds();
            assert_eq!(
                cell.left(),
                header(4).left(),
                "cells stay under their header"
            );
            (header(0), header(4))
        })
        .unwrap()
    };
    let (first, last) = draw(cx);
    assert!(first.size.width >= px(CELL_WIDTH), "{first:?}");
    assert!(last.size.width >= px(CELL_WIDTH), "{last:?}");
    let max = view.read_with(cx, |view, _| view.hscroll.max_offset());
    assert!(max.x > px(0.), "{max:?}");

    view.update(cx, |view, cx| {
        view.hscroll.set_offset(point(-max.x, px(0.)));
        cx.notify();
    });
    let (_, scrolled) = draw(cx);
    assert_eq!(scrolled.left(), last.left() - max.x);
    assert!(scrolled.right() <= px(760.), "{scrolled:?}");
}

#[gpui_kit::test]
fn the_field_column_grows_with_the_text_size(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (window, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    let width = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.find("compare-field-header").bounds().size.width
        })
        .unwrap()
    };
    let before = width(cx);
    assert_eq!(before, px(PATH_WIDTH));
    cx.update(|cx| crate::ui::text_size::show(20, cx));
    let after = width(cx);
    assert!(after > before, "{before:?} {after:?}");
}

fn repoint(cx: &mut TestAppContext, source: &Entity<ClustersModel>, side: usize) {
    source.update(cx, |model, cx| {
        model.clusters[side].definition += 1;
        model.clusters[side].info.server = Some("https://elsewhere.example".into());
        cx.notify();
    });
}

// Before comparing again has run at all.
#[gpui_kit::test]
fn a_re_pointed_cluster_loses_its_values_at_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["here", "there"]);
    view.update(cx, |view, cx| {
        // One readable object is left, whose fields are listed only on request.
        view.set_show_same(true, cx);
        view.select_row("data.mode", cx);
    });
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));

    repoint(cx, &source, 1);
    view.update(cx, |view, cx| {
        let row = view.model().rows.iter().find(|r| r.path == "data.mode");
        assert_eq!(row.unwrap().cells, ["here", UNAVAILABLE]);
        assert_ne!(view.model().headers[1].status, "Read");
        view.copy_value(US, cx);
        let shown = format!(
            "{:?}{}",
            view.detail(),
            view.cell_text_in_full("data.mode", 1)
        );
        assert!(!shown.contains("there"), "{shown}");
    });
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("before".to_owned())
    );
}

#[gpui_kit::test]
fn an_open_field_closes_with_its_row_and_stays_through_a_refresh(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    view.update(cx, |view, cx| {
        view.set_show_same(true, cx);
        view.select_row("data.same", cx);
        assert!(view.detail().is_some());
        view.set_show_same(false, cx);
        assert!(view.detail().is_none());
        view.set_show_same(true, cx);
        assert!(view.detail().is_none(), "it does not reopen by itself");
        view.step(1, cx);
        assert!(view.detail().is_none(), "moving does not open a field");
        view.set_show_same(false, cx);
        view.select_row("data.mode", cx);
        view.refresh(cx);
        drop_reads(view);
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        let opened = view.detail().expect("kept while reading");
        assert_eq!(opened.path, "data.mode");
        assert_eq!(opened.sides[1].lines[0].text, "b");
        assert_eq!(opened.sides[1].status, READING_AGAIN);
    });
    answer(cx, &view, &["a", "c"]);
    view.read_with(cx, |view, _| {
        assert_eq!(view.detail().unwrap().sides[1].lines[0].text, "c");
    });
}

#[gpui_kit::test]
fn a_column_read_before_a_disconnect_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "a"]);
    source.update(cx, |model, cx| {
        model.clusters[1].state = ConnectionState::Disconnected;
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        let side = &view.model().headers[1];
        assert_eq!(side.status, "Read before its cluster disconnected");
        assert!(side.problem);
        assert_eq!(
            view.model().read.as_deref(),
            Some("Read just now · 1 cluster paused, disconnected or removed since")
        );
    });
}

#[test]
fn each_side_is_marked_at_its_own_first_difference() {
    let target = target(KindId::new("", "configmaps"));
    let clusters = [EU.to_owned(), US.to_owned(), C.to_owned()];
    let value = |early: char, late: char| {
        let mut text = "x".repeat(detail::EXPANDED_CHARS * 2);
        text.replace_range(10..11, &early.to_string());
        text.replace_range(30_000..30_001, &late.to_string());
        present(config(&text))
    };
    let reads = [value('x', 'x'), value('b', 'x'), value('x', 'c')];
    let comparison = compare(&target, &reads, CompareOptions::default());
    let names = ClusterNames::new(clusters.iter().map(String::as_str), &BTreeMap::new());
    let shown = CompareModel::new(&target, &clusters, &names, &comparison, false);
    let row = comparison.rows.iter().find(|row| row.path == "data.mode");
    let opened = detail::detail(row.unwrap(), &shown.headers, &comparison.sides);
    let marked = |side: usize| {
        let side = &opened.sides[side];
        let line = &side.lines[0];
        (side.before, line.text[line.mark.unwrap()..].chars().next())
    };
    assert_eq!(marked(1), (0, Some('b')));
    let (before, first) = marked(2);
    assert!(before > 0 && first == Some('c'), "{before} {first:?}");
}

#[gpui_kit::test]
fn an_opened_field_scrolls_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (window, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    let long = "line\n".repeat(200);
    answer(cx, &view, &[&long, "b"]);
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        let focus = view.read(cx).focus.clone();
        focus.focus(window, cx);
        window.render_frame(cx);
    })
    .unwrap();
    press(cx, window, "down");
    press(cx, window, "enter");
    let at = |cx: &mut TestAppContext| view.read_with(cx, |view, _| view.detail_scroll.offset().y);
    press(cx, window, "pagedown");
    let paged = at(cx);
    assert!(paged < px(0.), "{paged:?}");
    press(cx, window, "end");
    assert!(at(cx) < paged);
    press(cx, window, "home");
    assert_eq!(at(cx), px(0.));
}

// Comparing the same object again shows the tab that is open, also once it has read.
#[gpui_kit::test]
async fn comparing_again_through_the_workspace_reuses_the_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.silent.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    t.stop_core_events(cx);
    t.model.update(cx, |model, cx| {
        let version = flint_core::ServerVersion {
            git_version: "v1".into(),
            platform: "linux/arm64".into(),
        };
        for cluster in &mut model.clusters {
            cluster.state = ConnectionState::Connected(version.clone());
        }
        cx.notify();
    });
    let web = json!({
        "cluster": "kind-beta",
        "kind": "pods",
        "namespace": "default",
        "name": "web",
    });
    t.dispatch(cx, "compare::CompareObject", web.clone())
        .unwrap();
    let shown = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            let dock = ws.dock_view();
            let dock = dock.read(cx);
            let view = dock.active_compare().expect("the compare tab").entity_id();
            (view, dock.tab_count())
        })
    };
    let first = shown(cx);
    let view = t
        .workspace
        .read_with(cx, |ws, cx| {
            ws.dock_view().read(cx).active_compare().cloned()
        })
        .unwrap();
    view.update(cx, |view, cx| {
        drop_reads(view);
        for side in 0..2 {
            view.answered(side, Ok(detail_of(config("a"))), cx);
        }
    });
    cx.run_until_parked();
    t.dispatch(cx, "compare::CompareObject", web).unwrap();
    assert_eq!(shown(cx), first);
    view.read_with(cx, |view, _| assert_eq!(view.tab_status(), TabStatus::Read));
}

#[gpui_kit::test]
fn a_disconnect_while_reading_still_marks_the_column(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    source.update(cx, |model, cx| {
        model.clusters[1].state = ConnectionState::Disconnected;
        cx.notify();
    });
    cx.run_until_parked();
    answer(cx, &view, &["a", "a"]);
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.model().headers[1].status,
            "Read before its cluster disconnected"
        );
        assert_eq!(
            view.model().read.as_deref(),
            Some("Read just now · 1 cluster paused, disconnected or removed since")
        );
    });
}

#[test]
fn a_value_of_many_lines_is_drawn_around_its_difference() {
    let target = target(KindId::new("", "configmaps"));
    let value = |at_2000: &str| {
        let mut lines = vec!["x"; 5_000];
        lines[2_000] = at_2000;
        present(config(&lines.join("\n")))
    };
    let opened = detail_model(&[value("a"), value("b")], &target, "data.mode");
    for (side, changed) in opened.sides.iter().zip(["a⏎", "b⏎"]) {
        assert_eq!(side.lines.len(), detail::EXPANDED_LINES);
        assert!(side.before > 0 && side.after > 0, "{side:?}");
        let marked = side.lines.iter().find(|line| line.mark.is_some());
        assert_eq!(marked.unwrap().text, changed);
    }
    let newlines = "\n".repeat(20_000);
    let opened = detail_model(
        &[present(config(&newlines)), present(config("b"))],
        &target,
        "data.mode",
    );
    let side = &opened.sides[0];
    assert_eq!(side.lines.len(), detail::EXPANDED_LINES);
    assert_eq!(side.after, 20_000 - detail::EXPANDED_LINES);
}

fn workload(replicas: i64, ready: i64, deleting: bool) -> SideRead {
    let mut object = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "demo", "generation": 1},
        "spec": {"replicas": replicas},
        "status": {"replicas": replicas, "readyReplicas": ready, "updatedReplicas": replicas,
                   "observedGeneration": 1},
    });
    if deleting {
        object["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
    }
    present(object)
}

// covers #1460: a match of configurations never reads as all being well.
#[test]
fn a_match_says_status_was_skipped_and_what_is_wrong() {
    let target = target(KindId::new("apps", "deployments"));
    let well = model(
        &target,
        &[workload(3, 3, false), workload(3, 3, false)],
        false,
    );
    assert_eq!(
        well.verdict,
        "No configuration differences. Status was not compared."
    );
    assert_eq!(well.headers[1].status, "Read");
    assert!(!well.headers[1].problem);

    let ill = model(
        &target,
        &[workload(3, 1, false), workload(3, 3, true)],
        false,
    );
    assert_eq!(
        ill.verdict,
        "No configuration differences. Status was not compared. Being deleted on 1 cluster. \
         Not ready or failing on 1 cluster."
    );
    assert_eq!(ill.headers[0].status, "Read · 1 of 3 ready");
    assert_eq!(ill.headers[1].status, "Read · being deleted");
    assert!(ill.headers.iter().all(|side| side.problem));
}

#[test]
fn a_verdict_names_what_was_asked_for() {
    let target = target(KindId::new("apps", "deployments"));
    let said = |include_status: bool, include_volatile: bool, ready: i64| {
        let options = CompareOptions {
            include_volatile,
            include_status,
        };
        let reads = [workload(0, ready, false), workload(0, 0, false)];
        text::verdict_text(&compare(&target, &reads, options))
    };
    assert_eq!(
        said(true, false, 0),
        "No configuration or status differences."
    );
    assert_eq!(
        said(false, true, 0),
        "No configuration or cluster-assigned differences. Status was not compared."
    );
    assert_eq!(said(true, true, 0), "No differences.");
    assert_eq!(said(true, false, 1), "1 field differs.");
}

/// How each cell of the one differing row is marked.
fn outliers_of(values: &[&str]) -> (RowModel, Vec<bool>) {
    let reads: Vec<SideRead> = values.iter().map(|v| present(config(v))).collect();
    let row = model_of(&reads).rows.remove(0);
    let outliers = row.marks.iter().map(|mark| mark.outlier).collect();
    (row, outliers)
}

// covers #1460
#[test]
fn only_the_cell_unlike_most_stands_out_and_the_label_says_so() {
    let (row, outliers) = outliers_of(&["a", "a", "b"]);
    assert_eq!(outliers, [false, false, true]);
    assert!(
        row.label.starts_with("data.mode, differs. "),
        "{}",
        row.label
    );
    assert!(
        row.label
            .ends_with("gamma: b (unlike the most common value)"),
        "{}",
        row.label
    );

    let (row, outliers) = outliers_of(&["a", "b"]);
    assert_eq!(outliers, [false, false]);
    assert!(!row.label.contains("unlike"), "{}", row.label);
    let (_, outliers) = outliers_of(&["a", "a", "b", "b"]);
    assert_eq!(outliers, [false; 4]);
}

#[test]
fn a_label_says_that_a_row_matches() {
    let target = target(KindId::new("", "configmaps"));
    let reads = [present(config("a")), present(config("b"))];
    let shown = model(&target, &reads, true);
    let same = shown.rows.iter().find(|row| row.path == "data.same");
    assert!(same.unwrap().label.starts_with("data.same, matches. "));
}

// covers #1460
#[test]
fn text_and_a_number_that_read_alike_draw_differently() {
    let other = |value: Value| {
        let mut object = config("unused");
        object["data"]["mode"] = value;
        present(object)
    };
    let cells = |values: &[Value]| {
        let reads: Vec<SideRead> = values.iter().cloned().map(other).collect();
        model_of(&reads).rows[0].cells.clone()
    };
    assert_eq!(cells(&[json!("80"), json!(80)]), ["\"80\"", "80"]);
    assert_eq!(cells(&[json!("null"), json!(null)]), ["\"null\"", "null"]);
    assert_eq!(cells(&[json!("80"), json!("81")]), ["80", "81"]);
    assert_eq!(cells(&[json!(""), json!("a")]), ["\"\"", "a"]);
}

#[test]
fn what_stands_for_no_value_is_marked_as_none() {
    let mut without = config("a");
    without["data"].as_object_mut().unwrap().remove("mode");
    let shown = model_of(&[
        present(config(NOT_SET)),
        present(without),
        SideRead::Missing,
        SideRead::Unavailable("timed out".to_owned()),
    ]);
    let row = &shown.rows[0];
    assert_eq!(row.cells, [NOT_SET, NOT_SET, MISSING, UNAVAILABLE]);
    let absent: Vec<bool> = row.marks.iter().map(|mark| mark.absent).collect();
    assert_eq!(absent, [false, true, true, true]);
}

fn empty_text(shown: &CompareModel) -> &str {
    assert!(shown.rows.is_empty(), "{:?}", shown.rows);
    &shown.empty.as_ref().expect("the body says why").text
}

// covers #1460: the body is never blank, and one object's fields never pose as differences.
#[test]
fn a_body_without_rows_says_why() {
    let gone = || SideRead::Unavailable("timed out".to_owned());
    let reading = model_of(&[present(config("a")), SideRead::Reading, SideRead::Reading]);
    assert_eq!(empty_text(&reading), "Reading 2 clusters…");

    let one = model_of(&[present(config("a")), SideRead::Missing, gone(), gone()]);
    let name = &one.headers[0].name;
    assert_eq!(
        empty_text(&one),
        format!(
            "Nothing to compare: only {name} has a readable object. 1 cluster does not have it. \
             2 clusters could not be read."
        )
    );
    assert_eq!(one.empty.unwrap().show, Some("Show Its Fields"));

    let none = model_of(&[SideRead::Missing, gone()]);
    assert_eq!(
        empty_text(&none),
        "Nothing to compare: no cluster has a readable object. 1 cluster does not have it. \
         1 cluster could not be read."
    );
    assert_eq!(none.empty.unwrap().show, None);

    let same = model_of(&[present(config("a")), present(config("a")), gone()]);
    let text = empty_text(&same);
    assert!(text.contains(" matching fields are hidden."), "{text}");
    assert!(text.ends_with("1 cluster could not be read."), "{text}");
    assert_eq!(same.empty.unwrap().show, Some("Show Matching"));
}

#[test]
fn one_readable_objects_fields_are_listed_on_request() {
    let target = target(KindId::new("", "configmaps"));
    let shown = model(&target, &[present(config("a")), SideRead::Missing], true);
    assert!(shown.rows.iter().any(|row| row.path == "data.mode"));
    assert_eq!(shown.empty, None);
}

// covers #1460: the button in the body lists what it counts.
#[gpui_kit::test]
fn the_body_offers_the_matching_fields(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (window, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    let label = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let body = window.try_find("compare-empty")?;
            body.label().map(str::to_owned)
        })
        .unwrap()
    };
    assert_eq!(label(cx).as_deref(), Some("Reading 2 clusters…"));
    answer(cx, &view, &["a", "a"]);
    assert!(label(cx).unwrap().contains("matching fields are hidden"));
    view.update(cx, |view, cx| view.set_show_same(true, cx));
    assert_eq!(label(cx), None);
}

// covers #1460
#[gpui_kit::test]
fn a_refresh_keeps_the_last_rows_until_every_cluster_answered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    let cells = |view: &CompareView| -> Vec<Vec<String>> {
        view.model()
            .rows
            .iter()
            .map(|row| row.cells.clone())
            .collect()
    };
    view.update(cx, |view, cx| {
        view.refresh(cx);
        drop_reads(view);
    });
    let still = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(cells(view), [["a", "b"]]);
            assert!(view.model().verdict.starts_with(READING_AGAIN));
            assert_eq!(view.model().headers[0].status, READING_AGAIN);
            assert_eq!(view.model().read, None);
            assert_eq!(view.tab_status(), TabStatus::Starting);
            assert!(!view.can_copy());
        });
    };
    still(cx);
    view.update(cx, |view, cx| {
        view.answered(0, Ok(detail_of(config("c"))), cx)
    });
    still(cx);
    // Another option compares the kept answers, not half of the new ones.
    view.update(cx, |view, cx| view.set_include_volatile(true, cx));
    still(cx);
    view.update(cx, |view, cx| {
        view.answered(1, Err("timed out".to_owned()), cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert!(view.model().rows.is_empty());
        assert!(view.model().headers[1].status.starts_with(UNAVAILABLE));
        assert!(view.can_copy());
    });
}

#[gpui_kit::test]
fn a_cluster_re_pointed_during_a_refresh_loses_its_kept_values(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["here", "there"]);
    view.update(cx, |view, cx| {
        view.set_show_same(true, cx);
        view.refresh(cx);
        drop_reads(view);
    });
    repoint(cx, &source, 1);
    let gone = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| {
            let shown = format!("{:?}{:?}", view.model(), view.comparison);
            assert!(!shown.contains("there"), "{shown}");
            assert!(view.model().headers[1].note.reopen.is_some());
        });
    };
    gone(cx);
    cx.run_until_parked();
    gone(cx);
}

// covers #1460: Refresh alone never reads a changed connection.
#[gpui_kit::test]
fn a_refresh_does_not_read_a_changed_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (window, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    repoint(cx, &source, 1);
    view.update(cx, |view, cx| {
        view.refresh(cx);
        drop_reads(view);
        assert!(matches!(&view.reads[1], SideRead::Unavailable(why) if why == CHANGED));
        assert!(matches!(&view.reads[0], SideRead::Reading));
    });
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("compare-reopen-1").is_some());
        assert!(window.try_find("compare-reopen-0").is_none());
    })
    .unwrap();
}

// covers #1460: keys reach every row, also a page at a time.
#[gpui_kit::test]
fn page_and_end_keys_move_over_the_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (window, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    for (side, value) in ["a", "b"].into_iter().enumerate() {
        let mut object = config(value);
        for ix in 0..100 {
            object["data"][format!("key{ix:03}")] = json!(value);
        }
        view.update(cx, |view, cx| {
            view.answered(side, Ok(detail_of(object)), cx)
        });
    }
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.activate_window();
        let focus = view.read(cx).focus.clone();
        focus.focus(window, cx);
        window.render_frame(cx);
    })
    .unwrap();
    let at = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| {
            let cursor = view.cursor.clone().unwrap();
            let rows = &view.model().rows;
            rows.iter().position(|row| row.path == cursor).unwrap()
        })
    };
    press(cx, window, "end");
    assert_eq!(at(cx), 100);
    press(cx, window, "home");
    assert_eq!(at(cx), 0);
    press(cx, window, "pagedown");
    let paged = at(cx);
    assert!((2..100).contains(&paged), "{paged}");
    press(cx, window, "pageup");
    assert_eq!(at(cx), 0);
}

fn copied(cx: &mut TestAppContext, view: &Entity<CompareView>) -> String {
    view.update(cx, |view, cx| view.copy_comparison(cx));
    cx.read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap()
}

// covers #1460
#[gpui_kit::test]
fn a_comparison_is_copied_with_its_clusters_time_and_coverage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let all = [EU, US, C, D, E];
    let (_, source, view) = open_view(cx, dir.path(), kind, &all, &all);
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
    assert_eq!(copied(cx, &view), "before", "nothing to copy while reading");
    let long = |end: &str| format!("{}{end}", "x".repeat(MAX_VALUE_CHARS * 2));
    let of = |mode: &str, end: &str| {
        let mut object = config(mode);
        object["data"]["long"] = json!(long(end));
        Ok(detail_of(object))
    };
    view.update(cx, |view, cx| {
        view.answered(0, of("a", "old"), cx);
        view.answered(1, of("a", "old"), cx);
        view.answered(2, of("` @team ![x](https://example.com)", "new"), cx);
        let missing = "NotFound: configmaps \"…\" not found".to_owned();
        view.answered(3, Err(missing), cx);
        view.answered(4, Err("timed out".to_owned()), cx);
    });
    source.update(cx, |model, cx| {
        model.clusters.push(connected("zeta"));
        cx.notify();
    });
    cx.run_until_parked();
    let text = copied(cx, &view);
    let (eu, us) = view.read_with(cx, |view, _| {
        let name = |ix: usize| view.model().headers[ix].name.clone();
        (name(0), name(1))
    });
    let has = |part: &str| assert!(text.contains(part), "{part}\n---\n{text}");
    has("**Comparison of `configmaps demo/web`**\n");
    has("2 configuration fields differ · 3 of 5 clusters compared · 1 missing · 1 unavailable\n");
    has("1 connected cluster is not in this comparison.\n");
    has(&format!("- `{eu}`: Read · 20"));
    has(" UTC\n");
    has("- `delta`: Missing · 20");
    has("- `epsilon`: Unavailable: `timed out`\n");
    has(&format!(
        "- `data.mode`\n  - `{eu}`: `a`\n  - `{us}`: `a`\n"
    ));
    has("  - `gamma`: `` ` @team ![x](https://example.com) `` (≠ the most common value)\n");
    // Long values are cut around what tells them apart.
    has("xold` (characters");
    has("xnew` (characters");
    assert!(!text.contains("data.same"), "{text}");
}

// covers #1460: neither the values nor whether they are equal.
#[gpui_kit::test]
fn no_secret_value_or_annotation_is_copied(cx: &mut TestAppContext) {
    let secret = |value: &str, extra: bool| {
        let mut object = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "web", "namespace": "demo",
                         "annotations": {"copy": value}},
            "data": {"password": value},
        });
        if extra {
            object["data"]["extra"] = json!(value);
        }
        detail_of(object)
    };
    let mut texts = Vec::new();
    for values in [["b25l", "dHdv"], ["b25l", "b25l"]] {
        let dir = tempfile::tempdir().unwrap();
        let kind = KindId::new("", "secrets");
        let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
        view.update(cx, |view, cx| {
            view.set_show_same(true, cx);
            view.set_include_volatile(true, cx);
            view.set_include_status(true, cx);
            view.answered(0, Ok(secret(values[0], true)), cx);
            view.answered(1, Ok(secret(values[1], false)), cx);
        });
        cx.run_until_parked();
        let text = copied(cx, &view);
        assert!(text.contains("_hidden_") && text.contains("_not set_"));
        assert!(text.contains("`data.extra`") && !text.contains("data.password"));
        assert!(text.contains("2 hidden values were not compared"), "{text}");
        assert!(!text.contains("b25l") && !text.contains("dHdv"), "{text}");
        // The times may be a second apart.
        texts.push(
            text.lines()
                .map(|line| line.split(" · 20").next().unwrap().to_owned())
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(texts[0], texts[1]);
}

#[test]
fn a_code_span_cannot_be_closed_from_inside() {
    assert_eq!(copy::code("plain"), "`plain`");
    assert_eq!(copy::code("a`b"), "``a`b``");
    assert_eq!(copy::code("``x"), "``` ``x ```");
}

/// A workspace comparing `demo/web` on alpha, beta and gamma, whose answers are all in. Delta is
/// not connected.
async fn compared_in_a_workspace(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (TestWorkspace, Entity<CompareView>) {
    let t = open_workspace_with(cx, dir, |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = ["kind-alpha", "kind-beta", "kind-gamma", "kind-delta"]
            .map(|name| (name, servers.silent.as_str()));
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    t.stop_core_events(cx);
    t.model.update(cx, |model, cx| {
        for cluster in &mut model.clusters {
            if cluster.info.name != "kind-delta" {
                cluster.state = connected("any").state;
            }
        }
        cx.notify();
    });
    let web = json!({
        "cluster": "kind-alpha",
        "kind": "configmaps",
        "namespace": "demo",
        "name": "web",
    });
    t.dispatch(cx, "compare::CompareObject", web).unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, cx| {
            ws.dock_view().read(cx).active_compare().cloned()
        })
        .unwrap();
    view.update(cx, |view, cx| {
        drop_reads(view);
        for side in 0..3 {
            view.answered(side, Ok(detail_of(config("a"))), cx);
        }
    });
    cx.run_until_parked();
    (t, view)
}

fn at_index(cx: &mut TestAppContext, view: &Entity<CompareView>, cluster: &str) -> usize {
    view.read_with(cx, |view, _| {
        view.clusters.iter().position(|c| c == cluster).unwrap()
    })
}

/// Points `cluster` at another server, leaving it in `state`.
fn move_cluster(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, state: ConnectionState) {
    t.model.update(cx, |model, cx| {
        let moved = (model.clusters.iter_mut())
            .find(|c| c.info.name == cluster)
            .unwrap();
        moved.definition += 1;
        moved.info.server = Some("https://elsewhere.example".into());
        moved.state = state;
        cx.notify();
    });
    cx.run_until_parked();
}

fn click_reopen(cx: &mut TestAppContext, t: &TestWorkspace, side: usize) {
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(SharedString::from(format!("compare-reopen-{side}")), cx);
    })
    .unwrap();
}

fn header_label(cx: &mut TestAppContext, t: &TestWorkspace, side: usize) -> String {
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        let header = window.find(("compare-side", side));
        header.label().unwrap().to_owned()
    })
    .unwrap()
}

// covers #1460: the column says which server Reopen will read, and keeps saying it.
#[gpui_kit::test]
async fn a_moved_column_names_its_server_before_and_after_reopen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = compared_in_a_workspace(cx, dir.path()).await;
    let beta = at_index(cx, &view, "kind-beta");
    move_cluster(cx, &t, "kind-beta", connected("any").state);
    let label = header_label(cx, &t, beta);
    assert!(
        label.contains("Now points at a different API server"),
        "{label}"
    );
    assert!(label.contains("now https://elsewhere.example."), "{label}");

    click_reopen(cx, &t, beta);
    view.update(cx, |view, cx| {
        assert!(matches!(view.reads[beta], SideRead::Reading));
        let known = &view.source.read(cx).clusters;
        let now = known.iter().find(|c| c.info.name == "kind-beta").unwrap();
        assert_eq!(view.pins[beta], Some(now.read_pin()));
        drop_reads(view);
        for side in 0..3 {
            view.answered(side, Ok(detail_of(config("a"))), cx);
        }
    });
    cx.run_until_parked();
    let label = header_label(cx, &t, beta);
    assert!(label.contains("On https://elsewhere.example."), "{label}");
}

// covers #1460: Reopen waits for the cluster, and neither drops it nor adds another.
#[gpui_kit::test]
async fn reopen_keeps_the_clusters_of_the_comparison(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = compared_in_a_workspace(cx, dir.path()).await;
    let columns = view.read_with(cx, |view, _| view.clusters.clone());
    assert_eq!(columns.len(), 3);
    let beta = at_index(cx, &view, "kind-beta");
    // Delta connects meanwhile, and beta is not back yet.
    t.model.update(cx, |model, _| {
        for cluster in &mut model.clusters {
            cluster.state = connected("any").state;
        }
    });
    move_cluster(cx, &t, "kind-beta", ConnectionState::Connecting);
    click_reopen(cx, &t, beta);
    view.read_with(cx, |view, _| assert_eq!(view.clusters, columns));
    let label = header_label(cx, &t, beta);
    assert!(label.contains("Connecting"), "{label}");

    t.model.update(cx, |model, cx| {
        for cluster in &mut model.clusters {
            cluster.state = connected("any").state;
        }
        cx.notify();
    });
    cx.run_until_parked();
    click_reopen(cx, &t, beta);
    view.read_with(cx, |view, _| {
        assert_eq!(view.clusters, columns);
        assert!(matches!(view.reads[beta], SideRead::Reading));
    });
}

// covers #1460: a copy never holds what a toggle has just left out.
#[gpui_kit::test]
fn nothing_is_copied_until_the_comparison_matches_the_toggles(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    view.update(cx, |view, cx| {
        assert!(view.can_copy());
        view.set_include_status(true, cx);
        assert!(!view.can_copy());
    });
    cx.run_until_parked();
    view.update(cx, |view, cx| {
        assert!(view.can_copy());
        view.set_include_status(false, cx);
        assert!(!view.can_copy());
    });
}

// covers #1460: a click means the server the column named, not the one after it.
#[gpui_kit::test]
fn a_column_that_changed_again_is_not_reopened(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    repoint(cx, &source, 1);
    let shown = view.read_with(cx, |view, _| view.model().headers[1].note.reopen.clone());
    let action = ReopenCompareColumn {
        cluster: US.to_owned(),
        definition: shown.unwrap().unwrap(),
    };
    repoint(cx, &source, 1);
    view.update(cx, |view, cx| {
        assert!(view.check_reopen(&action, cx).is_err());
        view.reopen_column(&action, cx);
        assert!(matches!(&view.reads[1], SideRead::Unavailable(why) if why == CHANGED));
    });
}

#[gpui_kit::test]
fn a_member_that_moved_out_of_its_set_is_not_reopened(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, source, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    answer(cx, &view, &["a", "b"]);
    let set = |names: &[&str]| Some(names.iter().map(|n| (*n).to_owned()).collect());
    view.update(cx, |view, _| view.scope = set(&[EU, US]));
    repoint(cx, &source, 1);
    let reopen = |cx: &mut TestAppContext, members| {
        view.update(cx, |view, cx| {
            view.set_members(members, cx);
            view.model().headers[1].note.reopen.clone().unwrap()
        })
    };
    assert_eq!(
        reopen(cx, set(&[EU])),
        Err("This cluster has left the set.".to_owned())
    );
    // The set closed: the comparison keeps its clusters.
    assert!(reopen(cx, None).is_ok());
}

// covers #1460
#[gpui_kit::test]
fn a_long_reason_is_whole_in_the_label_and_the_copy(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("", "configmaps");
    let (_, _, view) = open_view(cx, dir.path(), kind, &[EU, US], &[EU, US]);
    let why = format!("{} the end", "refused ".repeat(60));
    view.update(cx, |view, cx| {
        view.answered(0, Ok(detail_of(config("a"))), cx);
        view.answered(1, Err(why.clone()), cx);
    });
    cx.run_until_parked();
    assert!(copied(cx, &view).contains(&why));
    view.read_with(cx, |view, _| {
        let side = &view.model().headers[1];
        assert!(side.label().contains(&why));
        assert!(side.status.ends_with('…') && !side.status.contains("the end"));
    });
}

#[test]
fn the_opened_field_and_the_copy_tell_types_and_spaces_apart() {
    let target = target(KindId::new("", "configmaps"));
    let other = |value: Value| {
        let mut object = config("unused");
        object["data"]["mode"] = value;
        present(object)
    };
    let line = |values: [Value; 2], side: usize| {
        let opened = detail_model(&values.map(other), &target, "data.mode");
        opened.sides[side].lines[0].clone()
    };
    assert_eq!(line([json!("80"), json!(80)], 0).text, "\"80\"");
    assert_eq!(line([json!("80"), json!(80)], 1).text, "80");
    let spaces = line([json!("  "), json!("  a")], 0);
    assert_eq!(spaces.text, "\"  \"");
    assert_eq!(copy::code(&spaces.text), "`\"  \"`");
}

#[test]
fn a_secrets_verdict_never_claims_or_hints_at_its_status() {
    let target = target(KindId::new("", "secrets"));
    let said = |include_status: bool, status: Value| {
        let secret = || {
            let mut object = json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"name": "web", "namespace": "demo"},
            });
            if !status.is_null() {
                object["status"] = status.clone();
            }
            present(object)
        };
        let options = CompareOptions {
            include_status,
            ..Default::default()
        };
        text::verdict_text(&compare(&target, &[secret(), secret()], options))
    };
    let always = "No configuration differences. A Secret's status is never compared.";
    for include_status in [false, true] {
        assert_eq!(said(include_status, Value::Null), always);
        assert_eq!(said(include_status, json!({"phase": "x"})), always);
    }
}

// covers #1460
#[gpui_kit::test]
fn a_long_verdict_wraps_inside_a_narrow_dock(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kind = KindId::new("apps", "deployments");
    let all = [EU, US, C, D, E];
    let (window, _, view) = open_view(cx, dir.path(), kind, &all, &all);
    let height = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let bounds = window.find("compare-verdict").bounds();
            assert!(bounds.right() <= px(760.), "{bounds:?}");
            bounds.size.height
        })
        .unwrap()
    };
    let one_line = height(cx);
    view.update(cx, |view, cx| {
        for (side, deleting) in [(0, true), (1, false)] {
            let SideRead::Present(detail) = workload(3, 1, deleting) else {
                unreachable!()
            };
            view.answered(side, Ok(detail), cx);
        }
        for side in 2..5 {
            view.answered(side, Err("timed out".to_owned()), cx);
        }
    });
    assert!(height(cx) >= one_line * 2.);
}
