use std::sync::Arc;

use flint_core::logs::{LineSource, LogBuffer, LogLine, LogLines};
use flint_core::{
    CoreConfig, CoreHandle, LogSnapshot, LogState, LogSubject, PodSet, PodSetStatus, Settings,
    StreamStatus, WorkloadKind, WorkloadTarget,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};

use super::{MEMBER_LINES, MemberLogs, SetLogRequest, SetLogView, kind_of, newest_lines};

/// The newest `keep` lines of each `(member, lines, cutoff)`, merged.
fn merge(members: &[(usize, &LogLines, u64)], keep: usize) -> Vec<super::SetLine> {
    let newest: Vec<_> = members
        .iter()
        .map(|&(ix, lines, cutoff)| newest_lines(ix, lines, cutoff, keep))
        .collect();
    super::merge(newest.iter().map(Vec::as_slice))
}

/// A buffer of `lines`, each `(time, text)`, from `pod/app`; a time of `None` sends a line with
/// no timestamp.
fn buffer(pod: &str, lines: &[(Option<&str>, &str)]) -> LogBuffer {
    let source = Arc::new(LineSource::new(pod, "app"));
    let mut buffer = LogBuffer::new(10_000);
    for (time, text) in lines {
        let raw = match time {
            Some(time) => format!("2026-12-18T10:00:{time}Z {text}"),
            None => (*text).to_owned(),
        };
        let mut line = LogLine::parse(&raw, false);
        line.source = Some(source.clone());
        buffer.push(line);
    }
    buffer
}

fn texts(lines: &[super::SetLine]) -> Vec<(usize, &str)> {
    lines.iter().map(|l| (l.member, &*l.text)).collect()
}

#[test]
fn lines_of_two_clusters_merge_by_time_with_their_member() {
    let west = buffer("web-1", &[(Some("01"), "w1"), (Some("04"), "w4")]);
    let east = buffer("web-9", &[(Some("02"), "e2"), (Some("03"), "e3")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w1"), (1, "e2"), (1, "e3"), (0, "w4")]);
    assert_eq!(
        merged[1].source.as_ref().map(|s| s.label()),
        Some("web-9/app")
    );
}

#[test]
fn a_line_without_a_time_stays_after_the_line_before_it() {
    let west = buffer(
        "web-1",
        &[(Some("01"), "w1"), (None, "w1 more"), (Some("05"), "w5")],
    );
    let east = buffer("web-9", &[(Some("03"), "e3")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(
        texts(&merged),
        [(0, "w1"), (0, "w1 more"), (1, "e3"), (0, "w5")]
    );
}

#[test]
fn equal_times_keep_the_members_order() {
    let west = buffer("web-1", &[(Some("01"), "w")]);
    let east = buffer("web-9", &[(Some("01"), "e")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w"), (1, "e")]);
}

// The per-member line budget: only each member's newest lines are kept.
#[test]
fn each_member_keeps_only_its_newest_lines() {
    let west = buffer(
        "web-1",
        &[(Some("01"), "w1"), (Some("02"), "w2"), (Some("03"), "w3")],
    );
    let east = buffer("web-9", &[(Some("04"), "e4")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], 2);
    assert_eq!(texts(&merged), [(0, "w2"), (0, "w3"), (1, "e4")]);
}

// Lines the shared log budget trimmed from a session are not drawn.
#[test]
fn lines_before_the_trim_cutoff_are_left_out() {
    let west = buffer("web-1", &[(Some("01"), "w1"), (Some("02"), "w2")]);
    let view = west.view();
    let cutoff = view.first_id() + 1;
    let merged = merge(&[(0, &view, cutoff)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w2")]);
}

#[test]
fn kind_names_name_logs_kinds() {
    for name in super::KIND_NAMES {
        assert!(kind_of(name).is_some(), "{name}");
    }
    assert!(kind_of("pods").is_none());
}

// A member's lines before its first timestamp sort with that timestamp, not ahead of everyone.
#[test]
fn leading_lines_without_a_time_take_the_first_time() {
    let west = buffer("web-1", &[(Some("01"), "w1")]);
    let east = buffer("web-9", &[(None, "e start"), (Some("03"), "e3")]);
    let merged = merge(&[(0, &west.view(), 0), (1, &east.view(), 0)], MEMBER_LINES);
    assert_eq!(texts(&merged), [(0, "w1"), (1, "e start"), (1, "e3")]);
}

/// A merged tab of demo/web on two clusters, its snapshots fed only by the test.
fn open(cx: &mut TestAppContext) -> (Entity<SetLogView>, CoreHandle, tempfile::TempDir) {
    cx.executor().allow_parking();
    cx.update(gpui_kit::init);
    let dir = tempfile::tempdir().unwrap();
    let core = CoreHandle::start(CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    let subject = LogSubject::Workload(WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Workload {
            kind: WorkloadKind::Deployment,
            name: "web".into(),
        },
        container: None,
    });
    let clusters = vec!["west".to_owned(), "east".to_owned()];
    let members = clusters
        .iter()
        .map(|cluster| MemberLogs {
            cluster: cluster.clone(),
            shown: cluster.clone(),
            source: Ok(core.open_logs(cluster, subject.clone(), SetLogRequest::options(2))),
        })
        .collect();
    let request = SetLogRequest {
        origin: "west".into(),
        subject,
        clusters,
    };
    let view = cx.new(|cx| {
        let mut view = SetLogView::new(request, members, cx);
        view._pumps.clear();
        view
    });
    (view, core, dir)
}

fn snapshot(lines: LogLines, state: LogState, pods: PodSetStatus) -> Arc<LogSnapshot> {
    Arc::new(LogSnapshot {
        lines,
        state,
        follow_notice: None,
        paused: false,
        held_back: 0,
        version: 1,
        pods: Some(Arc::new(pods)),
        trimmed: false,
    })
}

fn streaming(lines: LogLines) -> Arc<LogSnapshot> {
    snapshot(lines, LogState::Streaming, PodSetStatus::default())
}

// Only new lines of the tab shown are merged: a hidden tab takes its snapshots without merging,
// and a snapshot that brings no line merges nothing.
#[gpui_kit::test]
fn only_new_lines_of_the_tab_shown_are_merged(cx: &mut TestAppContext) {
    let (view, _core, _dir) = open(cx);
    let west = buffer("web-1", &[(Some("01"), "w1"), (Some("04"), "w4")]);
    let east = buffer("web-9", &[(Some("02"), "e2")]);
    view.update(cx, |view, cx| {
        let start = view.merges;
        view.set_snapshot(0, streaming(west.view()), cx);
        view.set_snapshot(1, streaming(east.view()), cx);
        assert_eq!(view.merges, start, "hidden: nothing merged");
        assert!(view.lines.is_empty());
        assert!(view.status_text().starts_with("3 lines from 2 of 2"));

        view.set_shown(true);
        view.refresh(cx);
        assert_eq!(texts(&view.lines), [(0, "w1"), (1, "e2"), (0, "w4")]);
        let merged = view.merges;
        view.set_snapshot(1, streaming(east.view()), cx);
        assert_eq!(view.merges, merged, "no new line: nothing merged");

        let more = buffer("web-9", &[(Some("02"), "e2"), (Some("05"), "e5")]);
        view.set_snapshot(1, streaming(more.view()), cx);
        assert_eq!(view.merges, merged + 1);
        assert_eq!(
            texts(&view.lines),
            [(0, "w1"), (1, "e2"), (0, "w4"), (1, "e5")]
        );
    });
}

/// `pods` with one stream that failed.
fn one_failed(pods: PodSetStatus) -> PodSetStatus {
    PodSetStatus {
        streams: vec![StreamStatus::new(
            Arc::new(LineSource::new("web-1", "app")),
            "uid-web-1",
            ended(Some("boom")),
        )],
        ..pods
    }
}

fn ended(error: Option<&str>) -> LogState {
    LogState::Ended {
        hop: Default::default(),
        error: error.map(Into::into),
        pod_deleted: false,
    }
}

// Containers with no stream are said: past the stream cap, or not started yet.
#[test]
fn containers_not_read_are_counted_in_the_members_status() {
    let pods = PodSetStatus {
        pods: 40,
        capped: 8,
        waiting: 2,
        max_streams: 32,
        ..Default::default()
    };
    let status = super::member_status(&snapshot(Default::default(), LogState::Streaming, pods));
    assert!(status.contains("2 waiting to start"), "{status}");
    assert!(
        status.contains("8 not read (at most 32 streams at once)"),
        "{status}"
    );
}

// covers UP-45: the merged tab is not live while a member's streams failed or are not read, or a
// member is not read at all, and says how many.
#[gpui_kit::test]
fn a_member_with_unread_streams_makes_the_tab_live_only_in_part(cx: &mut TestAppContext) {
    use crate::ui::dock::{DockItem as _, TabStatus};
    let (view, _core, _dir) = open(cx);
    let with = |pods| snapshot(Default::default(), LogState::Streaming, pods);
    let ended = |error| snapshot(Default::default(), ended(error), PodSetStatus::default());
    let two = PodSetStatus {
        capped: 2,
        ..Default::default()
    };
    view.update(cx, |view, cx| {
        let mut check = |west, east, status, gap: Option<&str>| {
            view.set_snapshot(0, west, cx);
            view.set_snapshot(1, east, cx);
            assert_eq!(
                (view.tab_status(), view.tab_gap().as_deref()),
                (status, gap)
            );
            let text = view.tab_status_text();
            assert!(text.ends_with(gap.unwrap_or("2 clusters")), "{text}");
        };
        let ok = || streaming(Default::default());
        check(ok(), ok(), TabStatus::Live, None);
        check(
            ok(),
            with(one_failed(PodSetStatus::default())),
            TabStatus::Partial,
            Some("1 stream failed"),
        );
        check(
            with(one_failed(PodSetStatus::default())),
            with(one_failed(two)),
            TabStatus::Partial,
            Some("2 streams failed, 2 not read"),
        );
        check(
            ok(),
            ended(Some("disconnected")),
            TabStatus::Partial,
            Some("1 cluster not read"),
        );
        check(
            ended(Some("a")),
            ended(Some("b")),
            TabStatus::Failed,
            Some("2 clusters not read"),
        );
    });
}

// covers UP-45: a member that has not answered yet is not read, so the merged tab is not live.
#[gpui_kit::test]
fn a_member_still_resolving_keeps_the_tab_connecting(cx: &mut TestAppContext) {
    use crate::ui::dock::{DockItem as _, TabStatus};
    let (view, _core, _dir) = open(cx);
    let mut resolving = (*streaming(Default::default())).clone();
    resolving.state = LogState::Connecting;
    resolving.pods = None;
    view.update(cx, |view, cx| {
        view.set_snapshot(0, streaming(Default::default()), cx);
        view.set_snapshot(1, Arc::new(resolving), cx);
        assert_eq!(view.tab_status(), TabStatus::Starting);
        assert_eq!(view.tab_gap().as_deref(), Some("1 cluster connecting"));
        view.set_snapshot(1, streaming(Default::default()), cx);
        assert_eq!(view.tab_status(), TabStatus::Live);
    });
}

/// The tab's status and gap with its two members at `west` and `east`.
fn status_with(
    view: &Entity<SetLogView>,
    west: Arc<LogSnapshot>,
    east: Arc<LogSnapshot>,
    cx: &mut TestAppContext,
) -> (crate::ui::dock::TabStatus, Option<String>) {
    use crate::ui::dock::DockItem as _;
    view.update(cx, |view, cx| {
        view.set_snapshot(0, west, cx);
        view.set_snapshot(1, east, cx);
        (view.tab_status(), view.tab_gap())
    })
}

// covers UP-45: a cluster that is not read makes the tab amber whatever the others do: also while
// they connect, and once they ended cleanly.
#[gpui_kit::test]
fn a_cluster_not_read_counts_before_what_the_others_do(cx: &mut TestAppContext) {
    use crate::ui::dock::TabStatus;
    let (view, _core, _dir) = open(cx);
    let at = |state| snapshot(Default::default(), state, PodSetStatus::default());
    let failed = || at(ended(Some("refused")));
    let seen = [at(LogState::Connecting), at(ended(None))]
        .map(|other| status_with(&view, failed(), other, cx));
    let amber = |gap: &str| (TabStatus::Partial, Some(gap.to_owned()));
    assert_eq!(
        seen,
        [
            amber("1 cluster not read, 1 cluster connecting"),
            amber("1 cluster not read"),
        ]
    );
    let all_ended = status_with(&view, at(ended(None)), at(ended(None)), cx);
    assert_eq!(all_ended, (TabStatus::Ended, None));
}

// covers UP-45: once every stream of every cluster failed, the tab has failed, as one workload's
// tab has.
#[gpui_kit::test]
fn a_set_whose_every_stream_failed_has_failed(cx: &mut TestAppContext) {
    use crate::ui::dock::TabStatus;
    let (view, _core, _dir) = open(cx);
    let all_failed = || {
        let pods = one_failed(PodSetStatus::default());
        snapshot(Default::default(), LogState::Streaming, pods)
    };
    let refused = snapshot(
        Default::default(),
        ended(Some("refused")),
        PodSetStatus::default(),
    );
    let seen = [all_failed(), refused, streaming(Default::default())]
        .map(|other| status_with(&view, all_failed(), other, cx).0);
    assert_eq!(
        seen,
        [TabStatus::Failed, TabStatus::Failed, TabStatus::Partial]
    );
}

// covers UP-45: a member that ended says nothing of streams it no longer opens.
#[test]
fn an_ended_member_names_no_stream_it_still_opens() {
    let pods = PodSetStatus {
        streams: vec![StreamStatus::new(
            Arc::new(LineSource::new("web-1", "app")),
            "uid-web-1",
            LogState::Connecting,
        )],
        capped: 2,
        waiting: 1,
        ..Default::default()
    };
    let status = |state, pods| super::member_status(&snapshot(Default::default(), state, pods));
    assert_eq!(
        status(ended(Some("disconnected")), pods.clone()),
        "ended: disconnected"
    );
    assert_eq!(status(ended(None), pods), "ended");
    assert_eq!(
        status(ended(None), one_failed(PodSetStatus::default())),
        "ended, 1 stream failed"
    );
}

// Retry failed streams is offered only while a retry can reach the member's session.
#[gpui_kit::test]
fn retry_is_not_offered_once_the_members_session_ended(cx: &mut TestAppContext) {
    let (view, _core, _dir) = open(cx);
    view.update(cx, |view, cx| {
        let pods = one_failed(PodSetStatus {
            pods: 1,
            ..Default::default()
        });
        view.set_snapshot(
            0,
            snapshot(Default::default(), ended(Some("disconnected")), pods),
            cx,
        );
        assert!(!view.has_failed_streams());
    });
}
