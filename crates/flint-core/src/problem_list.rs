//! One ranked problem list over the cluster data a caller already holds.
//!
//! Home supplies its kept-watching clusters. A set dashboard supplies its members and marks
//! those without problem data as uncovered. Callers apply the settling filter from
//! [`Problem::hold_down`] before building the list.

use std::cmp::Reverse;
use std::collections::HashMap;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

use crate::alerts::{AlertKey, key_of};
use crate::cluster::ClusterId;
use crate::problems::{
    Problem, ProblemDetail, ProblemKind, ProblemOwner, ProblemReason, ProblemSeverity,
    ProblemSubject, Scaler, WorkloadKind,
};

/// The most problem rows shown in a dashboard.
pub const MAX_PROBLEM_ROWS: usize = 20;

/// The available problem data for one cluster in the list's scope.
#[derive(Clone, Copy, Debug)]
pub enum ClusterInput<'a> {
    /// Current problems after settling, possibly empty.
    Covered {
        cluster: &'a str,
        problems: &'a [Problem],
    },
    /// The cluster has no problem data.
    NoData { cluster: &'a str },
}

/// A group of current problems of the same kind on one cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemRow {
    pub cluster: ClusterId,
    pub kind: ProblemKind,
    pub severity: ProblemSeverity,
    /// The affected object from the group's newest problem.
    pub subject: ProblemSubject,
    /// The alert its problems raise. It can name an owner the row does not group under.
    pub alert: AlertKey,
    /// The controller the row groups under, when known. Its namespace comes from `subject`.
    pub owner: Option<ProblemOwner>,
    /// Flint's wording for the problem represented by `subject`.
    pub summary: &'static str,
    /// The known reason from the same problem as `summary`.
    pub reason: Option<ProblemReason>,
    /// The same problem's detail, for [`ProblemRow::description`].
    pub detail: Option<ProblemDetail>,
    /// Age of the newest known start, clamped to zero for future timestamps.
    pub age: Option<SignedDuration>,
    /// Number of problems in this group, or affected ExternalSecrets for a grouped finding.
    pub count: usize,
}

impl ProblemRow {
    /// `summary` with the problem's detail, as [`Problem::description`] says it.
    pub fn description(&self) -> std::borrow::Cow<'static, str> {
        crate::problems::describe(self.summary, self.detail.as_ref())
    }
}

/// The ranked groups and coverage for the requested clusters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemList {
    /// Up to 20 groups, most severe and then newest first.
    pub rows: Vec<ProblemRow>,
    /// Number of groups before the row cap.
    pub total: usize,
    /// Number of individual problems before grouping and capping.
    pub total_problems: usize,
    /// Number of clusters with problem data, including clusters with no problems.
    pub covered_clusters: usize,
    /// Clusters without problem data, in cluster ID order.
    pub not_covered: Vec<ClusterId>,
}

/// One dashboard entry, referring to the original ranked rows so each cluster keeps
/// its own subject, including a single pod whose controller is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProblemEntry {
    Single(usize),
    Group {
        kind: WorkloadKind,
        namespace: String,
        name: String,
        members: Vec<usize>,
        watched: usize,
    },
}

impl ProblemRow {
    fn workload_key(&self) -> Option<(WorkloadKind, &str, &str)> {
        let (kind, namespace, name) = match &self.subject {
            ProblemSubject::Workload {
                kind,
                namespace,
                name,
                ..
            } => (*kind, namespace, name),
            ProblemSubject::Pod { namespace, .. } | ProblemSubject::Container { namespace, .. } => {
                let owner = self.owner.as_ref()?;
                (owner.workload_kind()?, namespace, &owner.name)
            }
            _ => return None,
        };
        (!namespace.is_empty() && !name.is_empty()).then_some((kind, namespace, name))
    }
}

impl ProblemList {
    /// Group before applying the dashboard cap. The highest-ranked member determines
    /// the group's position. UIDs identify objects only within a cluster.
    pub fn entries(&self) -> Vec<ProblemEntry> {
        let watched = self.covered_clusters + self.not_covered.len();
        let mut entries = Vec::new();
        let mut first = HashMap::new();
        let mut seen = std::collections::HashSet::new();
        for (index, row) in self.rows.iter().enumerate() {
            if let Some(key @ (kind, namespace, name)) = row.workload_key() {
                let at = *first.entry((row.kind, key)).or_insert(entries.len());
                // Two UIDs for the same name on one cluster cannot count as two
                // clusters. Keep the highest-ranked row for that member.
                if !seen.insert((at, &row.cluster)) {
                    continue;
                }
                if let Some(entry) = entries.get_mut(at) {
                    match entry {
                        ProblemEntry::Single(other) => {
                            *entry = ProblemEntry::Group {
                                kind,
                                namespace: namespace.to_owned(),
                                name: name.to_owned(),
                                members: vec![*other, index],
                                watched,
                            };
                        }
                        ProblemEntry::Group { members, .. } => members.push(index),
                    }
                    continue;
                }
            }
            entries.push(ProblemEntry::Single(index));
        }
        entries
    }
}

/// Prefer known recent starts, then undated problems, then known long-standing ones.
pub fn rank(problem: &Problem, now: Timestamp) -> impl Ord + use<> {
    let old = problem
        .since
        .is_some_and(|start| now.duration_since(start) > SignedDuration::from_secs(86_400));
    (Reverse(problem.severity()), old, Reverse(problem.since))
}

/// Group and rank the current problems from one input per cluster.
///
/// Groups use the known controller within its namespace, or the exact subject when there is no
/// known controller. They rank by severity and age (see [`rank`]), then
/// by cluster ID, problem kind and group name. The newest problem supplies the row's subject,
/// summary and reason. Equal starts are resolved by subject identity and reason code.
///
/// Each cluster ID must appear in at most one input; a repeated ID would be counted twice and
/// could appear both in the rows and in `not_covered`. This is checked in debug builds.
///
/// [`ProblemOwner`] carries no UID, so two controllers that reuse a name within one namespace
/// (a CronJob deleted and recreated while the old Jobs still fail) group together.
pub fn build<'a>(
    inputs: impl IntoIterator<Item = ClusterInput<'a>>,
    now: Timestamp,
) -> ProblemList {
    build_capped(inputs, now, MAX_PROBLEM_ROWS)
}

/// [`build`], with at most `cap` rows instead of [`MAX_PROBLEM_ROWS`]: for a caller that offers
/// to show every row. `total` counts them all either way.
pub fn build_capped<'a>(
    inputs: impl IntoIterator<Item = ClusterInput<'a>>,
    now: Timestamp,
    cap: usize,
) -> ProblemList {
    let inputs: Vec<_> = inputs.into_iter().collect();
    debug_assert!(
        {
            let mut seen = std::collections::HashSet::new();
            inputs.iter().all(|input| match input {
                ClusterInput::Covered { cluster, .. } | ClusterInput::NoData { cluster } => {
                    seen.insert(*cluster)
                }
            })
        },
        "each cluster ID must appear in at most one input"
    );
    let mut groups = HashMap::new();
    let mut total_problems = 0;
    let mut covered_clusters = 0;
    let mut not_covered = Vec::new();
    for input in inputs {
        let (cluster, problems) = match input {
            ClusterInput::Covered { cluster, problems } => (cluster, problems),
            ClusterInput::NoData { cluster } => {
                not_covered.push(cluster.to_owned());
                continue;
            }
        };
        covered_clusters += 1;
        total_problems += problems.len();
        for problem in problems {
            let subject = ObjectKey::from(&problem.id.subject);
            let target = grouping_owner(problem).map_or(subject, |owner| ObjectKey {
                name: &owner.name,
                namespace: subject.namespace,
                identity: ObjectIdentity::Owner(&owner.group, &owner.kind),
            });
            let (representative, count) = groups
                .entry((cluster, problem.kind(), target))
                .or_insert((problem, 0));
            *count += if matches!(problem.kind(), ProblemKind::ExternalSecrets(..)) {
                problem.affected
            } else {
                1
            };
            if representative_key(problem) < representative_key(representative) {
                *representative = problem;
            }
        }
    }

    let total = groups.len();
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|(key, (problem, _))| (rank(problem, now), *key));
    not_covered.sort_unstable();
    ProblemList {
        rows: groups
            .into_iter()
            .take(cap)
            .map(|((cluster, kind, _), (problem, count))| ProblemRow {
                cluster: cluster.to_owned(),
                kind,
                severity: problem.severity(),
                subject: problem.id.subject.clone(),
                alert: key_of(problem),
                owner: grouping_owner(problem).cloned(),
                summary: problem.summary(),
                reason: problem.reason,
                detail: problem.detail.clone(),
                age: problem
                    .since
                    .map(|since| now.duration_since(since).max(SignedDuration::ZERO)),
                count,
            })
            .collect(),
        total,
        total_problems,
        covered_clusters,
        not_covered,
    }
}

pub(crate) fn known_owner(problem: &Problem) -> Option<&ProblemOwner> {
    problem.owner.as_ref().filter(|_| problem.owner_known)
}

/// The controller a problem is grouped under. A node owns its static pods and is no controller
/// of theirs: two of them are two applications, each a row of its own.
fn grouping_owner(problem: &Problem) -> Option<&ProblemOwner> {
    known_owner(problem).filter(|owner| !(owner.group.is_empty() && owner.kind == "Node"))
}

fn representative_key(
    problem: &Problem,
) -> (
    Reverse<Option<Timestamp>>,
    ObjectKey<'_>,
    Option<&'static str>,
) {
    (
        Reverse(problem.since),
        ObjectKey::from(&problem.id.subject),
        problem.reason.map(ProblemReason::as_str),
    )
}

/// A group target's name sorts first. Its namespace and the rest of its identity break ties.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ObjectKey<'a> {
    name: &'a str,
    namespace: &'a str,
    identity: ObjectIdentity<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ObjectIdentity<'a> {
    Owner(&'a str, &'a str),
    Container(Option<&'a str>, &'a str),
    Pod(Option<&'a str>),
    Node(Option<&'a str>),
    Job(Option<&'a str>),
    Workload(WorkloadKind, Option<&'a str>),
    Scaler(Scaler, Option<&'a str>),
    ExternalSecrets(crate::external_secrets::EsKind, Option<&'a str>),
    HelmRelease,
    GitOps(crate::problems::GitOpsKind, Option<&'a str>),
}

impl<'a> From<&'a ProblemSubject> for ObjectKey<'a> {
    fn from(subject: &'a ProblemSubject) -> Self {
        let (name, namespace, identity) = match subject {
            ProblemSubject::Container {
                namespace,
                pod,
                pod_uid,
                container,
            } => (
                pod.as_str(),
                namespace.as_str(),
                ObjectIdentity::Container(pod_uid.as_deref(), container),
            ),
            ProblemSubject::Pod {
                namespace,
                name,
                uid,
            } => (
                name.as_str(),
                namespace.as_str(),
                ObjectIdentity::Pod(uid.as_deref()),
            ),
            ProblemSubject::Node { name, uid } => {
                (name.as_str(), "", ObjectIdentity::Node(uid.as_deref()))
            }
            ProblemSubject::Job {
                namespace,
                name,
                uid,
            } => (
                name.as_str(),
                namespace.as_str(),
                ObjectIdentity::Job(uid.as_deref()),
            ),
            ProblemSubject::Workload {
                kind,
                namespace,
                name,
                uid,
            } => (
                name.as_str(),
                namespace.as_str(),
                ObjectIdentity::Workload(*kind, uid.as_deref()),
            ),
            ProblemSubject::Scaler {
                scaler,
                namespace,
                name,
                uid,
            } => (
                name.as_str(),
                namespace.as_str(),
                ObjectIdentity::Scaler(*scaler, uid.as_deref()),
            ),
            ProblemSubject::ExternalSecrets(subject) => (
                subject.name.as_str(),
                subject.namespace.as_deref().unwrap_or_default(),
                ObjectIdentity::ExternalSecrets(subject.kind, subject.uid.as_deref()),
            ),
            ProblemSubject::GitOps {
                kind,
                name,
                namespace,
                uid,
            } => (
                name.as_str(),
                namespace.as_str(),
                ObjectIdentity::GitOps(*kind, uid.as_deref()),
            ),
            ProblemSubject::HelmRelease { namespace, name } => (
                name.as_str(),
                namespace.as_str(),
                ObjectIdentity::HelmRelease,
            ),
        };
        Self {
            name,
            namespace,
            identity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problems::ProblemId;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    fn crashing_pod(cluster: &str, namespace: &str, pod: &str, since: Option<i64>) -> Problem {
        Problem {
            id: ProblemId {
                cluster: cluster.into(),
                kind: ProblemKind::CrashLoop,
                subject: ProblemSubject::Container {
                    namespace: namespace.to_owned(),
                    pod: pod.to_owned(),
                    pod_uid: Some(pod.to_owned()),
                    container: "app".to_owned(),
                },
            },
            owner: Some(ProblemOwner::workload(WorkloadKind::Deployment, "shop")),
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: Some(ProblemReason::CrashLoopBackOff),
            since: since.map(at),
            detail: None,
        }
    }

    #[test]
    fn static_pods_of_one_node_are_rows_of_their_own() {
        let mut pods = ["etcd-n1", "scheduler-n1"].map(|pod| crashing_pod("dev", "sys", pod, None));
        for pod in &mut pods {
            pod.owner = Some(ProblemOwner {
                group: String::new(),
                kind: "Node".into(),
                name: "n1".into(),
            });
        }
        let input = ClusterInput::Covered {
            cluster: "dev",
            problems: &pods,
        };
        let list = build([input], at(0));
        assert_eq!(list.rows.len(), 2);
        assert!(list.rows.iter().all(|row| row.owner.is_none()));
        // The alert is still the one the engine raises for them.
        for row in &list.rows {
            assert_eq!(row.alert, key_of(&pods[0]));
        }
    }

    fn unready_node(name: &str, since: Option<i64>) -> Problem {
        Problem {
            id: ProblemId {
                cluster: "dev".into(),
                kind: ProblemKind::NodeNotReady,
                subject: ProblemSubject::Node {
                    name: name.to_owned(),
                    uid: None,
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            since: since.map(at),
            detail: None,
        }
    }

    fn covered<'a>(cluster: &'a str, problems: &'a [Problem]) -> ClusterInput<'a> {
        ClusterInput::Covered { cluster, problems }
    }

    #[test]
    fn one_deployment_on_three_clusters_has_three_ranked_members() {
        let deployment = |cluster: &str, since| {
            let mut problem = crashing_pod(cluster, "demo", "pod", Some(since));
            problem.id.kind = ProblemKind::WorkloadShort;
            problem.id.subject = ProblemSubject::Workload {
                kind: WorkloadKind::Deployment,
                namespace: "demo".into(),
                name: "shop".into(),
                uid: Some(format!("uid-{cluster}")),
            };
            problem.owner = None;
            problem.reason = None;
            problem
        };
        let list = build(
            [
                covered("a", &[deployment("a", 10)]),
                covered("b", &[deployment("b", 30)]),
                covered("c", &[deployment("c", 20)]),
                covered("quiet", &[]),
                ClusterInput::NoData { cluster: "waiting" },
            ],
            at(100),
        );
        assert_eq!(
            list.entries(),
            [ProblemEntry::Group {
                kind: WorkloadKind::Deployment,
                namespace: "demo".into(),
                name: "shop".into(),
                members: vec![0, 1, 2],
                watched: 5,
            }]
        );
        assert_eq!(
            list.rows
                .iter()
                .map(|row| row.cluster.as_str())
                .collect::<Vec<_>>(),
            ["b", "c", "a"]
        );
    }

    #[test]
    fn one_crashing_pod_per_cluster_groups_by_known_controller_and_namespace() {
        let list = build(
            [
                covered("a", &[crashing_pod("a", "demo", "shop-a", Some(90))]),
                covered("b", &[crashing_pod("b", "demo", "shop-b", Some(70))]),
                covered("c", &[crashing_pod("c", "other", "shop-c", Some(80))]),
            ],
            at(100),
        );
        assert_eq!(
            list.entries(),
            [
                ProblemEntry::Group {
                    kind: WorkloadKind::Deployment,
                    namespace: "demo".into(),
                    name: "shop".into(),
                    members: vec![0, 2],
                    watched: 3,
                },
                ProblemEntry::Single(1),
            ]
        );
    }

    #[test]
    fn one_cluster_or_different_kinds_stay_single() {
        let a = crashing_pod("a", "demo", "shop-a", None);
        let mut b = crashing_pod("b", "demo", "shop-b", None);
        assert_eq!(
            build([covered("a", std::slice::from_ref(&a))], at(100)).entries(),
            [ProblemEntry::Single(0)]
        );
        b.id.kind = ProblemKind::ImagePull;
        let list = build([covered("a", &[a]), covered("b", &[b])], at(100));
        assert_eq!(
            list.entries(),
            [ProblemEntry::Single(0), ProblemEntry::Single(1)]
        );
    }

    // A caller that offers every row asks for a larger cap: the order and the total are the same.
    #[test]
    fn a_larger_cap_keeps_every_row_in_the_same_order() {
        let nodes: Vec<_> = (0..MAX_PROBLEM_ROWS as i64 + 4)
            .map(|n| unready_node(&format!("node-{n:02}"), Some(n)))
            .collect();
        let capped = build([covered("dev", &nodes)], at(1000));
        let all = build_capped([covered("dev", &nodes)], at(1000), usize::MAX);
        assert_eq!(capped.rows.len(), MAX_PROBLEM_ROWS);
        assert_eq!(all.rows.len(), MAX_PROBLEM_ROWS + 4);
        assert_eq!(capped.total, all.total);
        assert_eq!(capped.rows[..], all.rows[..MAX_PROBLEM_ROWS]);
    }

    // Home and set dashboard: three crashing pods of one Deployment read as one row with a count.
    #[test]
    fn crashing_pods_of_one_deployment_collapse_and_use_the_newest_problem() {
        let mut newest = crashing_pod("dev", "default", "shop-2", Some(80));
        newest.reason = Some(ProblemReason::OomKilled);
        let problems = [
            crashing_pod("dev", "default", "shop-1", Some(60)),
            newest,
            crashing_pod("dev", "default", "shop-3", None),
        ];
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(
            (list.rows.len(), list.total, list.total_problems),
            (1, 1, 3)
        );
        let row = &list.rows[0];
        assert_eq!(row.count, 3);
        assert_eq!(row.owner, problems[1].owner);
        assert_eq!(row.subject, problems[1].id.subject);
        assert_eq!(row.summary, problems[1].summary());
        assert_eq!(row.reason, Some(ProblemReason::OomKilled));
        assert_eq!(row.age, Some(SignedDuration::from_secs(20)));
    }

    // Home: the same app failing in two clusters shows once per cluster.
    #[test]
    fn the_same_owner_in_two_clusters_stays_two_rows() {
        let dev = [crashing_pod("dev", "default", "shop-1", Some(80))];
        let prod = [crashing_pod("prod", "default", "shop-1", Some(80))];
        let list = build([covered("prod", &prod), covered("dev", &dev)], at(100));

        assert_eq!(list.total, 2);
        assert_eq!(list.rows[0].cluster, "dev");
        assert_eq!(list.rows[1].cluster, "prod");
    }

    // Home: a down workload is listed above a newer, milder problem.
    #[test]
    fn critical_ranks_above_a_newer_warning() {
        let mut warning = crashing_pod("dev", "default", "shop-1", Some(90));
        warning.id.kind = ProblemKind::OomKilled;
        warning.reason = Some(ProblemReason::OomKilled);
        let critical = crashing_pod("dev", "default", "shop-1", Some(60));
        let list = build([covered("dev", &[warning, critical])], at(100));

        assert_eq!(list.total, 2);
        assert_eq!(list.rows[0].severity, ProblemSeverity::Critical);
        assert_eq!(list.rows[1].severity, ProblemSeverity::Warning);
    }

    #[test]
    fn only_known_starts_older_than_a_day_fall_behind_undated_problems() {
        let problems = [
            unready_node("old", Some(1)),
            unready_node("unknown", None),
            unready_node("day", Some(2)),
        ];
        let list = build([covered("dev", &problems)], at(86_402));
        assert_eq!(list.rows[0].subject, problems[2].id.subject);
        assert_eq!(list.rows[1].subject, problems[1].id.subject);
        assert_eq!(list.rows[2].subject, problems[0].id.subject);
    }

    // Home: among equally severe problems the newest comes first; unknown ages go last.
    #[test]
    fn newer_groups_rank_first_within_a_severity_and_unknown_starts_rank_last() {
        let problems = [
            crashing_pod("dev", "default", "shop-1", Some(60)),
            unready_node("unknown", None),
            unready_node("older", Some(80)),
            crashing_pod("dev", "default", "shop-2", Some(90)),
        ];
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(list.rows[0].subject, problems[3].id.subject);
        assert_eq!(list.rows[1].subject, problems[2].id.subject);
        assert_eq!(list.rows[2].subject, problems[1].id.subject);
        assert_eq!(list.rows[2].age, None);
        assert_eq!(list.rows[2].reason, None);
    }

    // Home and set dashboard: the list order is stable however the clusters hand over their problems.
    #[test]
    fn equal_ranks_use_kind_and_name_and_keep_namespaces_distinct() {
        let since = Some(80);
        let default = crashing_pod("dev", "default", "shop-2", since);
        let in_test = crashing_pod("dev", "test", "shop-1", since);
        let mut bookstore = crashing_pod("dev", "default", "bookstore-1", since);
        bookstore.owner = Some(ProblemOwner::workload(
            WorkloadKind::Deployment,
            "bookstore",
        ));
        let mut image = bookstore.clone();
        image.id.kind = ProblemKind::ImagePull;
        image.reason = Some(ProblemReason::ImagePullBackOff);
        let mut problems = [in_test, image, default, bookstore];
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(list.total, 4);
        assert_eq!(list.rows[0].subject, problems[3].id.subject);
        assert_eq!(list.rows[1].subject, problems[2].id.subject);
        assert_eq!(list.rows[2].subject, problems[0].id.subject);
        assert_eq!(list.rows[3].kind, ProblemKind::ImagePull);
        problems.reverse();
        assert_eq!(list, build([covered("dev", &problems)], at(100)));
    }

    // Home: with many problems the list shows 20 and still reports the full total.
    #[test]
    fn twenty_five_groups_keep_the_twenty_highest_ranked_rows_and_the_total() {
        let problems: Vec<_> = (0..25)
            .map(|i| unready_node(&format!("node-{i}"), Some(i)))
            .collect();
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(
            (list.rows.len(), list.total, list.total_problems),
            (20, 25, 25)
        );
        assert_eq!(list.rows[0].subject, problems[24].id.subject);
        assert_eq!(list.rows[19].subject, problems[5].id.subject);
    }

    // Set dashboard: a member without data reads "not covered", never all healthy.
    #[test]
    fn a_cluster_without_data_is_distinct_from_one_with_no_problems() {
        let unavailable = build([ClusterInput::NoData { cluster: "dev" }], at(100));
        let healthy = build([covered("dev", &[])], at(100));
        let no_clusters = build([], at(100));

        assert!(unavailable.rows.is_empty());
        assert_eq!(unavailable.not_covered, ["dev"]);
        assert_eq!(unavailable.covered_clusters, 0);
        assert!(healthy.rows.is_empty());
        assert!(healthy.not_covered.is_empty());
        assert_eq!(healthy.covered_clusters, 1);
        assert_ne!(healthy, no_clusters);
    }

    // Home: a row disappears on the next build once its problem clears.
    #[test]
    fn a_problem_that_clears_drops_its_row_on_the_next_build() {
        let problems = [unready_node("worker", Some(80))];
        let before = build([covered("dev", &problems)], at(100));
        let after = build([covered("dev", &[])], at(101));

        assert_eq!(before.rows.len(), 1);
        assert!(after.rows.is_empty());
        assert_eq!((after.total, after.total_problems), (0, 0));
    }

    // Home: two unready nodes are two rows, not one group.
    #[test]
    fn ownerless_nodes_stay_separate() {
        let problems = [
            unready_node("worker-1", None),
            unready_node("worker-2", None),
        ];
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(list.total, 2);
        assert!(
            list.rows
                .iter()
                .all(|row| row.owner.is_none() && row.count == 1)
        );
    }

    // Set dashboard: pods whose Deployment could not be resolved are not merged under a guess.
    #[test]
    fn pods_with_an_unresolved_owner_stay_separate() {
        let mut problems = [
            crashing_pod("dev", "default", "shop-1", None),
            crashing_pod("dev", "default", "shop-2", None),
        ];
        for problem in &mut problems {
            problem.owner = Some(ProblemOwner {
                group: "apps".to_owned(),
                kind: "ReplicaSet".to_owned(),
                name: "shop-123".to_owned(),
            });
            problem.owner_known = false;
        }
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(list.total, 2);
        assert!(
            list.rows
                .iter()
                .all(|row| row.owner.is_none() && row.count == 1)
        );
    }

    // Home: clock skew never shows a negative age.
    #[test]
    fn a_future_start_has_zero_age() {
        let problems = [unready_node("worker", Some(110))];
        let list = build([covered("dev", &problems)], at(100));

        assert_eq!(list.rows[0].age, Some(SignedDuration::ZERO));
    }
}
