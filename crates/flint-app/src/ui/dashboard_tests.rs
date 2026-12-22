//! The dashboard's view model and its drawing, from fixtures.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::cluster::SafeErrorText;
use flint_core::dashboard::{ProblemSnapshot, ProblemSummariser};
use flint_core::metrics::{Cpu, Memory, MetricsList, NodeMetrics, POLL_INTERVAL, Usage};
use flint_core::telemetry::{
    Allocatable, ClusterCapacity, ClusterTelemetry, NodeCapacity, SideRead, SideReads, UnreadyNode,
};
use flint_core::thresholds::ThresholdOverrides;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, Bounds, Entity, Point, TestAppContext, WindowBounds, WindowOptions, px, size,
};
use k8s_openapi::api::core::v1::{EventSeries, ObjectReference, PersistentVolumeClaimStatus};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta, Time};

use super::tiles::{tile_content_id, tile_id};
use super::*;
use core::prelude::v1::test;

const CLUSTER: &str = "one";

fn now() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
}

fn ago(seconds: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 - seconds).unwrap()
}

fn snapshot(availability: Availability, metrics: MetricsCheck) -> TelemetrySnapshot {
    let readable = matches!(availability, Availability::Checked | Availability::Partial);
    let unreadable = ProblemSnapshot::unavailable();
    let healthy = ProblemSnapshot {
        problems: &[],
        unchecked: &[
            ProblemCategory::WarningEvents,
            ProblemCategory::PendingClaims,
        ],
        warning_events: 0,
        pending_claims: 0,
    };
    let counts = ProblemSummariser::default()
        .summarise(if readable { &healthy } else { &unreadable }, now());
    let check = if readable {
        KindCheck::Current
    } else {
        KindCheck::Starting
    };
    TelemetrySnapshot {
        suppressed: Vec::new(),
        hidden: Default::default(),
        suppressed_count: 0,
        cluster: Arc::from(CLUSTER),
        at: now(),
        availability,
        kinds: WatchedKind::ALL.map(|kind| (kind, check.clone())),
        problems: Arc::from([]),
        unchecked: Vec::new(),
        unverified: Vec::new(),
        partial: Vec::new(),
        settling: Vec::new(),
        checked: Arc::default(),
        grouped_external_secrets: Arc::default(),
        objects: Arc::default(),
        counts,
        metrics,
        held: Default::default(),
        capacity: None,
        unready_nodes: Default::default(),
        pods: None,
        inventory: Default::default(),
        rollouts: Default::default(),
        version: Default::default(),
    }
}

fn checked() -> TelemetrySnapshot {
    snapshot(Availability::Checked, MetricsCheck::Current { nodes: 1 })
}

fn failure(cause: FailureCause, text: &str) -> CheckFailure {
    CheckFailure {
        cause,
        detail: SafeErrorText::reduced(text),
    }
}

fn warning(name: &str, seen: Timestamp) -> KubeEvent {
    KubeEvent {
        type_: Some("Warning".into()),
        reason: Some("BackOff".into()),
        message: Some("Back-off restarting failed container".into()),
        involved_object: ObjectReference {
            kind: Some("Pod".into()),
            namespace: Some("shop".into()),
            name: Some(name.into()),
            ..Default::default()
        },
        last_timestamp: Some(Time(seen)),
        metadata: ObjectMeta {
            name: Some(format!("{name}.1")),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn pending_claim() -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        status: Some(PersistentVolumeClaimStatus {
            phase: Some("Pending".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A store with one node sampled at each of `samples` steps, the last one at [`now`].
fn trends(samples: &[(u64, u64)]) -> TrendStore {
    let mut store = TrendStore::new();
    let step = POLL_INTERVAL.as_secs() as i64;
    for (index, (cpu, memory)) in samples.iter().enumerate() {
        let back = (samples.len() - 1 - index) as i64 * step;
        store.record(
            CLUSTER,
            ago(back),
            &Ok(MetricsList {
                items: vec![NodeMetrics {
                    name: "node-1".into(),
                    timestamp: None,
                    window: None,
                    usage: Usage {
                        cpu: Cpu::from_nanos(*cpu),
                        memory: Memory::from_bytes(*memory),
                    },
                }],
                skipped: 0,
            }),
        );
    }
    store
}

fn build(
    snapshot: &TelemetrySnapshot,
    trends: &TrendStore,
    events: Option<&[KubeEvent]>,
    claims: Option<&[PersistentVolumeClaim]>,
) -> DashboardModel {
    DashboardModel::build(&DashboardInput {
        snapshot,
        trends,
        thresholds: &Thresholds::default(),
        events_missing: Missing::Because("no permission".into()),
        claims_missing: Missing::Because("no permission".into()),
        warning_events: events,
        pending_claims: claims,
        node_usage: &UsageRead::Waiting,
        server: None,
        now: now(),
    })
}

fn tile(model: &DashboardModel, category: ProblemCategory) -> &ProblemTile {
    model
        .tiles
        .iter()
        .find(|tile| tile.category == category)
        .unwrap()
}

fn empty_model() -> DashboardModel {
    build(&checked(), &TrendStore::new(), Some(&[]), Some(&[]))
}

fn unavailable_model() -> DashboardModel {
    let snapshot = snapshot(
        Availability::CannotBeChecked(Some(failure(FailureCause::Forbidden, "denied"))),
        MetricsCheck::Unavailable(MetricsError::Forbidden(SafeErrorText::reduced("denied"))),
    );
    build(&snapshot, &TrendStore::new(), None, None)
}

fn no_metrics_model() -> DashboardModel {
    let snapshot = snapshot(
        Availability::Checked,
        MetricsCheck::Unavailable(MetricsError::NotInstalled),
    );
    build(&snapshot, &TrendStore::new(), Some(&[]), Some(&[]))
}

pub(super) fn full_model() -> DashboardModel {
    let events = [warning("web-0", ago(30)), warning("web-1", ago(300))];
    let claims = [pending_claim()];
    build(
        &TelemetrySnapshot {
            capacity: Some(one_node_capacity(2_000_000_000, 4 << 30)),
            ..checked()
        },
        &trends(&[(500_000_000, 1 << 30), (1_500_000_000, 2 << 30)]),
        Some(&events),
        Some(&claims),
    )
}

// View model

#[test]
fn the_automation_state_lists_the_feed_rows() {
    let model = full_model();
    let state = model.view_state(HistoryRange::default());
    assert!(state.warnings_available);
    assert_eq!(state.warnings_total, 2);
    let row = &state.warnings[0];
    assert_eq!(row.reason, "BackOff");
    assert_eq!(
        row.kind.as_deref(),
        None,
        "no apiVersion, so no exact object"
    );
    assert!(!row.opens);
    assert!(row.id.starts_with("dashboard-warning-"));
    assert!(
        !unavailable_model()
            .view_state(HistoryRange::default())
            .warnings_available
    );
}

#[test]
fn a_healthy_cluster_counts_zero_everywhere() {
    let model = empty_model();
    assert_eq!(model.status, DashboardStatus::Checked);
    assert_eq!(model.tiles.len(), ProblemCategory::ALL.len());
    for tile in &model.tiles {
        assert_eq!(tile.count, Some(0), "{}", tile.label);
        assert_eq!(tile.level, ThresholdLevel::Healthy, "{}", tile.label);
        // Helm releases have no list to open: their rows open the cluster's Helm releases.
        assert_eq!(
            tile.opens_list(),
            tile.category.has_list(),
            "{}",
            tile.label
        );
    }
    assert_eq!(
        model.warnings,
        WarningsPanel::Rows {
            rows: Vec::new(),
            total: 0,
            notice: None,
            loading: false,
        }
    );
}

#[test]
fn a_cluster_that_cannot_be_read_is_unknown_never_zero() {
    let model = unavailable_model();
    assert_eq!(
        model.status,
        DashboardStatus::CannotBeChecked("This cluster cannot be checked: no permission.".into())
    );
    for tile in &model.tiles {
        assert_eq!(tile.count, None, "{}", tile.label);
        assert_eq!(tile.level, ThresholdLevel::Unknown, "{}", tile.label);
        assert_eq!(tile.value(), NO_VALUE);
        assert!(!tile.opens_list());
    }
    assert_eq!(
        model.warnings,
        WarningsPanel::Unavailable(Missing::Because("no permission".into()))
    );
}

// #1261: a connected cluster whose kubeconfig definition is paused keeps its last values, aged
// by the core as a held feed's are. Nothing checks it now, so its overview never says "No
// problems found." and its tiles count nothing.
#[test]
fn a_paused_clusters_last_values_never_read_as_no_problems() {
    let snapshot = snapshot(
        Availability::CannotBeChecked(Some(failure(
            FailureCause::Failed,
            "kubeconfig paused; showing last values, 2 minutes old",
        ))),
        MetricsCheck::Waiting,
    );
    let model = build(&snapshot, &TrendStore::new(), None, None);
    assert!(
        matches!(model.status, DashboardStatus::CannotBeChecked(_)),
        "{:?}",
        model.status
    );
    assert!(matches!(model.problems, ProblemsPanel::Unknown));
    for tile in &model.tiles {
        assert_eq!(tile.count, None, "{}", tile.label);
    }
}

#[test]
fn events_and_claims_do_not_depend_on_the_watched_kinds() {
    let snapshot = snapshot(Availability::CannotBeChecked(None), MetricsCheck::Waiting);
    let events = [warning("web-0", ago(30))];
    let claims = [pending_claim()];
    let model = build(&snapshot, &TrendStore::new(), Some(&events), Some(&claims));
    assert_eq!(tile(&model, ProblemCategory::WarningEvents).count, Some(1));
    assert_eq!(tile(&model, ProblemCategory::PendingClaims).count, Some(1));
    assert_eq!(tile(&model, ProblemCategory::FailingPods).count, None);
    let WarningsPanel::Rows { rows, total, .. } = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    assert_eq!((rows.len(), *total), (1, 1));

    let model = build(&snapshot, &TrendStore::new(), None, Some(&claims));
    assert_eq!(tile(&model, ProblemCategory::WarningEvents).count, None);
    assert_eq!(tile(&model, ProblemCategory::PendingClaims).count, Some(1));
    // The events read failed on its own ("no permission") and the rollouts cannot be read because
    // the feed is unavailable, so the panel gives both reasons.
    assert_eq!(
        model.warnings,
        WarningsPanel::Unavailable(Missing::Because(
            "no permission. Deployment rollouts cannot be checked: cluster unavailable".into()
        ))
    );
}

#[test]
fn events_and_claims_that_were_not_read_stay_unknown() {
    let model = build(&checked(), &TrendStore::new(), None, None);
    assert_eq!(tile(&model, ProblemCategory::WarningEvents).count, None);
    assert_eq!(tile(&model, ProblemCategory::PendingClaims).count, None);
    assert_eq!(tile(&model, ProblemCategory::FailingPods).count, Some(0));
    assert_eq!(
        model.warnings,
        WarningsPanel::Rows {
            rows: vec![],
            total: 0,
            notice: Some("Warning events cannot be checked: no permission".into()),
            loading: false,
        }
    );
}

#[test]
fn a_new_connection_shows_checking_until_the_reads_finish() {
    let thresholds = Thresholds::default();
    let starting = ClusterTelemetry::for_tests(Availability::Starting, Default::default(), false);
    for telemetry in [None, Some(&starting)] {
        let (model, _) = feed::read(telemetry, CLUSTER, None, &thresholds, now());
        for tile in model.tiles {
            assert_eq!(tile.count, None);
            assert_eq!(tile.level, ThresholdLevel::Unknown);
            assert_eq!(tile.missing.tile_note(), "Checking…");
            assert_eq!(tile.description(), format!("{}: checking…", tile.label));
        }
        assert_eq!(model.warnings, WarningsPanel::Unavailable(Missing::Loading));
    }
}

#[test]
fn missing_events_and_claims_explain_their_own_reads() {
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    telemetry.snapshot = Arc::new(checked());
    telemetry.reads.pending_claims = SideRead::TooLarge;
    for (cause, reason) in [
        (FailureCause::Forbidden, "no permission"),
        (FailureCause::NotServed, "not served by this cluster"),
        (FailureCause::LoginFailed, "login failed"),
        (FailureCause::Failed, "API timed out"),
    ] {
        telemetry.reads.warning_events = SideRead::Failed(failure(cause, "API timed out"));
        let (model, _) = feed::read(
            Some(&telemetry),
            CLUSTER,
            None,
            &Thresholds::default(),
            now(),
        );
        let events = tile(&model, ProblemCategory::WarningEvents);
        assert_eq!(
            events.description(),
            format!("Warning events · 1 h: cannot be checked: {reason}")
        );
        assert_eq!(
            events.missing.tile_note(),
            format!("Cannot be checked: {reason}")
        );
        assert_eq!(
            tile(&model, ProblemCategory::PendingClaims).description(),
            "Pending claims: cannot be checked: too many objects"
        );
        assert_eq!(events.level, ThresholdLevel::Unknown);
        assert_eq!(events.count, None);
    }
}

#[test]
fn a_partial_check_names_what_is_missing() {
    let mut snapshot = snapshot(Availability::Partial, MetricsCheck::Waiting);
    snapshot.kinds[WatchedKind::Jobs as usize].1 =
        KindCheck::Failed(failure(FailureCause::Forbidden, "denied"));
    snapshot.kinds[WatchedKind::Nodes as usize].1 = KindCheck::TooLarge;
    snapshot.kinds[WatchedKind::Pods as usize].1 = KindCheck::Starting;
    snapshot.counts = flint_core::dashboard::ProblemCounts::from_fn(|category| match category {
        ProblemCategory::FailingPods
        | ProblemCategory::NotReadyNodes
        | ProblemCategory::FailedJobs => None,
        _ => Some(0),
    });
    let model = build(&snapshot, &TrendStore::new(), None, None);
    for (category, text) in [
        (ProblemCategory::FailingPods, "Checking…"),
        (
            ProblemCategory::NotReadyNodes,
            "Cannot be checked: too many objects",
        ),
        (
            ProblemCategory::FailedJobs,
            "Cannot be checked: no permission",
        ),
    ] {
        let tile = tile(&model, category);
        assert_eq!(tile.level, ThresholdLevel::Unknown);
        assert_eq!(tile.missing.tile_note(), text);
    }
    assert_eq!(
        model.status,
        DashboardStatus::Partial(
            "Not everything could be checked: Pods (still loading), Nodes (too many objects), \
             Jobs (no permission)."
                .into()
        )
    );
}

#[test]
fn supplied_events_and_claims_are_counted() {
    let model = full_model();
    assert_eq!(tile(&model, ProblemCategory::WarningEvents).count, Some(2));
    let claims = tile(&model, ProblemCategory::PendingClaims);
    assert_eq!(claims.count, Some(1));
    assert_eq!(claims.level, ThresholdLevel::Warning);
}

#[test]
fn the_warning_list_agrees_with_its_count() {
    let mut normal = warning("normal", ago(10));
    normal.type_ = Some("Normal".into());
    let mut timeless = warning("timeless", ago(10));
    timeless.last_timestamp = None;
    let events = [
        warning("old", ago(3600)),
        warning("recent", ago(3599)),
        warning("ahead", ago(-30)),
        normal,
        timeless,
    ];
    let model = build(&checked(), &TrendStore::new(), Some(&events), Some(&[]));
    let WarningsPanel::Rows { rows, total, .. } = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    assert_eq!(*total, 2);
    assert_eq!(
        tile(&model, ProblemCategory::WarningEvents).count,
        Some(*total as u32)
    );
    assert_eq!(rows[0].object, "Pod shop/ahead");
    assert_eq!(rows[0].age, "now");
    assert_eq!(rows[1].object, "Pod shop/recent");
    assert_eq!(rows[1].age, "59m");
}

#[test]
fn the_newest_time_of_an_event_decides_its_place() {
    let mut repeated = warning("repeated", ago(3000));
    repeated.series = Some(EventSeries {
        count: Some(7),
        last_observed_time: Some(MicroTime(ago(5))),
    });
    let events = [warning("single", ago(60)), repeated];
    let model = build(&checked(), &TrendStore::new(), Some(&events), Some(&[]));
    let WarningsPanel::Rows { rows, .. } = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    assert_eq!(rows[0].object, "Pod shop/repeated");
    assert_eq!(rows[0].occurrences, 7);
    assert_eq!(rows[0].age, "5s");
}

#[test]
fn the_warning_list_is_bounded_but_reports_the_total() {
    let events: Vec<KubeEvent> = (0..MAX_WARNING_ROWS as i64 + 5)
        .map(|index| warning(&format!("pod-{index}"), ago(index)))
        .collect();
    let model = build(&checked(), &TrendStore::new(), Some(&events), Some(&[]));
    let WarningsPanel::Rows { rows, total, .. } = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    assert_eq!(rows.len(), MAX_WARNING_ROWS);
    assert_eq!(*total, MAX_WARNING_ROWS + 5);
    assert_eq!(rows[0].object, "Pod shop/pod-0");
}

#[test]
fn text_from_the_cluster_cannot_break_a_row() {
    let mut event = warning("web\u{202e}-0", ago(5));
    event.message = Some(format!("line\nbreak{}", "x".repeat(MAX_MESSAGE_CHARS)));
    let model = build(&checked(), &TrendStore::new(), Some(&[event]), Some(&[]));
    let WarningsPanel::Rows { rows, .. } = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    assert_eq!(rows[0].object, "Pod shop/web -0");
    assert!(rows[0].message.starts_with("line break"));
    assert!(rows[0].message.ends_with('…'));
    assert_eq!(rows[0].message.chars().count(), MAX_MESSAGE_CHARS + 1);
}

#[test]
fn metrics_show_the_newest_sample_and_the_hour() {
    let model = full_model();
    let MetricsPanel::Tiles {
        cpu,
        memory,
        notice,
    } = &model.metrics
    else {
        panic!("{:?}", model.metrics);
    };
    assert_eq!(cpu.value.as_deref(), Some("1.50 cores"));
    assert_eq!(memory.value.as_deref(), Some("2.0 GiB"));
    assert_eq!(*notice, None);
    assert!(!cpu.shape.is_empty());
}

#[test]
fn the_selected_range_draws_only_the_newest_kept_slots() {
    let count = STEPS_PER_HOUR;
    let samples: Vec<_> = (0..count as u64).map(|cpu| (cpu, 100)).collect();
    let mut store = trends(&samples);
    store.set_window_hours(1);
    let model = build(&checked(), &store, None, None);
    let MetricsPanel::Tiles { cpu, .. } = model.metrics else {
        panic!("expected usage tiles")
    };
    assert_eq!(cpu.kept_steps, count);
    assert_eq!(HistoryRange::default(), HistoryRange::OneHour);
    for range in HistoryRange::ALL {
        let shape = cpu.history(range);
        let drawn = range.steps().min(count);
        assert_eq!(shape.values().len(), drawn);
        assert_eq!(shape.values()[0], Some((count - drawn) as u64));
        assert_eq!(shape.values()[drawn - 1], Some((count - 1) as u64));
        let action: SetHistoryRange =
            serde_json::from_value(serde_json::json!({"range": range.name()})).unwrap();
        assert_eq!(action.range, range);
    }
    assert_eq!(cpu.shape.values().len(), count);
}

#[test]
fn the_automation_state_exposes_the_selected_chart_samples() {
    let store = trends(&[(500, 128), (900, 256), (1300, 512)]);
    let model = build(&checked(), &store, None, None);
    let state = model.view_state(HistoryRange::FifteenMinutes);
    let slots = HistoryRange::FifteenMinutes.steps();
    assert_eq!(state.cpu_samples.len(), slots);
    assert_eq!(state.memory_samples.len(), slots);
    assert_eq!(
        &state.cpu_samples[slots - 4..],
        &[None, Some(500), Some(900), Some(1300)]
    );
    assert_eq!(
        &state.memory_samples[slots - 4..],
        &[None, Some(128), Some(256), Some(512)]
    );
}

#[test]
fn history_notes_explain_retention_or_partial_collection() {
    let hour = STEPS_PER_HOUR;
    assert_eq!(
        history_note(24 * hour, 6 * hour, &[]).as_deref(),
        Some("Only the last 6 h are kept for this cluster.")
    );
    let mut values = vec![None; 2 * hour];
    assert_eq!(
        history_note(hour, 2 * hour, &values).as_deref(),
        Some("0 min of 1 h collected so far")
    );
    // An older sample outside the selected window and missed polls inside it.
    values[0] = Some(0);
    values[2 * hour - hour / 4] = Some(1);
    values[2 * hour - 1] = Some(2);
    assert_eq!(
        history_note(hour, 2 * hour, &values).as_deref(),
        Some("15 min of 1 h collected so far")
    );
    assert_eq!(history_note(hour / 4, 2 * hour, &values), None);
}

fn one_node_capacity(cpu: u64, memory: u64) -> ClusterCapacity {
    ClusterCapacity {
        nodes: Arc::from([NodeCapacity {
            name: "node-1".into(),
            allocatable: Allocatable {
                cpu: Some(Cpu::from_nanos(cpu)),
                memory: Some(Memory::from_bytes(memory)),
                pods: Some(110),
            },
            requests: Default::default(),
            limits: Default::default(),
            pods: Some(0),
        }]),
    }
}

#[test]
fn warning_events_only_raise_card_worry_at_the_members_hourly_threshold() {
    use cluster_card::{CardTone, WORRY_NONE, WORRY_WARNING};

    let member = |name: &str, events: usize, threshold| {
        let mut overrides = ThresholdOverrides::default();
        overrides
            .set(ThresholdMetric::WarningEventsLastHour, Some(threshold))
            .unwrap();
        let mut telemetry =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
        telemetry.snapshot = Arc::new(checked());
        telemetry.reads.pending_claims = SideRead::Current(Arc::from([]));
        telemetry.reads.warning_events = SideRead::Current(
            (0..events)
                .map(|i| warning(&format!("pod-{i}"), ago(60)))
                .collect(),
        );
        cluster_card::card(
            cluster_card::ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: name.into(),
                shown: name.into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server: String::new(),
                thresholds: Thresholds::default().merged(&overrides),
            },
            now(),
        )
    };
    let below = member("b", 58, 60);
    assert_eq!(below.problem_count(), 0);
    assert_eq!((below.worry(), below.tone()), (WORRY_NONE, CardTone::Plain));
    assert!(below.description().contains("Warning events · 1 h: 58"));
    assert!(!below.description().contains("High warning-event rate"));

    let high = member("c", 58, 50);
    assert_eq!(
        (high.worry(), high.tone()),
        (WORRY_WARNING, CardTone::Warning)
    );
    assert!(high.note().unwrap().contains("High warning-event rate"));

    let model = set::assemble(vec![below, high, member("a", 0, 60)]);
    let order: Vec<_> = model
        .cards
        .iter()
        .map(|card| card.cluster.as_str())
        .collect();
    assert_eq!(order, ["c", "a", "b"]);
}

#[test]
fn the_fleet_card_and_overview_use_the_same_current_sample_and_cluster_thresholds() {
    use ThresholdLevel::{Healthy, Unknown, Warning};
    let mut overrides = ThresholdOverrides::default();
    overrides
        .set(ThresholdMetric::CpuPercent, Some(60))
        .unwrap();
    overrides
        .set(ThresholdMetric::MemoryPercent, Some(40))
        .unwrap();
    let thresholds = Thresholds::default().merged(&overrides);
    let capacity = one_node_capacity(2_000_000_000, 1000);
    for (sample, capacity, expected) in [
        (
            Some((1_200_000_000, 399)),
            Some(capacity.clone()),
            (Warning, Healthy),
        ),
        (
            Some((1_199_999_999, 400)),
            Some(capacity.clone()),
            (Healthy, Warning),
        ),
        (None, Some(capacity), (Unknown, Unknown)),
        (Some((1, 1)), None, (Unknown, Unknown)),
        (
            Some((1, 1)),
            Some(one_node_capacity(0, 0)),
            (Unknown, Unknown),
        ),
    ] {
        let mut telemetry =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false)
                .with_trends_for_tests(trends(sample.as_slice()));
        let known_capacity = capacity
            .as_ref()
            .is_some_and(|c| c.allocatable().cpu.is_some_and(|v| v.nanos() > 0));
        telemetry.snapshot = Arc::new(TelemetrySnapshot {
            capacity,
            ..checked()
        });
        let (overview, _) = feed::read(Some(&telemetry), CLUSTER, None, &thresholds, now());
        let MetricsPanel::Tiles { cpu, memory, .. } = overview.metrics else {
            panic!("expected usage tiles");
        };
        let card = cluster_card::card(
            cluster_card::ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: CLUSTER.into(),
                shown: CLUSTER.into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server: String::new(),
                thresholds,
            },
            now(),
        );
        assert_eq!(cpu.threshold, known_capacity.then_some(1_200_000_000));
        assert_eq!(memory.threshold, known_capacity.then_some(400));
        assert!(cpu.description().ends_with(", threshold 60%"));
        assert!(memory.description().ends_with(", threshold 40%"));
        assert_eq!(
            cpu.history(HistoryRange::OneHour)
                .plot(1)
                .threshold
                .is_some(),
            known_capacity && sample.is_some()
        );
        assert_eq!(cpu.shape.plot(1).threshold, None);
        assert_eq!((cpu.level, memory.level), expected);
        assert_eq!(card.cpu.unwrap().level, cpu.level);
        assert_eq!(card.memory.unwrap().level, memory.level);
        for tile in [cpu, memory] {
            assert_eq!(tile.value.is_some(), sample.is_some());
            assert_eq!(
                tile.description().contains(" (over its threshold)"),
                tile.level == Warning
            );
        }
    }
}

#[test]
fn an_old_sample_is_not_passed_off_as_current() {
    let store = trends(&[(500_000_000, 1 << 30)]);
    let later = now()
        .checked_add(jiff::SignedDuration::from_secs(
            POLL_INTERVAL.as_secs() as i64 * 10,
        ))
        .unwrap();
    let model = DashboardModel::build(&DashboardInput {
        snapshot: &TelemetrySnapshot {
            capacity: Some(one_node_capacity(500_000_000, 1 << 30)),
            ..checked()
        },
        trends: &store,
        thresholds: &Thresholds::default(),
        events_missing: Missing::Loading,
        claims_missing: Missing::Loading,
        warning_events: Some(&[]),
        pending_claims: Some(&[]),
        node_usage: &UsageRead::Waiting,
        server: None,
        now: later,
    });
    let MetricsPanel::Tiles { cpu, .. } = &model.metrics else {
        panic!("{:?}", model.metrics);
    };
    assert_eq!(cpu.value, None);
    assert_eq!(cpu.level, ThresholdLevel::Unknown);
    assert!(!cpu.shape.is_empty(), "the history stays");
}

fn node_metrics(name: &str, cpu: u64) -> NodeMetrics {
    NodeMetrics {
        name: name.into(),
        timestamp: None,
        window: None,
        usage: Usage {
            cpu: Cpu::from_nanos(cpu),
            memory: Memory::from_bytes(1 << 30),
        },
    }
}

fn metric_values(model: &DashboardModel) -> (Option<&str>, Option<&str>, bool) {
    let MetricsPanel::Tiles { cpu, memory, .. } = &model.metrics else {
        panic!("{:?}", model.metrics);
    };
    (
        cpu.value.as_deref(),
        memory.value.as_deref(),
        !cpu.shape.is_empty() && !memory.shape.is_empty(),
    )
}

#[test]
fn a_poll_missing_a_node_shows_no_current_total() {
    let step = POLL_INTERVAL.as_secs() as i64;
    let mut store = TrendStore::new();
    let both = vec![
        node_metrics("node-1", 500_000_000),
        node_metrics("node-2", 500_000_000),
    ];
    store.record(
        CLUSTER,
        ago(step),
        &Ok(MetricsList {
            items: both,
            skipped: 0,
        }),
    );
    store.record(
        CLUSTER,
        now(),
        &Ok(MetricsList {
            items: vec![node_metrics("node-1", 500_000_000)],
            skipped: 0,
        }),
    );
    let snapshot = snapshot(Availability::Checked, MetricsCheck::Current { nodes: 1 });
    let model = build(&snapshot, &store, Some(&[]), Some(&[]));
    assert_eq!(metric_values(&model), (None, None, true));
}

#[test]
fn an_empty_poll_shows_no_current_total() {
    let mut store = trends(&[(500_000_000, 1 << 30)]);
    store.record(
        CLUSTER,
        now(),
        &Ok(MetricsList {
            items: Vec::new(),
            skipped: 0,
        }),
    );
    let snapshot = snapshot(Availability::Checked, MetricsCheck::Current { nodes: 0 });
    let model = build(&snapshot, &store, Some(&[]), Some(&[]));
    assert_eq!(metric_values(&model), (None, None, true));
}

#[test]
fn a_complete_poll_stays_current_while_the_next_is_slow() {
    let store = trends(&[(500_000_000, 1 << 30)]);
    let step = POLL_INTERVAL.as_secs() as i64;
    let read_at = |steps: i64| {
        DashboardModel::build(&DashboardInput {
            snapshot: &checked(),
            trends: &store,
            thresholds: &Thresholds::default(),
            events_missing: Missing::Loading,
            claims_missing: Missing::Loading,
            warning_events: Some(&[]),
            pending_claims: Some(&[]),
            node_usage: &UsageRead::Waiting,
            server: None,
            now: now()
                .checked_add(jiff::SignedDuration::from_secs(step * steps))
                .unwrap(),
        })
    };
    assert_eq!(
        metric_values(&read_at(2)),
        (Some("500m"), Some("1.0 GiB"), true)
    );
    assert_eq!(metric_values(&read_at(3)), (None, None, true));
}

#[test]
fn a_failed_poll_keeps_the_history_without_a_current_value() {
    let snapshot = snapshot(
        Availability::Checked,
        MetricsCheck::Unavailable(MetricsError::Failed(SafeErrorText::reduced("timed out"))),
    );
    let store = trends(&[(500_000_000, 1 << 30)]);
    let model = build(&snapshot, &store, Some(&[]), Some(&[]));
    let MetricsPanel::Tiles { cpu, notice, .. } = &model.metrics else {
        panic!("{:?}", model.metrics);
    };
    assert_eq!(cpu.value, None);
    assert!(!cpu.shape.is_empty());
    assert!(notice.as_deref().unwrap().contains("cannot be checked"));
}

#[test]
fn missing_metrics_server_is_its_own_state() {
    let model = no_metrics_model();
    assert_eq!(
        model.metrics,
        MetricsPanel::NotInstalled {
            install_command: install_command(CLUSTER)
        }
    );
    let state = model.view_state(HistoryRange::default());
    assert!(state.cpu_samples.is_empty());
    assert!(state.memory_samples.is_empty());
}

#[test]
fn the_install_command_names_the_shown_cluster_and_a_pinned_release() {
    assert_eq!(
        install_command("one").as_deref(),
        Some(
            "kubectl --context one apply -f https://github.com/kubernetes-sigs/metrics-server/\
             releases/download/v0.9.1/components.yaml"
        )
    );
    assert!(!install_command("one").unwrap().contains("latest"));
}

#[test]
fn a_context_name_that_cannot_be_shown_safely_has_no_command() {
    for name in ["", "a\nb", "a\u{202e}b", "a\u{200b}b", "a\u{7}b"] {
        assert_eq!(install_command(name), None, "{name:?}");
    }
}

#[test]
fn the_install_command_quotes_context_names_for_a_shell() {
    let arn = "arn:aws:eks:eu-west-1:123456789012:cluster/prod";
    assert!(
        install_command(arn)
            .unwrap()
            .starts_with(&format!("kubectl --context {arn} apply"))
    );
    for (name, word) in [
        ("my cluster", "'my cluster'"),
        ("a'b", "'a'\\''b'"),
        ("x; rm -rf ~", "'x; rm -rf ~'"),
        ("$(id)", "'$(id)'"),
        ("--all", "'--all'"),
    ] {
        assert!(
            install_command(name)
                .unwrap()
                .starts_with(&format!("kubectl --context {word} apply -f ")),
            "{name:?}"
        );
    }
}

#[test]
fn before_the_first_poll_metrics_are_waiting() {
    let snapshot = snapshot(Availability::Starting, MetricsCheck::Waiting);
    let model = build(&snapshot, &TrendStore::new(), None, None);
    assert_eq!(model.status, DashboardStatus::Starting);
    assert_eq!(model.metrics, MetricsPanel::Waiting);
}

#[test]
fn a_feed_taking_over_shows_the_clusters_recent_sample_until_its_first_poll() {
    // A new feed of the cluster has read its kinds but not polled metrics yet; the history the
    // earlier feed wrote holds a sample from the newest step.
    let snapshot = TelemetrySnapshot {
        capacity: Some(one_node_capacity(2_000_000_000, 4 << 30)),
        ..snapshot(Availability::Checked, MetricsCheck::Waiting)
    };
    let store = trends(&[(500_000_000, 1 << 30), (1_500_000_000, 2 << 30)]);
    let model = build(&snapshot, &store, Some(&[]), Some(&[]));
    let MetricsPanel::Tiles {
        cpu,
        memory,
        notice,
    } = &model.metrics
    else {
        panic!("{:?}", model.metrics);
    };
    assert_eq!(cpu.value.as_deref(), Some("1.50 cores"));
    assert_eq!(memory.value.as_deref(), Some("2.0 GiB"));
    assert_eq!(cpu.level, ThresholdLevel::Healthy);
    assert_eq!(*notice, None);
}

#[test]
fn a_feed_taking_over_after_a_failed_poll_waits_for_its_own() {
    let mut store = trends(&[(500_000_000, 1 << 30), (1_500_000_000, 2 << 30)]);
    store.record(CLUSTER, now(), &Err(MetricsError::NotInstalled));
    let snapshot = TelemetrySnapshot {
        capacity: Some(one_node_capacity(2_000_000_000, 4 << 30)),
        ..snapshot(Availability::Checked, MetricsCheck::Waiting)
    };
    let model = build(&snapshot, &store, Some(&[]), Some(&[]));
    assert_eq!(model.metrics, MetricsPanel::Waiting);
}

#[test]
fn a_feed_with_only_an_old_sample_waits_for_its_first_poll() {
    let store = trends(&[(500_000_000, 1 << 30)]);
    let later = now()
        .checked_add(jiff::SignedDuration::from_secs(
            POLL_INTERVAL.as_secs() as i64 * 10,
        ))
        .unwrap();
    let model = DashboardModel::build(&DashboardInput {
        snapshot: &snapshot(Availability::Checked, MetricsCheck::Waiting),
        trends: &store,
        thresholds: &Thresholds::default(),
        events_missing: Missing::Loading,
        claims_missing: Missing::Loading,
        warning_events: Some(&[]),
        pending_claims: Some(&[]),
        node_usage: &UsageRead::Waiting,
        server: None,
        now: later,
    });
    assert_eq!(model.metrics, MetricsPanel::Waiting);
}

#[test]
fn amounts_read_in_their_units() {
    assert_eq!(format_cpu(250_000_000), "250m");
    assert_eq!(format_cpu(1_000_000_000), "1.00 cores");
    assert_eq!(format_memory(512 << 10), "512 KiB");
    assert_eq!(format_memory(300 << 20), "300 MiB");
    assert_eq!(format_memory(3 << 30), "3.0 GiB");
}

// Drawing

fn open(
    cx: &mut TestAppContext,
    model: DashboardModel,
) -> (AnyWindowHandle, Entity<DashboardView>) {
    open_at(cx, model, size(px(900.), px(800.)))
}

fn open_at(
    cx: &mut TestAppContext,
    model: DashboardModel,
    size: Size<Pixels>,
) -> (AnyWindowHandle, Entity<DashboardView>) {
    cx.update(gpui_kit::init);
    let mut view = None;
    let window = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size,
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    let entity = cx.new(|cx| DashboardView::new(model, cx));
                    view = Some(entity.clone());
                    entity
                },
            )
        })
        .unwrap()
        .0;
    cx.run_until_parked();
    (window, view.unwrap())
}

/// The label of the element `id` in a fresh frame, if it is drawn.
fn label(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Option<String> {
    let id = id.into();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(id)
            .map(|found| found.label().unwrap_or_default().to_owned())
    })
    .unwrap()
}

/// A window with the workspace's key context around the dashboard, counting Close Detail.
struct KeyHost {
    dashboard: Entity<DashboardView>,
    closed: Rc<std::cell::Cell<usize>>,
}

impl Render for KeyHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let closed = self.closed.clone();
        div()
            .size_full()
            .key_context("Workspace")
            .on_action(move |_: &crate::ui::registry::Close, _, _| closed.set(closed.get() + 1))
            .child(self.dashboard.clone())
    }
}

// Tab switches panes. Down and Up walk the tab stops within the dashboard.
#[gpui_kit::test]
async fn keyboard_focus_scrolls_to_the_last_inventory_row(cx: &mut TestAppContext) {
    let mut model = full_model();
    for count in &mut model.inventory.counts {
        count.count = Some(1);
    }
    let last = ("dashboard-count", model.inventory.counts.len() - 1);
    let (window, view) = open_at(cx, model, size(px(360.), px(200.)));
    cx.update(crate::ui::registry::init);
    cx.update_window(window, |_, window, cx| {
        let dashboard = view.read(cx);
        let scroll = dashboard.scroll.clone();
        let focus = dashboard.focus.clone();
        window.focus(&focus, cx);
        window.render_frame(cx);
        let viewport = scroll.bounds();
        let assert_visible = |window: &Window| {
            let count = window.find(last);
            assert_eq!(count.focused(), Some(true));
            let bounds = count.bounds();
            assert!(
                bounds.top() >= viewport.top() - px(1.)
                    && bounds.bottom() <= viewport.bottom() + px(1.),
                "last inventory count at {bounds:?}, outside {viewport:?}"
            );
        };

        assert!(window.find(last).bounds().top() >= viewport.bottom());
        for _ in crate::ui::focus::tab_stops_within(&focus, window, cx) {
            window.press("down", cx);
        }
        assert_visible(window);
        let bottom = scroll.offset().y;
        assert!(bottom < px(0.));

        // Wrap to the first control, then back to the last inventory count.
        window.press("down", cx);
        assert!(scroll.offset().y > bottom);
        window.press("up", cx);
        assert_visible(window);
    })
    .unwrap();
}

// covers UP-66: through the real keymap, where Home, End and Esc are the workspace's own keys, a
// focused history chart reads with Left, Right, Home and End and clears with Esc, and Esc with
// no readout still goes on to Close Detail.
#[gpui_kit::test]
async fn the_focused_history_chart_gets_its_keys_from_the_real_keymap(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::ui::registry::init);
    let model = full_model();
    let closed = Rc::new(std::cell::Cell::new(0));
    let window = cx.add_window({
        let closed = closed.clone();
        move |_, cx| KeyHost {
            dashboard: cx.new(|cx| DashboardView::new(model, cx)),
            closed,
        }
    });
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        for _ in 0..40 {
            if window.within("dashboard-cpu").find("sparkline").focused() == Some(true) {
                break;
            }
            window.focus_next(cx);
            window.render_frame(cx);
        }
        let chart = window.within("dashboard-cpu").find("sparkline");
        assert_eq!(chart.focused(), Some(true));
        assert_eq!(chart.role(), Some(Role::Slider));
        assert!(
            window
                .within("dashboard-cpu")
                .try_find("sparkline-readout")
                .is_none()
        );
        let mut read = |window: &mut Window, key: &str| {
            window.press(key, cx);
            let chart = window.within("dashboard-cpu");
            let readout = chart.find("sparkline-readout").label().unwrap().to_owned();
            assert_eq!(
                chart.find("sparkline").value(),
                Some(readout.as_str()),
                "{key}"
            );
            readout
        };
        let newest = read(window, "left");
        assert!(newest.ends_with("  1.50 cores"), "{newest}");
        let before = read(window, "left");
        assert_ne!(before, newest);
        assert_eq!(read(window, "right"), newest);
        let oldest = read(window, "home");
        assert_ne!(oldest, newest);
        assert_eq!(read(window, "end"), newest);
        window.press("escape", cx);
        assert!(
            window
                .within("dashboard-cpu")
                .try_find("sparkline-readout")
                .is_none()
        );
        assert_eq!(closed.get(), 0, "Esc cleared the readout and stopped there");
        window.press("escape", cx);
        assert_eq!(closed.get(), 1, "with no readout, Esc reaches Close Detail");
    })
    .unwrap();
}

#[gpui_kit::test]
async fn draws_a_full_dashboard(cx: &mut TestAppContext) {
    let model = full_model();
    let first = model.tiles[2].clone();
    let WarningsPanel::Rows { rows, .. } = &model.warnings else {
        panic!("the full model has Warning rows");
    };
    let warning_id = ElementId::Name(format!("dashboard-warning-{}", rows[0].key).into());
    let (window, _) = open(cx, model);
    assert_eq!(
        label(cx, window, tile_id(&first)).as_deref(),
        Some("Warning events · 1 h: 2")
    );
    assert_eq!(
        label(cx, window, tile_content_id(&first)).as_deref(),
        Some(""),
        "the name is on the control, not repeated on its content"
    );
    assert_eq!(
        label(cx, window, "dashboard-cpu").as_deref(),
        Some("CPU: 1.50 cores, threshold 90%")
    );
    assert_eq!(
        label(cx, window, "dashboard-memory").as_deref(),
        Some("Memory: 2.0 GiB, threshold 90%")
    );
    cx.update_window(window, |_, window, _| {
        let cpu = window.within("dashboard-cpu");
        assert_eq!(cpu.find("history-window").label(), Some("last 1 h"));
        assert_eq!(cpu.find("history-threshold").label(), Some("threshold 90%"));
        assert_eq!(
            cpu.find("history-note").label(),
            Some("30 s of 1 h collected so far")
        );
        assert_eq!(
            cpu.find("sparkline").label(),
            Some(
                "CPU history, last 1 h. Left and Right step through the chart; Home and End jump to the ends."
            )
        );
    })
    .unwrap();
    let row = label(cx, window, warning_id).unwrap();
    assert!(row.contains("Pod shop/web-0"), "{row}");
    assert_eq!(label(cx, window, "dashboard-status"), None);
}

#[gpui_kit::test]
async fn draws_the_empty_state(cx: &mut TestAppContext) {
    let (window, _) = open(cx, empty_model());
    assert_eq!(
        label(cx, window, "dashboard-warnings-empty").as_deref(),
        Some(NO_WARNINGS)
    );
}

#[gpui_kit::test]
async fn the_first_frame_says_which_checks_are_running(cx: &mut TestAppContext) {
    let (model, _) = feed::read(None, CLUSTER, None, &Thresholds::default(), now());
    let first = tile_content_id(&model.tiles[0]);
    let (window, _) = open(cx, model);
    assert_eq!(
        label(cx, window, first).as_deref(),
        Some("Failing pods: checking…")
    );
    for (id, text) in [
        ("dashboard-warnings-unavailable", "Checking Warning events…"),
        (
            "dashboard-problems-unknown",
            "Checking individual problems…",
        ),
        ("dashboard-capacity-unknown", "Checking capacity…"),
    ] {
        assert_eq!(label(cx, window, id).as_deref(), Some(text));
    }
}

#[gpui_kit::test]
async fn missing_events_have_a_notice_even_without_any_rollouts(cx: &mut TestAppContext) {
    let model = build(&checked(), &TrendStore::new(), None, None);
    let (window, _) = open(cx, model);
    assert_eq!(label(cx, window, "dashboard-warnings-empty"), None);
    assert_eq!(
        label(cx, window, "dashboard-warnings-notice").as_deref(),
        Some("Warning events cannot be checked: no permission")
    );
}

#[gpui_kit::test]
async fn draws_the_unavailable_state(cx: &mut TestAppContext) {
    let model = unavailable_model();
    let first = model.tiles[0].clone();
    let (window, _) = open(cx, model);
    assert_eq!(
        label(cx, window, "dashboard-status").as_deref(),
        Some("This cluster cannot be checked: no permission.")
    );
    assert_eq!(
        label(cx, window, tile_content_id(&first)).as_deref(),
        Some("Failing pods: cannot be checked: no permission")
    );
    assert_eq!(
        label(cx, window, "dashboard-warnings-unavailable").as_deref(),
        Some("Warning events cannot be checked: no permission")
    );
    assert_eq!(
        label(cx, window, "dashboard-cpu").as_deref(),
        Some("CPU: —, threshold 90%")
    );
}

#[gpui_kit::test]
async fn draws_the_install_hint_without_metrics_server(cx: &mut TestAppContext) {
    let (window, _) = open(cx, no_metrics_model());
    assert_eq!(
        label(cx, window, "dashboard-metrics-hint").as_deref(),
        Some(INSTALL_HINT)
    );
    assert_eq!(
        label(cx, window, "dashboard-install-command").as_deref(),
        install_command(CLUSTER).as_deref()
    );
    assert_eq!(label(cx, window, "dashboard-cpu"), None);
}

#[gpui_kit::test]
async fn clicking_a_tile_asks_for_its_filtered_list(cx: &mut TestAppContext) {
    let model = full_model();
    let target = tile(&model, ProblemCategory::PendingClaims).clone();
    let (window, view) = open(cx, model);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let record = seen.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &DashboardEvent, _| {
            record.borrow_mut().push(event.clone());
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(tile_id(&target), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        *seen.borrow(),
        vec![DashboardEvent::OpenFilteredList(
            ProblemCategory::PendingClaims
        )]
    );
}

#[gpui_kit::test]
async fn a_stale_click_on_an_unknown_tile_opens_nothing(cx: &mut TestAppContext) {
    let (window, view) = open(cx, unavailable_model());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let record = seen.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &DashboardEvent, _| {
            record.borrow_mut().push(event.clone());
        })
    });
    cx.update_window(window, |_, window, cx| {
        let focus = view.read(cx).focus.clone();
        focus.dispatch_action(
            &OpenProblemList {
                category: ProblemCategory::FailingPods,
            },
            window,
            cx,
        );
    })
    .unwrap();
    cx.run_until_parked();
    assert!(seen.borrow().is_empty());
}

#[gpui_kit::test]
async fn draws_capacity_and_inventory_with_usage_unavailable(cx: &mut TestAppContext) {
    use flint_core::telemetry::{
        Allocatable, ClusterCapacity, Inventory, NodeCapacity, Reserved, VersionCheck,
    };
    let scope = OpenScope {
        cluster: CLUSTER.to_owned(),
        server: None,
    };
    let capacity = ClusterCapacity {
        nodes: vec![NodeCapacity {
            name: "node-1".to_owned(),
            allocatable: Allocatable {
                cpu: Some(Cpu::from_nanos(4_000_000_000)),
                memory: Some(Memory::from_bytes(8 << 30)),
                pods: Some(110),
            },
            requests: Reserved {
                cpu: Some(Cpu::from_nanos(1_000_000_000)),
                memory: Some(Memory::from_bytes(2 << 30)),
            },
            limits: Reserved::default(),
            pods: Some(11),
        }]
        .into(),
    };
    let mut model = no_metrics_model();
    model.capacity = capacity_panel(
        Some(&capacity),
        &UsageRead::Unavailable(MetricsError::NotInstalled),
    );
    model.inventory = inventory_panel(
        &Inventory {
            nodes: Some(1),
            ..Inventory::default()
        },
        &VersionCheck::Known("v1.31.2".to_owned()),
        &scope,
    );
    let (window, _) = open(cx, model);
    assert_eq!(
        label(cx, window, ("dashboard-capacity", 0usize)).as_deref(),
        Some(
            "CPU: 3.00 cores unrequested of 4.00 cores, requested 1.00 cores (25%), used unavailable, \
             limits unknown"
        )
    );
    assert_eq!(
        label(cx, window, "dashboard-node-node-1").as_deref(),
        Some(
            "node-1: CPU requested 1.00 cores (25%), memory requested 2.0 GiB (25%), pods 11 / \
             110, CPU used unavailable, memory used unavailable, CPU limits unknown, memory limits \
             unknown"
        )
    );
    assert_eq!(
        label(cx, window, "dashboard-version").as_deref(),
        Some("Kubernetes v1.31.2")
    );
    assert_eq!(
        label(cx, window, ("dashboard-count-unknown", 1usize)).as_deref(),
        Some("Pods: unknown")
    );
}

#[gpui_kit::test]
async fn capacity_left_leaves_out_nodes_that_take_no_pods(cx: &mut TestAppContext) {
    let idle = |name, cpu| NodeCapacity {
        requests: flint_core::telemetry::Reserved {
            cpu: Some(Cpu::from_nanos(0)),
            memory: Some(Memory::from_bytes(0)),
        },
        ..node_capacity(name, cpu)
    };
    let snapshot = TelemetrySnapshot {
        capacity: Some(ClusterCapacity {
            nodes: Arc::from([idle("cordoned", 4_000_000_000), idle("well", 2_000_000_000)]),
        }),
        unready_nodes: Arc::from([UnreadyNode {
            name: "cordoned".into(),
            cordoned: true,
            not_ready: false,
        }]),
        ..checked()
    };
    let model = build(&snapshot, &TrendStore::new(), None, None);
    let (window, _) = open(cx, model);
    let card = label(cx, window, ("dashboard-capacity", 0usize)).unwrap();
    assert!(
        card.starts_with("CPU: 2.00 cores unrequested of 6.00 cores,"),
        "{card}"
    );
    assert!(
        card.ends_with("; what is left leaves out 4.00 cores on cordoned or NotReady nodes"),
        "{card}"
    );
    assert_eq!(
        label(cx, window, "dashboard-unready-note").as_deref(),
        Some(
            "What is left excludes 1 cordoned or NotReady node. The other figures count every node."
        )
    );
    let rows =
        ["dashboard-node-cordoned", "dashboard-node-well"].map(|id| label(cx, window, id).unwrap());
    for row in rows {
        assert_eq!(
            row.ends_with(", Cordoned"),
            row.starts_with("cordoned:"),
            "{row}"
        );
    }
}

#[test]
fn the_note_says_how_many_left_out_nodes_the_table_does_not_show() {
    // The busiest nodes fill the table, so the idle cordoned one is not in it.
    let busy = |index: usize| NodeCapacity {
        requests: flint_core::telemetry::Reserved {
            cpu: Some(Cpu::from_nanos(1_000_000_000)),
            memory: Some(Memory::from_bytes(1 << 30)),
        },
        ..node_capacity(&format!("busy-{index:02}"), 2_000_000_000)
    };
    let mut nodes: Vec<NodeCapacity> = (0..50).map(busy).collect();
    nodes.push(node_capacity("idle", 2_000_000_000));
    let snapshot = TelemetrySnapshot {
        capacity: Some(ClusterCapacity {
            nodes: nodes.into(),
        }),
        unready_nodes: Arc::from([UnreadyNode {
            name: "idle".into(),
            cordoned: true,
            not_ready: false,
        }]),
        ..checked()
    };
    let model = build(&snapshot, &TrendStore::new(), None, None);
    let note = model.unready.note.unwrap();
    assert!(
        note.ends_with("1 of them is not among the nodes in the table."),
        "{note}"
    );
}

#[test]
fn a_warning_links_only_to_an_object_it_names_exactly() {
    let scope = OpenScope {
        cluster: CLUSTER.to_owned(),
        server: Some("https://one".to_owned()),
    };
    let target = |kind: Option<&str>, api_version: Option<&str>, name: Option<&str>| {
        let mut event = warning("web-0", ago(10));
        event.involved_object.kind = kind.map(str::to_owned);
        event.involved_object.api_version = api_version.map(str::to_owned);
        event.involved_object.name = name.map(str::to_owned);
        warning_target(&event, &scope)
    };
    let core = target(Some("Pod"), Some("v1"), Some("web-0")).expect("a core object");
    assert_eq!(core.kind, "Pod.v1");
    assert_eq!(core.namespace.as_deref(), Some("shop"));
    assert_eq!(core.name, "web-0");
    assert_eq!(core.cluster.as_deref(), Some(CLUSTER));
    assert_eq!(core.server.as_deref(), Some("https://one"));
    let grouped = target(Some("Widget"), Some("example.io/v1beta1"), Some("w")).unwrap();
    assert_eq!(grouped.kind, "Widget.example.io");

    assert_eq!(target(None, Some("v1"), Some("web-0")), None);
    assert_eq!(target(Some("Pod"), None, Some("web-0")), None);
    assert_eq!(target(Some("Pod"), Some("v1"), None), None);
    assert_eq!(target(Some("Pod"), Some("v1"), Some("  ")), None);
    assert_eq!(target(Some("Pod.apps"), Some("v1"), Some("web-0")), None);
}

#[gpui_kit::test]
async fn a_new_model_redraws(cx: &mut TestAppContext) {
    let (window, view) = open(cx, unavailable_model());
    view.update(cx, |view, cx| view.set_model(empty_model(), cx));
    cx.run_until_parked();
    assert_eq!(label(cx, window, "dashboard-status"), None);
    assert_eq!(
        label(cx, window, "dashboard-warnings-empty").as_deref(),
        Some(NO_WARNINGS)
    );
}

fn rollout(name: &str, state: RolloutState, at: Option<Timestamp>) -> Rollout {
    Rollout {
        namespace: "shop".into(),
        name: name.into(),
        uid: Some(format!("uid-{name}")),
        state,
        at,
        desired: 3,
        updated: 1,
        available: 2,
        message: None,
    }
}

fn with_rollouts(rollouts: Vec<Rollout>) -> TelemetrySnapshot {
    TelemetrySnapshot {
        rollouts: rollouts.into(),
        ..checked()
    }
}

fn rows_of(model: &DashboardModel) -> (&[WarningRow], usize) {
    let WarningsPanel::Rows { rows, total, .. } = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    (rows, *total)
}

#[test]
fn a_readable_activity_source_keeps_its_rows_and_explains_the_other_source() {
    let mut snapshot = with_rollouts(vec![rollout(
        "web",
        RolloutState::Progressing,
        Some(ago(60)),
    )]);
    let store = TrendStore::new();
    let model = build(&snapshot, &store, None, None);
    let state = model.view_state(HistoryRange::default());
    assert!(state.warnings_available);
    assert_eq!(state.warnings_total, 1);
    assert_eq!(state.warnings[0].object, "Deployment shop/web");
    assert_eq!(
        state.warnings_notice.as_deref(),
        Some("Warning events cannot be checked: no permission")
    );

    let events = [warning("web-0", now())];
    for (availability, deployments, notice) in [
        (
            Availability::Partial,
            KindCheck::TooLarge,
            "Deployment rollouts cannot be checked: too many objects",
        ),
        (
            Availability::Starting,
            KindCheck::Current,
            "Checking Deployment rollouts…",
        ),
        (
            Availability::CannotBeChecked(Some(failure(FailureCause::LoginFailed, "expired"))),
            KindCheck::Current,
            "Deployment rollouts cannot be checked: login failed",
        ),
    ] {
        snapshot.availability = availability;
        snapshot.kinds[WatchedKind::Deployments as usize].1 = deployments;
        let model = build(&snapshot, &store, Some(&events), None);
        let state = model.view_state(HistoryRange::default());
        assert_eq!(state.warnings_total, 1);
        assert_eq!(state.warnings[0].object, "Pod shop/web-0");
        assert_eq!(state.warnings_notice.as_deref(), Some(notice));
    }
}

#[test]
fn rollouts_share_the_feed_with_warnings_newest_first() {
    let snapshot = with_rollouts(vec![
        rollout("web", RolloutState::Progressing, Some(ago(60))),
        rollout("api", RolloutState::Stalled, Some(ago(600))),
    ]);
    let events = [warning("web-0", ago(300))];
    let model = build(&snapshot, &TrendStore::new(), Some(&events), None);
    let (rows, total) = rows_of(&model);
    assert_eq!(total, 3);
    let reasons: Vec<&str> = rows.iter().map(|row| row.reason.as_str()).collect();
    assert_eq!(
        reasons,
        ["Rollout progressing", "BackOff", "Rollout stalled"]
    );
    assert_eq!(rows[0].object, "Deployment shop/web");
    assert_eq!(rows[0].message, "1 of 3 updated, 2 available");
    assert_eq!(rows[0].rollout, Some(RolloutState::Progressing));
    assert_eq!(rows[1].rollout, None);
}

#[test]
fn a_rollout_row_opens_its_deployment() {
    let snapshot = with_rollouts(vec![rollout("web", RolloutState::Started, None)]);
    let model = build(&snapshot, &TrendStore::new(), Some(&[]), None);
    let (rows, _) = rows_of(&model);
    assert_eq!(rows[0].age, "now");
    assert_eq!(rows[0].object_uid.as_deref(), Some("uid-web"));
    let open = rows[0].open.clone().unwrap();
    assert_eq!(
        (
            open.kind.as_str(),
            open.namespace.as_deref(),
            open.name.as_str()
        ),
        ("Deployment.apps", Some("shop"), "web")
    );
    assert_eq!(open.cluster.as_deref(), Some(CLUSTER));
}

#[test]
fn one_rollout_is_one_row_with_one_key_as_it_changes_state() {
    let key_in = |state| {
        let snapshot = with_rollouts(vec![rollout("web", state, Some(ago(30)))]);
        let model = build(&snapshot, &TrendStore::new(), Some(&[]), None);
        let (rows, total) = rows_of(&model);
        assert_eq!((rows.len(), total), (1, 1));
        rows[0].key.clone()
    };
    let keys = [
        RolloutState::Started,
        RolloutState::Progressing,
        RolloutState::Complete,
    ]
    .map(key_in);
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
}

#[test]
fn a_finished_rollout_leaves_the_feed_after_an_hour() {
    let snapshot = with_rollouts(vec![
        rollout("new", RolloutState::Complete, Some(ago(60))),
        rollout("old", RolloutState::Complete, Some(ago(3_700))),
        rollout("stuck", RolloutState::Stalled, Some(ago(7_200))),
    ]);
    let model = build(&snapshot, &TrendStore::new(), Some(&[]), None);
    let (rows, total) = rows_of(&model);
    let objects: Vec<&str> = rows.iter().map(|row| row.object.as_str()).collect();
    assert_eq!(objects, ["Deployment shop/new", "Deployment shop/stuck"]);
    assert_eq!(total, 2);
}

// covers UP-133: the HPA count is drawn only when it is not zero, and when it cannot be checked.
#[gpui_kit::test]
async fn the_hpa_tile_is_hidden_only_at_zero(cx: &mut TestAppContext) {
    let model = empty_model();
    let zero = tile(&model, ProblemCategory::Hpas).clone();
    assert!(zero.hidden());
    assert!(!tile(&model, ProblemCategory::FailingPods).hidden());
    let (window, view) = open(cx, model);
    assert_eq!(label(cx, window, tile_id(&zero)), None);

    let mut counted = empty_model();
    let at = ProblemCategory::ALL
        .iter()
        .position(|category| *category == ProblemCategory::Hpas)
        .unwrap();
    counted.tiles[at].count = Some(2);
    counted.tiles[at].level = ThresholdLevel::Warning;
    let shown = counted.tiles[at].clone();
    view.update(cx, |view, cx| view.set_model(counted, cx));
    assert_eq!(
        label(cx, window, tile_id(&shown)).as_deref(),
        Some("HPA problems: 2")
    );

    let unknown = unavailable_model();
    let hpas = tile(&unknown, ProblemCategory::Hpas).clone();
    assert!(
        !hpas.hidden(),
        "a count that cannot be checked is never hidden"
    );
    view.update(cx, |view, cx| view.set_model(unknown, cx));
    assert_eq!(
        label(cx, window, tile_content_id(&hpas)).as_deref(),
        Some("HPA problems: cannot be checked: no permission")
    );
}

// covers UP-136: the KEDA count is its own tile, drawn only when it is not zero, and when it
// cannot be checked.
#[gpui_kit::test]
async fn the_keda_tile_is_hidden_only_at_zero(cx: &mut TestAppContext) {
    let model = empty_model();
    let zero = tile(&model, ProblemCategory::Keda).clone();
    assert!(zero.hidden());
    let (window, view) = open(cx, model);
    assert_eq!(label(cx, window, tile_id(&zero)), None);

    let mut counted = empty_model();
    let at = ProblemCategory::ALL
        .iter()
        .position(|category| *category == ProblemCategory::Keda)
        .unwrap();
    counted.tiles[at].count = Some(1);
    counted.tiles[at].level = ThresholdLevel::Warning;
    let shown = counted.tiles[at].clone();
    view.update(cx, |view, cx| view.set_model(counted, cx));
    assert_eq!(
        label(cx, window, tile_id(&shown)).as_deref(),
        Some("KEDA problems: 1")
    );
    let hpas = tile(&empty_model(), ProblemCategory::Hpas).clone();
    assert_eq!(label(cx, window, tile_id(&hpas)), None, "counted apart");

    let unknown = unavailable_model();
    let keda = tile(&unknown, ProblemCategory::Keda).clone();
    assert!(!keda.hidden());
    view.update(cx, |view, cx| view.set_model(unknown, cx));
    assert_eq!(
        label(cx, window, tile_content_id(&keda)).as_deref(),
        Some("KEDA problems: cannot be checked: no permission")
    );
}

// covers UP-137: NodePools and NodeClaims share one Karpenter tile, drawn only when not zero,
// and when it cannot be checked.
#[gpui_kit::test]
async fn the_karpenter_tile_is_hidden_only_at_zero(cx: &mut TestAppContext) {
    let (category, text) = (ProblemCategory::Karpenter, "Karpenter problems");
    let model = empty_model();
    let zero = tile(&model, category).clone();
    assert!(zero.hidden());
    let (window, view) = open(cx, model);
    assert_eq!(label(cx, window, tile_id(&zero)), None);

    let mut counted = empty_model();
    let at = ProblemCategory::ALL
        .iter()
        .position(|shown| *shown == category)
        .unwrap();
    counted.tiles[at].count = Some(2);
    counted.tiles[at].level = ThresholdLevel::Warning;
    let shown = counted.tiles[at].clone();
    view.update(cx, |view, cx| view.set_model(counted, cx));
    assert_eq!(
        label(cx, window, tile_id(&shown)).as_deref(),
        Some(format!("{text}: 2").as_str())
    );

    let unknown = unavailable_model();
    let unchecked = tile(&unknown, category).clone();
    assert!(!unchecked.hidden());
    view.update(cx, |view, cx| view.set_model(unknown, cx));
    assert_eq!(
        label(cx, window, tile_content_id(&unchecked)).as_deref(),
        Some(format!("{text}: cannot be checked: no permission").as_str())
    );
}

// covers UP-141
#[gpui_kit::test]
async fn up_141_the_external_secrets_tile_is_hidden_at_zero_and_shown_when_unknown(
    cx: &mut TestAppContext,
) {
    let category = ProblemCategory::ExternalSecrets;
    let model = empty_model();
    let zero = tile(&model, category).clone();
    assert!(zero.hidden());
    let (window, view) = open(cx, model);
    assert_eq!(label(cx, window, tile_id(&zero)), None);

    let mut counted = empty_model();
    let shown = counted
        .tiles
        .iter_mut()
        .find(|tile| tile.category == category)
        .unwrap();
    shown.count = Some(2);
    shown.level = ThresholdLevel::Warning;
    let shown = shown.clone();
    let mut store = crate::ui::list::CountedObjects::default();
    store.insert(Some("demo"), "vault", None);
    let lists = ProblemLists::from([(
        category,
        vec![
            ProblemList {
                kind: "secretstores.external-secrets.io",
                filter: crate::ui::list::ObjectFilter {
                    label: "External Secrets problems".into(),
                    found_by: Default::default(),
                    objects: Arc::new(store),
                },
            },
            ProblemList {
                kind: "externalsecrets.external-secrets.io",
                filter: crate::ui::list::ObjectFilter {
                    label: "External Secrets problems".into(),
                    found_by: Default::default(),
                    objects: Arc::default(),
                },
            },
        ],
    )]);
    view.update(cx, |view, cx| view.set_data(counted, lists, cx));
    assert_eq!(
        label(cx, window, tile_id(&shown)).as_deref(),
        Some("External Secrets problems: 2")
    );

    let seen = Rc::new(RefCell::new(Vec::new()));
    let record = seen.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &DashboardEvent, _| {
            record.borrow_mut().push(event.clone());
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(tile_id(&shown), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(*seen.borrow(), [DashboardEvent::OpenFilteredList(category)]);
    assert_eq!(
        view.read_with(cx, |view, _| view.problem_list(category).unwrap().kind),
        "secretstores.external-secrets.io"
    );

    let unknown = unavailable_model();
    let shown = tile(&unknown, category).clone();
    assert!(!shown.hidden());
    view.update(cx, |view, cx| view.set_model(unknown, cx));
    assert_eq!(
        label(cx, window, tile_content_id(&shown)).as_deref(),
        Some("External Secrets problems: cannot be checked: no permission")
    );
}

fn node_metrics_of(names: &[&str], cpu: u64) -> MetricsList<NodeMetrics> {
    MetricsList {
        items: names.iter().map(|name| node_metrics(name, cpu)).collect(),
        skipped: 0,
    }
}

fn node_capacity(name: &str, cpu: u64) -> NodeCapacity {
    NodeCapacity {
        name: name.into(),
        allocatable: Allocatable {
            cpu: Some(Cpu::from_nanos(cpu)),
            memory: Some(Memory::from_bytes(4 << 30)),
            pods: Some(110),
        },
        requests: Default::default(),
        limits: Default::default(),
        pods: Some(0),
    }
}

// A node added or removed since the poll must not give a percentage of two different clusters.
#[test]
fn a_poll_and_a_node_list_of_different_nodes_give_no_threshold_level() {
    let mut store = TrendStore::new();
    store.record(
        CLUSTER,
        now(),
        &Ok(node_metrics_of(&["a", "b"], 1_000_000_000)),
    );
    for (capacity_nodes, level) in [
        (&["a", "b"][..], ThresholdLevel::Healthy),
        // "b" was removed from the list, and the usage still includes it: 200%.
        (&["a"][..], ThresholdLevel::Unknown),
        // "c" was added to the list and has no usage in this poll.
        (&["a", "b", "c"][..], ThresholdLevel::Unknown),
    ] {
        let snapshot = TelemetrySnapshot {
            capacity: Some(ClusterCapacity {
                nodes: capacity_nodes
                    .iter()
                    .map(|name| node_capacity(name, 2_000_000_000))
                    .collect(),
            }),
            ..checked()
        };
        let model = build(&snapshot, &store, Some(&[]), Some(&[]));
        let MetricsPanel::Tiles { cpu, notice, .. } = &model.metrics else {
            panic!("{:?}", model.metrics);
        };
        assert_eq!(cpu.level, level, "{capacity_nodes:?}");
        assert!(cpu.value.is_some(), "the sample itself is still shown");
        if level == ThresholdLevel::Unknown {
            assert!(
                notice.as_deref().unwrap().contains("nodes changed"),
                "{notice:?}"
            );
        }
    }
}

#[test]
fn each_count_names_its_own_kinds_failure() {
    let mut snapshot = snapshot(
        Availability::CannotBeChecked(Some(failure(FailureCause::Forbidden, "denied"))),
        MetricsCheck::Waiting,
    );
    snapshot.kinds[WatchedKind::Pods as usize].1 =
        KindCheck::Failed(failure(FailureCause::Forbidden, "denied"));
    snapshot.kinds[WatchedKind::Nodes as usize].1 =
        KindCheck::Failed(failure(FailureCause::Failed, "timed out"));
    let model = build(&snapshot, &TrendStore::new(), None, None);
    assert_eq!(
        tile(&model, ProblemCategory::FailingPods).missing,
        Missing::Because("no permission".into())
    );
    assert_eq!(
        tile(&model, ProblemCategory::NotReadyNodes).missing,
        Missing::Because("timed out".into())
    );
    // No kind of its own failed: the cluster-wide reason.
    assert_eq!(
        tile(&model, ProblemCategory::FailedJobs).missing,
        Missing::Because("no permission".into())
    );
}

#[test]
fn a_forbidden_node_list_explains_the_missing_usage_comparison() {
    let mut snapshot = checked();
    snapshot.kinds[WatchedKind::Nodes as usize].1 =
        KindCheck::Failed(failure(FailureCause::Forbidden, "denied"));
    let model = build(&snapshot, &TrendStore::new(), Some(&[]), Some(&[]));
    let MetricsPanel::Tiles { notice, .. } = &model.metrics else {
        panic!("{:?}", model.metrics);
    };
    assert_eq!(notice.as_deref(), Some("Cannot list nodes: no permission."));
}

#[test]
fn both_missing_activity_sources_are_named() {
    let mut snapshot = checked();
    snapshot.kinds[WatchedKind::Deployments as usize].1 = KindCheck::TooLarge;
    let model = build(&snapshot, &TrendStore::new(), None, None);
    let WarningsPanel::Unavailable(Missing::Because(why)) = &model.warnings else {
        panic!("{:?}", model.warnings);
    };
    assert!(why.contains("no permission"), "{why}");
    assert!(
        why.contains("Deployment rollouts cannot be checked: too many objects"),
        "{why}"
    );
}

#[test]
fn a_loading_activity_source_is_marked_loading_not_failed() {
    let mut snapshot = checked();
    snapshot.kinds[WatchedKind::Deployments as usize].1 = KindCheck::Starting;
    let model = build(&snapshot, &TrendStore::new(), Some(&[]), Some(&[]));
    let WarningsPanel::Rows {
        notice, loading, ..
    } = &model.warnings
    else {
        panic!("{:?}", model.warnings);
    };
    assert_eq!(notice.as_deref(), Some("Checking Deployment rollouts…"));
    assert!(loading);
}

#[test]
fn a_feed_that_never_began_says_it_could_not_start() {
    let (mut model, _) = feed::read(None, CLUSTER, None, &Thresholds::default(), now());
    assert_eq!(model.status, DashboardStatus::Starting);
    model.could_not_start_reading();
    assert!(matches!(model.status, DashboardStatus::CannotBeChecked(_)));
    for tile in &model.tiles {
        assert_eq!(tile.count, None);
        assert!(!tile.missing.is_loading(), "{}", tile.label);
    }
}

#[test]
fn a_card_tile_names_only_the_reason() {
    use cluster_card::CardState;
    for (state, expected) in [
        (
            CardState::Unavailable("This cluster cannot be checked: no permission.".into()),
            "Failing pods: cannot be checked: no permission",
        ),
        (
            CardState::Unavailable("This cluster cannot be checked.".into()),
            "Failing pods: cannot be checked: unavailable",
        ),
    ] {
        let mut card = cluster_card::card(
            cluster_card::ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: CLUSTER.into(),
                shown: CLUSTER.into(),
                tag: None,
                blocked: None,
                telemetry: None,
                server: String::new(),
                thresholds: Thresholds::default(),
            },
            now(),
        );
        card.take_down(state);
        let tile = card
            .tiles
            .iter()
            .find(|tile| tile.category == ProblemCategory::FailingPods)
            .unwrap();
        assert_eq!(tile.description(), expected);
    }
}

#[test]
fn warnings_of_one_object_take_one_row_and_never_push_out_a_live_rollout() {
    let mut events: Vec<KubeEvent> = (0..50)
        .map(|index| warning(&format!("web-{index}"), ago(10 + index)))
        .collect();
    // web-0 also fails to pull, later than its back-off.
    let mut pull = warning("web-0", ago(5));
    pull.reason = Some("ErrImagePull".into());
    pull.count = Some(4);
    pull.metadata.name = Some("web-0.2".into());
    events.push(pull);
    let snapshot = with_rollouts(vec![
        rollout("api", RolloutState::Stalled, Some(ago(3000))),
        rollout("done", RolloutState::Complete, Some(ago(3000))),
    ]);
    let model = build(&snapshot, &TrendStore::new(), Some(&events), None);
    let (rows, total) = rows_of(&model);
    assert_eq!(total, 52, "50 objects and two rollouts");
    assert_eq!(rows.len(), MAX_WARNING_ROWS);
    assert_eq!(rows[0].object, "Pod shop/web-0");
    assert_eq!(rows[0].reason, "ErrImagePull +1");
    assert_eq!(rows[0].occurrences, 5);
    let last = rows.last().unwrap();
    assert_eq!(
        last.object, "Deployment shop/api",
        "kept, and in time order"
    );
    assert!(rows.iter().all(|row| row.object != "Deployment shop/done"));
}

#[gpui_kit::test]
async fn capacity_says_what_is_unrequested_and_marks_live_usage(cx: &mut TestAppContext) {
    let capacity = ClusterCapacity {
        nodes: Arc::from([node_capacity("node-1", 4_000_000_000)]),
    };
    let usage = |nodes: &[&str]| {
        UsageRead::Current(Arc::new(
            nodes
                .iter()
                .map(|name| {
                    let used = Usage {
                        cpu: Cpu::from_nanos(3_800_000_000),
                        memory: Memory::from_bytes(1 << 30),
                    };
                    ((*name).to_owned(), used)
                })
                .collect(),
        ))
    };
    let cards = |read: &UsageRead<String>| match capacity_panel(Some(&capacity), read) {
        CapacityPanel::Known { cards, .. } => cards,
        CapacityPanel::Unknown => panic!("unknown"),
    };
    let [cpu, _, pods] = *cards(&usage(&["node-1"]));
    assert_eq!((cpu.word, pods.word), ("unrequested", "left"));
    assert_eq!(cpu.used_percent, Some(95));
    let [cpu, ..] = *cards(&usage(&[]));
    assert_eq!(cpu.used_percent, None, "no mark for usage not read");

    let snapshot = TelemetrySnapshot {
        capacity: Some(capacity.clone()),
        ..checked()
    };
    let model = build(&snapshot, &TrendStore::new(), None, None);
    let (window, _) = open(cx, model);
    let card = label(cx, window, ("dashboard-capacity", 0usize)).unwrap();
    assert!(card.starts_with("CPU: unknown unrequested of"), "{card}");
}

#[gpui_kit::test]
async fn the_node_table_shows_the_top_rows_and_those_that_take_no_pods(cx: &mut TestAppContext) {
    let nodes: Vec<NodeCapacity> = (0..9)
        .map(|index| node_capacity(&format!("node-{index}"), 2_000_000_000))
        .collect();
    let snapshot = TelemetrySnapshot {
        capacity: Some(ClusterCapacity {
            nodes: nodes.into(),
        }),
        unready_nodes: Arc::from([UnreadyNode {
            name: "node-8".into(),
            cordoned: true,
            not_ready: false,
        }]),
        ..checked()
    };
    let model = build(&snapshot, &TrendStore::new(), None, None);
    let CapacityPanel::Known { rows, .. } = &model.capacity else {
        panic!("unknown");
    };
    let opens = rows[0].open.clone().expect("a row opens its node");
    assert_eq!(
        (opens.kind.as_str(), opens.name.as_str()),
        ("nodes", "node-0")
    );
    assert!(model.links_object(&opens));
    let (window, view) = open(cx, model);
    let drawn = |cx: &mut TestAppContext| {
        (0..9usize)
            .filter(|&index| {
                let id = ElementId::Name(format!("dashboard-node-node-{index}").into());
                label(cx, window, id).is_some()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(drawn(cx), [0, 1, 2, 3, 4, 8]);
    cx.update_window(window, |_, window, cx| {
        view.focus_handle(cx).focus(window, cx);
        window.dispatch_action(Box::new(ToggleOverviewNodes), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(drawn(cx), [0, 1, 2, 3, 4, 5, 6, 7, 8]);
}

#[gpui_kit::test]
async fn the_install_command_can_be_copied(cx: &mut TestAppContext) {
    let model = no_metrics_model();
    let MetricsPanel::NotInstalled {
        install_command: Some(command),
    } = model.metrics.clone()
    else {
        panic!("{:?}", model.metrics);
    };
    let (window, view) = open(cx, model);
    let copied = Rc::new(RefCell::new(Vec::new()));
    let seen = copied.clone();
    let _events = cx.update(|cx| {
        cx.subscribe(&view, move |_, event: &DashboardEvent, _| {
            seen.borrow_mut().push(event.clone());
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.click("dashboard-install-copy", cx)
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(*copied.borrow(), [DashboardEvent::Copy(command)]);
}

// Usage from a feed that is not being read, or that stopped sampling, is not shown as current.
#[test]
fn old_usage_is_neither_said_nor_marked() {
    let capacity = ClusterCapacity {
        nodes: Arc::from([node_capacity("node-1", 4_000_000_000)]),
    };
    let used = Usage {
        cpu: Cpu::from_nanos(3_800_000_000),
        memory: Memory::from_bytes(1 << 30),
    };
    let read = UsageRead::Current(Arc::new([("node-1".to_owned(), used)].into()));
    let snapshot = TelemetrySnapshot {
        capacity: Some(capacity),
        ..checked()
    };
    // The newest sample of the history is far older than the poll that may still be running.
    let mut stale = TrendStore::new();
    stale.record(
        CLUSTER,
        ago(3600),
        &Ok(node_metrics_of(&["node-1"], 3_800_000_000)),
    );
    let model = DashboardModel::build(&DashboardInput {
        snapshot: &snapshot,
        trends: &stale,
        thresholds: &Thresholds::default(),
        warning_events: None,
        pending_claims: None,
        events_missing: Missing::Loading,
        claims_missing: Missing::Loading,
        node_usage: &read,
        server: None,
        now: now(),
    });
    let CapacityPanel::Known { cards, rows, .. } = &model.capacity else {
        panic!("unknown");
    };
    assert_eq!(cards[0].used_percent, None);
    assert_eq!(cards[0].used.as_deref(), Some("unavailable"));
    assert_eq!(rows[0].cpu_used, "unavailable");
}

#[test]
fn a_warning_row_keeps_its_key_as_events_age_out() {
    let mut older = warning("web-0", ago(3000));
    older.metadata.uid = Some("older".into());
    let mut newer = warning("web-0", ago(10));
    newer.metadata.uid = Some("newer".into());
    newer.reason = Some("ErrImagePull".into());
    let key = |events: &[KubeEvent]| {
        let model = build(&checked(), &TrendStore::new(), Some(events), None);
        rows_of(&model).0[0].key.clone()
    };
    assert_eq!(key(&[older, newer.clone()]), key(&[newer]));
}

#[gpui_kit::test]
async fn a_focused_node_keeps_the_focus_as_it_moves_and_hands_it_on_when_it_goes(
    cx: &mut TestAppContext,
) {
    let with = |nodes: &[(&str, u64)]| {
        let nodes: Vec<NodeCapacity> = nodes
            .iter()
            .map(|&(name, cores)| NodeCapacity {
                requests: flint_core::telemetry::Reserved {
                    cpu: Some(Cpu::from_nanos(cores * 1_000_000_000)),
                    memory: Some(Memory::from_bytes(0)),
                },
                ..node_capacity(name, 8_000_000_000)
            })
            .collect();
        let snapshot = TelemetrySnapshot {
            capacity: Some(ClusterCapacity {
                nodes: nodes.into(),
            }),
            ..checked()
        };
        build(&snapshot, &TrendStore::new(), None, None)
    };
    let (window, view) = open(cx, with(&[]));
    let show = |cx: &mut TestAppContext, model: DashboardModel| {
        view.update(cx, |view, cx| view.set_model(model, cx));
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    show(cx, with(&[("a", 3), ("b", 2), ("c", 1)]));
    let handle = view
        .read_with(cx, |view, _| view.row_focus_for_test("a"))
        .expect("a node row has a handle");
    cx.update_window(window, |_, window, cx| window.focus(&handle, cx))
        .unwrap();
    cx.run_until_parked();
    let focused = |cx: &mut TestAppContext, node: &str| {
        let handle = view.read_with(cx, |view, _| view.row_focus_for_test(node));
        cx.update_window(window, |_, window, _| {
            handle.is_some_and(|handle| handle.is_focused(window))
        })
        .unwrap()
    };
    // "b" ranks above it.
    show(cx, with(&[("a", 1), ("b", 3), ("c", 2)]));
    assert!(focused(cx, "a"));
    // It goes: the row now in its place, the last, takes the focus.
    show(cx, with(&[("b", 3), ("c", 2)]));
    assert!(focused(cx, "c"));
}

// A view reads its feed without the trends at first: the usage its capacity shows must still be
// the one those trends say is current.
#[test]
fn a_feed_with_recent_samples_shows_usage_on_the_capacity_cards() {
    let used = Usage {
        cpu: Cpu::from_nanos(3_800_000_000),
        memory: Memory::from_bytes(1 << 30),
    };
    let reads = SideReads {
        node_usage: UsageRead::Current(Arc::new([("node-1".to_owned(), used)].into())),
        ..Default::default()
    };
    let mut trends = TrendStore::new();
    trends.record(
        CLUSTER,
        now(),
        &Ok(node_metrics_of(&["node-1"], 3_800_000_000)),
    );
    let mut telemetry = ClusterTelemetry::for_tests(Availability::Checked, reads, false)
        .with_trends_for_tests(trends);
    telemetry.snapshot = Arc::new(TelemetrySnapshot {
        capacity: Some(ClusterCapacity {
            nodes: Arc::from([node_capacity("node-1", 4_000_000_000)]),
        }),
        ..checked()
    });
    let (model, _) = feed::read(
        Some(&telemetry),
        CLUSTER,
        None,
        &Thresholds::default(),
        now(),
    );
    let CapacityPanel::Known { cards, rows, .. } = &model.capacity else {
        panic!("unknown");
    };
    assert_eq!(cards[0].used_percent, Some(95));
    assert_ne!(rows[0].cpu_used, "unavailable");
    assert!(rows[0].open.is_some());
}

// One node without metrics leaves the cluster without a total, not the other nodes without their
// usage.
#[test]
fn a_silent_node_hides_only_its_own_usage() {
    let used = Usage {
        cpu: Cpu::from_nanos(3_800_000_000),
        memory: Memory::from_bytes(1 << 30),
    };
    let reads = SideReads {
        node_usage: UsageRead::Current(Arc::new([("a".to_owned(), used)].into())),
        ..Default::default()
    };
    let mut trends = TrendStore::new();
    let mut polled = node_metrics_of(&["a"], 3_800_000_000);
    polled.skipped = 1;
    trends.record(CLUSTER, now(), &Ok(polled));
    let mut telemetry = ClusterTelemetry::for_tests(Availability::Checked, reads, false)
        .with_trends_for_tests(trends);
    telemetry.snapshot = Arc::new(TelemetrySnapshot {
        capacity: Some(ClusterCapacity {
            nodes: Arc::from([
                node_capacity("a", 4_000_000_000),
                node_capacity("b", 4_000_000_000),
            ]),
        }),
        ..checked()
    });
    let (model, _) = feed::read(
        Some(&telemetry),
        CLUSTER,
        None,
        &Thresholds::default(),
        now(),
    );
    let CapacityPanel::Known {
        cards,
        rows,
        usage_note,
        ..
    } = &model.capacity
    else {
        panic!("unknown");
    };
    let row = |name: &str| rows.iter().find(|row| row.name == name).unwrap();
    assert_ne!(row("a").cpu_used, "unavailable");
    assert_eq!(row("b").cpu_used, "unavailable");
    assert_eq!(cards[0].used_percent, None, "no total without every node");
    assert!(
        usage_note
            .as_deref()
            .is_some_and(|note| note.contains("1 of 2")),
        "{usage_note:?}"
    );
}
