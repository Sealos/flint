//! What a set's list says about the members it did not read in full, and about each member's
//! matches and problems.

use std::collections::HashMap;

use flint_core::{RefusalCause, SafeErrorText, SyncState};
use gpui_kit::TestAppContext;

use super::super::super::super::list_combined_usage::MemberSources;
use super::super::super::super::list_usage::{MetricsGap, UsageSource};
use super::super::super::super::set_members::{MemberCause, MemberHelp};
use super::super::super::problems::ClusterProblems;
use super::super::super::problems_tests::checked_with_pod;
use super::*;

fn failed(cause: RefusalCause) -> SyncState {
    SyncState::Failed {
        error: "refused".into(),
        cause: Some(cause),
    }
}

/// `prod` with two pods, current, and `staging` with `rows` in `state`.
fn with_staging(rows: &[(&str, &str)], state: SyncState) -> CombinedSource {
    let prod = [("api", "Running"), ("web", "Pending")];
    CombinedSource::new(vec![
        member(
            snapshot("ctx-prod", "Status", &prod, SyncState::Synced),
            "prod",
            None,
        ),
        member(
            snapshot("ctx-staging", "Status", rows, state),
            "staging",
            None,
        ),
    ])
    .unwrap()
}

fn label(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> Option<String> {
    let id = id.to_owned();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(id)
            .map(|found| found.label().unwrap_or_default().to_owned())
    })
    .unwrap()
}

/// The title and the detail of what replaces the rows.
fn message(cx: &mut TestAppContext, window: AnyWindowHandle) -> (String, String) {
    (
        label(cx, window, "list-placeholder-title").unwrap_or_default(),
        label(cx, window, "list-placeholder-detail").unwrap_or_default(),
    )
}

fn search(cx: &mut TestAppContext, list: &Entity<CombinedResourceList>, text: &str) {
    list.update(cx, |list, cx| {
        list.query.text = text.to_owned();
        list.recompute(cx);
    });
    cx.run_until_parked();
}

fn set_problems(
    cx: &mut TestAppContext,
    list: &Entity<CombinedResourceList>,
    on: bool,
    values: Vec<(&str, ClusterProblems)>,
) {
    list.update(cx, |list, cx| {
        if on {
            list.problems.toggle();
        }
        let values: HashMap<_, _> = values
            .into_iter()
            .map(|(cluster, problems)| (cluster.to_owned(), problems))
            .collect();
        list.set_problems(values, cx);
    });
    cx.run_until_parked();
}

// #1454, #1463: a search that finds nothing names every member it was not checked on, and why.
#[gpui_kit::test]
async fn no_match_names_the_members_that_were_not_read(cx: &mut TestAppContext) {
    let (window, list) = open(cx, with_staging(&[], SyncState::Synced));
    search(cx, &list, "nothing");
    let hidden = "2 hidden by the namespace or text filter.";
    assert_eq!(state(cx, &list).placeholder, Some("no_match"));
    assert_eq!(
        message(cx, window),
        ("No Pods match the filters".to_owned(), hidden.to_owned())
    );

    let older: &[(&str, &str)] = &[("db", "Running")];
    for (rows, unread, why, hidden) in [
        (&[][..], SyncState::Loading, "Still loading", 2),
        (&[][..], failed(RefusalCause::Denied), "No access", 2),
        (
            &[][..],
            SyncState::Failed {
                error: "boom".into(),
                cause: None,
            },
            "Could not be listed",
            2,
        ),
        (
            older,
            SyncState::Reconnecting { error: None },
            "Reconnecting",
            3,
        ),
    ] {
        list.update(cx, |list, cx| {
            list.set_source(with_staging(rows, unread), cx)
        });
        assert_eq!(state(cx, &list).placeholder, Some("no_match_in_part"));
        assert_eq!(
            message(cx, window),
            (
                "No Pods match the filters on 1 of 2 clusters".to_owned(),
                format!("{hidden} hidden by the namespace or text filter. staging: {why}.")
            )
        );
    }

    // Narrowed to the cluster that was read, the answer is whole.
    list.update(cx, |list, cx| list.toggle_cluster_filter("ctx-prod", cx));
    assert_eq!(state(cx, &list).placeholder, Some("no_match"));
}

// #1454: what the set knows of a member says more than the state of its list, and a member it
// cannot read is not waited for.
#[gpui_kit::test]
async fn an_empty_list_says_why_a_member_could_not_be_read(cx: &mut TestAppContext) {
    let source = || {
        CombinedSource::new(vec![
            member(
                snapshot("ctx-prod", "Status", &[], SyncState::Synced),
                "prod",
                None,
            ),
            member(
                snapshot("ctx-staging", "Status", &[], SyncState::Idle),
                "staging",
                None,
            ),
        ])
        .unwrap()
    };
    let (window, list) = open(cx, source());
    assert_eq!(state(cx, &list).placeholder, Some("loading"));
    list.update(cx, |list, cx| {
        let help = MemberHelp {
            causes: HashMap::from([("ctx-staging".to_owned(), MemberCause::SignIn)]),
            ..Default::default()
        };
        list.set_member_help(help, cx);
    });
    assert_eq!(state(cx, &list).placeholder, Some("failed"));
    assert_eq!(
        message(cx, window),
        (
            "Could not list Pods on every cluster".to_owned(),
            "staging: Sign-in needed.".to_owned()
        )
    );
}

// #1454, #1463: with Problems hiding every row, the list says no problems were found, and only
// for the clusters whose problems were checked.
#[gpui_kit::test]
async fn no_problems_are_claimed_only_where_they_were_checked(cx: &mut TestAppContext) {
    let (window, list) = open(cx, with_staging(&[], SyncState::Synced));
    let healthy = || checked_with_pod("other", "uid-other", &["uid-api", "uid-web"]);
    set_problems(
        cx,
        &list,
        true,
        vec![("ctx-prod", healthy()), ("ctx-staging", healthy())],
    );
    let off = "Turn off Problems to see every row.";
    assert_eq!(
        message(cx, window),
        ("No problems found in Pods".to_owned(), off.to_owned())
    );

    set_problems(cx, &list, false, vec![("ctx-prod", healthy())]);
    assert_eq!(
        message(cx, window),
        (
            "No problems found in Pods on 1 of 2 clusters".to_owned(),
            format!("{off} staging: Problems not checked.")
        )
    );

    // A text filter that hides some rows too: both are counted.
    search(cx, &list, "api");
    assert_eq!(
        message(cx, window),
        (
            "No Pods match the filters".to_owned(),
            "1 hidden by the namespace or text filter. 1 hidden by Problems.".to_owned()
        )
    );
}

// #1454: rows nothing judged yet are marked, and counted beside the note on an unchecked member.
#[gpui_kit::test]
async fn unjudged_rows_are_marked_and_counted_beside_an_unchecked_member(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    set_problems(
        cx,
        &list,
        true,
        vec![("ctx-prod", checked_with_pod("web", "uid-web", &[]))],
    );
    let note = list
        .read_with(cx, |list, _| list.problems_note())
        .expect("a note");
    assert!(note.contains("cannot be checked on staging"), "{note}");
    assert!(note.contains("1 new row has not been checked"), "{note}");
    assert_eq!(
        label(cx, window, "unjudged-ctx-prod/uid-api").as_deref(),
        Some("Not checked for problems yet")
    );
    for judged in ["unjudged-ctx-prod/uid-web", "unjudged-ctx-staging/uid-api"] {
        assert_eq!(label(cx, window, judged), None, "{judged}");
    }
}

// #1454: a set's rows say what manages them, each on its own cluster, with room for it.
#[gpui_kit::test]
async fn managed_rows_carry_their_marker_in_a_set_list(cx: &mut TestAppContext) {
    let pods = |cluster: &str, manager: Option<&str>| {
        let mut pods = snapshot(cluster, "Status", &[("api", "ok")], SyncState::Synced);
        let row = Arc::make_mut(&mut Arc::make_mut(&mut pods).rows[0]);
        row.labels = manager
            .map(|m| (Arc::from(flint_core::gitops::ROW_MANAGER_KEY), Arc::from(m)))
            .into_iter()
            .collect();
        member(pods, cluster, None)
    };
    let source = CombinedSource::new(vec![
        pods("ctx-a", Some("Argo CD: shop")),
        pods("ctx-b", Some("Helm release: shop/web")),
        pods("ctx-c", None),
    ])
    .unwrap();
    let (window, list) = open(cx, source);
    assert!(label(cx, window, "managed-ctx-a/uid-api").is_some());
    assert!(label(cx, window, "managed-ctx-b/uid-api").is_some());
    assert_eq!(label(cx, window, "managed-ctx-c/uid-api"), None);
    assert_eq!(list.read_with(cx, |list, _| list.name_markers), 1);
}

// #1454: metrics that could not be read name their members per reason, on the list and the cell.
#[test]
fn unread_metrics_name_the_members_behind_each_reason() {
    let gaps = [
        ("a", MetricsGap::Forbidden),
        ("b", MetricsGap::Forbidden),
        ("c", MetricsGap::Failed(SafeErrorText::reduced("timed out"))),
    ];
    let members = gaps.iter().map(|(cluster, _)| {
        member(
            snapshot(cluster, "Status", &[("same", "ok")], SyncState::Synced),
            cluster,
            None,
        )
    });
    let sources: MemberSources = gaps
        .iter()
        .map(|(cluster, gap)| {
            let source = UsageSource::Unread(gap.clone());
            ((*cluster).to_owned(), (source, Default::default()))
        })
        .collect();
    let source = CombinedSource::with_usage(members.collect(), &sources).unwrap();
    assert_eq!(
        source.usage.hint.as_deref(),
        Some("No permission to read metrics on a, b. The last metrics read failed on c.")
    );
    let view = source.list.compute(&CombinedQuery::default(), 0);
    let hovers: Vec<String> = view
        .rows()
        .iter()
        .map(|&at| source.usage_hover(at, ColumnRole::CpuUsage).unwrap())
        .collect();
    assert!(hovers[0].contains("access does not allow"), "{hovers:?}");
    assert!(hovers[2].contains("timed out"), "{hovers:?}");
}

// #1463: a chip says how many of its rows match, how many problems they have, and whether they
// are from an older read.
#[gpui_kit::test]
async fn a_chip_counts_its_matches_and_problems(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    let counts = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        list.read_with(cx, |list, _| [list.member_count(0), list.member_count(1)])
    };
    assert_eq!(counts(cx), ["2", "2"]);
    set_problems(
        cx,
        &list,
        false,
        vec![("ctx-prod", checked_with_pod("web", "uid-web", &["uid-api"]))],
    );
    assert_eq!(counts(cx), ["2", "2"], "nothing is filtered");
    assert_eq!(
        label(cx, window, "member-problems-ctx-prod").as_deref(),
        Some("1 problem, the worst critical")
    );
    assert_eq!(
        label(cx, window, "member-problems-ctx-staging").as_deref(),
        Some("Problems cannot be checked")
    );
    assert_eq!(label(cx, window, "member-older-ctx-prod"), None);
    assert!(label(cx, window, "member-older-ctx-staging").is_some());

    list.update(cx, |list, cx| {
        list.problems.toggle();
        list.recompute(cx);
    });
    assert_eq!(counts(cx), ["1 of 2", "2 of 2"]);
    // A cluster left out was not matched, so it keeps its total.
    list.update(cx, |list, cx| list.toggle_cluster_filter("ctx-prod", cx));
    assert_eq!(counts(cx), ["1 of 2", "2"]);
}

// #1463: groups can come worst first, the unchecked before the healthy, each saying so.
#[gpui_kit::test]
async fn groups_can_come_worst_first(cx: &mut TestAppContext) {
    let pods = |cluster: &str, state: SyncState| {
        member(
            snapshot(cluster, "Status", &[("web", "ok")], state),
            cluster,
            None,
        )
    };
    let source = CombinedSource::new(vec![
        pods("a-healthy", SyncState::Synced),
        pods("b-unchecked", SyncState::Reconnecting { error: None }),
        pods("c-failing", SyncState::Synced),
    ])
    .unwrap();
    let (window, list) = open(cx, source);
    let groups = |cx: &mut TestAppContext| -> Vec<String> {
        cx.run_until_parked();
        list.read_with(cx, |list, _| {
            let members = list.shown.list.members();
            let groups = list.view.groups().iter();
            groups
                .map(|group| members[group.member].cluster().to_owned())
                .collect()
        })
    };
    list.update(cx, |list, cx| list.set_group_by_cluster(true, cx));
    assert_eq!(groups(cx), ["a-healthy", "b-unchecked", "c-failing"]);
    click(cx, window, "toggle-groups-worst-first");
    let healthy = ClusterProblems::read(Some(&super::super::super::problems_tests::healthy()));
    set_problems(
        cx,
        &list,
        false,
        vec![
            ("a-healthy", healthy),
            ("c-failing", checked_with_pod("web", "uid-web", &[])),
        ],
    );
    assert_eq!(groups(cx), ["c-failing", "b-unchecked", "a-healthy"]);
    assert_eq!(
        label(cx, window, "group-problems-c-failing").as_deref(),
        Some("1 problem, the worst critical")
    );
    assert_eq!(
        label(cx, window, "group-problems-b-unchecked").as_deref(),
        Some("Problems cannot be checked")
    );
    assert_eq!(label(cx, window, "group-problems-a-healthy"), None);
    assert_eq!(
        label(cx, window, "group-gap-b-unchecked").as_deref(),
        Some("Reconnecting")
    );

    // By name again.
    click(cx, window, "toggle-groups-worst-first");
    assert_eq!(groups(cx), ["a-healthy", "b-unchecked", "c-failing"]);
}
