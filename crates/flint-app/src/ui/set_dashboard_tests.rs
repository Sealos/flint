//! The set dashboard: worst-first order, honest totals, and links bound to the member's feed.

use std::sync::Arc;

use flint_core::cluster::SafeErrorText;
use flint_core::dashboard::{ProblemCategory, ProblemCounts};
use flint_core::metrics::{Cpu, Memory, MetricsError, MetricsList, NodeMetrics, Usage};
use flint_core::metrics_trend::TrendStore;
use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
use flint_core::telemetry::{Availability, ClusterTelemetry, MetricsCheck};
use flint_core::thresholds::{ThresholdLevel, Thresholds};
use flint_core::{KindId, KindSnapshot, SyncState};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowOptions};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::super::super::list::{CountedObjects, ObjectFilter};
use super::super::super::registry;
use super::super::super::support_tests::{TestWorkspace, WAIT, objects, open_workspace};
use super::super::feed::{FeedId, ProblemList, ProblemLists};
use super::super::{Missing, NO_VALUE, ProblemTile, category_label};
use super::{
    CardState, MemberRead, SetCard, SetDashboardModel, SetDashboardView, TestFeeds, TotalTile,
    assemble, build, card, kind_entry, total_kind,
};

fn tiles(count: impl Fn(ProblemCategory) -> Option<u32>) -> Vec<ProblemTile> {
    ProblemCategory::ALL
        .into_iter()
        .map(|category| ProblemTile {
            category,
            label: category_label(category),
            count: count(category),
            missing: Missing::Loading,
            level: ThresholdLevel::Healthy,
        })
        .collect()
}

fn card_with(cluster: &str, state: CardState, failing: Option<u32>, feed: &str) -> SetCard {
    let counting = state.counts();
    let count = move |category| {
        if !counting {
            None
        } else if category == ProblemCategory::FailingPods {
            failing
        } else {
            Some(0)
        }
    };
    SetCard {
        definition: 0,
        fingerprint: 0,
        cluster: cluster.to_owned(),
        shown: cluster.to_owned(),
        tag: None,
        tiles: tiles(count),
        counts: ProblemCounts::from_fn(count),
        thresholds: Default::default(),
        level: ThresholdLevel::Healthy,
        cpu: None,
        memory: None,
        metrics_notice: None,
        held: Default::default(),
        version: None,
        short_kinds: vec!["deployments"],
        feed: counting.then(|| FeedId::for_test(feed)),
        problems: counting.then(|| Arc::from([])),
        suppressed: 0,
        badge: counting.then(Default::default),
        complete: counting,
        carried: false,
        server: format!("https://{cluster}"),
        state,
    }
}

fn order(model: &SetDashboardModel) -> Vec<&str> {
    model.cards.iter().map(|c| c.cluster.as_str()).collect()
}

fn total(model: &SetDashboardModel, category: ProblemCategory) -> &TotalTile {
    model
        .totals
        .iter()
        .find(|t| t.category == category)
        .expect("every category has a total")
}

#[test]
fn cards_run_worst_first_and_missing_data_is_never_healthiest() {
    let model = assemble(vec![
        card_with("healthy", CardState::Live, Some(0), "a"),
        card_with("paused", CardState::Blocked("Paused".into()), None, "b"),
        card_with("broken", CardState::Live, Some(4), "c"),
    ]);
    assert_eq!(order(&model), ["broken", "paused", "healthy"]);
}

// covers UP-85: worst severity first, then most problems, whatever the counts add up to.
#[test]
fn cards_rank_by_worst_severity_before_the_count() {
    let listing = |cluster: &str, kinds: &[ProblemKind]| {
        let mut card = card_with(cluster, CardState::Live, Some(kinds.len() as u32), cluster);
        let problems: Vec<Problem> = kinds
            .iter()
            .map(|&kind| Problem {
                id: ProblemId {
                    cluster: cluster.into(),
                    kind,
                    subject: ProblemSubject::Pod {
                        namespace: "demo".into(),
                        name: "web".into(),
                        uid: None,
                    },
                },
                owner: None,
                owner_known: true,
                configured_hold_down: None,
                affected: 0,
                reason: None,
                since: None,
                detail: None,
            })
            .collect();
        card.problems = Some(Arc::from(problems));
        card.recount_badge();
        card
    };
    use ProblemKind::{CrashLoop, OomKilled};
    let model = assemble(vec![
        listing("a-warnings", &[OomKilled, OomKilled, OomKilled]),
        listing("b-one-warning", &[OomKilled]),
        listing("c-critical", &[CrashLoop]),
    ]);
    assert_eq!(order(&model), ["c-critical", "a-warnings", "b-one-warning"]);
}

fn card_problem(kind: ProblemKind, subject: ProblemSubject) -> Problem {
    Problem {
        id: ProblemId {
            cluster: "c".into(),
            kind,
            subject,
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

#[test]
fn problem_counts_use_the_worst_severity_in_their_own_category() {
    use super::super::cluster_card::WORRY_CRITICAL;
    use ProblemCategory::{FailedJobs, FailingPods, PendingClaims, WarningEvents};
    use ThresholdLevel::{Healthy, Unknown, Warning};

    let theme = gpui_kit::component::Theme::default();
    let pod = |name: &str| ProblemSubject::Pod {
        namespace: "demo".into(),
        name: name.into(),
        uid: None,
    };
    let mut card = card_with("c", CardState::Live, Some(2), "c");
    card.problems = Some(Arc::from([
        card_problem(ProblemKind::OomKilled, pod("worker")),
        card_problem(ProblemKind::CrashLoop, pod("web")),
        card_problem(
            ProblemKind::JobFailed,
            ProblemSubject::Job {
                namespace: "demo".into(),
                name: "backup".into(),
                uid: None,
            },
        ),
    ]));
    card.recount_badge();
    assert_eq!(card.worry(), WORRY_CRITICAL);

    let color = |category, level| {
        let tile = ProblemTile {
            category,
            label: category_label(category),
            count: Some(1),
            missing: Missing::Loading,
            level,
        };
        card.problem_color(&tile, &theme)
    };
    assert_eq!(color(FailingPods, Warning), theme.danger);
    for category in [FailedJobs, WarningEvents, PendingClaims] {
        assert_eq!(color(category, Warning), theme.warning);
    }
    assert_eq!(color(FailingPods, Healthy), theme.foreground);
    assert_eq!(color(FailingPods, Unknown), theme.muted_foreground);
}

// covers #1167: a card with a critical problem is drawn as Home's saved-set card draws one.
#[test]
fn a_card_with_a_critical_problem_is_drawn_critical_as_a_saved_set_card_is() {
    use super::super::cluster_card::{CardTone, WORRY_CRITICAL, WORRY_WARNING};
    let mut critical = card_with("c", CardState::Live, Some(1), "c");
    critical.problems = Some(Arc::from([card_problem(
        ProblemKind::CrashLoop,
        ProblemSubject::Pod {
            namespace: "demo".into(),
            name: "web".into(),
            uid: None,
        },
    )]));
    critical.recount_badge();
    let healthy = card_with("h", CardState::Live, Some(0), "h");
    let mut hot = card_with("m", CardState::Live, Some(0), "m");
    hot.level = ThresholdLevel::Warning;
    assert_eq!(critical.tone(), CardTone::Critical);
    assert_eq!(healthy.tone(), CardTone::Plain);
    assert_eq!(hot.tone(), CardTone::Warning);
    // The saved-set card's tone, from its members' worst worry alone.
    assert_eq!(
        CardTone::of(WORRY_CRITICAL, ThresholdLevel::Healthy),
        critical.tone()
    );
    assert_eq!(
        CardTone::of(WORRY_WARNING, ThresholdLevel::Healthy),
        CardTone::Warning
    );
    let state = assemble(vec![critical, healthy]).view_state();
    let tones: Vec<_> = state
        .cards
        .iter()
        .map(|c| (c.cluster.as_str(), c.tone))
        .collect();
    assert_eq!(tones, [("c", "critical"), ("h", "plain")]);
}

#[test]
fn equal_cards_keep_a_stable_order_by_name() {
    let model = assemble(vec![
        card_with("b", CardState::Live, Some(1), "b"),
        card_with("a", CardState::Live, Some(1), "a"),
    ]);
    assert_eq!(order(&model), ["a", "b"]);
}

#[test]
fn a_total_lacking_a_member_says_it_is_partial() {
    for state in [
        CardState::Blocked("Paused".into()),
        CardState::Blocked("Changed, left out of this set.".into()),
        CardState::Unavailable("This cluster cannot be checked.".into()),
        CardState::Waiting,
    ] {
        let model = assemble(vec![
            card_with("a", CardState::Live, Some(2), "a"),
            card_with("b", state, None, "b"),
        ]);
        let failing = total(&model, ProblemCategory::FailingPods);
        assert_eq!(failing.value(2), "2+");
        assert!(failing.description(2).contains("1 of 2 clusters"));
        assert!(model.partial.as_deref().unwrap().contains('b'));
    }
}

#[test]
fn a_full_total_is_exact_and_one_with_no_member_shows_no_number() {
    let full = assemble(vec![
        card_with("a", CardState::Live, Some(2), "a"),
        card_with("b", CardState::Live, Some(3), "b"),
    ]);
    assert_eq!(total(&full, ProblemCategory::FailingPods).value(2), "5");
    assert_eq!(full.partial, None);
    let none = assemble(vec![
        card_with("a", CardState::Blocked("Paused".into()), None, "a"),
        card_with("b", CardState::Waiting, None, "b"),
    ]);
    let failing = total(&none, ProblemCategory::FailingPods);
    assert_eq!(failing.value(2), NO_VALUE);
    assert!(!failing.opens);
}

#[test]
fn a_total_of_several_short_kinds_opens_no_single_list() {
    let short = |cluster: &str, kind: &'static str| {
        let count = |category| Some(u32::from(category == ProblemCategory::ShortWorkloads));
        SetCard {
            definition: 0,
            short_kinds: vec![kind],
            tiles: tiles(count),
            counts: ProblemCounts::from_fn(count),
            ..card_with(cluster, CardState::Live, Some(0), cluster)
        }
    };
    let mixed = assemble(vec![short("a", "deployments"), short("b", "daemonsets")]);
    assert!(!total(&mixed, ProblemCategory::ShortWorkloads).opens);
    let same = assemble(vec![short("a", "deployments"), short("b", "deployments")]);
    assert!(total(&same, ProblemCategory::ShortWorkloads).opens);
}

#[test]
fn a_blocked_member_shows_no_values_even_with_a_feed_on_the_board() {
    let member = MemberRead {
        definition: 0,
        fingerprint: 0,
        cluster: "a".into(),
        shown: "a".into(),
        tag: None,
        blocked: Some(CardState::Blocked("a now points at another server".into())),
        telemetry: None,
        server: "https://a".into(),
        thresholds: Thresholds::default(),
    };
    let card = card_with_read(member);
    assert!(matches!(card.state, CardState::Blocked(_)));
    assert_eq!(card.description(), "a: a now points at another server");
    assert!(card.tiles.iter().all(|tile| tile.count.is_none()));
    assert_eq!(card.feed, None);
    assert_eq!(card.level, ThresholdLevel::Unknown);
}

#[test]
fn paused_cards_are_muted_and_sign_in_and_timeout_warn() {
    let theme = gpui_kit::component::Theme::default();
    for (state, color) in [
        (
            CardState::blocked("paused".into(), true),
            theme.muted_foreground,
        ),
        (CardState::blocked("sign in".into(), false), theme.warning),
        (
            CardState::Unavailable(crate::ui::dashboard::START_FAILED.into()),
            theme.warning,
        ),
    ] {
        let mut member = member_with_metrics("prod", MetricsCheck::Waiting, None);
        member.blocked = Some(state.clone());
        let card = card_with_read(member);
        assert_eq!(card.note(), state.note());
        assert_eq!(card.note_color(&theme), color);
        assert!(!card.checked_in_full());
        assert!(card.badge.is_none() && card.problems.is_none());
        assert!(card.tiles.iter().all(|tile| tile.count.is_none()));
    }
}

// In either watch mode a member's feed runs, so one not yet read is waiting for it (#715).
#[test]
fn a_member_without_a_feed_is_waiting_for_it() {
    let member = MemberRead {
        definition: 0,
        fingerprint: 0,
        cluster: "a".into(),
        shown: "a".into(),
        tag: None,
        blocked: None,
        telemetry: None,
        server: "https://a".into(),
        thresholds: Thresholds::default(),
    };
    let card = card_with_read(member);
    assert_eq!(card.state, CardState::Waiting);
    assert_eq!(card.description(), "a: Checking this cluster…");
    assert_eq!(card.note().as_deref(), Some("Checking this cluster…"));
}

// #1261: values carried from an earlier feed are shown, but cover no problem across clusters and
// make no card complete until the feed serving it now reads.
#[test]
fn a_card_from_carried_values_covers_nothing() {
    use flint_core::telemetry::{KindCheck, WatchedKind};
    let read = |carried: bool| {
        let mut member = member_with_metrics("a", MetricsCheck::default(), None);
        let telemetry = member.telemetry.as_mut().unwrap();
        telemetry.carried = carried;
        let snapshot = Arc::make_mut(&mut telemetry.snapshot);
        for (kind, check) in snapshot.kinds.iter_mut() {
            if *kind == WatchedKind::Pods {
                *check = KindCheck::Current;
            }
        }
        card_with_read(member)
    };
    let current = read(false);
    assert!(current.problems.is_some());
    let carried = read(true);
    assert!(carried.problems.is_none());
    assert!(!carried.complete);
    assert!(carried.state.counts(), "its values are still shown");
}

fn card_with_read(member: MemberRead) -> SetCard {
    card(member, Timestamp::now())
}

fn member_with_metrics(
    cluster: &str,
    check: MetricsCheck,
    sample: Option<(Timestamp, u64, u64)>,
) -> MemberRead {
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = cluster.into();
    snapshot.metrics = check;
    let mut trends = TrendStore::new();
    if let Some((at, cpu_millis, memory_mib)) = sample {
        trends.record(
            cluster,
            at,
            &Ok(MetricsList {
                items: vec![NodeMetrics {
                    name: "node".into(),
                    timestamp: None,
                    window: None,
                    usage: Usage {
                        cpu: Cpu::from_nanos(cpu_millis * 1_000_000),
                        memory: Memory::from_bytes(memory_mib * 1024 * 1024),
                    },
                }],
                skipped: 0,
            }),
        );
    }
    MemberRead {
        definition: 0,
        fingerprint: 0,
        cluster: cluster.into(),
        shown: cluster.into(),
        tag: None,
        blocked: None,
        telemetry: Some(telemetry.with_trends_for_tests(trends)),
        server: format!("https://{cluster}"),
        thresholds: Thresholds::default(),
    }
}

/// `member` with its node list read, so its thresholds are judged against allocatable.
fn nodes_listed(mut member: MemberRead) -> MemberRead {
    use flint_core::telemetry::{KindCheck, WatchedKind};
    let telemetry = member.telemetry.as_mut().unwrap();
    for (kind, check) in Arc::make_mut(&mut telemetry.snapshot).kinds.iter_mut() {
        if *kind == WatchedKind::Nodes {
            *check = KindCheck::Current;
        }
    }
    member
}

#[test]
fn a_card_says_its_thresholds_wait_while_the_node_list_loads() {
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let model = build(
        vec![member_with_metrics(
            "member",
            MetricsCheck::Current { nodes: 1 },
            Some((now, 250, 64)),
        )],
        now,
    );
    assert_eq!(
        model.card("member").unwrap().note().as_deref(),
        Some("Thresholds for CPU and memory wait for the node list.")
    );
}

#[test]
fn cards_show_each_members_own_metrics() {
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let current = MetricsCheck::Current { nodes: 1 };
    let model = build(
        vec![
            nodes_listed(member_with_metrics(
                "active",
                current.clone(),
                Some((now, 250, 64)),
            )),
            nodes_listed(member_with_metrics(
                "member",
                current,
                Some((now, 750, 128)),
            )),
        ],
        now,
    );
    for (cluster, cpu, memory) in [("active", "250m", "64 MiB"), ("member", "750m", "128 MiB")] {
        let card = model.card(cluster).unwrap();
        assert_eq!(card.cpu.as_ref().unwrap().value.as_deref(), Some(cpu));
        assert_eq!(card.memory.as_ref().unwrap().value.as_deref(), Some(memory));
        assert_eq!(
            card.note().as_deref(),
            Some("Thresholds need a nonzero allocatable amount for CPU and memory.")
        );
    }
}

#[test]
fn a_card_keeps_its_sample_while_a_new_feed_waits_for_its_first_poll() {
    // The member's feed was replaced: the new one has read the kinds, not yet the metrics, and
    // the cluster's history still holds the sample the earlier feed took.
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let model = build(
        vec![member_with_metrics(
            "member",
            MetricsCheck::Waiting,
            Some((now, 250, 64)),
        )],
        now,
    );
    let card = model.card("member").unwrap();
    assert_eq!(card.state, CardState::Live);
    assert_eq!(card.cpu.as_ref().unwrap().value.as_deref(), Some("250m"));
    assert_eq!(
        card.memory.as_ref().unwrap().value.as_deref(),
        Some("64 MiB")
    );
    assert_ne!(card.note().as_deref(), Some(super::super::METRICS_WAITING));
}

#[test]
fn a_live_card_mutes_missing_metrics_unless_another_note_warns() {
    let theme = gpui_kit::component::Theme::default();
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    for (check, note) in [
        (MetricsCheck::Waiting, super::super::METRICS_WAITING),
        (
            MetricsCheck::Unavailable(MetricsError::NotInstalled),
            "No metrics-server installed.",
        ),
    ] {
        let mut card = card(member_with_metrics("member", check, None), now);
        assert_eq!(card.state, CardState::Live);
        assert_eq!(card.note().as_deref(), Some(note));
        assert_eq!(card.note_color(&theme), theme.muted_foreground);

        card.state = CardState::Partial("Could not check pods.".into());
        assert_eq!(card.note(), Some(format!("Could not check pods. {note}")));
        assert_eq!(card.note_color(&theme), theme.warning);

        card.state = CardState::Live;
        card.counts = ProblemCounts::from_fn(|category| {
            (category == ProblemCategory::WarningEvents).then_some(100)
        });
        assert_eq!(
            card.note(),
            Some(format!("High warning-event rate. {note}"))
        );
        assert_eq!(card.note_color(&theme), theme.warning);
    }
}

#[test]
fn cards_explain_when_cpu_and_memory_are_unavailable() {
    let theme = gpui_kit::component::Theme::default();
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let old = Timestamp::from_second(now.as_second() - 120).unwrap();
    for (check, sample, reason, color) in [
        (
            MetricsCheck::Waiting,
            None,
            "Waiting for the first metrics sample",
            theme.muted_foreground,
        ),
        (
            MetricsCheck::Unavailable(MetricsError::NotInstalled),
            None,
            "No metrics-server installed",
            theme.muted_foreground,
        ),
        (
            MetricsCheck::Unavailable(MetricsError::Forbidden(SafeErrorText::reduced("denied"))),
            Some((now, 250, 64)),
            "no permission to read metrics",
            theme.warning,
        ),
        (
            MetricsCheck::Unavailable(MetricsError::Failed(SafeErrorText::reduced("timed out"))),
            Some((now, 250, 64)),
            "cannot be checked",
            theme.warning,
        ),
        (
            MetricsCheck::Current { nodes: 0 },
            Some((now, 250, 64)),
            "No node metrics were returned",
            theme.warning,
        ),
        (
            MetricsCheck::Current { nodes: 1 },
            None,
            "Waiting for fresh metrics from all nodes",
            theme.warning,
        ),
        (
            MetricsCheck::Current { nodes: 1 },
            Some((old, 250, 64)),
            "Waiting for fresh metrics from all nodes",
            theme.warning,
        ),
    ] {
        let card = card(member_with_metrics("member", check, sample), now);
        assert_eq!(card.state, CardState::Live);
        assert_eq!(card.note_color(&theme), color, "{reason}");
        assert!(
            [card.cpu.as_ref(), card.memory.as_ref()]
                .into_iter()
                .flatten()
                .all(|metric| {
                    metric.value.is_none() && metric.level == ThresholdLevel::Unknown
                })
        );
        assert!(
            card.description().contains(reason),
            "{}",
            card.description()
        );
    }
}

#[test]
fn every_problem_list_kind_has_an_entry() {
    for kind in [
        "pods",
        "nodes",
        "events",
        "persistentvolumeclaims",
        "jobs",
        "deployments",
        "statefulsets",
        "daemonsets",
        "horizontalpodautoscalers",
        "scaledobjects",
        "nodepools.karpenter.sh",
        "nodeclaims.karpenter.sh",
    ] {
        assert!(kind_entry(kind).is_some(), "{kind}");
    }
    // Every autoscaler's list, as its count opens it.
    for scaler in flint_core::Scaler::ALL {
        let kind = scaler.qualified_plural();
        let (id, _) = kind_entry(kind).expect("an entry");
        assert_eq!(id, KindId::new(scaler.group(), scaler.resource()));
        assert_eq!(kind, id.as_str());
    }
    assert!(kind_entry("configmaps").is_none());
    // Another add-on serves a `nodepools` too: Karpenter's is named only with its group.
    assert!(kind_entry("nodepools").is_none());
}

#[test]
fn a_short_kind_row_names_the_kind_and_what_is_short() {
    assert_eq!(
        super::super::cluster_card::short_kind_label("Deployments"),
        "Deployments short of replicas"
    );
}

#[test]
fn home_card_note_tooltip_wraps_at_a_capped_width() {
    use gpui_kit::{Styled as _, WhiteSpace, px};

    let mut tooltip = super::super::cluster_card::home_note_tooltip("A long note ".repeat(20));
    let style = tooltip.style();
    assert_eq!(style.max_size.width, Some(px(280.).into()));
    assert_eq!(style.text.white_space, Some(WhiteSpace::Normal));
}

#[test]
fn sparkline_color_uses_primary_when_healthy_and_level_color_otherwise() {
    use super::super::cluster_card::{level_color, sparkline_color};

    let theme = gpui_kit::component::Theme::default();
    assert_eq!(
        sparkline_color(ThresholdLevel::Healthy, &theme),
        theme.primary
    );
    assert_eq!(
        sparkline_color(ThresholdLevel::Warning, &theme),
        level_color(ThresholdLevel::Warning, &theme)
    );
    assert_eq!(
        sparkline_color(ThresholdLevel::Warning, &theme),
        theme.warning
    );
    assert_eq!(
        sparkline_color(ThresholdLevel::Unknown, &theme),
        level_color(ThresholdLevel::Unknown, &theme)
    );
}

#[test]
fn card_metrics_use_allocatable_even_while_collecting() {
    use super::super::cluster_card::CARD_HISTORY_RANGE;
    use flint_core::metrics_trend::STEPS_PER_HOUR;
    use flint_core::telemetry::{Allocatable, ClusterCapacity, NodeCapacity};

    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let mut member = member_with_metrics(
        "a",
        MetricsCheck::Current { nodes: 1 },
        Some((now, 900, 64)),
    );
    let telemetry = member.telemetry.as_mut().unwrap();
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.capacity = Some(ClusterCapacity {
        nodes: Arc::from([NodeCapacity {
            name: "node".into(),
            allocatable: Allocatable {
                cpu: Some(Cpu::from_nanos(1_000_000_000)),
                memory: Some(Memory::from_bytes(1024 * 1024 * 1024)),
                pods: Some(110),
            },
            requests: Default::default(),
            limits: Default::default(),
            pods: Some(0),
        }]),
    });
    let card = card(member, now);
    let cpu = card.cpu.unwrap();
    let memory = card.memory.unwrap();

    // The full window is available to the dashboard, but one reading is not a chart.
    assert!(cpu.shape.values().len() > STEPS_PER_HOUR);
    let cpu_shape = cpu.history(CARD_HISTORY_RANGE);
    assert_eq!(cpu_shape.values().len(), STEPS_PER_HOUR);
    assert!(cpu_shape.plot(1).threshold.is_some());
    assert_eq!(cpu.level, ThresholdLevel::Warning);
    assert_eq!(cpu.used_percent, Some(90));
    assert!(cpu.card_history().is_none());

    let mem_shape = memory.history(CARD_HISTORY_RANGE);
    assert_eq!(mem_shape.values().len(), STEPS_PER_HOUR);
    assert!(mem_shape.plot(1).threshold.is_none());
    assert_eq!(memory.level, ThresholdLevel::Healthy);
    assert_eq!(memory.used_percent, Some(6));
    assert!(memory.card_history().is_none());
}

fn card_series(now: Timestamp, values: Vec<Option<u64>>) -> Arc<super::super::SparklineShape> {
    Arc::new(super::super::SparklineShape::new(
        values,
        Vec::new(),
        now,
        flint_core::metrics::POLL_INTERVAL,
        super::super::format_cpu,
    ))
}

#[test]
fn card_history_counts_readings_and_preserves_gaps_inside_the_collected_span() {
    use flint_core::metrics_trend::STEPS_PER_HOUR;
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let mut cpu = card(
        member_with_metrics(
            "a",
            MetricsCheck::Current { nodes: 1 },
            Some((now, 250, 64)),
        ),
        now,
    )
    .cpu
    .unwrap();
    let mut values = vec![None; STEPS_PER_HOUR + 1];
    values[0] = Some(1); // Outside the card window.
    values[STEPS_PER_HOUR - 3] = Some(2);
    values[STEPS_PER_HOUR - 1] = Some(3);
    cpu.shape = card_series(now, values.clone());
    assert!(cpu.card_history().is_none());
    values[STEPS_PER_HOUR - 2] = Some(4);
    cpu.shape = card_series(now, values);
    assert_eq!(
        cpu.card_history().unwrap().values(),
        &[Some(2), Some(4), Some(3), None]
    );

    cpu.shape = card_series(now, vec![Some(1); STEPS_PER_HOUR * 2]);
    assert_eq!(cpu.card_history().unwrap().values().len(), STEPS_PER_HOUR);
    cpu.kept_steps = STEPS_PER_HOUR / 2;
    assert_eq!(cpu.card_history().unwrap().values().len(), cpu.kept_steps);
}

// View tests.

#[gpui_kit::test]
fn versions_follow_the_members_with_readable_feeds(cx: &mut TestAppContext) {
    use flint_core::telemetry::VersionCheck;

    let member = |name, version: &str| {
        let mut read = member_with_metrics(name, MetricsCheck::default(), None);
        Arc::make_mut(&mut read.telemetry.as_mut().unwrap().snapshot).version =
            VersionCheck::Known(version.into());
        read
    };
    let mut waiting = member_with_metrics("east", MetricsCheck::default(), None);
    waiting.telemetry = None;
    let model = build(
        vec![
            member("west", "v1.35.1"),
            member("north", "v1.37.0"),
            waiting,
        ],
        Timestamp::now(),
    );
    cx.update(gpui_kit::init);
    let (window, view) = cx
        .update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| {
                    let mut view = SetDashboardView::new(cx);
                    view.set_model(model, cx);
                    view
                })
            })
        })
        .unwrap();
    let check = |cx: &mut TestAppContext, expected: &str| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.try_find("kubernetes-versions").unwrap().label(),
                Some(expected)
            );
        })
        .unwrap();
    };
    check(
        cx,
        "Kubernetes 1.37 (1), 1.35 (1) · Behind 1.37: west · 1 not read yet",
    );
    view.update(cx, |view, cx| {
        view.take_down(vec![("north".into(), CardState::Waiting)], cx);
    });
    check(cx, "Kubernetes 1.35 (1) · 2 not read yet");
}

#[gpui_kit::test]
async fn draws_metrics_and_an_unavailable_reason_on_their_own_cards(cx: &mut TestAppContext) {
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let mut model = build(
        vec![
            member_with_metrics(
                "a",
                MetricsCheck::Current { nodes: 1 },
                Some((now, 250, 64)),
            ),
            member_with_metrics(
                "b",
                MetricsCheck::Unavailable(MetricsError::NotInstalled),
                None,
            ),
        ],
        now,
    );
    let shown = "organisation/division/team/long-common-prefix/production-west";
    model
        .cards
        .iter_mut()
        .find(|c| c.cluster == "a")
        .unwrap()
        .shown = shown.into();
    let cpu = model
        .cards
        .iter_mut()
        .find_map(|card| card.cpu.as_mut())
        .unwrap();
    let mut values = vec![None; 10];
    values.extend([Some(100_000_000); 16]);
    values[12] = None;
    values[25] = Some(250_000_000);
    cpu.shape = card_series(now, values);
    cpu.used_percent = Some(25);
    cx.update(gpui_kit::init);
    let (window, _) = cx
        .update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| {
                    let mut view = SetDashboardView::new(cx);
                    view.set_model(model, cx);
                    view
                })
            })
        })
        .unwrap();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let header = window.find("set-card-open-a");
        assert_eq!(header.label(), Some(format!("Open {shown}").as_str()));
        assert_eq!(header.description(), None);
        let prefix = format!("{shown}, ");
        assert!(window.find("set-card-a-failing_pods").label().unwrap().starts_with(&prefix));
        assert!(!window.find("set-total-failing_pods").label().unwrap().starts_with(&prefix));
        for (id, label) in [
            ("set-card-cpu-a", "CPU: 250m · 25%, last 4 min"),
            ("set-card-memory-a", "Memory: 64 MiB, Collecting"),
            ("set-card-note-b", "No metrics-server installed."),
        ] {
            assert_eq!(window.try_find(id).unwrap().label(), Some(label));
        }
        let memory = window.within("set-card-memory-a");
        assert_eq!(memory.find("history-window").label(), Some("Collecting"));
        assert!(memory.try_find("sparkline").is_none());
        let cpu = window.within("set-card-cpu-a");
        assert_eq!(cpu.find("history-window").label(), Some("last 4 min"));
        assert_eq!(
            cpu.find("sparkline").label(),
            Some(format!("{shown}, CPU history, last 4 min. Left and Right step through the chart; Home and End jump to the ends.").as_str())
        );
        for _ in 0..40 {
            if window.within("set-card-cpu-a").find("sparkline").focused() == Some(true) {
                break;
            }
            window.focus_next(cx);
            window.render_frame(cx);
        }
        window.press("left", cx);
        assert!(window.within("set-card-cpu-a").find("sparkline-readout").label().unwrap().ends_with("  250m"));
    })
    .unwrap();
}

#[test]
fn count_link_labels_include_the_count_or_unchecked_state() {
    use super::super::cluster_card::count_link_label;

    assert_eq!(
        count_link_label(Some("east"), "Crash-looping pods", "3", true),
        "east, Crash-looping pods: 3. Open the list"
    );
    assert_eq!(
        count_link_label(Some("west"), "Crash-looping pods", NO_VALUE, false),
        "west, Crash-looping pods: not checked yet"
    );

    assert_eq!(
        count_link_label(None, "Crash-looping pods", "3", true),
        "Crash-looping pods: 3. Open the list"
    );
    assert_eq!(
        count_link_label(None, "Crash-looping pods", "0", false),
        "Crash-looping pods: 0"
    );
    assert_eq!(
        count_link_label(None, "Crash-looping pods", NO_VALUE, true),
        "Crash-looping pods: not checked yet. Open the list"
    );
    assert_eq!(
        count_link_label(None, "Crash-looping pods", NO_VALUE, false),
        "Crash-looping pods: not checked yet"
    );
    assert_eq!(
        count_link_label(None, "Deployments short of replicas", "", true),
        "Deployments short of replicas. Open the list"
    );
    assert_eq!(
        count_link_label(None, "Deployments short of replicas", "", false),
        "Deployments short of replicas"
    );
}

const OPEN: &str = "cluster_sets::OpenClusterSetDashboard";
const OPEN_PROBLEM: &str = "cluster_sets::OpenSetProblem";
const OPEN_MEMBER: &str = "cluster_sets::OpenSetMember";

fn pods_of(cluster: &str, rows: &[(&str, &str, i64)]) -> Arc<KindSnapshot> {
    let mut snapshot = (*objects(KindId::pods(), rows, SyncState::Synced, 1)).clone();
    snapshot.cluster = cluster.into();
    Arc::new(snapshot)
}

fn failing_lists(uid: &str) -> ProblemLists {
    let mut counted = CountedObjects::default();
    counted.insert(Some("default"), "web", Some(uid));
    ProblemLists::from([(
        ProblemCategory::FailingPods,
        vec![ProblemList {
            kind: "pods",
            filter: ObjectFilter {
                found_by: Default::default(),
                label: "failing pods".to_owned(),
                objects: Arc::new(counted),
            },
        }],
    )])
}

/// A set of both test clusters with a pod `web` and a pod `api` in each, its dashboard open on
/// hand-fed values: `kind-beta` has one failing pod.
async fn open_set(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (TestWorkspace, Entity<SetDashboardView>) {
    let t = open_workspace(cx, dir).await;
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", Value::Null)
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    let (window, workspace) = (t.window, t.workspace.clone());
    cx.update_window(window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let rows = [("default", "web", 1), ("default", "api", 2)];
            let snapshots = ["kind-alpha", "kind-beta"].map(|cluster| pods_of(cluster, &rows));
            ws.feed_set_rows_for_test(snapshots.into(), window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.set_dashboard())
        .expect("the dashboard is open");
    let (alpha, beta) = (FeedId::for_test("alpha"), FeedId::for_test("beta"));
    view.update(cx, |view, cx| {
        view.test_feeds = Some(TestFeeds {
            feeds: [
                ("kind-alpha".to_owned(), alpha.clone()),
                ("kind-beta".to_owned(), beta.clone()),
            ]
            .into(),
            lists: [
                ("kind-alpha".to_owned(), failing_lists("no-such-uid")),
                ("kind-beta".to_owned(), failing_lists("uid-web")),
            ]
            .into(),
            ..TestFeeds::default()
        });
        let mut quiet = card_with("kind-alpha", CardState::Live, Some(0), "alpha");
        quiet.feed = Some(alpha);
        let mut failing = card_with("kind-beta", CardState::Live, Some(1), "beta");
        failing.feed = Some(beta);
        view.set_model(assemble(vec![quiet, failing]), cx);
    });
    cx.run_until_parked();
    (t, view)
}

fn shown_label(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        let list = ws.set_list_for_test()?;
        list.read(cx).objects_label().map(str::to_owned)
    })
}

fn dashboard_open(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace
        .read_with(cx, |ws, _| ws.set_dashboard().is_some())
}

fn matched(cx: &mut TestAppContext, t: &TestWorkspace) -> usize {
    t.workspace.read_with(cx, |ws, cx| {
        ws.set_list_for_test()
            .map_or(0, |list| list.read(cx).view.matched())
    })
}

#[gpui_kit::test]
async fn a_count_opens_the_combined_list_of_exactly_what_it_counted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    t.dispatch(
        cx,
        OPEN_PROBLEM,
        json!({ "category": "failing_pods", "cluster": "kind-beta" }),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t));
    assert!(shown_label(cx, &t).unwrap().contains("kind-beta"));
    assert_eq!(matched(cx, &t), 1);
}

// #1428: a held count opens exactly the held objects, and ranks and warns about nothing.
#[gpui_kit::test]
async fn a_held_count_opens_the_objects_it_counted(cx: &mut TestAppContext) {
    use super::super::held::{HELD_KINDS, tests::held};
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    let quiet = view.read_with(cx, |view, _| view.model.card("kind-alpha").unwrap().clone());
    let mut holding = quiet.clone();
    holding.held = Arc::new(held([Some(2), None, Some(0)]));
    assert_eq!(holding.worry(), quiet.worry());
    assert_eq!(holding.tone(), quiet.tone());
    view.update(cx, |view, cx| {
        let beta = view.model.card("kind-beta").unwrap().clone();
        view.set_model(assemble(vec![holding, beta]), cx);
    });
    cx.run_until_parked();
    let id = format!("set-card-kind-alpha-held-{}", HELD_KINDS[0]);
    let label = cx
        .update_window(t.window, |_, window, _| {
            window.find(id).label().map(str::to_owned)
        })
        .unwrap();
    assert_eq!(
        label.as_deref(),
        Some("kind-alpha, Paused or held ScaledObjects: 2. Open the list")
    );
    assert_eq!(
        t.label(cx, "set-card-held-unchecked-kind-alpha").as_deref(),
        Some("Holds could not be checked: HPAs.")
    );
    assert!(t.find(cx, "set-card-held-unchecked-kind-beta").is_none());

    t.dispatch(
        cx,
        OPEN_PROBLEM,
        json!({"category": "held", "cluster": "kind-alpha", "kind": HELD_KINDS[0]}),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t));
    assert_eq!(
        shown_label(cx, &t).as_deref(),
        Some("paused or held ScaledObjects on kind-alpha")
    );
}

// covers UP-136: a member's KEDA count opens ScaledObjects filtered to what it counted.
#[gpui_kit::test]
async fn a_keda_count_opens_the_filtered_scaled_objects(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let mut counted = CountedObjects::default();
        counted.insert(Some("default"), "web", Some("uid-web"));
        let lists = ProblemLists::from([(
            ProblemCategory::Keda,
            vec![ProblemList {
                kind: "scaledobjects.keda.sh",
                filter: ObjectFilter {
                    found_by: Default::default(),
                    label: "ScaledObjects that cannot scale or sit at their maximum".to_owned(),
                    objects: Arc::new(counted),
                },
            }],
        )]);
        let test = view.test_feeds.as_mut().unwrap();
        test.lists.insert("kind-beta".to_owned(), lists);
    });
    t.dispatch(
        cx,
        OPEN_PROBLEM,
        json!({ "category": "keda", "cluster": "kind-beta" }),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t), "the KEDA link opened nothing");
    let label = shown_label(cx, &t).expect("a filtered list");
    assert!(label.contains("ScaledObjects"), "{label}");
    assert!(label.contains("kind-beta"), "{label}");
}

// covers UP-137: a member's Karpenter count opens NodePools, by group, filtered to what it
// counted.
#[gpui_kit::test]
async fn a_karpenter_count_opens_the_filtered_node_pools(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let mut counted = CountedObjects::default();
        counted.insert(None, "gpu", Some("uid-gpu"));
        let lists = ProblemLists::from([(
            ProblemCategory::Karpenter,
            vec![ProblemList {
                kind: "nodepools.karpenter.sh",
                filter: ObjectFilter {
                    label: "NodePools that cannot launch nodes or sit at a limit".to_owned(),
                    objects: Arc::new(counted),
                    found_by: Default::default(),
                },
            }],
        )]);
        let test = view.test_feeds.as_mut().unwrap();
        test.lists.insert("kind-beta".to_owned(), lists);
    });
    t.dispatch(
        cx,
        OPEN_PROBLEM,
        json!({ "category": "karpenter", "cluster": "kind-beta" }),
    )
    .unwrap();
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t), "the Karpenter link opened nothing");
    let label = shown_label(cx, &t).expect("a filtered list");
    assert!(label.contains("NodePools"), "{label}");
    assert!(label.contains("kind-beta"), "{label}");
}

#[gpui_kit::test]
async fn a_card_link_opens_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
    })
    .unwrap();
    t.press(cx, "down");
    t.press(cx, "enter");
    assert!(
        !dashboard_open(cx, &t),
        "Down then Enter opened a card link"
    );
}

#[gpui_kit::test]
async fn a_card_opens_the_list_of_its_member(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    t.dispatch(cx, OPEN_MEMBER, json!({ "cluster": "kind-beta" }))
        .unwrap();
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t));
    assert_eq!(matched(cx, &t), 2);
}

#[gpui_kit::test]
async fn a_card_of_a_replaced_feed_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let test = view.test_feeds.as_mut().unwrap();
        test.feeds
            .insert("kind-beta".to_owned(), FeedId::for_test("beta"));
    });
    for (action, args) in [
        (
            OPEN_PROBLEM,
            json!({ "category": "failing_pods", "cluster": "kind-beta" }),
        ),
        (OPEN_MEMBER, json!({ "cluster": "kind-beta" })),
        (OPEN_PROBLEM, json!({ "category": "failing_pods" })),
    ] {
        t.dispatch(cx, action, args).unwrap();
        cx.run_until_parked();
        assert!(dashboard_open(cx, &t), "{action} left the dashboard");
        assert_eq!(shown_label(cx, &t), None);
    }
}

#[gpui_kit::test]
async fn a_read_of_a_gone_feed_is_not_shown(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    let before = view.read_with(cx, |view, _| view.model.clone());
    let mut late = before.clone();
    late.cards[0].feed = Some(FeedId::for_test("older"));
    late.cards[0].shown = "from an older feed".to_owned();
    let (workspace, shown) = (t.workspace.clone(), view.clone());
    workspace.update(cx, |ws, cx| ws.finish_set_read(&shown, late, cx));
    assert_eq!(view.read_with(cx, |view, _| view.model.clone()), before);
}

/// `kind-beta`'s card and the failing total, read with no build having finished.
fn beta_and_total(cx: &mut TestAppContext, view: &Entity<SetDashboardView>) -> (bool, String) {
    view.read_with(cx, |view, _| {
        let card = view.model.card("kind-beta").unwrap();
        assert_eq!(card.feed, None);
        assert!(card.tiles.iter().all(|tile| tile.count.is_none()));
        assert!(view.model.partial.as_deref().unwrap().contains("kind-beta"));
        let failing = total(&view.model, ProblemCategory::FailingPods);
        (card.state.counts(), failing.value(2))
    })
}

#[gpui_kit::test]
async fn a_member_that_left_its_server_is_taken_down_during_a_build(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| view.reading = true);
    t.workspace
        .update(cx, |ws, cx| ws.discard_member_for_test("kind-beta", cx));
    assert_eq!(beta_and_total(cx, &view), (false, "0+".to_owned()));
    assert!(view.read_with(cx, |view, _| view.dirty));
}

#[gpui_kit::test]
async fn an_unreachable_feed_is_taken_down_and_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let test = view.test_feeds.as_mut().unwrap();
        test.availability
            .insert("kind-beta".to_owned(), Availability::CannotBeChecked(None));
    });
    // The click comes first: the aged snapshot keeps the feed's id.
    t.dispatch(cx, OPEN_MEMBER, json!({ "cluster": "kind-beta" }))
        .unwrap();
    cx.run_until_parked();
    assert!(dashboard_open(cx, &t));
    t.workspace
        .update(cx, |ws, cx| ws.refresh_set_dashboard_for_test(cx));
    assert_eq!(beta_and_total(cx, &view), (false, "0+".to_owned()));
}

#[gpui_kit::test]
async fn a_feed_replaced_during_a_click_never_supplies_its_objects(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let test = view.test_feeds.as_mut().unwrap();
        *test.replace_after_read.borrow_mut() = Some((
            "kind-beta".to_owned(),
            FeedId::for_test("replacement"),
            failing_lists("no-such-uid"),
        ));
    });
    t.dispatch(
        cx,
        OPEN_PROBLEM,
        json!({ "category": "failing_pods", "cluster": "kind-beta" }),
    )
    .unwrap();
    cx.run_until_parked();
    // One read: the rendered feed's own objects, none of the replacement's.
    assert_eq!(matched(cx, &t), 1);
}

#[gpui_kit::test]
async fn a_link_drawn_before_a_feed_changed_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    let drawn = view.read_with(cx, |view, _| view.drawn_feeds);
    view.update(cx, |view, cx| {
        let mut model = view.model.clone();
        let replaced = FeedId::for_test("replacement");
        model
            .cards
            .iter_mut()
            .find(|card| card.cluster == "kind-beta")
            .unwrap()
            .feed = Some(replaced.clone());
        view.test_feeds
            .as_mut()
            .unwrap()
            .feeds
            .insert("kind-beta".to_owned(), replaced);
        view.set_model(model, cx);
    });
    assert_ne!(view.read_with(cx, |view, _| view.drawn_feeds), drawn);
    for (action, args) in [
        (
            OPEN_PROBLEM,
            json!({ "category": "failing_pods", "cluster": "kind-beta", "drawn": drawn }),
        ),
        (
            OPEN_MEMBER,
            json!({ "cluster": "kind-beta", "drawn": drawn }),
        ),
    ] {
        t.dispatch(cx, action, args).unwrap();
        cx.run_until_parked();
        assert!(dashboard_open(cx, &t), "{action} left the dashboard");
    }
}

fn short_lists(kind: &'static str, uid: &str) -> ProblemLists {
    let mut counted = CountedObjects::default();
    counted.insert(Some("default"), "web", Some(uid));
    ProblemLists::from([(
        ProblemCategory::ShortWorkloads,
        vec![ProblemList {
            kind,
            filter: ObjectFilter {
                found_by: Default::default(),
                label: format!("short {kind}"),
                objects: Arc::new(counted),
            },
        }],
    )])
}

#[gpui_kit::test]
async fn a_total_whose_members_now_disagree_on_kind_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let test = view.test_feeds.as_mut().unwrap();
        test.lists.insert(
            "kind-alpha".to_owned(),
            short_lists("deployments", "uid-web"),
        );
        test.lists.insert(
            "kind-beta".to_owned(),
            short_lists("statefulsets", "uid-api"),
        );
    });
    for args in [
        json!({ "category": "short_workloads" }),
        json!({ "category": "short_workloads", "kind": "deployments" }),
    ] {
        t.dispatch(cx, OPEN_PROBLEM, args).unwrap();
        cx.run_until_parked();
        assert!(dashboard_open(cx, &t));
        assert_eq!(shown_label(cx, &t), None);
    }
}

#[test]
fn a_total_link_names_the_kind_its_counted_members_show() {
    let short = |cluster: &str, kind: &'static str, count: u32| {
        let counts =
            move |category| Some(u32::from(category == ProblemCategory::ShortWorkloads) * count);
        SetCard {
            definition: 0,
            short_kinds: vec![kind],
            tiles: tiles(counts),
            counts: ProblemCounts::from_fn(counts),
            ..card_with(cluster, CardState::Live, Some(0), cluster)
        }
    };
    let cards = [short("a", "deployments", 0), short("b", "statefulsets", 2)];
    assert_eq!(
        total_kind(&cards, ProblemCategory::ShortWorkloads),
        Some("statefulsets")
    );
    assert_eq!(total_kind(&cards, ProblemCategory::FailingPods), None);
}

#[gpui_kit::test]
async fn the_navigation_overview_opens_the_set_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    t.dispatch(cx, "cluster_sets::ShowClusterSetList", Value::Null)
        .unwrap();
    assert!(!dashboard_open(cx, &t));
    t.dispatch(cx, "workspace::OpenClusterOverview", Value::Null)
        .unwrap();
    assert!(dashboard_open(cx, &t));
    assert!(t.workspace.read_with(cx, |ws, _| ws.set_is_open_for_test()));
}

#[gpui_kit::test]
async fn closing_the_set_closes_its_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    t.dispatch(cx, "cluster_sets::CloseClusterSet", Value::Null)
        .unwrap();
    // An unsaved set asks before it closes: Discard.
    cx.wait_for(t.window, WAIT, |window, cx| {
        gpui_kit::component::WindowExt::has_active_dialog(window, cx)
    })
    .await;
    t.click(cx, "alternative");
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t));
    assert!(!t.workspace.read_with(cx, |ws, _| ws.set_is_open_for_test()));
}

fn click_waiting(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.begin_problem_for_test("kind-beta", window, cx)
        });
    })
    .unwrap();
    assert!(waiting(cx, t), "the click is waiting");
}

fn waiting(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace
        .read_with(cx, |ws, _| ws.problem_waiting_for_test())
}

// Every way out of the dashboard ends a problem click that was waiting for its cluster.
#[gpui_kit::test]
async fn showing_the_list_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    click_waiting(cx, &t);
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch("cluster_sets::ShowClusterSetList", Value::Null, window, cx)
    })
    .unwrap()
    .unwrap();
    assert!(!waiting(cx, &t));
}

#[gpui_kit::test]
async fn opening_a_member_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    click_waiting(cx, &t);
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch(OPEN_MEMBER, json!({ "cluster": "kind-beta" }), window, cx)
    })
    .unwrap()
    .unwrap();
    assert!(!waiting(cx, &t));
}

#[gpui_kit::test]
async fn opening_a_set_problem_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    click_waiting(cx, &t);
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch(
            OPEN_PROBLEM,
            json!({ "category": "failing_pods", "cluster": "kind-beta" }),
            window,
            cx,
        )
    })
    .unwrap()
    .unwrap();
    assert!(!waiting(cx, &t));
}

#[gpui_kit::test]
async fn a_dashboard_link_that_opens_nothing_keeps_a_waiting_problem_click(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    click_waiting(cx, &t);
    // A card of a cluster that is not a member: refused, and nothing opens.
    let _ = cx
        .update_window(t.window, |_, window, cx| {
            registry::dispatch(OPEN_MEMBER, json!({ "cluster": "no-such" }), window, cx)
        })
        .unwrap();
    assert!(waiting(cx, &t));
}

/// A card of `kind-beta` with one crash-looping pod per name in `pods`.
fn crashing_card(pods: &[&str]) -> SetCard {
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemReason, ProblemSubject};
    let mut card = card_with(
        "kind-beta",
        CardState::Live,
        Some(pods.len() as u32),
        "beta",
    );
    card.problems = Some(
        pods.iter()
            .map(|pod| Problem {
                id: ProblemId {
                    cluster: "kind-beta".into(),
                    kind: ProblemKind::CrashLoop,
                    subject: ProblemSubject::Container {
                        namespace: "demo".into(),
                        pod: (*pod).into(),
                        pod_uid: None,
                        container: "app".into(),
                    },
                },
                owner: None,
                owner_known: true,
                configured_hold_down: None,
                affected: 0,
                reason: Some(ProblemReason::CrashLoopBackOff),
                since: Some(Timestamp::from_second(1_000).unwrap()),
                detail: None,
            })
            .collect(),
    );
    card.recount_badge();
    card
}

fn show_pods(cx: &mut TestAppContext, view: &Entity<SetDashboardView>, pods: &[&str]) {
    view.update(cx, |view, cx| {
        let mut card = crashing_card(pods);
        // The feed running now: a card of any other is taken down at the next refresh.
        let feeds = view.test_feeds.as_ref().expect("fed by `open_set`");
        card.feed = feeds.feeds.get("kind-beta").cloned();
        view.set_model(assemble(vec![card]), cx)
    });
    cx.run_until_parked();
}

fn render_frame(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

// A problem row that held focus went with a rebuild: focus falls back to the dashboard.
#[gpui_kit::test]
async fn focus_falls_back_to_the_dashboard_when_its_row_goes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    show_pods(cx, &view, &["api", "web"]);
    let row = view.read_with(cx, |view, _| view.model.problems.handle_for_test(0));
    cx.update_window(t.window, |_, window, cx| window.focus(&row, cx))
        .unwrap();
    render_frame(cx, &t);
    // Rows run worst first, then by name: the first is `api`. It goes.
    show_pods(cx, &view, &["web"]);
    render_frame(cx, &t);
    render_frame(cx, &t);
    cx.update_window(t.window, |_, window, cx| {
        assert!(view.read(cx).focus.contains_focused(window, cx));
    })
    .unwrap();
}

// Focus the person moved elsewhere is not taken back when a row they were not on goes.
#[gpui_kit::test]
async fn a_rebuild_does_not_take_focus_from_elsewhere(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    show_pods(cx, &view, &["api", "web"]);
    let row = view.read_with(cx, |view, _| view.model.problems.handle_for_test(0));
    cx.update_window(t.window, |_, window, cx| window.focus(&row, cx))
        .unwrap();
    render_frame(cx, &t);
    // The person moves on to the sidebar, and the row goes before the next frame.
    let elsewhere = t
        .workspace
        .read_with(cx, |ws, _| ws.sidebar_focus_for_test());
    cx.update_window(t.window, |_, window, cx| window.focus(&elsewhere, cx))
        .unwrap();
    show_pods(cx, &view, &["web"]);
    for _ in 0..4 {
        render_frame(cx, &t);
    }
    cx.update_window(t.window, |_, window, cx| {
        assert!(!view.read(cx).focus.contains_focused(window, cx));
    })
    .unwrap();
}

// Opening another kind of the set from a problem count ends a waiting click.
#[gpui_kit::test]
async fn opening_a_set_problem_of_another_kind_ends_a_waiting_problem_click(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    view.update(cx, |view, _| {
        let test = view.test_feeds.as_mut().unwrap();
        test.lists.insert(
            "kind-beta".to_owned(),
            short_lists("deployments", "uid-web"),
        );
    });
    click_waiting(cx, &t);
    t.dispatch(
        cx,
        OPEN_PROBLEM,
        json!({ "category": "short_workloads", "cluster": "kind-beta", "kind": "deployments" }),
    )
    .unwrap();
    assert!(!waiting(cx, &t));
}

// Back to a set overview kept open under Home ends a click waiting from Home.
#[gpui_kit::test]
async fn returning_to_the_set_overview_ends_a_waiting_problem_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, _view) = open_set(cx, dir.path()).await;
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    click_waiting(cx, &t);
    t.dispatch(cx, "workspace::OpenClusterOverview", Value::Null)
        .unwrap();
    assert!(!waiting(cx, &t));
}

// covers UP-141
#[test]
fn up_141_set_totals_keep_unknown_members_and_prefer_a_store_link() {
    use flint_core::external_secrets::{EsKind, Subject};
    use flint_core::problems::{
        ExternalSecretsIssue, Problem, ProblemId, ProblemKind, ProblemSubject,
    };

    let category = ProblemCategory::ExternalSecrets;
    let member = |cluster: &str, count, kind: Option<EsKind>| {
        let counts = |at| if at == category { count } else { Some(0) };
        let problem = kind.map(|kind| Problem {
            id: ProblemId {
                cluster: cluster.into(),
                kind: ProblemKind::ExternalSecrets(
                    kind,
                    if kind == EsKind::ExternalSecret {
                        ExternalSecretsIssue::SyncFailed
                    } else {
                        ExternalSecretsIssue::StoreNotReady
                    },
                ),
                subject: ProblemSubject::ExternalSecrets(Subject {
                    kind,
                    namespace: Some("demo".into()),
                    name: "broken".into(),
                    uid: None,
                }),
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            reason: None,
            since: None,
            affected: if kind == EsKind::ExternalSecret { 0 } else { 2 },
            detail: None,
        });
        let mut card = SetCard {
            definition: 0,
            tiles: tiles(counts),
            counts: ProblemCounts::from_fn(counts),
            problems: Some(problem.into_iter().collect()),
            ..card_with(cluster, CardState::Live, Some(0), cluster)
        };
        card.recount_badge();
        card
    };
    let model = assemble(vec![
        member("a", Some(1), Some(EsKind::ExternalSecret)),
        member("b", Some(1), Some(EsKind::SecretStore)),
        member("c", None, None),
        member("d", Some(0), None),
    ]);
    let eso = total(&model, category);
    assert_eq!(eso.known, 2);
    assert_eq!(eso.missing, 1);
    assert_eq!(eso.value(4), "2+");
    assert!(eso.opens);
    assert_eq!(
        total_kind(&model.cards, category),
        Some("secretstores.external-secrets.io")
    );
    assert_eq!(total(&model, ProblemCategory::Karpenter).known, 0);
    assert!(total(&assemble(vec![member("d", Some(0), None)]), category).hidden(1));
    assert!(!total(&assemble(vec![member("c", None, None)]), category).hidden(1));
}

// #1261: coming back to a set's overview draws what it last showed at once, in the same update
// that opens it, while its build runs off the UI thread; it never starts from blank tiles.
#[gpui_kit::test]
async fn coming_back_to_the_overview_draws_what_it_last_showed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    // Cards of no running feed: the hand-fed feeds of `open_set` are not the core's, so a view
    // opened without them would take their cards down as stale, rightly.
    let shown = view.read_with(cx, |view, _| {
        let mut model = view.model.clone();
        for card in &mut model.cards {
            card.feed = None;
        }
        model
    });
    // As a finished build lands.
    cx.update_window(t.window, |_, _, cx| {
        t.workspace
            .update(cx, |ws, cx| ws.finish_set_read(&view, shown.clone(), cx));
    })
    .unwrap();
    cx.run_until_parked();
    t.dispatch(cx, "cluster_sets::ShowClusterSetList", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert!(!dashboard_open(cx, &t));
    let drawn = cx
        .update_window(t.window, |_, window, cx| {
            registry::dispatch(OPEN, Value::Null, window, cx).unwrap();
            let view = t.workspace.read(cx).set_dashboard().expect("open again");
            view.read(cx).model.clone()
        })
        .unwrap();
    let cards = |model: &SetDashboardModel| -> Vec<(String, CardState, Vec<Option<u32>>)> {
        model
            .cards
            .iter()
            .map(|card| {
                let counts = card.tiles.iter().map(|tile| tile.count).collect();
                (card.cluster.clone(), card.state.clone(), counts)
            })
            .collect()
    };
    assert_eq!(cards(&drawn), cards(&shown));
    assert!(drawn.cards.iter().any(|card| card.state == CardState::Live));
}

// #1336: with more than 20 problems on the set dashboard, the list shows the top 20 and a
// View all button that lists every row, keeps the expanded state across rebuilds, and collapses
// back to the top 20.
#[gpui_kit::test]
async fn problem_list_shows_top_twenty_and_view_all_expands_and_collapses(cx: &mut TestAppContext) {
    use flint_core::problem_list::MAX_PROBLEM_ROWS;
    use gpui_kit::{SharedString, VisualTestContext, px, size};

    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1200.), px(2400.)));

    let names: Vec<String> = (0..25).map(|n| format!("pod-{n:02}")).collect();
    let pods: Vec<&str> = names.iter().map(String::as_str).collect();
    show_pods(cx, &view, &pods);
    render_frame(cx, &t);

    let state = view.read_with(cx, |view, _| view.model.problems.view_state());
    assert_eq!(state.rows.len(), MAX_PROBLEM_ROWS);
    assert_eq!(state.total, 25);
    assert!(!state.expanded);
    assert_eq!(state.status, "Showing 20 of 25 problem rows.");
    cx.update_window(t.window, |_, window, _| {
        assert_eq!(
            window
                .try_find("cross-cluster-problems-view-all")
                .expect("View all button is drawn")
                .label(),
            Some("View all 25 problem rows")
        );
    })
    .unwrap();

    t.click(cx, "cross-cluster-problems-view-all");
    render_frame(cx, &t);

    let expanded = view.read_with(cx, |view, _| view.model.problems.view_state());
    assert_eq!(expanded.rows.len(), 25);
    assert_eq!(expanded.total, 25);
    assert!(expanded.expanded);
    assert_eq!(expanded.status, "25 problem rows.");
    let last_id = SharedString::from(expanded.rows[24].id.clone());
    cx.update_window(t.window, |_, window, _| {
        assert!(
            window.try_find(last_id).is_some(),
            "the 25th problem row is drawn"
        );
        assert_eq!(
            window
                .try_find("cross-cluster-problems-view-all")
                .expect("collapse button is drawn")
                .label(),
            Some("Show only the top 20")
        );
    })
    .unwrap();

    // The expanded flag survives a model rebuild.
    let more_names: Vec<String> = (0..26).map(|n| format!("pod-{n:02}")).collect();
    let more_pods: Vec<&str> = more_names.iter().map(String::as_str).collect();
    show_pods(cx, &view, &more_pods);
    render_frame(cx, &t);

    let rebuilt = view.read_with(cx, |view, _| view.model.problems.view_state());
    assert_eq!(rebuilt.rows.len(), 26);
    assert!(rebuilt.expanded);
    assert_eq!(rebuilt.status, "26 problem rows.");

    // Using the button again collapses back to the top 20.
    t.click(cx, "cross-cluster-problems-view-all");
    render_frame(cx, &t);

    let collapsed = view.read_with(cx, |view, _| view.model.problems.view_state());
    assert_eq!(collapsed.rows.len(), MAX_PROBLEM_ROWS);
    assert!(!collapsed.expanded);
    assert_eq!(collapsed.status, "Showing 20 of 26 problem rows.");
    cx.update_window(t.window, |_, window, _| {
        assert_eq!(
            window
                .try_find("cross-cluster-problems-view-all")
                .expect("View all button is drawn again")
                .label(),
            Some("View all 26 problem rows")
        );
    })
    .unwrap();
}

// #1336: toggling the set dashboard's problem list leaves Home's flag alone, and toggling
// while Home is shown over the set dashboard leaves the set dashboard's flag alone.
#[gpui_kit::test]
async fn toggling_set_problems_and_home_problems_stay_independent(cx: &mut TestAppContext) {
    use gpui_kit::{VisualTestContext, px, size};

    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1200.), px(2400.)));

    let names: Vec<String> = (0..25).map(|n| format!("pod-{n:02}")).collect();
    let pods: Vec<&str> = names.iter().map(String::as_str).collect();
    show_pods(cx, &view, &pods);
    render_frame(cx, &t);

    t.click(cx, "cross-cluster-problems-view-all");
    render_frame(cx, &t);
    assert!(view.read_with(cx, |view, _| view.model.problems.view_state().expanded));

    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    render_frame(cx, &t);
    assert!(
        !t.workspace
            .read_with(cx, |ws, cx| ws.home_problems(cx).view_state().expanded),
        "Home starts collapsed"
    );

    t.dispatch(cx, "workspace::ToggleHomeProblems", Value::Null)
        .unwrap();
    render_frame(cx, &t);
    assert!(
        t.workspace
            .read_with(cx, |ws, cx| ws.home_problems(cx).view_state().expanded),
        "Home expanded"
    );
    assert!(
        view.read_with(cx, |view, _| view.model.problems.view_state().expanded),
        "set dashboard under Home stayed expanded"
    );

    t.dispatch(cx, "workspace::ToggleHomeProblems", Value::Null)
        .unwrap();
    render_frame(cx, &t);
    assert!(
        !t.workspace
            .read_with(cx, |ws, cx| ws.home_problems(cx).view_state().expanded),
        "Home collapsed again"
    );
    assert!(
        view.read_with(cx, |view, _| view.model.problems.view_state().expanded),
        "set dashboard under Home is still expanded"
    );
}

// #1337: operator tiles (hidden_when_zero) stay hidden when known == 0 and at least one member
// was counted (never showing "0+"), while keeping the NO_VALUE tile when no member could be
// counted. Core categories always stay visible.
#[test]
fn operator_totals_hide_when_zero_on_counted_members_and_stay_when_all_missing() {
    let with_count = |cluster: &str, category: ProblemCategory, count: Option<u32>| {
        let counts = move |at| if at == category { count } else { Some(0) };
        SetCard {
            definition: 0,
            tiles: tiles(counts),
            counts: ProblemCounts::from_fn(counts),
            ..card_with(cluster, CardState::Live, Some(0), cluster)
        }
    };

    for category in ProblemCategory::ALL
        .into_iter()
        .filter(|category| category.hidden_when_zero())
    {
        // All counted and zero: hidden.
        let all_zero = assemble(vec![
            with_count("a", category, Some(0)),
            with_count("b", category, Some(0)),
        ]);
        let tile = total(&all_zero, category);
        assert!(tile.hidden(2), "{category:?} all zero should hide");

        // One counted at zero, one missing: hidden (no "0+" operator tile).
        let zero_plus = assemble(vec![
            with_count("a", category, Some(0)),
            with_count("b", category, None),
        ]);
        let tile = total(&zero_plus, category);
        assert_eq!((tile.known, tile.missing), (0, 1));
        assert!(
            tile.hidden(2),
            "{category:?} with known == 0 and one counted member should hide"
        );
        let name = super::super::category_name(category);
        assert!(
            zero_plus
                .view_state()
                .totals
                .iter()
                .all(|t| t.category != name),
            "{category:?} should be omitted from view_state totals"
        );

        // No member could be counted: kept so NO_VALUE stays visible.
        let all_missing = assemble(vec![
            with_count("a", category, None),
            with_count("b", category, None),
        ]);
        let tile = total(&all_missing, category);
        assert_eq!(tile.value(2), NO_VALUE);
        assert!(
            !tile.hidden(2),
            "{category:?} with no counted member should stay"
        );
        assert!(
            all_missing
                .view_state()
                .totals
                .iter()
                .any(|t| t.category == name),
            "{category:?} with no counted member should appear in view_state totals"
        );

        // Nonzero count with a missing member: shown as "2+".
        let partial_nonzero = assemble(vec![
            with_count("a", category, Some(2)),
            with_count("b", category, None),
        ]);
        let tile = total(&partial_nonzero, category);
        assert_eq!(tile.value(2), "2+");
        assert!(
            !tile.hidden(2),
            "{category:?} with known > 0 should stay visible"
        );
    }

    // Core categories stay visible even when known == 0 and a member is missing.
    let core_partial = assemble(vec![
        card_with("a", CardState::Live, Some(0), "a"),
        card_with("b", CardState::Blocked("Paused".into()), None, "b"),
    ]);
    let failing = total(&core_partial, ProblemCategory::FailingPods);
    assert_eq!(failing.value(2), "0+");
    assert!(!failing.hidden(2));
}

// #1337: at the minimum window width, every visible total tile fits in the window and shows its
// full count without clipping, while operator tiles with zero on counted members stay hidden.
#[gpui_kit::test]
async fn total_tiles_show_their_full_counts_at_the_minimum_window_width(cx: &mut TestAppContext) {
    use crate::ui::workspace::MIN_WINDOW_SIZE;
    use gpui_kit::{SharedString, VisualTestContext, px, size};

    let dir = tempfile::tempdir().unwrap();
    let (t, view) = open_set(cx, dir.path()).await;
    let (width, height) = MIN_WINDOW_SIZE;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(width), px(height)));

    // `kind-alpha` has problems in every category except KEDA (0 on alpha, missing on beta, so
    // KEDA must hide instead of showing "0+"). `kind-beta` is paused (missing) except we give
    // `kind-alpha` and `kind-beta` distinct short kinds on a third member so ShortWorkloads tests
    // the non-button `count_link` branch too.
    let counted = |cluster: &str, short_kind: &'static str| {
        let counts = |category| {
            if category == ProblemCategory::Keda {
                Some(0)
            } else {
                Some(12)
            }
        };
        SetCard {
            definition: 0,
            short_kinds: vec![short_kind],
            tiles: tiles(counts),
            counts: ProblemCounts::from_fn(counts),
            ..card_with(cluster, CardState::Live, Some(12), cluster)
        }
    };
    let model = assemble(vec![
        counted("kind-alpha", "deployments"),
        counted("kind-gamma", "statefulsets"),
        card_with(
            "kind-beta",
            CardState::Blocked("Paused".into()),
            None,
            "beta",
        ),
    ]);
    let members = model.cards.len();
    let visible: Vec<_> = model
        .totals
        .iter()
        .filter(|total| !total.hidden(members))
        .map(|total| (total.category, super::super::category_name(total.category)))
        .collect();
    assert!(
        visible
            .iter()
            .any(|(cat, _)| *cat == ProblemCategory::ExternalSecrets),
        "External Secrets total is visible"
    );
    assert!(
        visible.iter().all(|(cat, _)| *cat != ProblemCategory::Keda),
        "KEDA total with known == 0 and counted members is hidden"
    );
    assert!(
        !total(&model, ProblemCategory::ShortWorkloads).opens,
        "ShortWorkloads exercises the non-button count_link branch"
    );

    view.update(cx, |view, cx| view.set_model(model, cx));
    render_frame(cx, &t);
    render_frame(cx, &t);

    cx.update_window(t.window, |_, window, _| {
        assert!(
            window.try_find("set-total-tile-keda").is_none(),
            "hidden operator tile is not drawn"
        );
        for (_, name) in &visible {
            let tile_id = SharedString::from(format!("set-total-tile-{name}"));
            let link_id = SharedString::from(format!("set-total-{name}"));
            let value_id = SharedString::from(format!("set-total-{name}-value"));
            let tile = window
                .try_find(tile_id.clone())
                .unwrap_or_else(|| panic!("missing {tile_id}"))
                .bounds();
            let link = window
                .try_find(link_id.clone())
                .unwrap_or_else(|| panic!("missing {link_id}"))
                .bounds();
            let value = window
                .try_find(value_id.clone())
                .unwrap_or_else(|| panic!("missing {value_id}"))
                .bounds();
            assert!(
                tile.left() >= px(0.) && tile.right() <= px(width),
                "{tile_id} fits in minimum window width {width}: {tile:?}"
            );
            assert!(
                value.size.width > px(0.) && value.size.height > px(0.),
                "{value_id} has non-zero size: {value:?}"
            );
            assert!(
                value.left() >= link.left()
                    && value.right() <= link.right()
                    && value.right() <= tile.right(),
                "{value_id} ({value:?}) fits horizontally inside {link_id} ({link:?}) and {tile_id} ({tile:?})"
            );
            assert!(
                value.top() >= link.top()
                    && value.bottom() <= link.bottom()
                    && value.bottom() <= tile.bottom(),
                "{value_id} ({value:?}) fits vertically inside {link_id} ({link:?}) and {tile_id} ({tile:?})"
            );
        }
    })
    .unwrap();
}
