//! The alert decisions over real telemetry snapshots, with time passed in.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use flint_core::alerts::{AlertConfig, AlertEvent, AlertSummary};
use flint_core::dashboard::{ProblemSnapshot, ProblemSummariser};
use flint_core::discovery::ClusterDiscovery;
use flint_core::handle::{ClusterSummary, ConnectionState};
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::kubeconfig::ContextInfo;
use flint_core::problems::{Classifier, Problem, ProblemKind, ProblemSeverity};
use flint_core::settings::SETTINGS_FILE;
use flint_core::suppressions::Suppression;
use flint_core::telemetry::{
    Availability, KindCheck, MetricsCheck, TelemetrySnapshot, WatchedKind,
};
use flint_core::thresholds::Thresholds;
use flint_e2e::fake_api::{FakeApiServer, Fault, Gvr, Options, WatchStep, write_kubeconfigs};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, ClipboardItem, TestAppContext};
use jiff::{SignedDuration, Timestamp};
use k8s_openapi::api::core::v1::{Node, NodeCondition, NodeStatus};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use super::super::support_tests::{WAIT, open_workspace, open_workspace_with, standard_sections};
use flint_core::incident_history::IncidentStore;

use super::inbox::Source;
use super::pass::{Held, Judged, PassInput, Seen};
use super::{
    ALL_KINDS, AlertCenter, AlertJudge, AlertOrigin, Delivery, Discovered, MAX_INCIDENTS,
    MutedClusters, Reading, Standing, View, check_origin, kept_reading, kept_watching, menu_row,
    out_of_scope_kinds, reading, send_batch, source_of, verified_discovery,
};
use crate::notifications::{DeliveryError, FreedesktopSender, Notification, NotificationSender};

pub(super) const PROD: &str = "prod";
const SERVER: &str = "https://prod.example:6443";

pub(super) fn at(seconds: i64) -> Timestamp {
    static START: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    Timestamp::from_second(*START.get_or_init(|| Timestamp::now().as_second()) + seconds).unwrap()
}

fn summary(name: &str, state: ConnectionState) -> ClusterSummary {
    ClusterSummary {
        info: ContextInfo {
            name: name.into(),
            cluster: Some(name.into()),
            user: None,
            namespace: None,
            server: Some(SERVER.into()),
            proxy_url: None,
            proxy_source: None,
            source: PathBuf::from("kubeconfig"),
        },
        state,
        generation: 1,
        definition: 1,
        endpoint: 1,
        fingerprint: Some(1),
        write_epoch: 0,
        confirmed: true,
        provisional: false,
        paused: false,
    }
}

pub(super) fn connected(name: &str) -> ClusterSummary {
    let version = flint_core::ServerVersion {
        git_version: "v1".into(),
        platform: "linux/arm64".into(),
    };
    summary(name, ConnectionState::Connected(version))
}

pub(super) fn bad_node(cluster: &str, name: &str) -> Problem {
    let node = Node {
        metadata: ObjectMeta {
            name: Some(name.into()),
            uid: Some(name.into()),
            ..ObjectMeta::default()
        },
        status: Some(NodeStatus {
            conditions: Some(vec![NodeCondition {
                type_: "Ready".into(),
                status: "False".into(),
                ..NodeCondition::default()
            }]),
            ..NodeStatus::default()
        }),
        ..Node::default()
    };
    Classifier::new(cluster, at(0)).node(&node).unwrap()
}

pub(super) fn snapshot(cluster: &str, problems: Vec<Problem>, now: Timestamp) -> TelemetrySnapshot {
    let counts = ProblemSummariser::default().summarise(&ProblemSnapshot::unavailable(), now);
    let mut snapshot = TelemetrySnapshot {
        suppressed: Vec::new(),
        hidden: Default::default(),
        suppressed_count: 0,
        cluster: Arc::from(cluster),
        at: now,
        availability: Availability::Checked,
        kinds: WatchedKind::ALL.map(|kind| (kind, KindCheck::Current)),
        problems: problems.into(),
        unchecked: Vec::new(),
        unverified: Vec::new(),
        partial: Vec::new(),
        settling: Vec::new(),
        checked: Arc::default(),
        grouped_external_secrets: Arc::default(),
        objects: Arc::default(),
        counts,
        metrics: MetricsCheck::Waiting,
        held: Default::default(),
        capacity: None,
        unready_nodes: Default::default(),
        pods: None,
        inventory: Default::default(),
        rollouts: Default::default(),
        version: Default::default(),
    };
    snapshot.recount_problems();
    snapshot
}

pub(super) fn complete() -> ClusterDiscovery {
    ClusterDiscovery::new(Vec::new())
}

/// One cluster's input to a pass.
#[derive(Clone, Debug)]
pub(super) struct TrackerInput<'a> {
    pub(super) cluster: Arc<str>,
    pub(super) origin: AlertOrigin,
    pub(super) label: String,
    pub(super) reading: Reading<'a>,
    pub(super) unsure: bool,
    pub(super) untold: bool,
    pub(super) provisional: bool,
    pub(super) left: bool,
    pub(super) watching: bool,
    pub(super) deliver: bool,
    pub(super) turned_off: u64,
    pub(super) rules: Vec<Suppression>,
    pub(super) thresholds: Thresholds,
}

impl TrackerInput<'_> {
    pub(super) fn standing(&self) -> Standing {
        Standing {
            cluster: Arc::clone(&self.cluster),
            origin: self.origin.clone(),
            label: self.label.clone(),
            unsure: self.unsure,
            untold: self.untold,
            provisional: self.provisional,
            left: self.left,
            watching: self.watching,
            deliver: self.deliver,
            turned_off: self.turned_off,
            rules: self.rules.clone(),
            thresholds: self.thresholds,
        }
    }
}

impl super::AlertTracker {
    pub(super) fn bulk_action_on_all(&self) -> super::AcknowledgeAllAlerts {
        self.bulk_action(self.recent().map(|r| r.notification.tag.as_str()))
    }

    pub(super) fn record(
        &mut self,
        event: AlertEvent,
        input: &TrackerInput<'_>,
        now: Timestamp,
    ) -> Notification {
        self.enter(event, &input.origin, &input.label, input.deliver, now)
    }
}

/// `reading`, holding a copy of what it reads.
fn hold(reading: Reading<'_>) -> Held {
    let (snapshot, discovery) = match reading {
        Reading::Feed {
            snapshot,
            discovery,
        } => (Some(snapshot), discovery),
        Reading::Kept { snapshot, .. } => (Some(snapshot), None),
        _ => (None, None),
    };
    let snapshot = snapshot.cloned().map(Arc::new);
    let discovery = discovery.cloned().map(Arc::new);
    Held::of(reading, snapshot.as_ref(), discovery.as_ref())
}

/// The inbox and the judge, run one after the other with nothing happening in between.
pub(super) struct AlertTracker {
    pub(super) inbox: super::AlertTracker,
    pub(super) judge: Arc<AlertJudge>,
    pub(super) grace: SignedDuration,
    /// What the passes dropped in a row read.
    pub(super) earlier: Vec<Seen>,
}

impl AlertTracker {
    fn new(run: String) -> Self {
        Self::with_config(run, AlertConfig::default())
    }

    pub(super) fn with_config(run: String, config: AlertConfig) -> Self {
        Self {
            inbox: super::AlertTracker::new(run),
            judge: Arc::new(AlertJudge::new(config)),
            grace: config.coverage_loss_after,
            earlier: Vec::new(),
        }
    }

    /// A person ends `rule`, with `others` in force and `seen` of its cluster.
    pub(super) fn end(
        &mut self,
        rule: &Suppression,
        others: &[Suppression],
        seen: Option<&[Problem]>,
        now: Timestamp,
    ) {
        let tags = self.inbox.hidden_by_alone(rule, others, seen, now);
        let judge = Arc::clone(&self.judge);
        let followed = |key: &flint_core::alerts::AlertKey| judge.hides(&rule.cluster, key);
        let opened = self.inbox.open_again(&tags, followed, now);
        drop(judge);
        Arc::make_mut(&mut self.judge).open_again(&rule.cluster, &opened);
    }

    /// Applies one pass and returns what to send.
    pub(super) fn observe(
        &mut self,
        inputs: &[TrackerInput<'_>],
        now: Timestamp,
    ) -> Vec<Notification> {
        let judged = self.start(inputs, now);
        self.finish(judged, inputs).expect("nothing changed")
    }

    /// Starts a pass, with its answer still on its way to the inbox.
    pub(super) fn start(&mut self, inputs: &[TrackerInput<'_>], now: Timestamp) -> Judged {
        let view = self.view(inputs);
        let held = inputs.iter().map(|input| hold(input.reading)).collect();
        let earlier = std::mem::take(&mut self.earlier);
        PassInput::new(&mut self.inbox, earlier, view, held, now)
            .judge(&self.judge)
            .expect("no panic")
    }

    /// Takes the answer of a pass, with the clusters as `inputs` says by then. `None` if it is
    /// dropped: the next pass judges what it read first.
    pub(super) fn finish(
        &mut self,
        mut judged: Judged,
        inputs: &[TrackerInput<'_>],
    ) -> Option<Vec<Notification>> {
        if !judged.holds(&self.view(inputs)) {
            self.earlier = judged.into_seen();
            return None;
        }
        let sent = self.inbox.apply(&mut judged);
        self.judge = judged.judge;
        Some(sent)
    }

    pub(super) fn view(&self, inputs: &[TrackerInput<'_>]) -> View {
        View {
            grace: self.grace,
            clusters: inputs.iter().map(TrackerInput::standing).collect(),
        }
    }
}

impl std::ops::Deref for AlertTracker {
    type Target = super::AlertTracker;

    fn deref(&self) -> &Self::Target {
        &self.inbox
    }
}

impl std::ops::DerefMut for AlertTracker {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inbox
    }
}

pub(super) fn tracker() -> AlertTracker {
    AlertTracker::new("test".to_owned())
}

pub(super) fn input<'a>(cluster: &ClusterSummary, reading: Reading<'a>) -> TrackerInput<'a> {
    TrackerInput {
        cluster: Arc::from(cluster.info.name.as_str()),
        origin: AlertOrigin::of(cluster),
        label: cluster.info.name.clone(),
        reading,
        unsure: false,
        untold: false,
        provisional: false,
        left: false,
        watching: false,
        deliver: true,
        turned_off: 0,
        rules: Vec::new(),
        thresholds: Thresholds::default(),
    }
}

/// [`input`] of a cluster kept watching.
pub(super) fn kept<'a>(cluster: &ClusterSummary, reading: Reading<'a>) -> TrackerInput<'a> {
    TrackerInput {
        watching: true,
        deliver: true,
        ..input(cluster, reading)
    }
}

/// One pass of `cluster` reading `problems` with complete discovery.
pub(super) fn feed(
    tracker: &mut AlertTracker,
    cluster: &ClusterSummary,
    problems: Vec<Problem>,
    now: Timestamp,
) -> Vec<Notification> {
    let snapshot = snapshot(&cluster.info.name, problems, now);
    let discovery = complete();
    let reading = Reading::Feed {
        snapshot: &snapshot,
        discovery: Some(&discovery),
    };
    tracker.observe(&[input(cluster, reading)], now)
}

/// Takes a healthy baseline, then raises one alert on `name`.
pub(super) fn raised(
    tracker: &mut AlertTracker,
    cluster: &ClusterSummary,
    name: &str,
) -> Notification {
    let id = &cluster.info.name;
    assert!(feed(tracker, cluster, Vec::new(), at(0)).is_empty());
    let mut sent = feed(tracker, cluster, vec![bad_node(id, name)], at(600));
    assert_eq!(sent.len(), 1, "{sent:?}");
    sent.remove(0)
}

#[test]
fn a_change_across_many_clusters_sends_one_combined_notification() {
    let clusters: Vec<ClusterSummary> = (0..8).map(|n| connected(&format!("c{n}"))).collect();
    let discovery = complete();
    let pass = |tracker: &mut AlertTracker, nodes: usize, now: Timestamp| {
        let snapshots: Vec<TelemetrySnapshot> = clusters
            .iter()
            .map(|cluster| {
                let id = &cluster.info.name;
                let problems = (0..nodes)
                    .map(|n| bad_node(id, &format!("node-{n}")))
                    .collect();
                snapshot(id, problems, now)
            })
            .collect();
        let inputs: Vec<TrackerInput<'_>> = clusters
            .iter()
            .zip(&snapshots)
            .map(|(cluster, snapshot)| {
                input(
                    cluster,
                    Reading::Feed {
                        snapshot,
                        discovery: Some(&discovery),
                    },
                )
            })
            .collect();
        tracker.observe(&inputs, now)
    };
    let mut tracker = tracker();
    assert!(pass(&mut tracker, 0, at(0)).is_empty());
    let sent = pass(&mut tracker, 8, at(600));
    assert!(sent.len() <= 12, "{} notifications", sent.len());
    let combined: Vec<&Notification> = sent
        .iter()
        .filter(|n| n.title.ends_with(" clusters"))
        .collect();
    assert_eq!(combined.len(), 1, "{sent:?}");
    assert!(combined[0].body.contains("across"), "{}", combined[0].body);
    let recent = tracker.find(&combined[0].tag).expect("listed");
    assert!(matches!(recent.event, AlertEvent::FleetSummary(_)));
    let before = tracker.unacknowledged_count();
    assert!(tracker.acknowledge(&combined[0].tag));
    assert_eq!(tracker.unacknowledged_count() + 1, before);
}

#[test]
fn a_new_problem_notifies_once_and_names_the_cluster() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let sent = raised(&mut tracker, &prod, "n1");
    assert!(sent.title.contains(PROD));
    assert_eq!(&*sent.cluster, PROD);
    assert!(tracker.find(&sent.tag).is_some());
    let again = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(615));
    assert!(again.is_empty(), "{again:?}");
}

#[test]
fn suppressing_an_open_group_clears_the_badge_without_notifying_recovery() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let n1 = bad_node(PROD, "n1");
    let mut hidden = snapshot(PROD, vec![], at(615));
    hidden.hidden = [n1.clone()].into();
    let discovery = complete();
    let with_rule = TrackerInput {
        rules: vec![Suppression {
            cluster: PROD.into(),
            server: prod.info.server.clone().unwrap(),
            kind: n1.kind(),
            scope: flint_core::suppressions::Scope::Object(n1.id.subject.clone()),
            reason: "planned".into(),
            who: "operator".into(),
            expires_at: at(100_000),
        }],
        ..input(&prod, feed_of(&hidden, &discovery))
    };
    assert!(tracker.observe(&[with_rule], at(615)).is_empty());
    assert_eq!(tracker.unacknowledged_count(), 0);
    // It expired.
    assert_eq!(feed(&mut tracker, &prod, vec![n1], at(630)).len(), 1);
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn acknowledging_one_problem_still_notifies_for_another_object() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    assert!(!tracker.acknowledge("unknown"));
    assert_eq!(tracker.unacknowledged_count(), 1);
    assert!(tracker.acknowledge(&first.tag));
    assert!(!tracker.acknowledge(&first.tag));
    assert_eq!(tracker.unacknowledged_count(), 0);

    let sent = feed(
        &mut tracker,
        &prod,
        vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")],
        at(615),
    );
    assert_eq!(sent.len(), 1);
    assert!(sent[0].body.contains("n2"));
    assert_ne!(sent[0].tag, first.tag);
    assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);
    assert!(tracker.find(&first.tag).unwrap().acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn a_snoozed_alert_returns_to_the_count_after_one_hour() {
    let mut tracker = tracker();
    let tag = raised(&mut tracker, &connected(PROD), "n1").tag;
    assert_eq!(tracker.unacknowledged_count(), 1);
    assert!(!tracker.snooze("unknown", at(600), 1));
    assert!(tracker.snooze(&tag, at(600), 1));
    assert!(!tracker.snooze(&tag, at(601), 1));
    assert!(!tracker.find(&tag).unwrap().acknowledged);
    assert!(!tracker.expire_snoozes(at(4199)));
    assert_eq!(tracker.unacknowledged_count(), 0);
    assert!(tracker.expire_snoozes(at(4200)));
    assert_eq!(tracker.unacknowledged_count(), 1);
    assert!(!tracker.expire_snoozes(at(4201)));
}

#[test]
fn a_snooze_lasts_the_offered_length_and_rounds_up_to_one() {
    let mut tracker = tracker();
    let tag = raised(&mut tracker, &connected(PROD), "n1").tag;
    assert!(tracker.snooze(&tag, at(0), 4));
    assert_eq!(
        tracker.find(&tag).unwrap().snoozed_until,
        Some(at(4 * 3600))
    );
    assert!(tracker.unsnooze(&tag));
    // 0 (left out) is one hour, 2 rounds up to 4, and a huge request takes the longest.
    assert!(tracker.snooze(&tag, at(0), 0));
    assert_eq!(tracker.find(&tag).unwrap().snoozed_until, Some(at(3600)));
    assert!(tracker.unsnooze(&tag));
    assert!(tracker.snooze(&tag, at(0), 2));
    assert_eq!(
        tracker.find(&tag).unwrap().snoozed_until,
        Some(at(4 * 3600))
    );
    assert!(tracker.unsnooze(&tag));
    assert!(tracker.snooze(&tag, at(0), 1000));
    assert_eq!(
        tracker.find(&tag).unwrap().snoozed_until,
        Some(at(24 * 3600))
    );
}

#[test]
fn unsnoozing_returns_one_alert_to_the_count_and_leaves_the_others_snoozed() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    assert!(tracker.snooze(&first.tag, at(600), 24));
    let sent = feed(
        &mut tracker,
        &prod,
        vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")],
        at(615),
    );
    assert!(tracker.snooze(&sent[0].tag, at(620), 24));
    assert_eq!(tracker.unacknowledged_count(), 0);

    assert!(!tracker.unsnooze("unknown"));
    assert!(tracker.unsnooze(&first.tag));
    assert!(!tracker.unsnooze(&first.tag));
    assert!(tracker.find(&first.tag).unwrap().snoozed_until.is_none());
    assert!(tracker.find(&sent[0].tag).unwrap().snoozed_until.is_some());
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn a_snooze_and_an_unsnooze_act_on_the_cluster_that_raised_the_alert() {
    let clusters = [connected(PROD), connected("staging")];
    let discovery = complete();
    let pass = |tracker: &mut AlertTracker, bad: bool, now: Timestamp| {
        let snapshots: Vec<TelemetrySnapshot> = clusters
            .iter()
            .map(|cluster| {
                let id = &cluster.info.name;
                let problems = if bad {
                    vec![bad_node(id, "n1")]
                } else {
                    Vec::new()
                };
                snapshot(id, problems, now)
            })
            .collect();
        let inputs: Vec<TrackerInput<'_>> = clusters
            .iter()
            .zip(&snapshots)
            .map(|(cluster, snapshot)| {
                input(
                    cluster,
                    Reading::Feed {
                        snapshot,
                        discovery: Some(&discovery),
                    },
                )
            })
            .collect();
        tracker.observe(&inputs, now)
    };
    let mut tracker = tracker();
    assert!(pass(&mut tracker, false, at(0)).is_empty());
    let sent = pass(&mut tracker, true, at(600));
    assert_eq!(sent.len(), 2, "{sent:?}");
    let (first, second) = (sent[0].tag.clone(), sent[1].tag.clone());
    assert_ne!(first, second);
    assert!(tracker.snooze(&first, at(600), 1));
    assert!(tracker.find(&second).unwrap().snoozed_until.is_none());
    assert!(!tracker.unsnooze(&second));
    assert!(tracker.find(&first).unwrap().snoozed_until.is_some());
}

#[test]
fn snoozing_one_incident_still_notifies_for_another() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    assert!(tracker.snooze(&first.tag, at(600), 1));
    let sent = feed(
        &mut tracker,
        &prod,
        vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")],
        at(615),
    );
    assert_eq!(sent.len(), 1);
    assert!(sent[0].body.contains("n2"));
    let new = tracker.find(&sent[0].tag).unwrap();
    assert!(new.snoozed_until.is_none());
    assert!(!new.acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);

    assert!(tracker.acknowledge(&first.tag));
    assert!(!tracker.snooze(&first.tag, at(616), 1));
    assert!(!tracker.expire_snoozes(at(4200)));
    assert!(tracker.find(&first.tag).unwrap().acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn a_resolved_problem_can_raise_a_fresh_unacknowledged_alert() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    assert!(feed(&mut tracker, &prod, vec![], at(610)).is_empty());
    assert!(tracker.acknowledge(&first.tag));
    assert!(feed(&mut tracker, &prod, vec![], at(1209)).is_empty());
    let resolved = feed(&mut tracker, &prod, vec![], at(1210));
    assert_eq!(resolved.len(), 1);
    assert!(matches!(
        tracker.find(&resolved[0].tag).unwrap().event,
        AlertEvent::Resolved(_)
    ));
    assert_eq!(tracker.unacknowledged_count(), 0);

    let all = tracker.bulk_action_on_all();
    tracker.acknowledge_all(&all);
    assert!(tracker.recent().all(|r| r.acknowledged));
    let sent = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(1225));
    assert_eq!(sent.len(), 1);
    assert_ne!(sent[0].tag, first.tag);
    let again = tracker.find(&sent[0].tag).unwrap();
    assert!(matches!(again.event, AlertEvent::Raised(_)));
    assert!(!again.acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn what_already_exists_when_first_checked_is_a_baseline() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    assert!(feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(0)).is_empty());
    assert!(feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(600)).is_empty());
}

#[test]
fn a_reconnect_does_not_repeat_open_alerts() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let lost = summary(PROD, ConnectionState::Connecting);
    for second in [610, 620, 630] {
        let reading = reading(&lost, None, None);
        assert!(matches!(reading, Reading::Lost));
        assert!(
            tracker
                .observe(&[input(&lost, reading)], at(second))
                .is_empty()
        );
    }
    let back = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(640));
    assert!(back.is_empty(), "{back:?}");
}

#[test]
fn a_feed_restarting_while_connected_keeps_open_alerts() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let gap = reading(&prod, None, None);
    assert!(matches!(gap, Reading::NotWatched));
    assert!(tracker.observe(&[input(&prod, gap)], at(610)).is_empty());
    let back = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(620));
    assert!(back.is_empty(), "{back:?}");
}

#[test]
fn a_long_outage_is_reported_once_and_recovery_raises_nothing_old() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let lost = summary(
        PROD,
        ConnectionState::Failed(flint_core::SafeErrorText::reduced("x")),
    );
    let pass = |tracker: &mut AlertTracker, second| {
        tracker.observe(&[input(&lost, Reading::Lost)], at(second))
    };
    assert!(pass(&mut tracker, 610).is_empty());
    let reported = pass(&mut tracker, 800);
    assert_eq!(reported.len(), 1);
    assert!(reported[0].title.starts_with("Cluster unavailable"));
    assert_eq!(tracker.unacknowledged_count(), 2);
    assert!(pass(&mut tracker, 900).is_empty());
    let back = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(950));
    assert_eq!(back.len(), 1);
    assert!(back[0].title.starts_with("Cluster available"));
    // The outage is over. The problem from before it is not said to be.
    assert_eq!(tracker.unacknowledged_count(), 1);
    let recovered = |tag: &str| tracker.find(tag).unwrap().recovered_at();
    assert_eq!(recovered(&reported[0].tag), Some(at(950)));
    assert_eq!(recovered(&first.tag), None);
}

#[test]
fn a_recovered_problem_is_no_longer_open_and_a_second_raise_is() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    feed(&mut tracker, &prod, vec![], at(610));
    assert_eq!(
        tracker.find(&first.tag).unwrap().recovered_at(),
        None,
        "clear for too short a time to be called recovered"
    );
    let resolved = feed(&mut tracker, &prod, vec![], at(1210));
    let entry = tracker.find(&first.tag).unwrap();
    assert_eq!(entry.recovered_at(), Some(at(1210)));
    assert!(!entry.acknowledged, "recovering acknowledges nothing");
    assert_eq!(tracker.find(&resolved[0].tag).unwrap().recovered_at(), None);
    assert_eq!(tracker.unacknowledged_count(), 0);

    let again = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(1225));
    assert_eq!(tracker.find(&again[0].tag).unwrap().recovered_at(), None);
    assert_eq!(
        tracker.find(&first.tag).unwrap().recovered_at(),
        Some(at(1210))
    );
    assert_eq!(tracker.unacknowledged_count(), 1);

    // Read back in another run, the first is still recovered.
    let mut later = super::AlertTracker::new("later".to_owned());
    later.restore(tracker.incidents());
    later.resume(at(1300), |_| Some(AlertOrigin::of(&prod)));
    let recovered = later.recent().filter(|r| r.recovered_at().is_some());
    assert_eq!(recovered.count(), 1);
}

#[test]
fn a_recovery_ends_only_the_same_problem_of_the_same_cluster_and_server() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1").tag;
    let AlertEvent::Raised(alert) = tracker.find(&first).unwrap().event.clone() else {
        panic!("not a raise");
    };
    let mut elsewhere = alert.clone();
    elsewhere.cluster = "other".into();
    let mut moved = connected(PROD);
    moved.info.server = Some("https://moved.example:6443".into());
    let mut end = |alert: &flint_core::alerts::Alert, cluster: &ClusterSummary| {
        let input = input(cluster, Reading::NotWatched);
        tracker.record(AlertEvent::Resolved(alert.clone()), &input, at(700));
        tracker.find(&first).unwrap().recovered_at()
    };
    assert_eq!(end(&elsewhere, &connected("other")), None);
    assert_eq!(end(&alert, &moved), None, "another server");
    assert_eq!(end(&alert, &prod), Some(at(700)));
}

#[test]
fn missing_discovery_claims_nothing() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    // The node is gone, but with no discovery that proves nothing: it must not resolve.
    for second in [700, 1400, 2100] {
        let healthy = snapshot(PROD, Vec::new(), at(second));
        let reading = Reading::Feed {
            snapshot: &healthy,
            discovery: None,
        };
        let sent = tracker.observe(&[input(&prod, reading)], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    }
}

#[test]
fn incomplete_discovery_makes_only_its_kinds_unchecked() {
    let incomplete =
        |group: &str| ClusterDiscovery::with_incomplete_groups(Vec::new(), vec![group.to_owned()]);
    assert_eq!(out_of_scope_kinds(None).len(), ALL_KINDS.len());
    assert!(out_of_scope_kinds(Some(&complete())).is_empty());
    assert!(out_of_scope_kinds(Some(&incomplete("metrics.k8s.io"))).is_empty());
    assert_eq!(
        out_of_scope_kinds(Some(&incomplete("BATCH"))),
        [ProblemKind::JobFailed]
    );
    let apps = out_of_scope_kinds(Some(&incomplete("apps")));
    assert!(apps.contains(&ProblemKind::WorkloadShort));
    assert!(apps.contains(&ProblemKind::CrashLoop));
    assert!(!apps.contains(&ProblemKind::NodeNotReady));
}

#[test]
fn a_problem_of_an_incomplete_group_raises_nothing() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let core_incomplete =
        ClusterDiscovery::with_incomplete_groups(Vec::new(), vec!["core".to_owned()]);
    assert!(feed(&mut tracker, &prod, Vec::new(), at(0)).is_empty());
    for second in [1, 600] {
        let bad = snapshot(PROD, vec![bad_node(PROD, "n1")], at(second));
        let reading = Reading::Feed {
            snapshot: &bad,
            discovery: Some(&core_incomplete),
        };
        assert!(
            tracker
                .observe(&[input(&prod, reading)], at(second))
                .is_empty()
        );
    }
}

#[test]
fn clusters_with_no_feed_of_their_own_are_never_read_as_lost() {
    let no_feed = connected("view");
    assert!(matches!(reading(&no_feed, None, None), Reading::NotWatched));
    let idle = summary("idle", ConnectionState::Disconnected);
    assert!(matches!(reading(&idle, None, None), Reading::NotWatched));
    let mut paused = connected("paused");
    paused.paused = true;
    assert!(matches!(reading(&paused, None, None), Reading::NotWatched));
}

#[test]
fn a_cluster_left_unwatched_starts_over() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let unwatched = |tracker: &mut AlertTracker, second| {
        tracker.observe(&[input(&prod, Reading::NotWatched)], at(second))
    };
    assert!(unwatched(&mut tracker, 610).is_empty());
    assert!(unwatched(&mut tracker, 700).is_empty());
    // Back later with the same problem: a new baseline, so no repeat.
    let back = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(800));
    assert!(back.is_empty(), "{back:?}");
}

#[test]
fn a_repointed_context_shares_no_history() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let mut moved = connected(PROD);
    moved.generation = 2;
    moved.definition = 2;
    moved.info.server = Some("https://other.example:6443".into());
    // The new cluster's first check is a baseline: nothing about the old one is reported.
    let sent = feed(&mut tracker, &moved, vec![bad_node(PROD, "n1")], at(610));
    assert!(sent.is_empty(), "{sent:?}");
}

#[test]
fn turning_off_and_on_does_not_replay_a_backlog() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let bad = snapshot(
        PROD,
        vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")],
        at(650),
    );
    let reading = Reading::Feed {
        snapshot: &bad,
        discovery: Some(&discovery),
    };
    tracker.observe(&[quiet(&prod, reading)], at(650));
    assert!(
        tracker
            .observe(&[input(&prod, reading)], at(700))
            .is_empty()
    );
    assert!(
        tracker
            .observe(&[input(&prod, reading)], at(1400))
            .is_empty()
    );
}

#[test]
fn an_alert_only_opens_the_cluster_that_raised_it() {
    let prod = connected(PROD);
    let origin = AlertOrigin::of(&prod);
    let other = connected("other");

    let clusters = [other.clone(), prod.clone()];
    let opened = check_origin(PROD, &origin, &clusters, PROD).unwrap();
    assert_eq!(opened.info.name, PROD);

    let removed = check_origin(PROD, &origin, std::slice::from_ref(&other), PROD).unwrap_err();
    assert!(removed.contains("removed"), "{removed}");

    let mut repointed = prod.clone();
    repointed.info.server = Some("https://other.example:6443".into());
    let refused = check_origin(PROD, &origin, &[repointed], PROD).unwrap_err();
    assert!(refused.contains("changed"), "{refused}");

    // A move and back keeps the URL but not the definition.
    let mut moved_back = prod.clone();
    moved_back.definition = 2;
    assert!(check_origin(PROD, &origin, &[moved_back], PROD).is_err());

    let mut recreated = prod.clone();
    recreated.generation = 2;
    assert!(check_origin(PROD, &origin, &[recreated], PROD).is_err());

    let mut paused = prod;
    paused.paused = true;
    let refused = check_origin(PROD, &origin, &[paused], PROD).unwrap_err();
    assert!(refused.contains("paused"), "{refused}");
}

#[test]
fn a_refusal_cleans_the_name_it_shows() {
    let origin = AlertOrigin::of(&connected(PROD));
    let refused = check_origin(PROD, &origin, &[], "a\n<b>").unwrap_err();
    assert!(
        !refused.contains('\n') && !refused.contains('<'),
        "{refused}"
    );
}

#[test]
fn tags_differ_between_runs_and_alerts() {
    let prod = connected(PROD);
    let (mut one, mut two) = (AlertTracker::new("1".into()), AlertTracker::new("2".into()));
    let first = raised(&mut one, &prod, "n1");
    let second = raised(&mut two, &prod, "n1");
    assert_ne!(first.tag, second.tag);
    assert!(one.find(&second.tag).is_none());
    let next = feed(
        &mut one,
        &prod,
        vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")],
        at(1300),
    );
    assert!(next.iter().all(|n| n.tag != first.tag));
}

#[test]
fn a_failed_rediscovery_vouches_for_nothing() {
    let catalog = Arc::new(complete());
    let found = |error: Option<&str>, generation| Discovered {
        discovery: Some(Arc::clone(&catalog)),
        error: error.map(str::to_owned),
        generation,
    };
    assert!(verified_discovery(Some(&found(None, 1)), 1).is_some());
    assert!(verified_discovery(Some(&found(Some("timed out"), 1)), 1).is_none());
    assert!(verified_discovery(Some(&found(None, 1)), 2).is_none());
    assert!(verified_discovery(None, 1).is_none());
}

#[test]
fn recovery_needs_a_pass_that_checked_every_kind() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    for second in [610, 800] {
        tracker.observe(&[input(&prod, Reading::Lost)], at(second));
    }
    let healthy = snapshot(PROD, Vec::new(), at(900));
    let blind = Reading::Feed {
        snapshot: &healthy,
        discovery: None,
    };
    let sent = tracker.observe(&[input(&prod, blind)], at(900));
    assert!(sent.is_empty(), "{sent:?}");
    let back = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(915));
    assert_eq!(back.len(), 1, "{back:?}");
    assert!(back[0].title.starts_with("Cluster available"));
}

#[test]
fn a_feed_gap_does_not_complete_a_resolution_cooldown() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    // Clear from 610, so the cooldown would end at 1210, inside the gap.
    assert!(feed(&mut tracker, &prod, Vec::new(), at(610)).is_empty());
    let gap = tracker.observe(&[input(&prod, Reading::NotWatched)], at(1200));
    assert!(gap.is_empty(), "{gap:?}");
    assert!(tracker.checked.is_empty(), "a gap is not checked");
    let back = feed(&mut tracker, &prod, Vec::new(), at(1215));
    assert!(back.is_empty(), "the cooldown restarts: {back:?}");
    let done = feed(&mut tracker, &prod, Vec::new(), at(1815));
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].title.starts_with("Alert resolved"));
}

#[test]
fn only_admitted_contexts_are_tracked() {
    let mut tracker = tracker();
    for index in 0..300 {
        let mut paused = connected(&format!("never-watched-{index}"));
        paused.paused = true;
        tracker.observe(&[input(&paused, Reading::Lost)], at(0));
    }
    assert!(tracker.judge.origins.is_empty());
}

#[test]
fn removing_a_context_purges_its_alerts() {
    let prod = connected(PROD);
    let other = connected("other");
    let mut tracker = tracker();
    let sent = raised(&mut tracker, &prod, "n1");
    let reading = Reading::NotWatched;
    tracker.observe(&[input(&prod, reading), input(&other, reading)], at(610));
    assert!(tracker.find(&sent.tag).is_some());
    tracker.observe(&[input(&other, reading)], at(620));
    assert!(tracker.find(&sent.tag).is_none());
    assert_eq!(tracker.recent().count(), 0);
}

#[test]
fn turning_off_cancels_what_was_on_its_way() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let sent = raised(&mut tracker, &prod, "n1");
    let calm = snapshot(PROD, Vec::new(), at(650));
    let discovery = complete();
    let reading = Reading::Feed {
        snapshot: &calm,
        discovery: Some(&discovery),
    };
    tracker.observe(&[quiet(&prod, reading)], at(650));
    assert_eq!(
        tracker.find(&sent.tag).unwrap().delivery,
        Delivery::Cancelled
    );
}

#[derive(Default)]
struct CountingSender {
    sent: AtomicUsize,
}

impl NotificationSender for CountingSender {
    fn prepare(&self) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn send(&self, _: &Notification) -> Result<(), DeliveryError> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Default)]
struct RecordingSender(std::sync::Mutex<Vec<Notification>>);

impl NotificationSender for RecordingSender {
    fn prepare(&self) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn send(&self, notification: &Notification) -> Result<(), DeliveryError> {
        self.0.lock().unwrap().push(notification.clone());
        Ok(())
    }
}

#[gpui_kit::test]
async fn sending_a_test_while_alerts_are_off_only_updates_the_test_status(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let sender = Arc::new(RecordingSender::default());
    let center = cx.update(|cx| {
        super::install_with(&t.model, sender.clone(), cx);
        cx.global::<super::Alerts>().0.clone()
    });
    let before = center.read_with(cx, |center, _| center.view_state());
    assert!(!before.enabled);
    center.update(cx, |center, cx| {
        center.send_test_notification(cx);
        center.send_test_notification(cx);
    });
    cx.run_until_parked();
    center.read_with(cx, |center, cx| {
        assert_eq!(
            super::test_status(cx),
            Some(format!("Test notification: {}", super::ACCEPTED_TEXT))
        );
        assert!(center.tracker.recent.is_empty());
        assert_eq!(center.view_state().delivery, before.delivery);
    });
    let sent = sender.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].title, "Flint test notification");
    assert_eq!(sent[0].tag, super::TEST_TAG);
}

/// Refuses every send and counts the permission requests it is asked for.
#[derive(Default)]
struct RefusingSender {
    prepared: AtomicUsize,
}

impl NotificationSender for RefusingSender {
    fn prepare(&self) -> Result<(), DeliveryError> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn send(&self, _: &Notification) -> Result<(), DeliveryError> {
        Err(DeliveryError::NotPermitted)
    }
}

#[gpui_kit::test]
async fn a_test_notification_never_asks_the_os_for_permission(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let sender = Arc::new(RefusingSender::default());
    let center = cx.update(|cx| {
        super::install_with(&t.model, sender.clone(), cx);
        cx.global::<super::Alerts>().0.clone()
    });
    center.update(cx, |center, cx| center.send_test_notification(cx));
    cx.run_until_parked();
    center.read_with(cx, |_, cx| {
        assert_eq!(
            super::test_status(cx),
            Some(format!(
                "Test notification: {}",
                DeliveryError::NotPermitted.message()
            ))
        );
    });
    assert_eq!(sender.prepared.load(Ordering::SeqCst), 0);
}

#[gpui_kit::test]
async fn settings_shows_a_granted_permission_before_the_first_alert(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::install_with(&t.model, Arc::new(CountingSender::default()), cx);
        cx.global::<super::Alerts>().0.clone()
    });
    center.update(cx, |center, cx| {
        center.permission_answered(Ok(()), cx);
    });
    center.read_with(cx, |_, cx| {
        let status = super::delivery_status(cx).unwrap();
        assert!(status.starts_with("Notifications are allowed"), "{status}");
    });
}

#[gpui_kit::test]
async fn turning_alerts_off_keeps_the_last_delivery_and_permission(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::install_with(&t.model, Arc::new(CountingSender::default()), cx);
        cx.global::<super::Alerts>().0.clone()
    });
    // Alerts were on and delivered one; the setting now reads off.
    center.update(cx, |center, cx| {
        center.enabled = true;
        center.permission = Some(Ok(()));
        center.delivery = Some(Delivery::Accepted);
        center.sync_enabled(cx);
        assert!(!center.enabled);
    });
    center.read_with(cx, |center, cx| {
        assert_eq!(center.delivery, Some(Delivery::Accepted));
        assert_eq!(center.permission, Some(Ok(())));
        assert_eq!(
            super::delivery_status(cx),
            Some(super::ACCEPTED_TEXT.to_owned())
        );
    });
    // Work that never got an answer is dropped.
    center.update(cx, |center, cx| {
        center.enabled = true;
        center.delivery = Some(Delivery::Sending);
        center.sync_enabled(cx);
        assert_eq!(center.delivery, None);
    });
}

#[gpui_kit::test]
async fn a_permission_refusal_goes_once_the_permission_is_granted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::install_with(&t.model, Arc::new(CountingSender::default()), cx);
        cx.global::<super::Alerts>().0.clone()
    });
    center.update(cx, |center, cx| {
        center.permission_answered(Err(DeliveryError::NotPermitted), cx);
        assert_eq!(
            center.delivery,
            Some(Delivery::Refused(DeliveryError::NotPermitted))
        );
        center.permission_answered(Ok(()), cx);
        assert_eq!(center.delivery, None);
    });
}

#[test]
fn a_cancelled_batch_stops_before_its_next_submission() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let one = raised(&mut tracker, &prod, "n1");
    let batch = vec![one.clone(), one.clone(), one];
    let sender = CountingSender::default();
    let answers = send_batch(
        &sender,
        &batch,
        || sender.sent.load(Ordering::SeqCst) < 1,
        |_| false,
    );
    assert_eq!(answers.len(), 1);
    assert_eq!(sender.sent.load(Ordering::SeqCst), 1);
}

#[test]
fn a_cluster_turned_off_and_on_keeps_its_batch_cancelled() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let batch = vec![raised(&mut tracker, &prod, "n1")];
    let mut muted = MutedClusters::default();
    let since = muted.turned_off.clone();

    let (off, back_on) = muted.set(HashSet::from([PROD.to_owned()]));
    assert_eq!((off, back_on), (vec![PROD.to_owned()], false));
    let (off, back_on) = muted.set(HashSet::new());
    assert!(off.is_empty() && back_on);

    let sender = CountingSender::default();
    let answers = send_batch(&sender, &batch, || true, |c| muted.blocks(c, &since));
    assert!(answers.is_empty());
    assert_eq!(sender.sent.load(Ordering::SeqCst), 0);

    // A batch started after it came back on sends.
    let since = muted.turned_off.clone();
    let answers = send_batch(&sender, &batch, || true, |c| muted.blocks(c, &since));
    assert_eq!(answers.len(), 1);
}

/// Runs passes until `done` holds, on real time: the feeds answer from a real local server.
fn pass_until(
    cx: &mut TestAppContext,
    center: &gpui_kit::Entity<AlertCenter>,
    what: &str,
    done: impl Fn(&AlertCenter) -> bool,
) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        center.update(cx, |center, cx| center.pass(cx));
        cx.executor().advance_clock(super::PASS_GAP);
        cx.run_until_parked();
        if center.read_with(cx, |center, _| done(center)) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

// covers #210
#[gpui_kit::test]
async fn a_feed_of_an_earlier_slot_is_not_read_for_the_new_one(cx: &mut TestAppContext) {
    let a = FakeApiServer::start_blocking(Options::default()).unwrap();
    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        let servers = [(&a, "a", Some("demo")), (&b, "b", Some("demo"))];
        write_kubeconfigs(&path, &servers).unwrap();
        let settings = format!(
            "desktop_notifications = true\n\n[[watched_clusters]]\ncontext = \"b\"\n\
             server = \"{}\"\n",
            b.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let deadline = std::time::Instant::now() + WAIT;
    let feed = loop {
        cx.run_until_parked();
        if let Some(feed) = t
            .model
            .read_with(cx, |model, _| model.core().telemetry("b"))
        {
            break feed;
        }
        assert!(std::time::Instant::now() < deadline, "no feed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut summary = t.model.read_with(cx, |model, _| {
        model
            .clusters
            .iter()
            .find(|cluster| cluster.info.name == "b")
            .unwrap()
            .clone()
    });
    assert_eq!(feed.generation, summary.generation);
    assert!(matches!(
        super::feed_reading(&summary, Some(&feed), None),
        Reading::Kept { .. }
    ));

    summary.generation += 1;
    let reading = super::feed_reading(&summary, Some(&feed), None);
    assert!(matches!(reading, Reading::NotWatched), "{reading:?}");
    let mut tracker = tracker();
    assert!(
        tracker
            .observe(&[input(&summary, reading)], at(0))
            .is_empty()
    );
    assert!(!tracker.checked.contains("b"), "it took a baseline");
}

// covers #210
#[gpui_kit::test]
async fn a_cluster_kept_watching_from_launch_alerts_before_it_is_selected(cx: &mut TestAppContext) {
    let a = FakeApiServer::start_blocking(Options::default()).unwrap();
    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        let servers = [(&a, "a", Some("demo")), (&b, "b", Some("demo"))];
        write_kubeconfigs(&path, &servers).unwrap();
        let settings = format!(
            "desktop_notifications = true\n\n[[watched_clusters]]\ncontext = \"b\"\n\
             server = \"{}\"\n",
            b.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let sender = Arc::new(CountingSender::default());
    let model = t.model.clone();
    let notifier = Arc::clone(&sender);
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, notifier, cx)));

    pass_until(cx, &center, "b is checked", |center| {
        center.tracker.checked.contains("b")
    });

    let jobs = Gvr::new("batch", "v1", "jobs");
    b.set_object(
        &jobs,
        serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "nightly", "namespace": "demo", "uid": "job-1",
                         "resourceVersion": "1"},
            "status": {"conditions": [{"type": "Failed", "status": "True",
                                       "reason": "BackoffLimitExceeded"}]},
        }),
    );
    b.send_watch(&jobs, WatchStep::Expired);
    pass_until(cx, &center, "b raises an alert", |center| {
        center
            .tracker
            .recent()
            .any(|r| &*r.notification.cluster == "b")
    });

    let active = t.model.read_with(cx, |model, _| {
        model.active_cluster().map(|c| c.info.name.clone())
    });
    assert_ne!(active.as_deref(), Some("b"), "it was never selected");
    assert!(b.writes().is_empty(), "{:?}", b.writes());
}

fn keep_view(status: KeepWatching) -> KeepWatchView {
    KeepWatchView {
        status,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        session: None,
        saved: status != KeepWatching::Off,
        route: Some(SERVER.into()),
        grant_route: Some(SERVER.into()),
        credential: None,
    }
}

pub(super) fn short_outage() -> AlertConfig {
    AlertConfig {
        coverage_loss_after: SignedDuration::from_secs(1),
        ..AlertConfig::default()
    }
}

#[test]
fn only_a_cluster_watching_expects_to_be_readable() {
    assert!(kept_watching(Some(&keep_view(KeepWatching::Watching))));
    for status in [KeepWatching::SignInNeeded, KeepWatching::NeedsConfirming] {
        assert!(kept_watching(Some(&keep_view(status))));
        assert!(super::super::clusters::any_watching(
            &[(PROD.to_owned(), keep_view(status))].into()
        ));
    }
    for status in [KeepWatching::Off, KeepWatching::Paused] {
        assert!(!kept_watching(Some(&keep_view(status))), "{status:?}");
    }
    assert!(!kept_watching(None));
}

#[test]
fn coverage_changes_are_listed_even_when_muted_and_forwarded_only_when_enabled() {
    let prod = connected(PROD);
    let discovery = complete();
    let healthy = snapshot(PROD, Vec::new(), at(0));
    let full = feed_of(&healthy, &discovery);
    for deliver in [true, false] {
        let mut tracker = AlertTracker::with_config("test".into(), short_outage());
        let mut pass = |reading, second| {
            tracker.observe(
                &[TrackerInput {
                    deliver,
                    ..kept(&prod, reading)
                }],
                at(second),
            )
        };
        assert!(pass(full, 0).is_empty());
        assert!(pass(Reading::SignIn, 1).is_empty());
        assert_eq!(pass(Reading::SignIn, 2).len(), usize::from(deliver));
        assert!(pass(Reading::SignIn, 3).is_empty());
        assert_eq!(pass(full, 4).len(), usize::from(deliver));
        assert!(pass(full, 5).is_empty());

        let history = tracker.incidents();
        assert_eq!(history.len(), 2);
        assert!(
            history
                .iter()
                .any(|entry| entry.body.contains("sign in again"))
        );
        let events = tracker.take_outbox();
        if deliver {
            assert!(matches!(
                &events[..],
                [
                    AlertEvent::ClusterUnavailable { .. },
                    AlertEvent::ClusterAvailable { .. }
                ]
            ));
            let payload = flint_core::alert_webhook::Payload::of(&events[0], at(2));
            assert!(payload.title.contains("Sign-in expired"));
        } else {
            assert!(events.is_empty());
        }
    }
}

#[test]
fn coverage_loss_uses_the_latest_failure_over_last_values() {
    use flint_core::alerts::CoverageLoss;
    use flint_core::telemetry::{CheckFailure, FailureCause};

    let failure = |cause| CheckFailure {
        cause,
        detail: flint_core::SafeErrorText::reduced("denied"),
    };
    let mut aged = snapshot(PROD, Vec::new(), at(0));
    for (cause, expected) in [
        (FailureCause::LoginFailed, CoverageLoss::SignIn),
        (FailureCause::Forbidden, CoverageLoss::Forbidden),
        (FailureCause::Failed, CoverageLoss::Unreachable),
    ] {
        aged.availability = Availability::CannotBeChecked(Some(failure(cause)));
        aged.kinds[0].1 = KindCheck::Current;
        assert_eq!(super::coverage_loss(&aged), expected);
        aged.kinds[0].1 = KindCheck::Failed(failure(FailureCause::LoginFailed));
        assert_eq!(super::coverage_loss(&aged), expected);
    }
}

#[test]
fn a_partial_watch_reports_denied_access_until_the_full_check_returns() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = AlertTracker::with_config("test".into(), short_outage());
    let mut partial = snapshot(PROD, Vec::new(), at(0));
    partial.availability = Availability::Partial;
    partial.kinds[0].1 = KindCheck::Failed(flint_core::telemetry::CheckFailure {
        cause: flint_core::telemetry::FailureCause::Forbidden,
        detail: flint_core::SafeErrorText::reduced("private detail"),
    });
    let input = kept(&prod, feed_of(&partial, &discovery));
    let pass = |tracker: &mut AlertTracker, second| {
        tracker.observe(std::slice::from_ref(&input), at(second))
    };
    assert!(pass(&mut tracker, 0).is_empty());
    let sent = pass(&mut tracker, 1);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].body.contains("Permission denied"));
    assert!(!sent[0].body.contains("private detail"));
    assert!(pass(&mut tracker, 2).is_empty());
    let full = snapshot(PROD, Vec::new(), at(3));
    let back = tracker.observe(&[kept(&prod, feed_of(&full, &discovery))], at(3));
    assert_eq!(back.len(), 1);
    assert!(back[0].title.starts_with("Cluster available"));
}

#[test]
fn turning_off_keep_watching_on_a_partial_cluster_reports_no_recovery_or_outage() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = AlertTracker::with_config("test".into(), short_outage());
    let mut partial = snapshot(PROD, Vec::new(), at(0));
    partial.availability = Availability::Partial;
    partial.kinds[0].1 = KindCheck::Failed(flint_core::telemetry::CheckFailure {
        cause: flint_core::telemetry::FailureCause::Forbidden,
        detail: flint_core::SafeErrorText::reduced("denied"),
    });
    partial.unchecked = vec![ProblemKind::NodeNotReady];
    let reading = feed_of(&partial, &discovery);
    assert!(tracker.observe(&[kept(&prod, reading)], at(0)).is_empty());
    assert_eq!(tracker.observe(&[kept(&prod, reading)], at(1)).len(), 1);
    // Keep Watching off: the same partial pass is no recovery.
    for second in [2, 3] {
        let sent = tracker.observe(&[input(&prod, reading)], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    }
    // The ordinary outage grace counts from the switch, not from the coverage loss.
    let mut tracker = AlertTracker::with_config("test".into(), short_outage());
    assert!(tracker.observe(&[kept(&prod, reading)], at(0)).is_empty());
    assert!(
        tracker
            .observe(&[kept(&prod, Reading::Lost)], at(0))
            .is_empty()
    );
    for second in [100, 200] {
        let sent = tracker.observe(&[input(&prod, Reading::Lost)], at(second));
        assert!(sent.is_empty(), "{second}: {sent:?}");
    }
}

#[test]
fn a_paused_status_keeps_a_live_feed_but_drops_a_lost_one() {
    let discovery = complete();
    let healthy = snapshot(PROD, Vec::new(), at(0));
    let live = feed_of(&healthy, &discovery);
    assert!(matches!(
        kept_reading(Some(KeepWatching::Paused), false, live),
        Reading::Feed { .. }
    ));
    for lost in [Reading::Lost, Reading::NotWatched] {
        assert!(matches!(
            kept_reading(Some(KeepWatching::Paused), false, lost),
            Reading::NotWatched
        ));
    }
    // A cluster really paused has no feed: `reading` sees `summary.paused` first.
    let mut paused = connected(PROD);
    paused.paused = true;
    assert!(matches!(
        kept_reading(
            Some(KeepWatching::Paused),
            false,
            reading(&paused, Some(&healthy), Some(&discovery))
        ),
        Reading::NotWatched
    ));
    assert!(matches!(
        kept_reading(Some(KeepWatching::SignInNeeded), true, Reading::Lost),
        Reading::SignIn
    ));
}

// Paused behind a kubeconfig file that can't be read, nothing is told, and the grace of an outage
// that ran before stands still. A disconnected foreground read in the background is checked.
#[test]
fn a_pause_tells_nothing_and_holds_the_grace() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    feed(&mut tracker, &prod, Vec::new(), at(0));
    tracker.observe(&[kept(&prod, Reading::Lost)], at(1));
    let mut paused = prod.clone();
    paused.paused = true;
    for second in [500, 700] {
        let input = TrackerInput {
            unsure: true,
            left: true,
            ..input(&paused, reading(&paused, None, None))
        };
        assert!(tracker.observe(&[input], at(second)).is_empty());
    }
    let disconnected = summary(PROD, ConnectionState::Disconnected);
    // The 201 seconds of the pause do not count.
    for (second, told) in [(701, 0), (801, 0), (802, 1)] {
        let sent = tracker.observe(&[kept(&disconnected, Reading::Lost)], at(second));
        assert_eq!(sent.len(), told, "{second}: {sent:?}");
    }
    let discovery = complete();
    let healthy = snapshot(PROD, Vec::new(), at(803));
    let background = reading(&disconnected, Some(&healthy), Some(&discovery));
    let back = tracker.observe(&[kept(&disconnected, background)], at(803));
    assert_eq!(back.len(), 1, "{back:?}");
    assert_eq!(tracker.incidents().len(), 2);
}

#[test]
fn a_kept_cluster_unreachable_from_launch_reports_unavailable_then_recovery() {
    let prod = summary(PROD, ConnectionState::Disconnected);
    let mut tracker = tracker();
    for second in [0, 60] {
        let sent = tracker.observe(&[kept(&prod, Reading::NotWatched)], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    }
    let sent = tracker.observe(&[kept(&prod, Reading::NotWatched)], at(600));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(&*sent[0].cluster, PROD);
    let recent = tracker.find(&sent[0].tag).expect("listed");
    assert!(matches!(
        recent.event,
        AlertEvent::ClusterUnavailable { open: 0, .. }
    ));
    let again = tracker.observe(&[kept(&prod, Reading::NotWatched)], at(900));
    assert!(again.is_empty(), "{again:?}");

    // Its first read is a baseline: the problem already there raises nothing.
    let prod = connected(PROD);
    let back = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(910));
    assert_eq!(back.len(), 1, "{back:?}");
    let recent = tracker.find(&back[0].tag).expect("listed");
    assert!(matches!(recent.event, AlertEvent::ClusterAvailable { .. }));
}

#[test]
fn a_kept_cluster_whose_feed_never_reads_it_reports_unavailable() {
    let prod = connected(PROD);
    let mut starting = snapshot(PROD, Vec::new(), at(0));
    starting.availability = Availability::Starting;
    let discovery = complete();
    let reading = Reading::Feed {
        snapshot: &starting,
        discovery: Some(&discovery),
    };
    let mut tracker = tracker();
    assert!(tracker.observe(&[kept(&prod, reading)], at(0)).is_empty());
    let sent = tracker.observe(&[kept(&prod, reading)], at(600));
    assert_eq!(sent.len(), 1, "{sent:?}");
    // The same feed of a cluster not kept watching starts nothing.
    let mut tracker = AlertTracker::new("other".to_owned());
    for second in [0, 120, 600] {
        assert!(
            tracker
                .observe(&[input(&prod, reading)], at(second))
                .is_empty()
        );
    }
}

#[test]
fn a_pending_outage_ends_when_keep_watching_is_turned_off() {
    let lost = summary(
        PROD,
        ConnectionState::Failed(flint_core::SafeErrorText::reduced("x")),
    );
    let mut tracker = tracker();
    assert!(
        tracker
            .observe(&[kept(&lost, Reading::Lost)], at(0))
            .is_empty()
    );
    for second in [60, 120, 600] {
        let sent = tracker.observe(&[input(&lost, Reading::Lost)], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    }
}

#[test]
fn an_expected_outage_restarts_after_a_pause_in_watching() {
    let prod = summary(PROD, ConnectionState::Disconnected);
    let mut tracker = tracker();
    assert!(
        tracker
            .observe(&[kept(&prod, Reading::NotWatched)], at(0))
            .is_empty()
    );
    assert!(
        tracker
            .observe(&[kept(&prod, Reading::NotWatched)], at(110))
            .is_empty()
    );
    // Watching off for a moment, then on again: the outage starts over.
    assert!(
        tracker
            .observe(&[input(&prod, Reading::NotWatched)], at(115))
            .is_empty()
    );
    assert!(!tracker.judge.origins.contains_key(PROD));
    for second in [125, 200] {
        let sent = tracker.observe(&[kept(&prod, Reading::NotWatched)], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    }
    let sent = tracker.observe(&[kept(&prod, Reading::NotWatched)], at(725));
    assert_eq!(sent.len(), 1, "{sent:?}");
}

#[test]
fn a_kept_cluster_waiting_its_first_turn_starts_its_outage_when_tried() {
    let mut queued = keep_view(KeepWatching::Watching);
    queued.waiting_turn = true;
    assert!(!kept_watching(Some(&queued)));
    let tried = keep_view(KeepWatching::Watching);

    // A slow first cluster holds the connections; the second waits its turn for five minutes.
    let second = summary("second", ConnectionState::Disconnected);
    let mut tracker = tracker();
    for at_second in [0, 120, 300] {
        let input = TrackerInput {
            turned_off: 0,
            rules: Vec::new(),
            thresholds: Thresholds::default(),
            watching: kept_watching(Some(&queued)),
            deliver: true,
            ..input(&second, Reading::NotWatched)
        };
        let sent = tracker.observe(&[input], at(at_second));
        assert!(sent.is_empty(), "{sent:?}");
    }
    // Its turn comes and it still cannot be reached: the outage runs from then.
    for at_second in [310, 400] {
        let input = TrackerInput {
            turned_off: 0,
            rules: Vec::new(),
            thresholds: Thresholds::default(),
            watching: kept_watching(Some(&tried)),
            deliver: true,
            ..input(&second, Reading::NotWatched)
        };
        let sent = tracker.observe(&[input], at(at_second));
        assert!(sent.is_empty(), "{sent:?}");
    }
    let input = TrackerInput {
        watching: kept_watching(Some(&tried)),
        deliver: true,
        ..input(&second, Reading::NotWatched)
    };
    assert_eq!(tracker.observe(&[input], at(910)).len(), 1);
}

#[test]
fn a_cluster_not_kept_watching_that_never_connects_reports_nothing() {
    let lost = summary(
        PROD,
        ConnectionState::Failed(flint_core::SafeErrorText::reduced("refused")),
    );
    let idle = summary("idle", ConnectionState::Disconnected);
    let mut tracker = tracker();
    for second in [0, 120, 600] {
        let inputs = [
            input(&lost, reading(&lost, None, None)),
            input(&idle, reading(&idle, None, None)),
        ];
        assert!(tracker.observe(&inputs, at(second)).is_empty());
    }
}

/// A center over `kind-alpha` and `kind-beta` that only the test tells anything, with no grace
/// and its history in `dir`.
async fn told_by_hand(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (
    crate::ui::support_tests::TestWorkspace,
    gpui_kit::Entity<AlertCenter>,
) {
    let t = crate::ui::support_tests::open_workspace(cx, dir).await;
    t.model.update(cx, |model, _| model.stop_core_events());
    let center = center_with_history(cx, &t, dir);
    (t, center)
}

fn center_with_history(
    cx: &mut TestAppContext,
    t: &crate::ui::support_tests::TestWorkspace,
    dir: &std::path::Path,
) -> gpui_kit::Entity<AlertCenter> {
    let model = t.model.clone();
    let store = flint_core::incident_history::IncidentStore::new(dir.to_owned());
    let sender = Arc::new(CountingSender::default());
    let center =
        cx.update(|cx| cx.new(|cx| AlertCenter::with_history(model, sender, Some(store), cx)));
    center.update(cx, |center, _| center.grace = SignedDuration::ZERO);
    center
}

/// The core's settings event with `watched` (context and grant route) saved.
fn saved_watches(watched: &[(&str, &str)]) -> flint_core::Event {
    let watched_clusters = (watched.iter())
        .map(|(context, server)| flint_core::keep_watching::WatchedCluster::new(*context, *server))
        .collect();
    flint_core::Event::SettingsChanged {
        settings: Arc::new(flint_core::Settings {
            watched_clusters,
            ..Default::default()
        }),
        error: None,
        restart_needed: false,
        trust_settled: 0,
    }
}

/// The core's list without `gone`, with `broken` files that can't be read.
fn list_without(
    cx: &mut TestAppContext,
    t: &crate::ui::support_tests::TestWorkspace,
    gone: &str,
    broken: &[&str],
) {
    let mut clusters = t.model.read_with(cx, |model, _| model.clusters.clone());
    clusters.retain(|c| c.info.name != gone);
    let snapshot = flint_core::ClustersSnapshot {
        clusters,
        errors: (broken.iter())
            .map(|path| (std::path::PathBuf::from(path), "bad".to_owned()))
            .collect(),
        ..Default::default()
    };
    t.feed(cx, flint_core::Event::ClustersChanged(Arc::new(snapshot)));
}

/// The tags of the alerts that say `cluster` can't be checked.
fn outages(center: &AlertCenter, cluster: &str) -> Vec<String> {
    (center.tracker.recent())
        .filter(|r| {
            &*r.notification.cluster == cluster
                && matches!(r.event, AlertEvent::ClusterUnavailable { .. })
        })
        .map(|r| r.id.clone())
        .collect()
}

// covers UP-124: a watched cluster whose context leaves kubeconfig is told as a coverage loss. The
// alert stays listed whatever else changes in the model, and after a restart, until its watch is
// stopped.
#[gpui_kit::test]
async fn a_watched_context_that_leaves_kubeconfig_is_told(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    t.feed(cx, saved_watches(&[("kind-beta", t.server.as_str())]));
    list_without(cx, &t, "kind-beta", &[]);
    pass_until(cx, &center, "the missing cluster is told", |center| {
        !outages(center, "kind-beta").is_empty()
    });
    let first = center.read_with(cx, |center, _| outages(center, "kind-beta").remove(0));
    let lost = |center: &AlertCenter| outages(center, "kind-beta").contains(&first);

    // The model changes, and no pass has run since.
    t.feed(
        cx,
        flint_core::Event::ActiveChanged(Some("kind-alpha".into())),
    );
    assert!(center.read_with(cx, |center, _| lost(center)), "still told");

    center
        .update(cx, |center, cx| center.save_on_quit(cx))
        .await;
    drop(center);
    let center = center_with_history(cx, &t, dir.path());
    t.model.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert!(center.read_with(cx, |center, _| lost(center)), "restarted");

    t.feed(cx, saved_watches(&[]));
    assert!(!center.read_with(cx, |center, _| lost(center)), "stopped");
}

// covers UP-124: a cluster behind a proxy that was gone before this run is known by its API server
// alone, so its own alert choice holds.
#[gpui_kit::test]
async fn a_missing_cluster_behind_a_proxy_keeps_its_own_alert_choice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    let route = "https://prod.example:6443 via http://proxy.example:3128";
    let flint_core::Event::SettingsChanged { settings, .. } = saved_watches(&[("prod", route)])
    else {
        unreachable!()
    };
    let mut settings = (*settings).clone();
    settings.cluster_alerts = vec![flint_core::settings::ClusterAlerts {
        context: "prod".into(),
        server: "https://prod.example:6443".into(),
        enabled: false,
    }];
    t.feed(
        cx,
        flint_core::Event::SettingsChanged {
            settings: Arc::new(settings),
            error: None,
            restart_needed: false,
            trust_settled: 0,
        },
    );
    pass_until(cx, &center, "it is recorded", |center| {
        !outages(center, "prod").is_empty()
    });
    center.read_with(cx, |center, _| {
        let alert = center.tracker.recent().next().unwrap();
        assert_eq!(alert.server(), Some("https://prod.example:6443"));
        assert_eq!(alert.delivery, super::Delivery::Off, "it is muted");
    });
}

fn passes(cx: &mut TestAppContext, center: &gpui_kit::Entity<AlertCenter>) {
    for _ in 0..3 {
        center.update(cx, |center, cx| center.pass(cx));
        cx.executor().advance_clock(super::PASS_GAP);
        cx.run_until_parked();
    }
}

/// The outages of `cluster` that nobody closed.
fn open_outages(center: &AlertCenter, cluster: &str) -> Vec<String> {
    (center.tracker.recent())
        .filter(|r| &*r.notification.cluster == cluster && r.is_open_outage())
        .map(|r| r.id.clone())
        .collect()
}

// covers UP-124: after a restart with a kubeconfig file that can't be read, nothing is known of a
// cluster that was gone: its alert stays open.
#[gpui_kit::test]
async fn a_restart_behind_a_broken_file_closes_no_outage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    t.feed(cx, saved_watches(&[("prod", "https://prod.example")]));
    pass_until(cx, &center, "it is told", |center| {
        !outages(center, "prod").is_empty()
    });
    let first = center.read_with(cx, |center, _| outages(center, "prod"));
    center
        .update(cx, |center, cx| center.save_on_quit(cx))
        .await;
    drop(center);

    list_without(cx, &t, "none", &["/k/broken.yaml"]);
    let center = center_with_history(cx, &t, dir.path());
    passes(cx, &center);
    let open = |cx: &mut TestAppContext| {
        center.read_with(cx, |center, _| {
            (outages(center, "prod"), open_outages(center, "prod"))
        })
    };
    assert_eq!(open(cx), (first.clone(), first.clone()));
    // Repaired, it is still gone, and still told.
    list_without(cx, &t, "none", &[]);
    passes(cx, &center);
    assert_eq!(open(cx), (first.clone(), first));
}

// covers UP-12, UP-124: while settings.toml can't be read nobody knows what is watched, so what was
// told of a missing cluster stays, and the repair tells nothing twice.
#[gpui_kit::test]
async fn a_broken_settings_file_keeps_a_missing_clusters_alert(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    t.feed(cx, saved_watches(&[("kind-beta", t.server.as_str())]));
    list_without(cx, &t, "kind-beta", &[]);
    pass_until(cx, &center, "it is told", |center| {
        !outages(center, "kind-beta").is_empty()
    });
    let first = center.read_with(cx, |center, _| outages(center, "kind-beta"));
    let flint_core::Event::SettingsChanged { settings, .. } = saved_watches(&[]) else {
        unreachable!()
    };
    let broken = flint_core::Event::SettingsChanged {
        settings,
        error: Some("bad".into()),
        restart_needed: false,
        trust_settled: 0,
    };
    for event in [broken, saved_watches(&[("kind-beta", t.server.as_str())])] {
        t.feed(cx, event);
        passes(cx, &center);
        let now = center.read_with(cx, |center, _| {
            (
                outages(center, "kind-beta"),
                open_outages(center, "kind-beta"),
            )
        });
        assert_eq!(now, (first.clone(), first.clone()));
    }
}

// covers UP-12, UP-124: a watch for this session goes on while settings.toml can't be read. Whether
// to notify is in that file, so an outage waits for it, and is told after the repair if it lasts.
#[gpui_kit::test]
async fn an_outage_while_settings_are_broken_is_told_after_the_repair(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    // Still in its grace when the file breaks.
    center.update(cx, |center, _| {
        center.grace = SignedDuration::from_secs(3600);
    });
    let mut view = keep_view(KeepWatching::Watching);
    (view.session, view.saved) = (Some(true), false);
    let views = [("kind-beta".to_owned(), view)].into();
    t.feed(cx, flint_core::Event::KeepWatchingChanged(Arc::new(views)));
    let settings = |error: Option<&str>| flint_core::Event::SettingsChanged {
        settings: Arc::default(),
        error: error.map(str::to_owned),
        restart_needed: false,
        trust_settled: 0,
    };
    passes(cx, &center);
    assert!(center.read_with(cx, |center, _| outages(center, "kind-beta").is_empty()));
    t.feed(cx, settings(Some("bad")));
    center.update(cx, |center, _| center.grace = SignedDuration::ZERO);
    passes(cx, &center);
    let while_broken = center.read_with(cx, |center, _| outages(center, "kind-beta").len());

    t.feed(cx, settings(None));
    passes(cx, &center);
    center.read_with(cx, |center, _| {
        let told: Vec<_> = (center.tracker.recent())
            .filter(|r| &*r.notification.cluster == "kind-beta")
            .map(|r| r.delivery.clone())
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_ne!(told[0], super::Delivery::Off, "it notifies");
    });
    assert_eq!(while_broken, 0, "it waited");
}

/// `kind-beta` saved as watched on its server, with `view` as the core says it.
fn watch_beta(
    cx: &mut TestAppContext,
    t: &crate::ui::support_tests::TestWorkspace,
    view: KeepWatchView,
) {
    let views = [("kind-beta".to_owned(), view)].into();
    t.feed(cx, flint_core::Event::KeepWatchingChanged(Arc::new(views)));
}

// covers UP-124: Stop Watching takes effect in the core before it is saved. A save that fails leaves
// the entry in settings.toml, and the outage is over all the same.
#[gpui_kit::test]
async fn a_stop_that_could_not_be_saved_ends_the_outage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    t.feed(cx, saved_watches(&[("kind-beta", t.server.as_str())]));
    let view = |status| KeepWatchView {
        saved: true,
        ..keep_view(status)
    };
    watch_beta(cx, &t, view(KeepWatching::Watching));
    pass_until(cx, &center, "it is told", |center| {
        !open_outages(center, "kind-beta").is_empty()
    });
    watch_beta(cx, &t, view(KeepWatching::Off));
    passes(cx, &center);
    let open = center.read_with(cx, |center, _| open_outages(center, "kind-beta"));
    assert!(open.is_empty(), "{open:?}");
}

// covers UP-124: a watch that was stopped is known to be, also while the cluster is paused behind a
// kubeconfig file that can't be read.
#[gpui_kit::test]
async fn a_stop_while_paused_ends_the_outage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    t.feed(cx, saved_watches(&[("kind-beta", t.server.as_str())]));
    watch_beta(cx, &t, keep_view(KeepWatching::Watching));
    pass_until(cx, &center, "it is told", |center| {
        !open_outages(center, "kind-beta").is_empty()
    });
    let mut clusters = t.model.read_with(cx, |model, _| model.clusters.clone());
    let beta = clusters.iter_mut().find(|c| c.info.name == "kind-beta");
    beta.unwrap().paused = true;
    let snapshot = flint_core::ClustersSnapshot {
        clusters,
        ..Default::default()
    };
    t.feed(cx, flint_core::Event::ClustersChanged(Arc::new(snapshot)));
    watch_beta(cx, &t, keep_view(KeepWatching::Paused));
    passes(cx, &center);
    let open = |cx: &mut TestAppContext| {
        center.read_with(cx, |center, _| open_outages(center, "kind-beta").len())
    };
    assert_eq!(open(cx), 1, "paused, it stays");

    t.feed(cx, saved_watches(&[]));
    watch_beta(cx, &t, keep_view(KeepWatching::Off));
    passes(cx, &center);
    assert_eq!(open(cx), 0, "stopped, it is over");
}

// covers UP-124: a watched context that points at another server is not watched until that is
// confirmed, and nobody chose that: it is told, also if that server was never checked.
#[gpui_kit::test]
async fn a_moved_watch_that_waits_to_be_confirmed_is_told(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    t.feed(
        cx,
        saved_watches(&[("kind-beta", "https://before.example")]),
    );
    let view = KeepWatchView {
        saved: true,
        route: Some("https://before.example".into()),
        grant_route: Some(t.server.clone()),
        ..keep_view(KeepWatching::NeedsConfirming)
    };
    watch_beta(cx, &t, view);
    passes(cx, &center);
    let told: Vec<String> = center.read_with(cx, |center, _| {
        (center.tracker.recent())
            .filter(|r| r.is_open_outage())
            .map(|r| r.notification.body.clone())
            .collect()
    });
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("server or proxy changed"), "{told:?}");

    // One an unreadable file only seems to have moved is not.
    let (dir, mut fallback) = (
        tempfile::tempdir().unwrap(),
        t.model.read_with(cx, |model, _| model.clusters.clone()),
    );
    for cluster in &mut fallback {
        (cluster.confirmed, cluster.paused) = (false, true);
    }
    let snapshot = flint_core::ClustersSnapshot {
        clusters: fallback,
        ..Default::default()
    };
    t.feed(cx, flint_core::Event::ClustersChanged(Arc::new(snapshot)));
    let center = center_with_history(cx, &t, dir.path());
    passes(cx, &center);
    assert!(center.read_with(cx, |center, _| outages(center, "kind-beta").is_empty()));
}

// covers UP-124: while an unrelated file can't be read, what was told of a missing cluster stays,
// and its repair tells nothing twice.
#[gpui_kit::test]
async fn an_unrelated_broken_file_keeps_a_missing_clusters_alert(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, center) = told_by_hand(cx, dir.path()).await;
    // Gone before this run, so a broken file may still define it.
    t.feed(cx, saved_watches(&[("prod", "https://prod.example")]));
    pass_until(cx, &center, "it is told", |center| {
        !outages(center, "prod").is_empty()
    });
    let first = center.read_with(cx, |center, _| outages(center, "prod"));
    for broken in [&["/k/broken.yaml"][..], &[]] {
        list_without(cx, &t, "none", broken);
        for _ in 0..3 {
            center.update(cx, |center, cx| center.pass(cx));
            cx.executor().advance_clock(super::PASS_GAP);
            cx.run_until_parked();
        }
        let now = center.read_with(cx, |center, _| outages(center, "prod"));
        assert_eq!(now, first, "broken: {broken:?}");
    }
}

// covers #210
#[gpui_kit::test]
async fn a_kept_cluster_unreachable_from_launch_raises_cluster_unavailable(
    cx: &mut TestAppContext,
) {
    let a = FakeApiServer::start_blocking(Options::default()).unwrap();
    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    // Every request to b fails from the launch on, as a cluster that cannot be reached.
    b.inject(Fault::drop_connection());
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        let servers = [(&a, "a", Some("demo")), (&b, "b", Some("demo"))];
        write_kubeconfigs(&path, &servers).unwrap();
        let settings = format!(
            "[[watched_clusters]]\ncontext = \"b\"\nserver = \"{}\"\n",
            b.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let sender = Arc::new(CountingSender::default());
    let model = t.model.clone();
    let notifier = Arc::clone(&sender);
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, notifier, cx)));
    // Shorter than any grace the settings allow, so the test needs no minute of waiting.
    center.update(cx, |center, _| {
        center.grace = SignedDuration::from_secs(1);
    });

    pass_until(cx, &center, "b reports it can't be checked", |center| {
        center.tracker.recent().any(|r| {
            &*r.notification.cluster == "b"
                && matches!(r.event, AlertEvent::ClusterUnavailable { .. })
        })
    });
    let (status, feed) = t.model.read_with(cx, |model, _| {
        (
            model.keep_watching("b").map(|view| view.status),
            model.core().telemetry("b"),
        )
    });
    assert_eq!(status, Some(KeepWatching::Watching));
    assert!(feed.is_none(), "b was never read");
    center.read_with(cx, |center, _| {
        let others: Vec<_> = center
            .tracker
            .recent()
            .filter(|r| &*r.notification.cluster != "b")
            .map(|r| r.notification.clone())
            .collect();
        assert!(others.is_empty(), "{others:?}");
        assert!(!center.tracker.checked.contains("b"));
    });
    assert!(b.writes().is_empty(), "{:?}", b.writes());
}

#[gpui_kit::test]
async fn show_alerts_dismisses_the_namespace_popover(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| super::install(&t.model, cx));
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    t.click(cx, "namespace-filter-button");
    t.wait_for_element(cx, "ns-all").await;

    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    assert!(t.find(cx, "ns-all").is_none());
    assert_eq!(t.find(cx, "alerts-view").unwrap().focused(), Some(true));
}

#[gpui_kit::test]
async fn acknowledging_in_the_inbox_updates_the_rows_and_count(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::install(&t.model, cx);
        cx.global::<super::Alerts>().0.clone()
    });
    t.connect_alpha(cx, standard_sections()).await;
    let tag = center.update(cx, |center, cx| {
        let cluster = center.model.read(cx).active_cluster().unwrap();
        let input = input(cluster, Reading::Lost);
        let event = AlertEvent::Summary(AlertSummary {
            cluster: input.cluster.clone(),
            new: 2,
            resolved: 0,
            untracked: 0,
            highest: None,
        });
        center.tracker.record(event.clone(), &input, at(600));
        let tag = center.tracker.record(event, &input, at(600)).tag;
        cx.notify();
        tag
    });
    let state = |cx: &TestAppContext| center.read_with(cx, |center, _| center.view_state());
    assert_eq!(state(cx).unacknowledged, 2);
    assert_eq!(
        t.label(cx, "alerts-menu").as_deref(),
        Some("Alerts: off here (2)")
    );
    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    t.click(cx, format!("alert-actions-{tag}"));
    for key in ["down", "down", "enter"] {
        t.press(cx, key);
    }
    let after = state(cx);
    assert_eq!(after.unacknowledged, 1);
    assert_eq!(after.recent[0].tag, tag);
    assert!(after.recent[0].acknowledged);
    assert!(!after.recent[1].acknowledged);
    // Keep the frame's actual button handler while a new incident arrives.
    let new_tag = cx
        .update_window(t.window, |_, window, cx| {
            use gpui_kit::{
                InputEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
            };
            window.render_frame(cx);
            let position = window.find("alerts-ack-all").bounds().center();
            let modifiers = Modifiers::default();
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
            let tag = center.update(cx, |center, cx| {
                let cluster = center.model.read(cx).active_cluster().unwrap();
                let input = input(cluster, Reading::Lost);
                let event = AlertEvent::Summary(AlertSummary {
                    cluster: input.cluster.clone(),
                    new: 1,
                    resolved: 0,
                    untracked: 0,
                    highest: None,
                });
                center.tracker.record(event, &input, at(601)).tag
            });
            // Dispatch against the existing frame, without a test helper redrawing first.
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            tag
        })
        .unwrap();
    cx.run_until_parked();
    let after = state(cx);
    assert_eq!(after.unacknowledged, 1);
    assert_eq!(after.recent[0].tag, new_tag);
    assert!(!after.recent[0].acknowledged);
    assert!(after.recent[1..].iter().all(|r| r.acknowledged));

    t.dispatch(
        cx,
        "workspace::AcknowledgeAllAlerts",
        serde_json::Value::Null,
    )
    .unwrap();
    let after = state(cx);
    assert_eq!(after.unacknowledged, 0);
    assert!(after.recent.iter().all(|r| r.acknowledged));
    assert_eq!(t.label(cx, "alerts-menu").as_deref(), Some("Alerts: off"));
}

#[gpui_kit::test]
async fn investigate_copies_a_plain_prompt_for_any_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, standard_sections()).await;
    cx.run_until_parked();
    let model = t.model.clone();
    let center = cx.update(|cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("before".to_owned()));
        cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx))
    });
    let tag = center.update(cx, |center, cx| {
        let summary = center.model.read(cx).active_cluster().unwrap().clone();
        let event = AlertEvent::Summary(AlertSummary {
            cluster: Arc::from("kind-alpha"),
            new: 2,
            resolved: 0,
            untracked: 0,
            highest: Some(ProblemSeverity::Critical),
        });
        let input = TrackerInput {
            unsure: false,
            untold: false,
            provisional: false,
            left: false,
            turned_off: 0,
            rules: Vec::new(),
            thresholds: Thresholds::default(),
            cluster: Arc::from("kind-alpha"),
            origin: AlertOrigin::of(&summary),
            label: "kind-alpha".to_owned(),
            reading: Reading::NotWatched,
            watching: false,
            deliver: true,
        };
        center.tracker.record(event, &input, at(600)).tag
    });

    center.update(cx, |center, cx| center.investigate(&tag, cx));
    // Copied once the core answers the activation, on its own runtime.
    cx.wait_for(t.window, WAIT, |_, cx| {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|text| text != "before")
    })
    .await;

    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();
    assert!(copied.contains("cluster: \"kind-alpha\""), "{copied}");
    assert!(copied.contains("do not change anything"), "{copied}");
}

#[test]
fn a_menu_row_keeps_the_whole_label() {
    let label = format!("{}-suffix [2]", "x".repeat(50));
    let notification = Notification {
        title: format!("Critical alert: {label}"),
        body: "y".repeat(200),
        cluster: Arc::from(PROD),
        tag: String::new(),
    };
    assert!(menu_row(&notification).contains(&label));
}

// covers UP-124: a list has the room for a whole problem and its workload, however long.
#[test]
fn a_menu_row_keeps_the_whole_problem() {
    let body = "Container keeps crashing and restarting: shop/Deployment/notifications-sender";
    let notification = Notification {
        title: "Critical alert: prod".into(),
        body: body.into(),
        cluster: Arc::from(PROD),
        tag: String::new(),
    };
    assert_eq!(
        menu_row(&notification),
        format!("Critical alert: prod: {body}")
    );
}

#[test]
fn eviction_prefers_the_oldest_acknowledged_then_non_raised_then_raised_alert() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let event = tracker.find(&first.tag).unwrap().event.clone();
    let input = input(&prod, Reading::Lost);
    let recovery = AlertEvent::ClusterAvailable {
        cluster: input.cluster.clone(),
    };
    let older_recovery = tracker.record(recovery.clone(), &input, at(600));
    let newer_recovery = tracker.record(recovery, &input, at(600));
    let older_ack = tracker.record(event.clone(), &input, at(600));
    let newer_ack = tracker.record(event.clone(), &input, at(600));
    tracker.acknowledge(&newer_ack.tag);
    tracker.acknowledge(&older_ack.tag);
    while tracker.recent.len() < MAX_INCIDENTS {
        tracker.record(event.clone(), &input, at(600));
    }

    for next in [older_ack, newer_ack, older_recovery, newer_recovery, first] {
        assert!(tracker.find(&next.tag).is_some());
        tracker.record(event.clone(), &input, at(600));
        assert!(tracker.find(&next.tag).is_none());
        assert_eq!(tracker.recent.len(), MAX_INCIDENTS);
    }
}

#[test]
fn trimming_preserves_the_resolution_between_raises() {
    use flint_core::alerts::AlertSubject;

    let prod = connected(PROD);
    let input = quiet(&prod, Reading::Lost);
    let mut tracker = tracker();
    let node = |name: &str| {
        alert_for(
            AlertSubject::Node { name: name.into() },
            ProblemKind::NodeNotReady,
        )
    };
    let filler = node("other");
    tracker.record(filler.clone(), &input, at(0));
    tracker.record(filler.clone(), &input, at(0));
    let event = node("n1");
    let AlertEvent::Raised(alert) = event.clone() else {
        unreachable!()
    };
    tracker.record(event.clone(), &input, at(1));
    let resolved = tracker.record(AlertEvent::Resolved(alert), &input, at(2));
    tracker.record(event, &input, at(3));
    while tracker.recent.len() < MAX_INCIDENTS {
        tracker.record(filler.clone(), &input, at(4));
    }
    for acknowledged in [false, true] {
        if acknowledged {
            assert!(tracker.acknowledge(&resolved.tag));
        }
        tracker.record(filler.clone(), &input, at(4));
        let incidents = tracker.incidents();
        assert_eq!(incidents.len(), MAX_INCIDENTS);
        let history_at = |second| {
            incidents
                .iter()
                .find(|i| i.at == at(second))
                .unwrap()
                .history
        };
        assert_eq!(history_at(1).resolved_at, Some(at(2)));
        assert_eq!(history_at(3).recurrence_count, 1);
    }
}

pub(super) fn feed_of<'a>(
    snapshot: &'a TelemetrySnapshot,
    discovery: &'a ClusterDiscovery,
) -> Reading<'a> {
    Reading::Feed {
        snapshot,
        discovery: Some(discovery),
    }
}

/// [`input`] of a cluster whose notifications are off.
pub(super) fn quiet<'a>(cluster: &ClusterSummary, reading: Reading<'a>) -> TrackerInput<'a> {
    TrackerInput {
        deliver: false,
        ..input(cluster, reading)
    }
}

#[test]
fn a_cluster_with_alerts_off_is_recorded_but_not_sent() {
    let prod = connected(PROD);
    let id = prod.info.name.clone();
    let discovery = complete();
    let mut tracker = tracker();
    let read = |snapshot| feed_of(snapshot, &discovery);
    let calm = snapshot(&id, Vec::new(), at(0));
    assert!(
        tracker
            .observe(&[quiet(&prod, read(&calm))], at(0))
            .is_empty()
    );
    let bad = snapshot(&id, vec![bad_node(&id, "n1")], at(600));
    let sent = tracker.observe(&[quiet(&prod, read(&bad))], at(600));
    assert!(sent.is_empty(), "nothing is sent: {sent:?}");

    let listed: Vec<_> = tracker.recent().collect();
    assert_eq!(listed.len(), 1, "the incident is in the inbox");
    assert_eq!(listed[0].delivery, Delivery::Off);
    assert!(!listed[0].acknowledged);
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn a_cluster_with_alerts_off_shares_no_summary_with_clusters_that_notify() {
    let clusters: Vec<ClusterSummary> = (0..8).map(|n| connected(&format!("c{n}"))).collect();
    let discovery = complete();
    let mut tracker = tracker();
    let pass = |tracker: &mut AlertTracker, nodes: usize, now: Timestamp| {
        let snapshots: Vec<TelemetrySnapshot> = clusters
            .iter()
            .map(|c| {
                let id = &c.info.name;
                let problems = (0..nodes).map(|n| bad_node(id, &format!("n{n}"))).collect();
                snapshot(id, problems, now)
            })
            .collect();
        let inputs: Vec<TrackerInput<'_>> = clusters
            .iter()
            .zip(&snapshots)
            .enumerate()
            .map(|(n, (c, s))| {
                let reading = Reading::Feed {
                    snapshot: s,
                    discovery: Some(&discovery),
                };
                // The first cluster has alerts off.
                if n == 0 {
                    quiet(c, reading)
                } else {
                    input(c, reading)
                }
            })
            .collect();
        tracker.observe(&inputs, now)
    };
    assert!(pass(&mut tracker, 0, at(0)).is_empty());
    let sent = pass(&mut tracker, 1, at(600));
    assert!(!sent.is_empty());
    assert!(
        sent.iter().all(|n| &*n.cluster != "c0"),
        "nothing about the quiet cluster is sent: {sent:?}"
    );
    assert!(
        tracker
            .recent()
            .any(|r| &*r.notification.cluster == "c0" && r.delivery == Delivery::Off),
        "its incident is listed"
    );
}

#[test]
fn turning_alerts_on_again_notifies_new_incidents_from_a_new_baseline() {
    let prod = connected(PROD);
    let id = prod.info.name.clone();
    let discovery = complete();
    let mut tracker = tracker();
    let read = |snapshot| feed_of(snapshot, &discovery);
    let calm = snapshot(&id, Vec::new(), at(0));
    tracker.observe(&[quiet(&prod, read(&calm))], at(0));
    let bad = snapshot(&id, vec![bad_node(&id, "n1")], at(600));
    tracker.observe(&[quiet(&prod, read(&bad))], at(600));
    assert_eq!(tracker.recent().count(), 1);

    // On again: what is broken now is the baseline, and a different node notifies.
    assert!(
        tracker
            .observe(&[input(&prod, read(&bad))], at(700))
            .is_empty()
    );
    let worse = snapshot(&id, vec![bad_node(&id, "n1"), bad_node(&id, "n2")], at(800));
    let sent = tracker.observe(&[input(&prod, read(&worse))], at(800));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        tracker.recent().count(),
        2,
        "the earlier entry stays listed"
    );
}

#[test]
fn a_batch_skips_a_cluster_muted_while_it_is_sent() {
    let note = |cluster: &str, tag: &str| Notification {
        title: "t".into(),
        body: "b".into(),
        cluster: Arc::from(cluster),
        tag: tag.into(),
    };
    let sender = RecordingSender::default();
    let batch = [note("off", "1"), note(PROD, "2")];
    let answers = send_batch(&sender, &batch, || true, |cluster| cluster == "off");
    assert_eq!(answers.len(), 1);
    assert_eq!(*sender.0.lock().unwrap(), [batch[1].clone()]);
}

#[test]
fn delivery_records_the_refusal_and_the_list_is_bounded() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let sent = raised(&mut tracker, &prod, "n1");
    assert_eq!(tracker.find(&sent.tag).unwrap().delivery, Delivery::Sending);
    tracker.delivered(&sent.tag, Delivery::Refused(DeliveryError::NotPermitted));
    let recorded = &tracker.find(&sent.tag).unwrap().delivery;
    assert_eq!(recorded.state(), "not_permitted");
    assert!(recorded.text().starts_with("Not delivered"));
    assert!(!Delivery::Accepted.text().contains("shown"));

    let input = input(&prod, Reading::Lost);
    for _ in 0..MAX_INCIDENTS + 5 {
        tracker.record(
            AlertEvent::ClusterAvailable {
                cluster: Arc::from(PROD),
            },
            &input,
            at(600),
        );
    }
    assert_eq!(tracker.recent().count(), MAX_INCIDENTS);
}

#[test]
fn a_disconnected_cluster_tells_how_to_connect_it_and_what_was_not_done() {
    use flint_core::handle::ActivationRefused;
    let open = super::refusal_text(ActivationRefused::Disconnected, "prod", false);
    assert!(open.contains("was not opened"), "{open}");
    assert!(open.contains("Select it in the sidebar"), "{open}");
    let prompt = super::refusal_text(ActivationRefused::Disconnected, "prod", true);
    assert!(prompt.contains("prompt was not copied"), "{prompt}");
    assert!(prompt.contains("Select it in the sidebar"), "{prompt}");
    assert!(!prompt.contains("not opened"), "{prompt}");
}

// An alert opened, then another navigation: the alert's activation answered late shows nothing,
// and the selection goes back to what the person chose meanwhile.
#[gpui_kit::test]
async fn a_stale_alert_click_does_not_override_a_later_navigation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-beta").await;
    let model = t.model.clone();
    let center =
        cx.update(|cx| cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx)));
    let tag = center.update(cx, |center, cx| {
        let summary = center
            .model
            .read(cx)
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-alpha")
            .unwrap()
            .clone();
        let event = AlertEvent::Summary(AlertSummary {
            cluster: Arc::from("kind-alpha"),
            new: 1,
            resolved: 0,
            untracked: 0,
            highest: Some(ProblemSeverity::Critical),
        });
        let input = TrackerInput {
            unsure: false,
            untold: false,
            provisional: false,
            left: false,
            turned_off: 0,
            rules: Vec::new(),
            thresholds: Thresholds::default(),
            cluster: Arc::from("kind-alpha"),
            origin: AlertOrigin::of(&summary),
            label: "kind-alpha".to_owned(),
            reading: Reading::NotWatched,
            watching: false,
            deliver: true,
        };
        center.tracker.record(event, &input, at(600)).tag
    });
    center.update(cx, |center, cx| center.open(&tag, cx));
    // The person navigates before the answer: a pick of kind-beta.
    t.model.update(cx, |model, _| {
        model.navigation_epoch += 1;
        let beta = model
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        model.picked = Some(super::PickedCluster {
            name: "kind-beta".into(),
            pin: beta.read_pin(),
            generation: beta.generation,
            at: model.navigation_epoch,
        });
    });
    cx.run_until_parked();
    let wanted = center.read_with(cx, |center, _| center.wanted_overview().cloned());
    assert_eq!(wanted, None, "no overview for a stale click");
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .active_cluster()
            .is_some_and(|c| c.info.name == "kind-beta")
    })
    .await;
}

#[test]
fn a_refusal_for_investigate_says_the_prompt_was_not_copied() {
    use flint_core::handle::ActivationRefused;
    for refused in [
        ActivationRefused::Removed,
        ActivationRefused::Changed,
        ActivationRefused::Paused,
    ] {
        let prompt = super::refusal_text(refused, "prod", true);
        assert!(prompt.contains("prompt was not copied"), "{prompt}");
        assert!(!prompt.contains("opened"), "{prompt}");
    }
    let open = super::refusal_text(ActivationRefused::Paused, "prod", false);
    assert!(open.contains("was not opened"), "{open}");
}

// An alert for a cluster outside the open set, clicked, then Show Cluster Set List before the
// reply: the click is cancelled, and the cluster it moves to must not close the set.
#[gpui_kit::test]
async fn a_cancelled_alert_click_does_not_close_the_open_set(cx: &mut TestAppContext) {
    use super::super::support_tests::kubeconfig_yaml;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", servers.refused.as_str()),
            ("kind-gamma", servers.refused.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await;
    let null = serde_json::Value::Null;
    // `kind-alpha` is selected, and the set opens over it.
    t.activate(cx, "kind-alpha").await;
    t.dispatch(cx, "cluster_sets::ToggleClusterPicking", null.clone())
        .unwrap();
    for cluster in ["kind-alpha", "kind-beta"] {
        t.dispatch(
            cx,
            "cluster_sets::TogglePickedCluster",
            serde_json::json!({ "cluster": cluster }),
        )
        .unwrap();
    }
    t.dispatch(cx, "cluster_sets::OpenPickedClusters", null.clone())
        .unwrap();
    t.wait_for_element(cx, "cluster-set-view").await;
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", null.clone())
        .unwrap();
    let model = t.model.clone();
    let center =
        cx.update(|cx| cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx)));
    cx.update(|cx| cx.set_global(super::Alerts(center.clone())));
    let tag = center.update(cx, |center, cx| {
        let summary = center
            .model
            .read(cx)
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-gamma")
            .unwrap()
            .clone();
        let event = AlertEvent::Summary(AlertSummary {
            cluster: Arc::from("kind-gamma"),
            new: 1,
            resolved: 0,
            untracked: 0,
            highest: Some(ProblemSeverity::Critical),
        });
        let input = TrackerInput {
            unsure: false,
            untold: false,
            provisional: false,
            left: false,
            turned_off: 0,
            rules: Vec::new(),
            thresholds: Thresholds::default(),
            cluster: Arc::from("kind-gamma"),
            origin: AlertOrigin::of(&summary),
            label: "kind-gamma".to_owned(),
            reading: Reading::NotWatched,
            watching: false,
            deliver: true,
        };
        center.tracker.record(event, &input, at(600)).tag
    });
    // The person navigates (Show Cluster Set List) before the core answers: the model moves to
    // the alert's cluster with the click already cancelled.
    center.update(cx, |center, cx| {
        center.open(&tag, cx);
        center
            .model
            .update(cx, |model, _| model.navigation_epoch += 1);
    });
    let watched = center.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        watched.read(cx).activating.is_empty()
    })
    .await;
    cx.run_until_parked();
    assert!(
        t.workspace.read_with(cx, |ws, _| ws.set_is_open_for_test()),
        "the set stayed open"
    );
}

// covers UP-133: an HPA that cannot scale on a cluster kept watching raises an alert naming it,
// after the cluster's first check took its baseline.
#[gpui_kit::test]
async fn an_hpa_that_cannot_scale_raises_an_alert(cx: &mut TestAppContext) {
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        write_kubeconfigs(&path, &[(&server, "b", Some("demo"))]).unwrap();
        let settings = format!(
            "desktop_notifications = true\n\n[[watched_clusters]]\ncontext = \"b\"\n\
             server = \"{}\"\n",
            server.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let sender = Arc::new(CountingSender::default());
    let model = t.model.clone();
    let notifier = Arc::clone(&sender);
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, notifier, cx)));
    pass_until(cx, &center, "b is checked", |center| {
        center.tracker.checked.contains("b")
    });

    let hpas = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    server.set_object(
        &hpas,
        serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "blind-hpa", "namespace": "demo", "uid": "hpa-1",
                         "resourceVersion": "1"},
            "spec": {"minReplicas": 1, "maxReplicas": 5,
                     "scaleTargetRef": {"kind": "Deployment", "name": "web"}},
            "status": {"desiredReplicas": 1, "conditions": [{
                "type": "ScalingActive", "status": "False",
                "reason": "FailedGetResourceMetric",
                "lastTransitionTime": "2020-01-01T00:00:00Z"}]},
        }),
    );
    server.send_watch(&hpas, WatchStep::Expired);
    pass_until(cx, &center, "b raises an alert", |center| {
        center
            .tracker
            .recent()
            .any(|r| &*r.notification.cluster == "b" && r.notification.body.contains("blind-hpa"))
    });
    assert!(server.writes().is_empty(), "{:?}", server.writes());
}

// covers UP-136: a ScaledObject whose HPA sits at its maximum, on a cluster kept watching that
// serves KEDA, raises one alert naming the ScaledObject, not its HPA.
#[gpui_kit::test]
async fn a_scaled_object_at_its_maximum_raises_one_alert(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::fixtures::{FIXTURES_DIR, copy_with_keda, scaled_objects};

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_keda(std::path::Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_blocking(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        write_kubeconfigs(&path, &[(&server, "b", Some("demo"))]).unwrap();
        let settings = format!(
            "desktop_notifications = true\n\n[[watched_clusters]]\ncontext = \"b\"\n\
             server = \"{}\"\n",
            server.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let sender = Arc::new(CountingSender::default());
    let model = t.model.clone();
    let notifier = Arc::clone(&sender);
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, notifier, cx)));
    pass_until(cx, &center, "b is checked", |center| {
        center.tracker.checked.contains("b")
    });

    server.set_object(
        &scaled_objects(),
        serde_json::json!({
            "apiVersion": "keda.sh/v1alpha1",
            "kind": "ScaledObject",
            "metadata": {"name": "busy-scaler", "namespace": "demo", "uid": "so-1",
                         "resourceVersion": "1"},
            "spec": {"scaleTargetRef": {"name": "web"}},
            "status": {"conditions": [
                {"type": "Ready", "status": "True", "reason": "ScaledObjectReady"}]},
        }),
    );
    let hpas = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    server.set_object(
        &hpas,
        serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "keda-hpa-busy-scaler", "namespace": "demo", "uid": "hpa-1",
                         "resourceVersion": "1",
                         "ownerReferences": [{"apiVersion": "keda.sh/v1alpha1",
                                              "kind": "ScaledObject", "name": "busy-scaler",
                                              "uid": "so-1", "controller": true}]},
            "spec": {"minReplicas": 1, "maxReplicas": 5,
                     "scaleTargetRef": {"kind": "Deployment", "name": "web"}},
            "status": {"desiredReplicas": 5, "conditions": [{
                "type": "ScalingLimited", "status": "True", "reason": "TooManyReplicas",
                "lastTransitionTime": "2020-01-01T00:00:00Z"}]},
        }),
    );
    server.send_watch(&scaled_objects(), WatchStep::Expired);
    server.send_watch(&hpas, WatchStep::Expired);
    pass_until(cx, &center, "b raises an alert", |center| {
        center
            .tracker
            .recent()
            .any(|r| &*r.notification.cluster == "b" && r.notification.body.contains("busy-scaler"))
    });
    let about_b = center.read_with(cx, |center, _| {
        center
            .tracker
            .recent()
            .filter(|r| &*r.notification.cluster == "b")
            .map(|r| r.notification.body.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(about_b.len(), 1, "{about_b:?}");
    assert!(about_b[0].contains("ScaledObject"), "{about_b:?}");
    assert!(!about_b[0].contains("keda-hpa"), "{about_b:?}");
    assert!(server.writes().is_empty(), "{:?}", server.writes());
}

// covers UP-137: a NodePool whose NodeClass is not ready, on a cluster kept watching that serves
// Karpenter, raises an alert naming the NodePool.
#[gpui_kit::test]
async fn a_node_pool_that_cannot_launch_nodes_raises_an_alert(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::fixtures::{FIXTURES_DIR, copy_with_karpenter, node_pools};

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_karpenter(std::path::Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_blocking(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        write_kubeconfigs(&path, &[(&server, "b", Some("demo"))]).unwrap();
        let settings = format!(
            "desktop_notifications = true\n\n[[watched_clusters]]\ncontext = \"b\"\n\
             server = \"{}\"\n",
            server.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let sender = Arc::new(CountingSender::default());
    let model = t.model.clone();
    let notifier = Arc::clone(&sender);
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, notifier, cx)));
    pass_until(cx, &center, "b is checked", |center| {
        center.tracker.checked.contains("b")
    });

    let since = "2020-01-01T00:00:00Z";
    server.set_object(
        &node_pools(),
        serde_json::json!({
            "apiVersion": "karpenter.sh/v1",
            "kind": "NodePool",
            "metadata": {"name": "gpu-pool", "uid": "np-1", "resourceVersion": "1"},
            "spec": {"limits": {"cpu": "100"}},
            "status": {"conditions": [
                {"type": "Ready", "status": "False", "reason": "NodeClassReady",
                 "lastTransitionTime": since},
                {"type": "NodeClassReady", "status": "False", "reason": "NodeClassNotFound",
                 "lastTransitionTime": since}]},
        }),
    );
    server.send_watch(&node_pools(), WatchStep::Expired);
    pass_until(cx, &center, "b raises an alert", |center| {
        center
            .tracker
            .recent()
            .any(|r| &*r.notification.cluster == "b" && r.notification.body.contains("gpu-pool"))
    });
    assert!(server.writes().is_empty(), "{:?}", server.writes());
}

// covers UP-141
#[gpui_kit::test]
async fn up_141_a_kept_external_secrets_store_raises_one_alert_with_its_affected_count(
    cx: &mut TestAppContext,
) {
    use flint_core::external_secrets::EsKind;
    use flint_e2e::fake_api::fixtures::{
        FIXTURES_DIR, copy_with_external_secrets, external_secrets_gvr, external_secrets_object,
    };
    use serde_json::json;

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_external_secrets(std::path::Path::new(FIXTURES_DIR), fixtures.path(), "v1").unwrap();
    let server = FakeApiServer::start_blocking(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .unwrap();
    let external = external_secrets_gvr("v1", EsKind::ExternalSecret);
    let stores = external_secrets_gvr("v1", EsKind::SecretStore);
    let failure = json!({"conditions": [{
        "type": "Ready", "status": "False", "reason": "InvalidProviderConfig",
        "message": "sensitive provider detail",
    }]});
    for name in ["backend", "frontend"] {
        let mut object =
            external_secrets_object("v1", EsKind::ExternalSecret, name, failure.clone());
        object["spec"]["secretStoreRef"]["name"] = json!("vault");
        server.set_object(&external, object);
    }
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        write_kubeconfigs(&path, &[(&server, "b", Some("demo"))]).unwrap();
        let settings = format!(
            "desktop_notifications = true\n\n[[watched_clusters]]\ncontext = \"b\"\nserver = \"{}\"\n",
            server.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    }).await;
    let sender = Arc::new(CountingSender::default());
    let model = t.model.clone();
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, sender, cx)));
    pass_until(cx, &center, "b is checked", |center| {
        center.tracker.checked.contains("b")
    });

    server.set_object(
        &stores,
        external_secrets_object("v1", EsKind::SecretStore, "vault", failure),
    );
    server.send_watch(&stores, WatchStep::Expired);
    pass_until(cx, &center, "a grouped alert", |center| {
        center
            .tracker
            .recent()
            .any(|r| r.notification.body.contains("demo/vault"))
    });
    let alerts = center.read_with(cx, |center, _| {
        center
            .tracker
            .recent()
            .filter(|r| &*r.notification.cluster == "b")
            .map(|r| r.notification.body.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].contains("2 affected"), "{alerts:?}");
    assert!(!alerts[0].contains("sensitive provider detail"));
    assert!(server.writes().is_empty());
}

fn alert_for(subject: flint_core::alerts::AlertSubject, kind: ProblemKind) -> AlertEvent {
    AlertEvent::Raised(flint_core::alerts::Alert {
        cluster: Arc::from(PROD),
        key: flint_core::alerts::AlertKey { kind, subject },
        affected: 1,
        summary: "x",
    })
}

#[test]
fn an_alert_opens_the_object_it_is_about() {
    use super::{AlertGoal, AlertObject};
    use flint_core::alerts::AlertSubject;
    use flint_core::problems::ProblemOwner;

    let goal = |subject, kind| AlertGoal::of(&alert_for(subject, kind));
    let object = |kind: &str, namespace: Option<&str>, name: &str| {
        AlertGoal::Object(AlertObject {
            kind: kind.into(),
            namespace: namespace.map(Into::into),
            name: name.into(),
        })
    };
    assert_eq!(
        goal(
            AlertSubject::Pod {
                namespace: "demo".into(),
                name: "web-0".into()
            },
            ProblemKind::CrashLoop
        ),
        object("pods", Some("demo"), "web-0")
    );
    assert_eq!(
        goal(
            AlertSubject::Node { name: "n1".into() },
            ProblemKind::NodeNotReady
        ),
        object("nodes", None, "n1")
    );
    // A workload's pods are one alert, and it opens the workload.
    let owner = |group: &str, kind: &str| ProblemOwner {
        group: group.into(),
        kind: kind.into(),
        name: "web".into(),
    };
    assert_eq!(
        goal(
            AlertSubject::Workload {
                namespace: "demo".into(),
                owner: owner("apps", "Deployment")
            },
            ProblemKind::CrashLoop
        ),
        object("Deployment.apps", Some("demo"), "web")
    );
    assert_eq!(
        goal(
            AlertSubject::Workload {
                namespace: "demo".into(),
                owner: owner("", "ReplicationController")
            },
            ProblemKind::CrashLoop
        ),
        object("ReplicationController.v1", Some("demo"), "web")
    );
}

#[test]
fn an_alert_about_many_opens_the_list_of_problems() {
    use super::AlertGoal;
    let summary = AlertEvent::Summary(AlertSummary {
        cluster: Arc::from(PROD),
        new: 3,
        resolved: 0,
        untracked: 0,
        highest: Some(ProblemSeverity::Critical),
    });
    assert_eq!(AlertGoal::of(&summary), AlertGoal::Overview);
    let fleet = AlertEvent::FleetSummary(flint_core::alerts::FleetSummary {
        first: Arc::from(PROD),
        clusters: 2,
        new: 3,
        resolved: 0,
        untracked: 0,
        highest: None,
    });
    assert_eq!(AlertGoal::of(&fleet), AlertGoal::Fleet);
}

#[test]
fn an_incident_open_before_muting_still_reports_its_recovery_silently() {
    let prod = connected(PROD);
    let id = prod.info.name.clone();
    let discovery = complete();
    let mut tracker = tracker();
    raised(&mut tracker, &prod, "n1");
    let bad = snapshot(&id, vec![bad_node(&id, "n1")], at(650));
    let sent = tracker.observe(&[quiet(&prod, feed_of(&bad, &discovery))], at(650));
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(
        tracker.recent().count(),
        1,
        "the open incident is not raised again"
    );

    let calm = snapshot(&id, Vec::new(), at(700));
    assert!(
        tracker
            .observe(&[quiet(&prod, feed_of(&calm, &discovery))], at(700))
            .is_empty()
    );
    let calm = snapshot(&id, Vec::new(), at(1300));
    let sent = tracker.observe(&[quiet(&prod, feed_of(&calm, &discovery))], at(1300));
    assert!(sent.is_empty(), "nothing is sent while off: {sent:?}");
    let newest = tracker.recent().next().unwrap();
    assert!(
        matches!(newest.event, AlertEvent::Resolved(_)),
        "{newest:?}"
    );
    assert_eq!(newest.delivery, Delivery::Off);
}

#[test]
fn an_incident_open_while_off_reports_its_recovery_once_on() {
    let prod = connected(PROD);
    let id = prod.info.name.clone();
    let discovery = complete();
    let mut tracker = tracker();
    let calm = snapshot(&id, Vec::new(), at(0));
    tracker.observe(&[quiet(&prod, feed_of(&calm, &discovery))], at(0));
    let bad = snapshot(&id, vec![bad_node(&id, "n1")], at(600));
    tracker.observe(&[quiet(&prod, feed_of(&bad, &discovery))], at(600));
    assert_eq!(tracker.recent().count(), 1);

    // On again: the open incident is not raised a second time.
    let bad = snapshot(&id, vec![bad_node(&id, "n1")], at(700));
    let sent = tracker.observe(&[input(&prod, feed_of(&bad, &discovery))], at(700));
    assert!(sent.is_empty(), "no stale burst: {sent:?}");
    assert_eq!(tracker.recent().count(), 1);

    let calm = snapshot(&id, Vec::new(), at(800));
    assert!(
        tracker
            .observe(&[input(&prod, feed_of(&calm, &discovery))], at(800))
            .is_empty()
    );
    let calm = snapshot(&id, Vec::new(), at(1400));
    let sent = tracker.observe(&[input(&prod, feed_of(&calm, &discovery))], at(1400));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(matches!(
        tracker.find(&sent[0].tag).unwrap().event,
        AlertEvent::Resolved(_)
    ));
}

#[test]
fn a_summary_of_recoveries_alone_is_not_counted_unacknowledged() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let input = input(&prod, Reading::Lost);
    let summary = |new, untracked| {
        AlertEvent::Summary(AlertSummary {
            cluster: input.cluster.clone(),
            new,
            resolved: 3,
            untracked,
            highest: None,
        })
    };
    tracker.record(summary(0, 0), &input, at(600));
    assert_eq!(tracker.unacknowledged_count(), 0);
    tracker.record(summary(1, 0), &input, at(600));
    tracker.record(summary(0, 1), &input, at(600));
    assert_eq!(tracker.unacknowledged_count(), 2);
}

#[test]
fn a_cluster_that_left_is_no_longer_followed_as_quiet() {
    let prod = connected(PROD);
    let other = connected("other");
    let mut tracker = tracker();
    tracker.observe(
        &[quiet(&prod, Reading::Lost), quiet(&other, Reading::Lost)],
        at(0),
    );
    assert_eq!(tracker.judge.quiet.len(), 2);
    tracker.observe(&[quiet(&prod, Reading::Lost)], at(10));
    assert_eq!(tracker.judge.quiet.len(), 1);
    assert!(tracker.judge.quiet.contains(PROD));
}

#[test]
fn alerts_off_everywhere_record_incidents_and_send_nothing() {
    // `AlertCenter::pass` asks for delivery only where a cluster's alerts are on and the
    // center is enabled, so with the global setting off every input is quiet.
    let clusters: Vec<ClusterSummary> = (0..3).map(|n| connected(&format!("c{n}"))).collect();
    let discovery = complete();
    let mut tracker = tracker();
    let pass = |tracker: &mut AlertTracker, problems: usize, now: Timestamp| {
        let snapshots: Vec<TelemetrySnapshot> = clusters
            .iter()
            .map(|c| {
                let id = &c.info.name;
                let list = (0..problems)
                    .map(|n| bad_node(id, &format!("n{n}")))
                    .collect();
                snapshot(id, list, now)
            })
            .collect();
        let inputs: Vec<TrackerInput<'_>> = clusters
            .iter()
            .zip(&snapshots)
            .map(|(c, s)| quiet(c, feed_of(s, &discovery)))
            .collect();
        tracker.observe(&inputs, now)
    };
    assert!(pass(&mut tracker, 0, at(0)).is_empty());
    assert!(pass(&mut tracker, 2, at(600)).is_empty());
    assert!(
        tracker.recent().count() >= 3,
        "every cluster's incident is listed"
    );
    assert!(tracker.recent().all(|r| r.delivery == Delivery::Off));
}

#[gpui_kit::test]
async fn show_alerts_reaches_the_view_on_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    cx.update(|cx| super::install(&t.model, cx));
    t.dispatch(cx, "workspace::OpenHome", serde_json::Value::Null)
        .unwrap();
    assert!(
        t.find(cx, "alerts-menu").is_some(),
        "Home shows notification settings"
    );
    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    assert_eq!(t.find(cx, "alerts-view").unwrap().focused(), Some(true));
}

/// The history `tracker` would save, read back by a tracker of a new run.
fn restarted(tracker: &AlertTracker) -> AlertTracker {
    let dir = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(dir.path());
    store.save(1, tracker.incidents()).unwrap();
    let mut next = AlertTracker::new("next".to_owned());
    next.restore(store.load());
    next
}

#[test]
fn a_restored_alert_links_a_recording_when_its_context_arrives_late() {
    use flint_core::alerts::AlertSubject;
    use flint_core::recordings::{RecordingId, RecordingSummary, RecordingTarget};

    let prod = connected(PROD);
    let mut before = tracker();
    let event = alert_for(
        AlertSubject::Pod {
            namespace: "demo".into(),
            name: "web".into(),
        },
        ProblemKind::CrashLoop,
    );
    before.record(event, &quiet(&prod, Reading::Lost), at(600));
    let mut tracker = AlertTracker::new("next".into());
    tracker.restore(before.incidents());
    assert!(!tracker.resume(at(700), |_| None));
    assert!(tracker.resume(at(701), |_| Some(AlertOrigin::of(&prod))));
    let id = RecordingId(42);
    assert!(tracker.link_recordings(&[RecordingSummary {
        id,
        cluster: 1,
        context: PROD.into(),
        server: Some(SERVER.into()),
        namespace: "demo".into(),
        target: RecordingTarget::Pod { name: "web".into() },
        started_ms: at(599).as_millisecond(),
        ended_ms: Some(at(601).as_millisecond()),
        starred: false,
        paused: false,
        bytes: 2048,
        object: None,
        abandoned: false,
        uncaptured: Default::default(),
    }]));
    assert_eq!(tracker.incidents()[0].recording, Some(id));
}

#[test]
fn an_incident_is_listed_again_once_its_context_shows_the_same_server() {
    let prod = connected(PROD);
    let mut before = tracker();
    let sent = raised(&mut before, &prod, "n1");
    before.delivered(&sent.tag, Delivery::Accepted);
    before.acknowledge(&sent.tag);
    let mut tracker = restarted(&before);

    // Nothing shows its context yet, or only on another server: kept, not listed.
    assert!(!tracker.resume(at(700), |_| None));
    let mut elsewhere = connected(PROD);
    elsewhere.info.server = Some(format!("{SERVER}/"));
    tracker.observe(&[input(&elsewhere, Reading::NotWatched)], at(700));
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.incidents(), before.incidents());

    // Back, in a run that numbers its slots differently.
    let mut back = connected(PROD);
    (back.generation, back.definition) = (7, 9);
    tracker.observe(&[input(&back, Reading::NotWatched)], at(800));
    let listed: Vec<_> = tracker.recent().collect();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].earlier_run && listed[0].acknowledged);
    assert_eq!(listed[0].delivery, Delivery::Accepted);
    assert_eq!(listed[0].at, at(600));
    assert_eq!(listed[0].notification.title, sent.title);
    assert_eq!(listed[0].notification.body, sent.body);
    assert_ne!(listed[0].notification.tag, sent.tag);
    assert!(tracker.find(&sent.tag).is_none());
    assert_eq!(tracker.incidents(), before.incidents());
}

#[test]
fn an_incident_recorded_while_muted_survives_a_restart_and_keeps_new_ones_apart() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut before = tracker();
    let calm = snapshot(PROD, Vec::new(), at(0));
    before.observe(&[quiet(&prod, feed_of(&calm, &discovery))], at(0));
    let bad = snapshot(PROD, vec![bad_node(PROD, "n1")], at(600));
    before.observe(&[quiet(&prod, feed_of(&bad, &discovery))], at(600));

    let mut tracker = restarted(&before);
    // What is still broken is the new run's baseline, and a new problem is listed above the old.
    assert!(feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(900)).is_empty());
    let both = vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")];
    let sent = feed(&mut tracker, &prod, both, at(1000));
    assert_eq!(sent.len(), 1, "{sent:?}");
    let listed: Vec<_> = tracker.recent().collect();
    assert_eq!(listed.len(), 2);
    assert!(!listed[0].earlier_run && listed[1].earlier_run);
    assert_eq!(listed[1].delivery, Delivery::Off);
    assert_eq!(tracker.unacknowledged_count(), 2);
}

#[test]
fn a_snooze_and_an_unanswered_delivery_survive_a_restart() {
    let prod = connected(PROD);
    let mut before = tracker();
    let sent = raised(&mut before, &prod, "n1");
    assert!(before.snooze(&sent.tag, at(600), 1));
    let mut tracker = restarted(&before);
    tracker.resume(at(600), |_| Some(AlertOrigin::of(&prod)));
    assert_eq!(tracker.unacknowledged_count(), 0);
    let delivery = &tracker.recent().next().unwrap().delivery;
    assert_eq!(delivery.state(), "unknown");
    assert!(tracker.expire_snoozes(at(600 + 60 * 60)));
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn an_incident_of_an_earlier_run_acts_only_on_a_context_with_its_server() {
    let prod = connected(PROD);
    let mut before = tracker();
    raised(&mut before, &prod, "n1");
    let mut tracker = restarted(&before);
    tracker.resume(at(600), |_| Some(AlertOrigin::of(&prod)));
    let listed = tracker.recent().next().unwrap().clone();

    let mut redefined = connected(PROD);
    (redefined.generation, redefined.definition) = (3, 4);
    let now = [redefined];
    let origin = listed.origin_now(&now);
    assert!(check_origin(PROD, &origin, &now, PROD).is_ok());
    let mut repointed = connected(PROD);
    repointed.info.server = Some("https://elsewhere.example".into());
    let now = [repointed];
    let origin = listed.origin_now(&now);
    let refused = check_origin(PROD, &origin, &now, PROD).unwrap_err();
    assert!(refused.contains("changed since"), "{refused}");
    // An alert of this run holds the exact context that raised it.
    let live = before.recent().next().unwrap();
    let now = [connected(PROD)];
    assert_eq!(live.origin_now(&now), AlertOrigin::of(&prod));
    let mut redefined = connected(PROD);
    redefined.definition = 4;
    let now = [redefined];
    assert!(check_origin(PROD, &live.origin_now(&now), &now, PROD).is_err());
}

#[test]
fn a_removed_context_leaves_the_history() {
    let prod = connected(PROD);
    let mut before = tracker();
    raised(&mut before, &prod, "n1");
    let mut tracker = restarted(&before);
    tracker.resume(at(600), |_| Some(AlertOrigin::of(&prod)));
    tracker.observe(&[input(&connected("other"), Reading::NotWatched)], at(700));
    assert_eq!(tracker.incidents(), Vec::new());
}

#[test]
fn a_noisy_cluster_does_not_displace_recent_history() {
    let mut tracker = tracker();
    let other = connected("other");
    let prod = connected(PROD);
    let recovery = |cluster: &str| AlertEvent::ClusterAvailable {
        cluster: Arc::from(cluster),
    };
    tracker.record(recovery("other"), &input(&other, Reading::Lost), at(0));
    for second in 1..=250 {
        tracker.record(recovery(PROD), &input(&prod, Reading::Lost), at(second));
    }
    assert_eq!(tracker.recent().count(), 251);
    assert_eq!(tracker.incidents().len(), 251);
}

#[gpui_kit::test]
async fn the_center_saves_each_change_and_lists_it_in_the_next_run(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let history = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let open = |cx: &mut TestAppContext| {
        let (model, store) = (t.model.clone(), IncidentStore::new(history.path()));
        cx.update(|cx| {
            cx.new(|cx| {
                AlertCenter::with_history(model, Arc::new(FreedesktopSender), Some(store), cx)
            })
        })
    };
    let first = open(cx);
    first.update(cx, |center, cx| {
        let context = center.model.read(cx).clusters[0].info.name.clone();
        let tag = center.summary_alert_for_test(&context, cx);
        assert!(center.tracker.acknowledge(&tag));
        cx.notify();
    });
    cx.run_until_parked();
    let saved = flint_core::incident_history::load(history.path());
    assert_eq!(saved.len(), 1);
    assert!(saved[0].acknowledged);

    let next = open(cx);
    next.read_with(cx, |center, _| {
        let recent = center.view_state().recent;
        assert_eq!(recent.len(), 1);
        assert!(recent[0].earlier_run && recent[0].acknowledged);
    });
}

#[test]
fn a_context_removed_while_its_incidents_wait_keeps_them_unless_its_server_matched() {
    let prod = connected(PROD);
    let mut before = tracker();
    raised(&mut before, &prod, "n1");
    let other = input(&connected("other"), Reading::NotWatched);

    // Never listed in this run: it may belong to another kubeconfig.
    let mut tracker = restarted(&before);
    tracker.observe(std::slice::from_ref(&other), at(700));
    assert_eq!(tracker.incidents(), before.incidents());

    // Listed on another server, then removed: a same-named context elsewhere may still be the
    // one that raised them.
    let mut repointed = connected(PROD);
    repointed.info.server = Some("https://elsewhere.example".into());
    tracker.observe(&[input(&repointed, Reading::NotWatched)], at(800));
    assert_eq!(tracker.incidents(), before.incidents());
    tracker.observe(std::slice::from_ref(&other), at(900));
    assert_eq!(tracker.incidents(), before.incidents());

    // Listed on its own server, re-pointed, then removed: what went was not its definition. It
    // is kept, but never listed against the other server nor once its context is gone.
    tracker.observe(&[input(&prod, Reading::NotWatched)], at(1000));
    assert_eq!(tracker.recent().count(), 1);
    tracker.observe(&[input(&repointed, Reading::NotWatched)], at(1100));
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.incidents(), before.incidents());
    tracker.observe(&[input(&prod, Reading::NotWatched)], at(1150));
    assert_eq!(
        tracker.recent().count(),
        1,
        "listed again on its own server"
    );
    tracker.observe(&[input(&repointed, Reading::NotWatched)], at(1175));
    tracker.observe(std::slice::from_ref(&other), at(1200));
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.incidents(), before.incidents());

    // Listed on its own server, then removed.
    tracker.observe(&[input(&prod, Reading::NotWatched)], at(1300));
    tracker.observe(&[other], at(1400));
    assert_eq!(tracker.incidents(), Vec::new());
}

#[test]
fn a_restored_alert_whose_context_loses_its_server_leaves_the_inbox_untouched() {
    let prod = connected(PROD);
    let mut before = tracker();
    raised(&mut before, &prod, "n1");
    let mut tracker = restarted(&before);
    tracker.observe(&[input(&prod, Reading::NotWatched)], at(700));
    assert_eq!(tracker.unacknowledged_count(), 1);

    // Its cluster entry deleted: the context is still listed, with no server.
    let mut serverless = connected(PROD);
    serverless.info.server = None;
    tracker.observe(&[input(&serverless, Reading::NotWatched)], at(800));
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.unacknowledged_count(), 0, "not on the badge");
    let all = tracker.bulk_action_on_all();
    tracker.acknowledge_all(&all);
    assert_eq!(tracker.incidents(), before.incidents(), "kept as it was");

    // The context then goes: what went was not its definition, so it stays on disk.
    tracker.observe(&[input(&connected("other"), Reading::NotWatched)], at(900));
    assert_eq!(tracker.recent().count(), 0);
    assert_eq!(tracker.incidents(), before.incidents());
}

#[test]
fn removing_a_context_keeps_the_incidents_of_a_same_named_one_on_another_server() {
    // Two processes, each with a context of the same name on its own server, share the history.
    let dir = tempfile::tempdir().unwrap();
    let ours = connected(PROD);
    let mut theirs = connected(PROD);
    theirs.info.server = Some("https://elsewhere.example".into());
    let mut a = AlertTracker::new("a".to_owned());
    let mut b = AlertTracker::new("b".to_owned());
    raised(&mut a, &ours, "n1");
    raised(&mut b, &theirs, "n1");
    IncidentStore::new(dir.path())
        .save(1, a.incidents())
        .unwrap();
    IncidentStore::new(dir.path())
        .save(1, b.incidents())
        .unwrap();
    let store = IncidentStore::new(dir.path());
    let saved = store.load();
    assert_eq!(saved.len(), 2);

    // A new run of the first process lists its own and keeps the other's waiting.
    let mut next = AlertTracker::new("a2".to_owned());
    next.restore(saved);
    next.observe(&[input(&ours, Reading::NotWatched)], at(700));
    assert_eq!(next.recent().count(), 1);

    // Its context goes: only its own incident goes with it, on disk too.
    next.observe(&[input(&connected("other"), Reading::NotWatched)], at(800));
    assert_eq!(next.incidents(), b.incidents());
    store.save(1, next.incidents()).unwrap();
    assert_eq!(
        flint_core::incident_history::load(dir.path()),
        b.incidents()
    );

    // The other process still finds its incident in its next run.
    let mut later = AlertTracker::new("b2".to_owned());
    later.restore(IncidentStore::new(dir.path()).load());
    later.observe(&[input(&theirs, Reading::NotWatched)], at(900));
    assert_eq!(later.recent().count(), 1);
    assert_eq!(
        later.recent().next().unwrap().origin.pin.server,
        theirs.info.server
    );
}

#[test]
fn each_server_of_a_context_keeps_its_own_incidents() {
    let prod = connected(PROD);
    let mut repointed = connected(PROD);
    repointed.info.server = Some("https://elsewhere.example".into());
    let mut tracker = tracker();
    let recovery = || AlertEvent::ClusterAvailable {
        cluster: Arc::from(PROD),
    };
    tracker.record(recovery(), &input(&prod, Reading::Lost), at(0));
    for second in 1..=250 {
        tracker.record(recovery(), &input(&repointed, Reading::Lost), at(second));
    }
    assert_eq!(tracker.recent().count(), 251);
    assert_eq!(tracker.incidents().len(), 251);
}

#[test]
fn a_restored_incident_is_weighed_with_those_already_listed() {
    let prod = connected(PROD);
    let mut before = tracker();
    let event = || AlertEvent::ClusterAvailable {
        cluster: Arc::from(PROD),
    };
    let old = before.record(event(), &input(&prod, Reading::Lost), at(0));
    before.acknowledge(&old.tag);

    let mut tracker = restarted(&before);
    for second in 1..=MAX_INCIDENTS as i64 {
        tracker.record(event(), &input(&prod, Reading::Lost), at(second));
    }
    tracker.resume(at(700), |_| Some(AlertOrigin::of(&prod)));
    // The restored one is acknowledged, so it is the one to go, not a live one.
    assert_eq!(tracker.recent().count(), MAX_INCIDENTS);
    assert!(tracker.recent().all(|r| !r.earlier_run));
}

#[test]
fn a_snooze_that_ran_out_while_closed_is_cleared_on_restore() {
    let prod = connected(PROD);
    let mut before = tracker();
    let sent = raised(&mut before, &prod, "n1");
    assert!(before.snooze(&sent.tag, at(600), 1));
    let mut tracker = restarted(&before);
    tracker.resume(at(600 + 60 * 60), |_| Some(AlertOrigin::of(&prod)));
    assert_eq!(tracker.recent().next().unwrap().snoozed_until, None);
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[gpui_kit::test]
async fn a_notification_pushed_out_of_the_permission_queue_says_it_was_not_sent(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let model = t.model.clone();
    let center =
        cx.update(|cx| cx.new(|cx| AlertCenter::new(model, Arc::new(FreedesktopSender), cx)));
    center.update(cx, |center, cx| {
        let context = center.model.read(cx).clusters[0].info.name.clone();
        let tags = [
            center.summary_alert_for_test(&context, cx),
            center.summary_alert_for_test(&context, cx),
        ];
        // The first two wait, then others fill the queue until the first is pushed out.
        for tag in &tags {
            let notification = center.tracker.find(tag).unwrap().notification.clone();
            center.tracker.delivered(tag, Delivery::AwaitingPermission);
            center.hold(notification);
        }
        let delivery =
            |center: &AlertCenter, tag: &str| center.tracker.find(tag).unwrap().delivery.clone();
        for _ in 2..super::MAX_HELD {
            center.hold(Notification {
                title: "t".into(),
                body: "b".into(),
                cluster: Arc::from(context.as_str()),
                tag: "filler".into(),
            });
        }
        assert_eq!(center.held.len(), super::MAX_HELD);
        assert_eq!(delivery(center, &tags[0]), Delivery::AwaitingPermission);
        center.hold(Notification {
            title: "t".into(),
            body: "b".into(),
            cluster: Arc::from(context.as_str()),
            tag: "filler".into(),
        });
        assert_eq!(center.held.len(), super::MAX_HELD);
        assert_eq!(delivery(center, &tags[0]), Delivery::Dropped);
        assert_eq!(delivery(center, &tags[1]), Delivery::AwaitingPermission);
    });
}

#[test]
fn an_earlier_years_incident_says_its_year() {
    let zone = jiff::tz::TimeZone::UTC;
    let raised: Timestamp = "2026-12-31T23:05:00Z".parse().unwrap();
    let later: Timestamp = "2026-12-31T23:30:00Z".parse().unwrap();
    let next_year: Timestamp = "2027-01-01T00:30:00Z".parse().unwrap();
    assert_eq!(
        super::earlier_run_label(raised, later, &zone),
        "From an earlier run, Dec 31, 23:05"
    );
    assert_eq!(
        super::earlier_run_label(raised, next_year, &zone),
        "From an earlier run, Dec 31 2026, 23:05"
    );
}

// covers #1159: the inbox lists an alert under its cluster only while the cluster still holds the
// identity that raised it, as Open checks it. A move away and back keeps the URL, not the
// definition, so the alert is listed apart.
#[test]
fn an_alert_is_listed_under_its_cluster_only_while_open_would_accept_it() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let tag = raised(&mut tracker, &prod, "node-a").tag;
    let alert = tracker.find(&tag).unwrap();
    assert_eq!(
        source_of(alert, std::slice::from_ref(&prod)),
        Source::Cluster(PROD.into())
    );

    let mut moved_back = prod.clone();
    moved_back.definition = 2;
    assert_eq!(
        source_of(alert, std::slice::from_ref(&moved_back)),
        Source::Changed {
            context: PROD.into(),
            origin: AlertOrigin::of(&prod),
        }
    );
    assert!(check_origin(PROD, &alert.origin, &[moved_back], PROD).is_err());
    let Source::Changed { .. } = source_of(alert, &[]) else {
        panic!("a removed context's alert is listed apart");
    };
}

// #1332: Snooze from a problem row acts on the newest raise of its problem only. Once that one
// is acknowledged an older raise left unacknowledged is another incident: none is offered.
#[test]
fn a_problem_rows_snooze_never_reaches_back_to_an_older_raise() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let key = match &tracker.find(&first.tag).unwrap().event {
        AlertEvent::Raised(alert) => alert.key.clone(),
        other => panic!("{other:?}"),
    };
    assert!(feed(&mut tracker, &prod, vec![], at(610)).is_empty());
    assert!(feed(&mut tracker, &prod, vec![], at(1209)).is_empty());
    assert_eq!(
        feed(&mut tracker, &prod, vec![], at(1210)).len(),
        1,
        "resolved"
    );
    let sent = feed(&mut tracker, &prod, vec![bad_node(PROD, "n1")], at(1225));
    assert_eq!(sent.len(), 1);
    let newest = sent[0].tag.clone();
    assert_ne!(newest, first.tag);
    assert_eq!(
        tracker.problem_alert(PROD, SERVER, &key),
        Some((newest.clone(), false))
    );

    assert!(tracker.acknowledge(&newest));
    assert!(
        !tracker.find(&first.tag).unwrap().acknowledged,
        "left as it was"
    );
    assert_eq!(tracker.problem_alert(PROD, SERVER, &key), None);
}

#[gpui_kit::test]
async fn a_recovery_links_to_its_clusters_incident_history(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::install(&t.model, cx);
        cx.global::<super::Alerts>().0.clone()
    });
    let (alpha, beta, recovery) = center.update(cx, |center, cx| {
        let alpha = center.summary_alert_for_test("kind-alpha", cx);
        let beta = center.summary_alert_for_test("kind-beta", cx);
        let cluster = center
            .model
            .read(cx)
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-alpha")
            .unwrap();
        let event = AlertEvent::ClusterAvailable {
            cluster: "kind-alpha".into(),
        };
        let recovery =
            center
                .tracker
                .record(event, &input(cluster, Reading::Lost), Timestamp::now());
        (alpha, beta, recovery.tag)
    });
    t.dispatch(cx, "workspace::ShowAlerts", serde_json::Value::Null)
        .unwrap();
    t.click(cx, format!("alert-history-{recovery}"));
    assert!(t.find(cx, format!("alert-actions-{alpha}")).is_some());
    assert!(t.find(cx, format!("alert-actions-{beta}")).is_none());
    t.click(cx, "alerts-copy-handover");
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap();
    assert!(copied.contains("kind-alpha"));
    assert!(!copied.contains("kind-beta"));
    t.click(cx, "alerts-back");
    assert!(t.find(cx, format!("alert-actions-{beta}")).is_some());
}

/// 10,000 ExternalSecret targets that cannot be verified and 12,500 problems: 10,000 crash loops
/// over 2,000 Deployments, 2,000 StatefulSets in their hold-down and 500 pods of unknown owner.
pub(super) fn large_snapshot(cluster: &str, now: Timestamp) -> TelemetrySnapshot {
    use flint_core::external_secrets::{EsKind, Subject};
    use flint_core::problems::{ProblemId, ProblemOwner, ProblemSubject, WorkloadKind};
    let problem = |kind, subject, owner| Problem {
        id: ProblemId {
            cluster: Arc::from(cluster),
            kind,
            subject,
        },
        owner: Some(owner),
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    };
    let crash = |namespace: String, owner: String, pod: String| {
        let subject = ProblemSubject::Container {
            namespace,
            pod_uid: Some(format!("uid-{pod}")),
            pod,
            container: "app".into(),
        };
        let owner = ProblemOwner::workload(WorkloadKind::Deployment, &owner);
        problem(ProblemKind::CrashLoop, subject, owner)
    };
    let mut problems: Vec<Problem> = (0..10_000)
        .map(|i| {
            crash(
                "apps".into(),
                format!("web-{}", i % 2_000),
                format!("p-{i}"),
            )
        })
        .collect();
    problems.extend((0..2_000).map(|i| {
        let name = format!("db-{i}");
        let owner = ProblemOwner::workload(WorkloadKind::StatefulSet, &name);
        let subject = ProblemSubject::Workload {
            kind: WorkloadKind::StatefulSet,
            namespace: "apps".into(),
            uid: Some(format!("uid-{name}")),
            name,
        };
        problem(ProblemKind::WorkloadShort, subject, owner)
    }));
    problems.extend((0..500).map(|i| {
        let mut orphan = crash(format!("ns-{i}"), "unknown".into(), format!("orphan-{i}"));
        orphan.owner_known = false;
        orphan
    }));
    let mut snapshot = snapshot(cluster, problems, now);
    snapshot.unverified = (0..10_000)
        .map(|i| {
            flint_core::alerts::AlertKey::external_secret_target(&Subject {
                kind: EsKind::ExternalSecret,
                namespace: Some("apps".into()),
                name: format!("es-{i}"),
                uid: None,
            })
        })
        .collect();
    snapshot
}

#[test]
fn bulk_acknowledgement_skips_new_and_changed_alerts() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    let first = raised(&mut tracker, &prod, "n1");
    let action = tracker.bulk_action_on_all();
    tracker.snooze(&first.tag, at(601), 1);
    let sent = feed(
        &mut tracker,
        &prod,
        vec![bad_node(PROD, "n1"), bad_node(PROD, "n2")],
        at(615),
    );
    assert_eq!(sent.len(), 1);
    tracker.acknowledge_all(&action);
    assert!(tracker.find(&first.tag).unwrap().snoozed_until.is_some());
    assert!(!tracker.find(&sent[0].tag).unwrap().acknowledged);
    let all = tracker.bulk_action_on_all();
    tracker.acknowledge_all(&all);
    assert!(
        tracker
            .recent()
            .all(|r| r.acknowledged && r.snoozed_until.is_none())
    );
}

/// The inbox of a run before, read back with the same clusters listed, and an engine that saw none
/// of it.
fn next_run(before: &AlertTracker) -> AlertTracker {
    let mut tracker = AlertTracker::new("later".to_owned());
    tracker.restore(before.incidents());
    tracker
}

#[test]
fn an_alert_of_an_earlier_run_goes_on_until_its_recovery_is_told() {
    let prod = connected(PROD);
    for still_there in [false, true] {
        let mut first_run = tracker();
        raised(&mut first_run, &prod, "n1");
        let mut tracker = next_run(&first_run);
        let problems = |there: bool| there.then(|| bad_node(PROD, "n1")).into_iter().collect();
        // Told before, so not again.
        assert!(feed(&mut tracker, &prod, problems(still_there), at(700)).is_empty());
        assert_eq!(tracker.unacknowledged_count(), 1);
        assert!(feed(&mut tracker, &prod, vec![], at(701)).is_empty());
        assert_eq!(
            tracker.unacknowledged_count(),
            1,
            "clear for too short a time"
        );
        let told = feed(&mut tracker, &prod, vec![], at(1310));
        assert_eq!(told.len(), 1, "{told:?}");
        let raise = (tracker.recent())
            .find(|r| matches!(r.event, AlertEvent::Raised(_)))
            .unwrap();
        assert_eq!(raise.recovered_at(), Some(at(1310)));
        assert_eq!(tracker.unacknowledged_count(), 0);
        // Another run after that has nothing left to tell.
        let mut later = next_run(&tracker);
        feed(&mut later, &prod, vec![], at(1400));
        assert!(feed(&mut later, &prod, vec![], at(2100)).is_empty());
    }
}

#[test]
fn an_alert_of_an_earlier_run_stays_open_while_its_cluster_cannot_be_checked() {
    let prod = connected(PROD);
    let mut first_run = tracker();
    raised(&mut first_run, &prod, "n1");
    let mut tracker = next_run(&first_run);
    for second in [700, 1400, 2100] {
        let mut unchecked = snapshot(PROD, vec![], at(second));
        unchecked.unchecked = ALL_KINDS.to_vec();
        let discovery = complete();
        let reading = Reading::Feed {
            snapshot: &unchecked,
            discovery: Some(&discovery),
        };
        assert!(
            tracker
                .observe(&[input(&prod, reading)], at(second))
                .is_empty()
        );
    }
    assert_eq!(tracker.unacknowledged_count(), 1);
}

#[test]
fn a_recovery_told_only_in_a_summary_has_an_entry_that_says_so() {
    let prod = connected(PROD);
    let mut tracker = tracker();
    feed(&mut tracker, &prod, vec![], at(0));
    let limit = AlertConfig::default().burst_limit as usize;
    // One more than one window tells, raised over two.
    let nodes = |count: usize| (0..count).map(|i| bad_node(PROD, &format!("n{i}")));
    feed(&mut tracker, &prod, nodes(limit).collect(), at(10));
    feed(&mut tracker, &prod, nodes(limit + 1).collect(), at(1000));
    assert_eq!(tracker.unacknowledged_count(), limit + 1);
    feed(&mut tracker, &prod, vec![], at(1010));
    feed(&mut tracker, &prod, vec![], at(1610));
    let recoveries = |tracker: &AlertTracker, summarised: bool| {
        (tracker.recent())
            .filter(|r| matches!(r.event, AlertEvent::Resolved(_)))
            .filter(|r| (r.delivery == Delivery::Summarised) == summarised)
            .count()
    };
    assert_eq!(recoveries(&tracker, false), limit);
    assert_eq!(recoveries(&tracker, true), 1);
    let open = (tracker.recent())
        .filter(|r| matches!(r.event, AlertEvent::Raised(_)) && r.recovered_at().is_none());
    assert_eq!(open.count(), 0);
    assert_eq!(tracker.unacknowledged_count(), 0);
}

/// A summary counts them whether or not anything is sent, so Home counts each once.
#[test]
fn what_a_summary_counts_is_known_also_with_alerts_off() {
    let prod = connected(PROD);
    let discovery = complete();
    let mut tracker = tracker();
    let limit = AlertConfig::default().burst_limit as usize;
    let mut check = |count: usize, second: i64| {
        let nodes = (0..count).map(|i| bad_node(PROD, &format!("n{i}")));
        let read = snapshot(PROD, nodes.collect(), at(second));
        let sent = tracker.observe(&[quiet(&prod, feed_of(&read, &discovery))], at(second));
        assert!(sent.is_empty(), "{sent:?}");
    };
    check(0, 0);
    check(limit, 10);
    check(limit + 1, 1000);
    check(0, 1010);
    check(0, 1610);
    let counted: Vec<_> = tracker.recent().filter(|r| r.in_summary).collect();
    assert_eq!(counted.len(), 1, "{counted:?}");
    assert!(matches!(counted[0].event, AlertEvent::Resolved(_)));
    assert_eq!(counted[0].delivery, Delivery::Off, "nothing was sent");
    // Also after a restart.
    let mut later = next_run(&tracker);
    feed(&mut later, &prod, vec![], at(1700));
    assert_eq!(later.recent().filter(|r| r.in_summary).count(), 1);
}

/// An older Flint told some recoveries only in a summary and left what they ended open.
#[test]
fn an_alert_an_older_version_left_open_ends_quietly() {
    let prod = connected(PROD);
    for still_there in [false, true] {
        let mut first_run = tracker();
        raised(&mut first_run, &prod, "n1");
        let mut saved = first_run.incidents();
        for incident in &mut saved {
            incident.notes_recovery = false;
        }
        let mut tracker = AlertTracker::new("later".to_owned());
        tracker.restore(saved);
        let problems = |there: bool| there.then(|| bad_node(PROD, "n1")).into_iter().collect();
        for (there, second) in [(still_there, 700), (false, 701), (false, 1310)] {
            let sent = feed(&mut tracker, &prod, problems(there), at(second));
            assert!(sent.is_empty(), "{sent:?}");
        }
        let raise = tracker.recent().next().unwrap();
        assert_eq!(raise.recovered_at(), Some(at(1310)));
        assert_eq!(tracker.recent().count(), 1);
        // It fails again: that is new.
        let sent = feed(&mut tracker, &prod, problems(true), at(2000));
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(tracker.unacknowledged_count(), 1);
    }
}

#[gpui_kit::test]
async fn the_last_answer_of_the_system_says_whether_alerts_are_blocked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let center = cx.update(|cx| {
        super::install_with(&t.model, Arc::new(RefusingSender::default()), cx);
        cx.global::<super::Alerts>().0.clone()
    });
    let blocked = |cx: &TestAppContext| t.model.read_with(cx, |model, _| model.alerts_blocked);
    assert_eq!(blocked(cx), None);
    // A refused test.
    center.update(cx, |center, cx| center.send_test_notification(cx));
    cx.run_until_parked();
    let refused = Some("the system does not allow notifications");
    assert_eq!(blocked(cx), refused);
    // A check that grants it, though the last delivery was refused.
    center.update(cx, |center, cx| {
        center.delivery = Some(Delivery::Refused(DeliveryError::NotPermitted));
        center.permission_answered(Ok(()), cx);
    });
    cx.run_until_parked();
    assert_eq!(blocked(cx), None);
    center.update(cx, |center, cx| {
        center.permission_answered(Err(DeliveryError::NotPermitted), cx);
    });
    cx.run_until_parked();
    assert_eq!(blocked(cx), refused);
    // A test that works.
    center.update(cx, |center, cx| {
        center.sender = Arc::new(CountingSender::default());
        center.send_test_notification(cx);
    });
    cx.run_until_parked();
    assert_eq!(blocked(cx), None);
}
