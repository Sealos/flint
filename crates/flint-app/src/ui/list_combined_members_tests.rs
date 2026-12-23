//! What a set's list says about the members it did not read in full, and about each member's
//! matches and problems.

use std::collections::HashMap;

use flint_core::{RefusalCause, SafeErrorText, SyncState};
use gpui_kit::TestAppContext;

use super::super::super::super::list_combined_usage::MemberSources;
use super::super::super::super::list_usage::{MetricsGap, UsageSource};
use super::super::super::super::set_members::{MemberCause, MemberHelp};
use super::super::super::problems::ClusterProblems;
use super::super::super::problems_tests::{checked_with_pod, healthy as no_problems};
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
    let healthy = || no_problems(&["uid-api", "uid-web"]);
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

// #1468: with Problems on, each row of a set says why it is shown under its cells, and the
// selected one says it in full under the list, where the keyboard reaches it.
#[gpui_kit::test]
async fn each_row_says_why_it_is_shown_with_problems_on(cx: &mut TestAppContext) {
    let (window, list) = open(cx, fixture());
    let height = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            f32::from(window.find("row-ctx-prod/uid-web").bounds().size.height)
        })
        .unwrap()
    };
    let plain = height(cx);
    assert_eq!(label(cx, window, "reason-ctx-prod/uid-web"), None);
    set_problems(
        cx,
        &list,
        true,
        vec![("ctx-prod", checked_with_pod("web", "uid-web", &[]))],
    );
    let reason = label(cx, window, "reason-ctx-prod/uid-web").unwrap();
    assert_eq!(reason, "Container keeps crashing and restarting");
    assert!(height(cx) > plain, "the reason has a line of its own");
    for (id, says) in [
        ("reason-ctx-prod/uid-api", "Not checked for problems yet"),
        ("reason-ctx-staging/uid-api", "Not checked for problems"),
    ] {
        assert_eq!(label(cx, window, id).as_deref(), Some(says), "{id}");
    }

    assert_eq!(label(cx, window, "list-selected-reason"), None);
    let select = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            list.update(cx, |list, cx| {
                let row = super::super::SelectCombinedRow {
                    cluster: "ctx-prod".into(),
                    uid: "uid-web".into(),
                };
                list.on_select_row(&row, window, cx);
            })
        })
        .unwrap();
    };
    select(cx);
    let full = label(cx, window, "list-selected-reason").unwrap();
    assert_eq!(full, format!("web on prod: {reason}"));

    set_problems(cx, &list, true, vec![]);
    // As turning the toggle off does.
    list.update(cx, |list, cx| list.recompute(cx));
    assert_eq!(label(cx, window, "reason-ctx-prod/uid-web"), None);
    assert_eq!(label(cx, window, "list-selected-reason"), None);
    assert_eq!(height(cx), plain);

    // Opened from a count, each row says why without the toggle, and keeps its height when the
    // first problem comes and the last one goes.
    let objects = || {
        let mut objects = flint_core::combined::CombinedObjects::default();
        let uids = ["uid-web", "uid-api"].map(str::to_owned);
        objects.extend("ctx-prod", uids, []);
        Arc::new(objects)
    };
    list.update(cx, |list, cx| {
        list.show_counted("failing pods".into(), objects(), cx)
    });
    let why = |cx: &mut TestAppContext| label(cx, window, "reason-ctx-prod/uid-web");
    assert_eq!(why(cx).as_deref(), Some("Not checked for problems"));
    let tall = height(cx);
    assert!(tall > plain);
    let web = || checked_with_pod("web", "uid-web", &["uid-api"]);
    set_problems(cx, &list, false, vec![("ctx-prod", web())]);
    assert_eq!(why(cx).as_deref(), Some(reason.as_str()));
    assert_eq!(height(cx), tall);
    let healthy = no_problems(&["uid-web", "uid-api"]);
    set_problems(cx, &list, false, vec![("ctx-prod", healthy)]);
    assert_eq!(why(cx).as_deref(), Some("No problem found now"));
    assert_eq!(height(cx), tall);

    // Show Pods and a count of held objects ask for no problems: no row speaks of them.
    list.update(cx, |list, cx| {
        list.show_objects("pods of web".into(), objects(), cx)
    });
    set_problems(cx, &list, false, vec![("ctx-prod", web())]);
    assert_eq!(why(cx), None);
    assert_eq!(height(cx), plain);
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
    assert_eq!(
        list.read_with(cx, |list, _| list.marker_chars),
        crate::ui::list_model::MARKER_CHARS
    );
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
        Some(
            "No permission to read metrics on a, b. The last metrics read failed on c: timed out."
        )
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
    let healthy = no_problems(&[]);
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

// #1454: every state and every cause that keeps a member from being read is named, whatever the
// other member answered. One that does not serve the kind holds no match, so it leaves no gap.
#[gpui_kit::test]
async fn the_message_names_each_state_and_cause(cx: &mut TestAppContext) {
    use flint_core::handle::FailedNext;

    let (window, list) = open(cx, with_staging(&[], SyncState::Synced));
    search(cx, &list, "nothing");
    let checking = SyncState::RetryingRefusal {
        error: "forbidden".into(),
        cause: Some(RefusalCause::Denied),
    };
    let causes = [
        MemberCause::Removed,
        MemberCause::Provisional,
        MemberCause::Moved,
        MemberCause::Paused,
        MemberCause::SignIn,
        MemberCause::Failed(FailedNext::Retry),
        MemberCause::Disconnected,
        MemberCause::Changed,
    ];
    let cases = causes
        .map(|cause| (SyncState::Idle, Some(cause), Some(cause.line())))
        .into_iter()
        .chain([
            (SyncState::Idle, None, Some("Not read")),
            (checking, None, Some("Checking access")),
            (SyncState::Unavailable, None, None),
        ]);
    for (unread, cause, why) in cases {
        list.update(cx, |list, cx| {
            let help = MemberHelp {
                causes: cause
                    .map(|cause| ("ctx-staging".to_owned(), cause))
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            list.set_member_help(help, cx);
            list.set_source(with_staging(&[], unread), cx);
        });
        let hidden = "2 hidden by the namespace or text filter.";
        let (placeholder, title, detail) = match why {
            Some(why) => (
                "no_match_in_part",
                "No Pods match the filters on 1 of 2 clusters",
                format!("{hidden} staging: {why}."),
            ),
            None => ("no_match", "No Pods match the filters", hidden.to_owned()),
        };
        assert_eq!(state(cx, &list).placeholder, Some(placeholder), "{why:?}");
        assert_eq!(message(cx, window), (title.to_owned(), detail));
    }

    // A member that lists only some namespaces.
    let some = member(
        limited(prod(&[("api", "Running")]), &["default"], 3),
        "prod",
        None,
    );
    list.update(cx, |list, cx| {
        list.set_source(CombinedSource::new(vec![some]).unwrap(), cx)
    });
    assert_eq!(
        message(cx, window),
        (
            "No Pods match the filters in what was read".to_owned(),
            "1 hidden by the namespace or text filter. prod: Only some namespaces listed."
                .to_owned()
        )
    );
}

// The problem feed can be ahead of the list: a problem whose row is not there yet is not "none".
#[gpui_kit::test]
async fn a_problem_without_its_row_is_not_called_no_problem(cx: &mut TestAppContext) {
    let (window, list) = open(cx, with_staging(&[], SyncState::Synced));
    let healthy = no_problems(&[]);
    set_problems(
        cx,
        &list,
        true,
        vec![
            (
                "ctx-prod",
                checked_with_pod("new", "uid-new", &["uid-api", "uid-web"]),
            ),
            ("ctx-staging", healthy),
        ],
    );
    assert_eq!(
        message(cx, window),
        (
            "No problems found in Pods on 1 of 2 clusters".to_owned(),
            "Turn off Problems to see every row. prod: Has problems whose rows are not in the \
             list yet."
                .to_owned()
        )
    );
}

// Until the rows of a changed setting are there, the message is about the rows that are.
#[gpui_kit::test]
async fn the_message_keeps_to_the_settings_its_rows_were_computed_with(cx: &mut TestAppContext) {
    let (_window, list) = open(cx, with_staging(&[], SyncState::Synced));
    let healthy = || no_problems(&[]);
    let judged = checked_with_pod("web", "uid-web", &["uid-api"]);
    search(cx, &list, "api");
    set_problems(
        cx,
        &list,
        true,
        vec![("ctx-prod", judged), ("ctx-staging", healthy())],
    );
    let said = |list: &CombinedResourceList| {
        let empty = list.empty_state().expect("no rows");
        (empty, list.empty_text(empty), list.member_count(0))
    };
    let before = list.read_with(cx, |list, _| said(list));
    assert_eq!(before.2, "0 of 2");
    // Read at once, before anything is computed again.
    list.update(cx, |list, cx| {
        list.problems.toggle();
        list.recompute(cx);
        assert_eq!(said(list), before);
        list.problems.toggle();
        list.toggle_cluster_filter("ctx-staging", cx);
        assert_eq!(said(list), before);
        list.query.text.clear();
        assert_eq!(said(list), before);
    });
}

// The keys act from the selected row, so groups that change places keep it on screen.
#[gpui_kit::test]
async fn the_selected_row_stays_on_screen_when_its_group_moves(cx: &mut TestAppContext) {
    let names: Vec<String> = (0..40).map(|i| format!("pod-{i:02}")).collect();
    let rows: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "ok")).collect();
    let source = CombinedSource::new(
        ["ctx-a", "ctx-b"]
            .map(|cluster| {
                let pods = snapshot(cluster, "Status", &rows, SyncState::Synced);
                member(pods, cluster, None)
            })
            .into(),
    )
    .unwrap();
    let (window, list) = open(cx, source);
    list.update(cx, |list, cx| list.set_group_by_cluster(true, cx));
    let healthy = || no_problems(&[]);
    let failing = || checked_with_pod("pod-00", "uid-pod-00", &[]);
    set_problems(
        cx,
        &list,
        false,
        vec![("ctx-a", failing()), ("ctx-b", healthy())],
    );
    click(cx, window, "toggle-groups-worst-first");
    click(cx, window, "row-ctx-a/uid-pod-03");
    let on_screen = |cx: &mut TestAppContext| {
        // The scroll is worked out while one frame is drawn, and the rows follow in the next.
        label(cx, window, "rows");
        label(cx, window, "row-ctx-a/uid-pod-03").is_some()
    };
    assert!(on_screen(cx));
    // b is the worse one now, so its 40 rows come above.
    set_problems(
        cx,
        &list,
        false,
        vec![("ctx-a", healthy()), ("ctx-b", failing())],
    );
    assert!(on_screen(cx), "after a new problem");
    click(cx, window, "toggle-groups-worst-first");
    assert!(on_screen(cx), "after ordering by name");
}

// Worst First says nothing of a kind without problem rules, so it cannot be set there unseen.
#[gpui_kit::test]
async fn worst_first_is_not_set_on_a_kind_without_problems(cx: &mut TestAppContext) {
    let mut shown = (*snapshot("ctx-prod", "Data", &[("a", "1")], SyncState::Synced)).clone();
    shown.kind = flint_core::KindId::new("", "configmaps");
    let (window, list) = open(cx, one(Arc::new(shown)));
    window
        .update(cx, |_, window, cx| {
            list.update(cx, |list, cx| {
                list.on_worst_first(&super::super::ToggleGroupsWorstFirst, window, cx);
            });
        })
        .unwrap();
    assert!(!list.read_with(cx, |list, _| list.worst_first
        || list.query.group_by_cluster));
}

// With Worst First on, new problems filter the rows again only if they can move a group.
#[gpui_kit::test]
async fn new_problems_compute_nothing_while_the_list_is_not_grouped(cx: &mut TestAppContext) {
    let (window, list) = open(cx, with_staging(&[], SyncState::Synced));
    list.update(cx, |list, cx| list.set_group_by_cluster(true, cx));
    cx.run_until_parked();
    click(cx, window, "toggle-groups-worst-first");
    let failing = || vec![("ctx-prod", checked_with_pod("web", "uid-web", &["uid-api"]))];
    let grouped = computes(cx, &list);
    set_problems(cx, &list, false, failing());
    assert_eq!(computes(cx, &list), grouped + 1);
    list.update(cx, |list, cx| list.set_group_by_cluster(false, cx));
    let flat = computes(cx, &list);
    set_problems(cx, &list, false, Vec::new());
    assert_eq!(computes(cx, &list), flat);
}

// With a text filter the message is about matches: the problem a chip counts may be on a row
// the list does not hold yet, so it never says that there are none.
#[gpui_kit::test]
async fn a_text_filter_never_says_there_are_no_problems(cx: &mut TestAppContext) {
    let (window, list) = open(cx, with_staging(&[], SyncState::Synced));
    // Every row passes the text, and Problems hides them all.
    search(cx, &list, "prod");
    set_problems(
        cx,
        &list,
        true,
        vec![
            (
                "ctx-prod",
                checked_with_pod("new", "uid-new", &["uid-api", "uid-web"]),
            ),
            ("ctx-staging", no_problems(&[])),
        ],
    );
    assert_eq!(
        label(cx, window, "member-problems-ctx-prod").as_deref(),
        Some("1 problem, the worst critical")
    );
    assert_eq!(
        message(cx, window),
        (
            "No Pods match the filters".to_owned(),
            "2 hidden by Problems.".to_owned()
        )
    );
}
