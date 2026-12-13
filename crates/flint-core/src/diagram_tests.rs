use super::*;
use crate::read::KindId;
use crate::replicas::ReplicaKind;
use crate::store::NamespaceLimit;
use crate::table::{Column, ColumnRole, ColumnType, ControllerOwner};

const NS: &str = "shop";

fn column(name: &str, role: ColumnRole) -> Column {
    Column {
        name: name.into(),
        ty: ColumnType::String,
        format: "".into(),
        description: "".into(),
        priority: 0,
        role,
    }
}

/// A row in `namespace`, owned by the controller `owner` (group, kind, uid) if any.
fn row_in(
    namespace: &str,
    name: &str,
    owner: Option<(&str, &str, &str)>,
    created: i64,
    status: Cell,
) -> Arc<Row> {
    Arc::new(Row {
        uid: format!("uid-{name}").into(),
        name: name.into(),
        namespace: Some(namespace.into()),
        resource_version: "1".into(),
        generation: None,
        created: Some(created),
        labels: Box::new([]),
        controller_owner: owner.map(|(group, kind, uid)| ControllerOwner {
            group: group.into(),
            kind: kind.into(),
            uid: uid.into(),
        }),
        cells: vec![Cell::Name, Cell::Namespace, status].into(),
    })
}

fn row(name: &str, owner: Option<(&str, &str, &str)>, status: Cell) -> Arc<Row> {
    row_in(NS, name, owner, 100, status)
}

fn text(s: &str) -> Cell {
    Cell::Text(s.into())
}

fn replicas(kind: ReplicaKind, ready: i64, desired: i64) -> Cell {
    Cell::Replicas(Box::new(ReplicaFacts::from_cells(
        kind, ready, desired, ready,
    )))
}

fn snapshot(plural: &str, group: &str, mut rows: Vec<Arc<Row>>) -> KindSnapshot {
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    let third = if plural == "pods" || plural == "jobs" {
        column("Status", ColumnRole::Value)
    } else {
        column("Ready", ColumnRole::Ready)
    };
    KindSnapshot {
        cluster: "kind".into(),
        kind: KindId::new(group, plural),
        namespaced: true,
        columns: vec![
            column("Name", ColumnRole::Name),
            column("Namespace", ColumnRole::Namespace),
            third,
        ]
        .into(),
        rows,
        state: SyncState::Synced,
        ..Default::default()
    }
}

fn deployments(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("deployments", "apps", rows)
}
fn replica_sets(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("replicasets", "apps", rows)
}
fn stateful_sets(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("statefulsets", "apps", rows)
}
fn daemon_sets(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("daemonsets", "apps", rows)
}
fn cron_jobs(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("cronjobs", "batch", rows)
}
fn jobs(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("jobs", "batch", rows)
}
fn pods(rows: Vec<Arc<Row>>) -> KindSnapshot {
    snapshot("pods", "", rows)
}

/// Every kind, empty unless given.
fn all(given: Vec<KindSnapshot>) -> Vec<KindSnapshot> {
    let mut out = given;
    for (plural, group) in [
        ("deployments", "apps"),
        ("replicasets", "apps"),
        ("statefulsets", "apps"),
        ("daemonsets", "apps"),
        ("cronjobs", "batch"),
        ("jobs", "batch"),
        ("pods", ""),
    ] {
        if !out.iter().any(|s| s.kind == KindId::new(group, plural)) {
            out.push(snapshot(plural, group, Vec::new()));
        }
    }
    out
}

fn object(node: &Node) -> &ObjectNode {
    match node {
        Node::Object(object) => object,
        other => panic!("expected an object, found {other:?}"),
    }
}

/// The tree as `kind name` lines, indented by level, for compact assertions.
fn outline(diagram: &Diagram) -> Vec<String> {
    fn walk(node: &Node, depth: usize, out: &mut Vec<String>) {
        let pad = "  ".repeat(depth);
        match node {
            Node::Object(o) => {
                out.push(format!("{pad}{:?} {}", o.kind, o.row.name));
                for child in &o.children {
                    walk(child, depth + 1, out);
                }
            }
            Node::Pods(count) => out.push(format!("{pad}{} pods", count.total)),
            Node::More(more) => out.push(format!("{pad}{} more", more.trees)),
        }
    }
    let mut out = Vec::new();
    for root in &diagram.roots {
        walk(root, 0, &mut out);
    }
    out
}

fn pod(name: &str, owner: Option<(&str, &str, &str)>) -> Arc<Row> {
    row(name, owner, text("Running"))
}

#[test]
fn a_deployment_owns_its_replica_set_and_pods() {
    let snapshots = all(vec![
        deployments(vec![row(
            "web",
            None,
            replicas(ReplicaKind::Deployment, 2, 2),
        )]),
        replica_sets(vec![row(
            "web-1",
            Some(("apps", "Deployment", "uid-web")),
            replicas(ReplicaKind::ReplicaSet, 2, 2),
        )]),
        pods(vec![
            pod("web-1-a", Some(("apps", "ReplicaSet", "uid-web-1"))),
            pod("web-1-b", Some(("apps", "ReplicaSet", "uid-web-1"))),
        ]),
    ]);
    let diagram = build(NS, &snapshots);
    assert_eq!(
        outline(&diagram),
        [
            "Deployment web",
            "  ReplicaSet web-1",
            "    Pod web-1-a",
            "    Pod web-1-b",
        ]
    );
    assert_eq!(object(&diagram.roots[0]).status, NodeStatus::Healthy);
    assert!(diagram.left_out.is_empty());
    assert!(diagram.more.is_none());
}

#[test]
fn stateful_and_daemon_sets_own_their_pods() {
    let snapshots = all(vec![
        stateful_sets(vec![row(
            "db",
            None,
            replicas(ReplicaKind::StatefulSet, 1, 1),
        )]),
        daemon_sets(vec![row(
            "agent",
            None,
            replicas(ReplicaKind::DaemonSet, 1, 1),
        )]),
        pods(vec![
            pod("db-0", Some(("apps", "StatefulSet", "uid-db"))),
            pod("agent-x", Some(("apps", "DaemonSet", "uid-agent"))),
        ]),
    ]);
    assert_eq!(
        outline(&build(NS, &snapshots)),
        [
            "StatefulSet db",
            "  Pod db-0",
            "DaemonSet agent",
            "  Pod agent-x"
        ]
    );
}

#[test]
fn a_cron_job_owns_jobs_and_their_pods_on_three_levels() {
    let snapshots = all(vec![
        cron_jobs(vec![row("backup", None, text("False"))]),
        jobs(vec![row(
            "backup-1",
            Some(("batch", "CronJob", "uid-backup")),
            text("Running"),
        )]),
        pods(vec![pod(
            "backup-1-p",
            Some(("batch", "Job", "uid-backup-1")),
        )]),
    ]);
    let diagram = build(NS, &snapshots);
    assert_eq!(
        outline(&diagram),
        ["CronJob backup", "  Job backup-1", "    Pod backup-1-p"]
    );
}

#[test]
fn objects_without_an_owner_stand_on_their_own() {
    let snapshots = all(vec![
        replica_sets(vec![row(
            "lone-rs",
            None,
            replicas(ReplicaKind::ReplicaSet, 1, 1),
        )]),
        jobs(vec![row("one-off", None, text("Running"))]),
        pods(vec![
            pod("bare", None),
            // Owned by something the diagram does not draw.
            pod("custom", Some(("example.com", "Widget", "uid-w"))),
            // Owned by a ReplicaSet that is not in the list.
            pod("lost", Some(("apps", "ReplicaSet", "uid-gone"))),
        ]),
    ]);
    assert_eq!(
        outline(&build(NS, &snapshots)),
        [
            "ReplicaSet lone-rs",
            "Job one-off",
            "Pod bare",
            "Pod custom",
            "Pod lost",
        ]
    );
}

#[test]
fn an_owner_in_another_namespace_is_not_a_parent() {
    let snapshots = all(vec![
        replica_sets(vec![row_in(
            "other",
            "web-1",
            None,
            100,
            replicas(ReplicaKind::ReplicaSet, 1, 1),
        )]),
        pods(vec![
            pod("web-1-a", Some(("apps", "ReplicaSet", "uid-web-1"))),
            row_in(
                "other",
                "web-1-b",
                Some(("apps", "ReplicaSet", "uid-web-1")),
                100,
                text("Running"),
            ),
        ]),
    ]);
    let diagram = build(NS, &snapshots);
    assert_eq!(outline(&diagram), ["Pod web-1-a"]);
}

#[test]
fn an_owner_of_the_wrong_kind_with_the_same_uid_is_not_a_parent() {
    // A ReplicaSet named as a Pod's owner must be a ReplicaSet, not a Job with that uid.
    let snapshots = all(vec![
        jobs(vec![row("web-1", None, text("Running"))]),
        pods(vec![pod("p", Some(("apps", "ReplicaSet", "uid-web-1")))]),
    ]);
    assert_eq!(outline(&build(NS, &snapshots)), ["Job web-1", "Pod p"]);
}

#[test]
fn empty_replica_sets_and_finished_jobs_start_collapsed() {
    let snapshots = all(vec![
        deployments(vec![row(
            "web",
            None,
            replicas(ReplicaKind::Deployment, 1, 1),
        )]),
        replica_sets(vec![
            row_in(
                NS,
                "web-new",
                Some(("apps", "Deployment", "uid-web")),
                200,
                replicas(ReplicaKind::ReplicaSet, 1, 1),
            ),
            row_in(
                NS,
                "web-old",
                Some(("apps", "Deployment", "uid-web")),
                100,
                replicas(ReplicaKind::ReplicaSet, 0, 0),
            ),
        ]),
        cron_jobs(vec![row("backup", None, text("False"))]),
        jobs(vec![
            row_in(
                NS,
                "backup-done",
                Some(("batch", "CronJob", "uid-backup")),
                100,
                text("Complete"),
            ),
            row_in(
                NS,
                "backup-failed",
                Some(("batch", "CronJob", "uid-backup")),
                200,
                text("Failed"),
            ),
        ]),
        pods(vec![
            pod("web-new-a", Some(("apps", "ReplicaSet", "uid-web-new"))),
            row(
                "backup-done-p",
                Some(("batch", "Job", "uid-backup-done")),
                text("Completed"),
            ),
        ]),
    ]);
    let diagram = build(NS, &snapshots);
    let web = object(&diagram.roots[0]);
    let new = object(&web.children[0]);
    let old = object(&web.children[1]);
    assert_eq!((&*new.row.name, new.collapsed), ("web-new", false));
    assert_eq!((&*old.row.name, old.collapsed), ("web-old", true));
    assert_eq!(old.status, NodeStatus::Idle);
    assert!(!web.collapsed);

    let backup = object(&diagram.roots[1]);
    let failed = object(&backup.children[0]);
    let done = object(&backup.children[1]);
    assert_eq!(
        (&*failed.row.name, failed.collapsed),
        ("backup-failed", false)
    );
    assert_eq!(failed.status, NodeStatus::Problem);
    assert_eq!((&*done.row.name, done.collapsed), ("backup-done", true));
    assert_eq!(done.status, NodeStatus::Finished);
    // Collapsed groups keep their children for the view to expand.
    assert_eq!(done.children.len(), 1);
}

#[test]
fn a_replica_set_whose_pods_cannot_be_seen_stays_open() {
    let mut denied = pods(vec![]);
    denied.state = SyncState::Failed {
        error: "forbidden".into(),
        cause: Some(RefusalCause::Denied),
    };
    let snapshots = all(vec![
        replica_sets(vec![row(
            "web-1",
            None,
            replicas(ReplicaKind::ReplicaSet, 2, 2),
        )]),
        denied,
    ]);
    let diagram = build(NS, &snapshots);
    let web = object(&diagram.roots[0]);
    assert!(web.children.is_empty());
    assert!(!web.collapsed);
}

#[test]
fn a_job_status_of_complete_reads_as_finished() {
    assert_eq!(status_health("Complete"), StatusHealth::Finished);
}

#[test]
fn a_group_over_fifty_pods_carries_a_count() {
    let owner = Some(("apps", "ReplicaSet", "uid-big-1"));
    let mut many: Vec<Arc<Row>> = (0..POD_GROUP_LIMIT + 1)
        .map(|i| pod(&format!("big-1-{i:03}"), owner))
        .collect();
    many.push(row("big-1-crash", owner, text("CrashLoopBackOff")));
    many.push(row("big-1-pending", owner, text("Pending")));
    let snapshots = all(vec![
        replica_sets(vec![row(
            "big-1",
            None,
            replicas(ReplicaKind::ReplicaSet, 51, 53),
        )]),
        pods(many),
    ]);
    let diagram = build(NS, &snapshots);
    let big = object(&diagram.roots[0]);
    assert_eq!(
        big.children,
        [Node::Pods(PodCount {
            total: POD_GROUP_LIMIT + 3,
            problem: 1,
            waiting: 1,
        })]
    );

    // Exactly fifty pods are still drawn one by one.
    let snapshots = all(vec![
        replica_sets(vec![row(
            "big-1",
            None,
            replicas(ReplicaKind::ReplicaSet, 50, 50),
        )]),
        pods(
            (0..POD_GROUP_LIMIT)
                .map(|i| pod(&format!("big-1-{i:03}"), owner))
                .collect(),
        ),
    ]);
    let big = object(&build(NS, &snapshots).roots[0]).children.len();
    assert_eq!(big, POD_GROUP_LIMIT);
}

#[test]
fn past_the_node_limit_the_rest_is_one_summary_node() {
    // Each Deployment brings itself, a ReplicaSet and three pods: five nodes.
    let count = NODE_LIMIT / 5 + 3;
    let mut deps = Vec::new();
    let mut sets = Vec::new();
    let mut pod_rows = Vec::new();
    for i in 0..count {
        let name = format!("d{i:04}");
        let rs = format!("{name}-rs");
        let dep_uid = format!("uid-{name}");
        let rs_uid = format!("uid-{rs}");
        deps.push(row(&name, None, replicas(ReplicaKind::Deployment, 3, 3)));
        sets.push(row(
            &rs,
            Some(("apps", "Deployment", &dep_uid)),
            replicas(ReplicaKind::ReplicaSet, 3, 3),
        ));
        for p in 0..3 {
            pod_rows.push(pod(
                &format!("{rs}-{p}"),
                Some(("apps", "ReplicaSet", &rs_uid)),
            ));
        }
    }
    let snapshots = all(vec![deployments(deps), replica_sets(sets), pods(pod_rows)]);
    let diagram = build(NS, &snapshots);
    assert_eq!(diagram.roots.len(), NODE_LIMIT / 5);
    assert_eq!(diagram.node_count(), NODE_LIMIT);
    assert_eq!(
        diagram.more,
        Some(Summary {
            trees: 3,
            objects: 15,
        })
    );
}

#[test]
fn the_first_tree_is_kept_and_its_children_past_the_limit_are_summarized() {
    let mut sets = Vec::new();
    let mut pod_rows = Vec::new();
    for i in 0..12 {
        let rs = format!("web-{i:02}");
        sets.push(row_in(
            NS,
            &rs,
            Some(("apps", "Deployment", "uid-web")),
            1_000 - i,
            replicas(ReplicaKind::ReplicaSet, 50, 50),
        ));
        let uid = format!("uid-{rs}");
        for p in 0..POD_GROUP_LIMIT {
            pod_rows.push(pod(
                &format!("{rs}-{p:02}"),
                Some(("apps", "ReplicaSet", &uid)),
            ));
        }
    }
    let snapshots = all(vec![
        deployments(vec![row(
            "web",
            None,
            replicas(ReplicaKind::Deployment, 50, 50),
        )]),
        replica_sets(sets),
        pods([pod_rows, vec![pod("zz-bare", None)]].concat()),
    ]);
    let diagram = build(NS, &snapshots);
    // Nine ReplicaSets of 51 nodes fit in 499; the last three become one summary.
    let web = object(&diagram.roots[0]);
    assert_eq!(web.children.len(), 10);
    assert_eq!(&*object(&web.children[0]).row.name, "web-00");
    assert_eq!(
        web.children[9],
        Node::More(Summary {
            trees: 3,
            objects: 3 * (1 + POD_GROUP_LIMIT),
        })
    );
    // The bare pod still fits in what is left.
    assert_eq!(diagram.roots.len(), 2);
    assert!(diagram.more.is_none());
    assert!(diagram.node_count() <= NODE_LIMIT);
}

#[test]
fn a_cron_job_with_a_thousand_jobs_stays_bounded() {
    let jobs_rows: Vec<Arc<Row>> = (0..1_000)
        .map(|i| {
            row_in(
                NS,
                &format!("backup-{i:04}"),
                Some(("batch", "CronJob", "uid-backup")),
                i,
                text("Complete"),
            )
        })
        .collect();
    let snapshots = all(vec![
        cron_jobs(vec![row("backup", None, text("False"))]),
        jobs(jobs_rows),
    ]);
    let diagram = build(NS, &snapshots);
    let backup = object(&diagram.roots[0]);
    assert_eq!(backup.children.len(), NODE_LIMIT);
    assert_eq!(&*object(&backup.children[0]).row.name, "backup-0999");
    assert_eq!(
        backup.children[NODE_LIMIT - 1],
        Node::More(Summary {
            trees: 1_000 - (NODE_LIMIT - 1),
            objects: 1_000 - (NODE_LIMIT - 1),
        })
    );
    assert_eq!(diagram.node_count(), NODE_LIMIT + 1);
}

#[test]
fn a_rollout_shows_the_old_replica_set_scaling_down() {
    let dep = Some(("apps", "Deployment", "uid-web"));
    let build_at = |old_ready: i64, old_pods: usize| {
        let mut pod_rows: Vec<Arc<Row>> = (0..3)
            .map(|i| {
                pod(
                    &format!("web-v2-{i}"),
                    Some(("apps", "ReplicaSet", "uid-web-v2")),
                )
            })
            .collect();
        for i in 0..old_pods {
            pod_rows.push(row(
                &format!("web-v1-{i}"),
                Some(("apps", "ReplicaSet", "uid-web-v1")),
                text(if i == 0 { "Terminating" } else { "Running" }),
            ));
        }
        let snapshots = all(vec![
            deployments(vec![row(
                "web",
                None,
                replicas(ReplicaKind::Deployment, 3, 3),
            )]),
            replica_sets(vec![
                row_in(
                    NS,
                    "web-v1",
                    dep,
                    100,
                    replicas(ReplicaKind::ReplicaSet, old_ready, old_ready),
                ),
                row_in(
                    NS,
                    "web-v2",
                    dep,
                    200,
                    replicas(ReplicaKind::ReplicaSet, 3, 3),
                ),
            ]),
            pods(pod_rows),
        ]);
        build(NS, &snapshots)
    };

    let mid = build_at(2, 2);
    let web = object(&mid.roots[0]);
    let old = object(&web.children[1]);
    assert_eq!(&*object(&web.children[0]).row.name, "web-v2");
    assert_eq!(&*old.row.name, "web-v1");
    assert!(!old.collapsed);
    assert_eq!(old.children.len(), 2);
    assert_eq!(object(&old.children[0]).status, NodeStatus::Waiting);

    let done = build_at(0, 0);
    let web = object(&done.roots[0]);
    let old = object(&web.children[1]);
    assert!(old.collapsed);
    assert!(old.children.is_empty());
    assert_eq!(old.status, NodeStatus::Idle);
    assert_eq!(object(&web.children[0]).children.len(), 3);
}

#[test]
fn kinds_that_cannot_be_listed_are_left_out_with_a_note() {
    let mut denied = replica_sets(vec![row(
        "web-1",
        None,
        replicas(ReplicaKind::ReplicaSet, 1, 1),
    )]);
    denied.state = SyncState::Failed {
        error: "forbidden".into(),
        cause: Some(RefusalCause::Denied),
    };
    let mut limited = jobs(vec![]);
    limited.limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec!["other".into()],
        denied: vec![NS.into()],
        ..Default::default()
    }));
    let mut missing_api = cron_jobs(vec![]);
    missing_api.state = SyncState::Unavailable;
    let mut loading = daemon_sets(vec![]);
    loading.state = SyncState::Loading;
    let snapshots = vec![
        deployments(vec![row(
            "web",
            None,
            replicas(ReplicaKind::Deployment, 1, 1),
        )]),
        denied,
        limited,
        missing_api,
        loading,
        pods(vec![pod(
            "web-1-a",
            Some(("apps", "ReplicaSet", "uid-web-1")),
        )]),
    ];
    let diagram = build(NS, &snapshots);
    // The pod's ReplicaSet is not visible, so it stands on its own.
    assert_eq!(outline(&diagram), ["Deployment web", "Pod web-1-a"]);
    assert_eq!(
        diagram.left_out,
        [
            LeftOut {
                kind: DiagramKind::StatefulSet,
                reason: LeftOutReason::NotLoaded,
            },
            LeftOut {
                kind: DiagramKind::DaemonSet,
                reason: LeftOutReason::NotLoaded,
            },
            LeftOut {
                kind: DiagramKind::CronJob,
                reason: LeftOutReason::Unavailable,
            },
            LeftOut {
                kind: DiagramKind::ReplicaSet,
                reason: LeftOutReason::Denied,
            },
            LeftOut {
                kind: DiagramKind::Job,
                reason: LeftOutReason::Denied,
            },
        ]
    );
}

#[test]
fn a_limited_list_goes_by_the_namespace_lane() {
    // The list as a whole is still loading another namespace; this one is current.
    let mut current = deployments(vec![row(
        "web",
        None,
        replicas(ReplicaKind::Deployment, 1, 1),
    )]);
    current.state = SyncState::Loading;
    current.limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec!["other".into(), NS.into()],
        revisions: vec![0, 7],
        ..Default::default()
    }));
    // Listed, but its lane has no rows yet.
    let mut pending = stateful_sets(vec![]);
    pending.limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec![NS.into()],
        revisions: vec![0],
        ..Default::default()
    }));
    let diagram = build(NS, &all(vec![current, pending]));
    assert_eq!(outline(&diagram), ["Deployment web"]);
    assert_eq!(
        diagram.left_out,
        [LeftOut {
            kind: DiagramKind::StatefulSet,
            reason: LeftOutReason::NotLoaded,
        }]
    );
}

#[test]
fn a_first_list_being_retried_is_not_loaded_but_a_reconnect_keeps_rows() {
    let mut first = deployments(vec![]);
    first.state = SyncState::Reconnecting { error: None };
    let mut later = pods(vec![pod("bare", None)]);
    later.state = SyncState::Reconnecting { error: None };
    later.revision = 3;
    let diagram = build(NS, &all(vec![first, later]));
    assert_eq!(outline(&diagram), ["Pod bare"]);
    assert_eq!(
        diagram.left_out,
        [LeftOut {
            kind: DiagramKind::Deployment,
            reason: LeftOutReason::NotLoaded,
        }]
    );
}

#[test]
fn held_rows_of_a_lane_on_its_first_list_are_shown() {
    // Rows from before an outage, held while this namespace's lane lists again.
    let mut held = replica_sets(vec![row(
        "web-1",
        Some(("apps", "Deployment", "uid-web")),
        replicas(ReplicaKind::ReplicaSet, 1, 1),
    )]);
    held.state = SyncState::Reconnecting { error: None };
    held.limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec![NS.into()],
        revisions: vec![0],
        current: vec![false],
        ..Default::default()
    }));
    let snapshots = all(vec![
        deployments(vec![row(
            "web",
            None,
            replicas(ReplicaKind::Deployment, 1, 1),
        )]),
        held,
    ]);
    let diagram = build(NS, &snapshots);
    assert_eq!(outline(&diagram), ["Deployment web", "  ReplicaSet web-1"]);
    assert!(diagram.left_out.is_empty());
}

#[test]
fn a_lane_left_out_for_other_columns_is_noted() {
    // The lane listed (revision 7) but its rows were not merged: its columns differ.
    let mut lagging = replica_sets(vec![]);
    lagging.limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec![NS.into()],
        revisions: vec![7],
        current: vec![false],
        ..Default::default()
    }));
    // A current lane with no rows is a namespace with none.
    let mut empty = jobs(vec![]);
    empty.limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec![NS.into()],
        revisions: vec![3],
        current: vec![true],
        ..Default::default()
    }));
    let diagram = build(NS, &all(vec![lagging, empty]));
    assert_eq!(
        diagram.left_out,
        [LeftOut {
            kind: DiagramKind::ReplicaSet,
            reason: LeftOutReason::NotLoaded,
        }]
    );
}

#[test]
fn a_namespace_not_found_is_not_blamed_on_permissions() {
    let mut missing = jobs(vec![]);
    missing.state = SyncState::Failed {
        error: "not found".into(),
        cause: Some(RefusalCause::NotFound),
    };
    missing.limited_to = Some(Arc::new(NamespaceLimit {
        denied: vec![NS.into()],
        ..Default::default()
    }));
    let diagram = build(NS, &all(vec![missing]));
    assert_eq!(
        diagram.left_out,
        [LeftOut {
            kind: DiagramKind::Job,
            reason: LeftOutReason::Unavailable,
        }]
    );
}

/// Pods with a Ready column before Status, as the pods Table prints them.
fn pods_with_ready(rows: &[(&str, &str, &str)], owner: Option<(&str, &str, &str)>) -> KindSnapshot {
    let rows = rows
        .iter()
        .map(|&(name, ready, status)| {
            let base = row(name, owner, text(status));
            Arc::new(Row {
                cells: vec![Cell::Name, Cell::Namespace, text(ready), text(status)].into(),
                ..(*base).clone()
            })
        })
        .collect();
    let mut snapshot = pods(rows);
    snapshot.columns = vec![
        column("Name", ColumnRole::Name),
        column("Namespace", ColumnRole::Namespace),
        column("Ready", ColumnRole::Value),
        column("Status", ColumnRole::Value),
    ]
    .into();
    snapshot
}

#[test]
fn a_running_pod_with_containers_not_ready_is_waiting() {
    let owner = Some(("apps", "ReplicaSet", "uid-web-1"));
    let snapshots = all(vec![
        replica_sets(vec![row(
            "web-1",
            None,
            replicas(ReplicaKind::ReplicaSet, 1, 3),
        )]),
        pods_with_ready(
            &[
                ("web-1-a", "1/1", "Running"),
                ("web-1-b", "0/1", "Running"),
                ("web-1-c", "0/1", "Completed"),
            ],
            owner,
        ),
    ]);
    let diagram = build(NS, &snapshots);
    let statuses: Vec<NodeStatus> = object(&diagram.roots[0])
        .children
        .iter()
        .map(|pod| object(pod).status)
        .collect();
    assert_eq!(
        statuses,
        [
            NodeStatus::Healthy,
            NodeStatus::Waiting,
            NodeStatus::Finished
        ]
    );

    // Counted as waiting in a large group too.
    let mut many: Vec<(String, &str, &str)> = (0..POD_GROUP_LIMIT)
        .map(|i| (format!("web-1-{i:03}"), "1/1", "Running"))
        .collect();
    many.push(("web-1-zzz".into(), "0/2", "Running"));
    let many: Vec<(&str, &str, &str)> = many.iter().map(|(n, r, s)| (n.as_str(), *r, *s)).collect();
    let snapshots = all(vec![
        replica_sets(vec![row(
            "web-1",
            None,
            replicas(ReplicaKind::ReplicaSet, 50, 51),
        )]),
        pods_with_ready(&many, owner),
    ]);
    let diagram = build(NS, &snapshots);
    assert_eq!(
        object(&diagram.roots[0]).children,
        [Node::Pods(PodCount {
            total: POD_GROUP_LIMIT + 1,
            problem: 0,
            waiting: 1,
        })]
    );
}

#[test]
fn ready_counts_are_read_from_ready_columns() {
    assert_eq!(ready_count("1/2"), Some((1, 2)));
    assert_eq!(ready_count(" 3/3 "), Some((3, 3)));
    assert_eq!(ready_count("True"), None);
    assert_eq!(ready_count("1/x"), None);
}

#[test]
fn snapshots_of_other_kinds_are_ignored() {
    let snapshots = all(vec![snapshot(
        "services",
        "",
        vec![row("svc", None, text(""))],
    )]);
    let diagram = build(NS, &snapshots);
    assert!(diagram.roots.is_empty());
    assert!(diagram.left_out.is_empty());
}
