//! The External Secrets screen of a cluster set: what each kind of member says (with the
//! operator, without it, still connecting, forbidden, not readable), that no member is ever
//! shown as healthy for want of data, and the screen in a running set. Covers UP-129.
//!
//! The issue asks for a check on two kind clusters. Kind cannot run on the test hosts, so the
//! members are covered here with view tests, and their pinned reads with the fake API server in
//! `flint-e2e/tests/external_secrets.rs`.

use std::sync::Arc;

use flint_core::external_secrets::{
    self, Detection, EsKind, ExternalSecret, GROUP, Inventory, KindRead, ReadGap, SecretPresence,
    SecretStore,
};
use flint_core::handle::ReadPin;
use flint_core::{ConnectionState, Event, SectionKind, ServerVersion, SyncState};
use gpui_kit::TestAppContext;
use gpui_kit::test::TestAppContextExt as _;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::super::external_secrets::{
    CHECKING_TARGETS, Input, Loaded, NOTHING_FOUND, OpenScope, Opened, Refused, ScreenModel,
};
use super::super::external_secrets_rows::MAX_ROWS;
use super::super::nav::EXTERNAL_SECRETS_ID;
use super::super::support_tests::{
    CURRENT_GENERATION, TestWorkspace, WAIT, discovery, entry, kubeconfig_yaml, objects,
    open_workspace_with, section, standard_sections,
};
use super::*;
use core::prelude::v1::test;

fn now() -> Timestamp {
    "2026-11-30T12:00:00Z".parse().unwrap()
}

fn ago(seconds: i64) -> String {
    Timestamp::from_second(now().as_second() - seconds)
        .unwrap()
        .to_string()
}

fn es(name: &str, store: &str, ok: bool) -> ExternalSecret {
    ExternalSecret::from_object(&json!({
        "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
        "spec": {"secretStoreRef": {"name": store}, "refreshInterval": "1h"},
        "status": {"refreshTime": ago(600), "conditions": [
            {"type": "Ready", "status": if ok { "True" } else { "False" },
             "reason": if ok { "SecretSynced" } else { "SecretSyncedError" }}]},
    }))
    .unwrap()
}

fn store(name: &str, ready: bool) -> SecretStore {
    SecretStore::from_object(
        &json!({"metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
            "spec": {"provider": {"vault": {}}},
            "status": {"conditions": [{"type": "Ready",
                "status": if ready { "True" } else { "False" }, "reason": "x"}]}}),
        false,
    )
    .unwrap()
}

fn inventory(external: Vec<ExternalSecret>, stores: Vec<SecretStore>) -> Inventory {
    let mut secrets = SecretPresence::default();
    for target in external.iter().filter(|e| e.checks_target()) {
        secrets.set("shop", target.target.clone(), true);
    }
    Inventory {
        external_secrets: KindRead::Listed(external),
        cluster_external_secrets: KindRead::Listed(Vec::new()),
        secret_stores: KindRead::Listed(stores),
        cluster_secret_stores: KindRead::Listed(Vec::new()),
        secrets,
    }
}

/// Two failing `ExternalSecret`s and a healthy one behind a store that is not ready.
fn failing() -> Inventory {
    inventory(
        vec![
            es("db", "vault", false),
            es("api", "vault", false),
            es("fine", "good", true),
        ],
        vec![store("vault", false), store("good", true)],
    )
}

fn healthy() -> Inventory {
    inventory(vec![es("web", "good", true)], vec![store("good", true)])
}

fn denied() -> Inventory {
    Inventory {
        external_secrets: KindRead::Unreadable(ReadGap::Forbidden),
        cluster_external_secrets: KindRead::Unreadable(ReadGap::Forbidden),
        secret_stores: KindRead::Unreadable(ReadGap::Forbidden),
        cluster_secret_stores: KindRead::Unreadable(ReadGap::Forbidden),
        secrets: SecretPresence::default(),
    }
}

fn scope(cluster: &str) -> OpenScope {
    OpenScope {
        cluster: cluster.into(),
        server: Some(format!("https://{cluster}.example")),
    }
}

/// What a member's own screen says of `loaded`, with `change` on its input.
fn screen_of<'a>(
    cluster: &str,
    loaded: Option<&'a Loaded>,
    change: impl FnOnce(&mut Input<'a>),
) -> ScreenModel {
    let scope: &'static OpenScope = Box::leak(Box::new(scope(cluster)));
    let mut input = Input {
        loaded,
        read_error: None,
        refused: None,
        targets_pending: false,
        targets_error: None,
        batches: Box::leak(Box::default()),
        opened: Box::leak(Box::new(Opened::default())),
        connected: true,
        now: now(),
        scope,
    };
    change(&mut input);
    ScreenModel::build(&input)
}

fn read(cluster: &str, inventory: Inventory) -> Source {
    let loaded = Loaded::new(inventory, now());
    Source::Screen {
        model: Box::new(screen_of(cluster, Some(&loaded), |_| {})),
        down: None,
    }
}

/// The set's model with the lists as they open.
fn set_model(facts: &[MemberFacts]) -> SetModel {
    SetModel::build(facts, MAX_ROWS, MAX_ROWS, None)
}

fn fact(cluster: &str, source: Source) -> MemberFacts {
    MemberFacts {
        cluster: cluster.into(),
        shown: cluster.into(),
        tag: None,
        source,
    }
}

fn state_of(model: &SetModel, cluster: &str) -> MemberState {
    model
        .members
        .iter()
        .find(|m| m.cluster == cluster)
        .unwrap()
        .state
}

fn count(model: &SetModel, kind: EsKind) -> &SetCount {
    model.counts.iter().find(|c| c.kind == kind).unwrap()
}

/// Members of every kind: with the operator and failures, without it, still connecting,
/// forbidden, changed, and one whose discovery cannot say.
fn mixed_members() -> Vec<MemberFacts> {
    let denied = Loaded::new(denied(), now());
    vec![
        fact("with-operator", read("with-operator", failing())),
        fact("no-operator", Source::Closed(Closed::NoOperator)),
        fact(
            "connecting",
            Source::Closed(Closed::Waiting("Connecting…".into())),
        ),
        fact(
            "forbidden",
            Source::Screen {
                model: Box::new(screen_of("forbidden", Some(&denied), |_| {})),
                down: None,
            },
        ),
        fact(
            "changed",
            Source::Closed(Closed::Blocked("changed since this set opened".into())),
        ),
        fact(
            "unsure",
            Source::Closed(Closed::NotConfirmed(String::new())),
        ),
    ]
}

// covers UP-129: a member without the operator, still connecting, forbidden, changed or
// unconfirmed is shown as such and adds nothing: it is never counted as healthy.
#[test]
fn members_that_cannot_be_read_are_shown_as_such_and_never_as_healthy() {
    let model = set_model(&mixed_members());
    let states: Vec<_> = model.members.iter().map(|m| m.state).collect();
    assert_eq!(
        states,
        [
            MemberState::Counted,
            MemberState::NoOperator,
            MemberState::Waiting,
            MemberState::Forbidden,
            MemberState::Blocked,
            MemberState::NotConfirmed,
        ]
    );
    assert_eq!(model.counted(), 1);
    // Only the member that was read has rows.
    assert!(
        model
            .attention
            .iter()
            .all(|row| row.cluster == "with-operator")
    );
    assert!(
        model
            .stores
            .iter()
            .all(|row| row.cluster == "with-operator")
    );
    assert_eq!(model.attention.len(), 3, "two failing syncs and the store");
    // The numbers say how many clusters they cover.
    let externals = count(&model, EsKind::ExternalSecret);
    assert_eq!(
        externals.text,
        "3, 2 failing on 1 of 6 clusters; 4 clusters not read"
    );
    assert_eq!((externals.covered, externals.of), (1, 6));
    assert_eq!(externals.failing, 2);
    // Each excluded member says why.
    let detail = |cluster: &str| {
        model
            .members
            .iter()
            .find(|m| m.cluster == cluster)
            .unwrap()
            .detail
            .clone()
    };
    assert_eq!(detail("no-operator"), NO_OPERATOR);
    assert_eq!(detail("connecting"), "Connecting…");
    assert_eq!(detail("forbidden"), FORBIDDEN);
    assert_eq!(detail("changed"), "changed since this set opened");
    assert_eq!(detail("unsure"), NOT_CONFIRMED);
}

// covers UP-129
#[test]
fn a_set_where_no_member_can_be_read_counts_nothing() {
    let members = vec![
        fact("a", Source::Closed(Closed::NoOperator)),
        fact(
            "b",
            Source::Closed(Closed::Waiting("Not connected.".into())),
        ),
    ];
    let model = set_model(&members);
    assert_eq!(model.counted(), 0);
    assert!(model.counts.is_empty(), "no zero is shown as a count");
    assert!(model.attention.is_empty() && model.stores.is_empty());
}

// covers UP-129
#[test]
fn counts_add_up_across_the_members_read_and_failures_carry_their_cluster() {
    let model = set_model(&[
        fact("one", read("one", failing())),
        fact("two", read("two", healthy())),
    ]);
    let externals = count(&model, EsKind::ExternalSecret);
    assert_eq!(externals.text, "4, 2 failing");
    assert_eq!((externals.covered, externals.of), (2, 2));
    let stores = count(&model, EsKind::SecretStore);
    assert_eq!(stores.text, "3, 1 failing");
    let mut readiness: Vec<_> = model
        .view_state()
        .stores
        .into_iter()
        .map(|row| row.ready)
        .collect();
    readiness.sort_unstable();
    assert_eq!(readiness, ["Not ready", "Ready", "Ready"]);
    // The same names on two clusters keep their own rows and element ids.
    let ids: Vec<_> = model.stores.iter().map(|s| s.id.clone()).collect();
    assert_eq!(ids.len(), 3);
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), 3, "{ids:?}");
    assert_eq!(
        model
            .stores
            .iter()
            .filter(|s| s.row.name == "good")
            .map(|s| s.cluster.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    // A row opens its object on its own cluster, on the server it was read on.
    let open = &model.attention[0].row.open;
    assert_eq!(open.cluster.as_deref(), Some("one"));
    assert_eq!(open.server.as_deref(), Some("https://one.example"));
}

// covers UP-129: the operator is installed and has nothing: zero of everything, still
// said to be a cluster of the count.
#[test]
fn a_member_with_the_operator_and_nothing_in_it_counts_zero() {
    let model = set_model(&[
        fact("one", read("one", failing())),
        fact("empty", read("empty", inventory(Vec::new(), Vec::new()))),
    ]);
    assert_eq!(state_of(&model, "empty"), MemberState::Empty);
    assert_eq!(model.counted(), 2);
    assert_eq!(count(&model, EsKind::ExternalSecret).text, "3, 2 failing");
    assert_eq!(count(&model, EsKind::ExternalSecret).covered, 2);
}

// covers UP-129: a kind one member cannot list is not folded into the sum as zero.
#[test]
fn a_kind_a_member_cannot_list_is_not_counted_as_zero() {
    let mut partial = healthy();
    partial.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    let model = set_model(&[
        fact("one", read("one", failing())),
        fact("two", read("two", partial)),
    ]);
    assert_eq!(
        count(&model, EsKind::SecretStore).text,
        "2, 1 failing on 1 of 2 clusters; 1 cluster cannot be read"
    );
    assert_eq!(count(&model, EsKind::ExternalSecret).text, "4, 2 failing");
}

// covers UP-129: a member that was read and then lost keeps its rows, marked out of date.
#[test]
fn a_member_that_went_down_keeps_its_rows_marked_out_of_date() {
    let loaded = Loaded::new(failing(), now());
    let model = screen_of("one", Some(&loaded), |input| input.connected = false);
    let set = set_model(&[fact(
        "one",
        Source::Screen {
            model: Box::new(model),
            down: Some("Reconnecting: boom".into()),
        },
    )]);
    assert_eq!(set.members[0].state, MemberState::OutOfDate);
    assert!(
        set.members[0]
            .detail
            .contains("The cluster is not connected")
    );
    assert!(set.attention.iter().all(|row| row.out_of_date));
    assert!(set.stores.iter().all(|row| row.out_of_date));
    // Nothing read before: the reason it is down.
    let nothing = screen_of("two", None, |input| input.connected = false);
    let set = set_model(&[fact(
        "two",
        Source::Screen {
            model: Box::new(nothing),
            down: Some("Sign-in needed: expired".into()),
        },
    )]);
    assert_eq!(set.members[0].state, MemberState::Waiting);
    assert_eq!(set.members[0].detail, "Sign-in needed: expired");
}

// covers UP-129
#[test]
fn before_the_first_read_and_after_a_refused_or_failed_one_the_member_says_so() {
    let first = screen_of("one", None, |_| {});
    let refused = screen_of("two", None, |input| input.refused = Some(Refused::Changed));
    let failed = screen_of("three", None, |input| input.read_error = Some("boom"));
    let set = set_model(&[
        fact(
            "one",
            Source::Screen {
                model: Box::new(first),
                down: None,
            },
        ),
        fact(
            "two",
            Source::Screen {
                model: Box::new(refused),
                down: None,
            },
        ),
        fact(
            "three",
            Source::Screen {
                model: Box::new(failed),
                down: None,
            },
        ),
    ]);
    assert_eq!(state_of(&set, "one"), MemberState::Loading);
    assert_eq!(state_of(&set, "two"), MemberState::Blocked);
    assert_eq!(state_of(&set, "three"), MemberState::Unreadable);
    assert_eq!(set.counted(), 0);
}

// covers UP-129
#[test]
fn the_lists_are_capped_across_the_set_and_say_who_was_left_out() {
    let many: Vec<ExternalSecret> = (0..80)
        .map(|n| es(&format!("es{n:03}"), "vault", false))
        .collect();
    let big = inventory(many, vec![store("vault", true)]);
    let model = set_model(&[
        fact("one", read("one", big.clone())),
        fact("two", read("two", big)),
    ]);
    assert_eq!(model.attention.len(), MAX_ROWS);
    assert_eq!(model.attention_more, 160 - MAX_ROWS);
    assert_eq!(
        model.attention_left_out,
        [("one".to_owned(), 30), ("two".to_owned(), 30)]
    );
    assert_eq!(
        left_out_text(model.attention_more, &model.attention_left_out),
        "And 60 more: 30 on one, 30 on two."
    );
}

// covers UP-129: one noisy member does not hide another's failures.
#[test]
fn a_noisy_first_member_does_not_hide_the_second() {
    let many: Vec<ExternalSecret> = (0..150)
        .map(|n| es(&format!("es{n:03}"), "vault", false))
        .collect();
    let model = set_model(&[
        fact(
            "one",
            read("one", inventory(many, vec![store("vault", true)])),
        ),
        fact("two", read("two", failing())),
    ]);
    let second: Vec<_> = model
        .attention
        .iter()
        .filter(|row| row.cluster == "two")
        .map(|row| row.row.name.as_str())
        .collect();
    assert_eq!(second, ["vault", "api", "db"]);
    assert_eq!(model.attention[0].cluster, "two", "stores come first");
    assert_eq!(model.stores[0].cluster, "two", "not ready stores first");
    assert_eq!(model.stores[0].row.name, "vault");
    assert_eq!(model.attention_left_out, [("one".to_owned(), 51)]);
}

// covers UP-129: a member that cannot list one kind says which and why.
#[test]
fn a_member_denied_one_kind_is_partly_read() {
    let mut partial = healthy();
    partial.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    let model = set_model(&[fact("one", read("one", partial))]);
    assert_eq!(model.members[0].state, MemberState::PartlyRead);
    assert_eq!(model.members[0].detail, "Secret Stores: no access.");
    assert_eq!(
        model.members[0].description(),
        "one: Partly read. Secret Stores: no access."
    );
    assert_eq!(model.counted(), 1);
    assert_eq!(model.empty_text(), NOTHING_FOUND);
    assert_eq!(
        model.notes,
        ["one: Secret Stores could not be read: no access."]
    );
}

// covers UP-129: the plain all-clear only when every member was read in full.
#[test]
fn a_set_with_a_gap_anywhere_does_not_say_all_is_well() {
    let clean = set_model(&[
        fact("one", read("one", healthy())),
        fact("none", Source::Closed(Closed::NoOperator)),
    ]);
    assert_eq!(clean.empty_text(), NOTHING_TO_ATTEND);

    let mut pending = healthy();
    pending.secrets = SecretPresence::default();
    let loaded = Loaded::new(pending, now());
    let waiting = screen_of("two", Some(&loaded), |input| input.targets_pending = true);
    let set = set_model(&[
        fact("one", read("one", healthy())),
        fact(
            "two",
            Source::Screen {
                model: Box::new(waiting),
                down: None,
            },
        ),
    ]);
    assert_eq!(set.empty_text(), NOTHING_FOUND);
    assert_eq!(set.notes, [format!("two: {CHECKING_TARGETS}")]);

    let set = set_model(&[
        fact("one", read("one", healthy())),
        fact(
            "three",
            Source::Closed(Closed::Waiting("Connecting…".into())),
        ),
    ]);
    assert_eq!(set.empty_text(), NOTHING_FOUND);
    assert_eq!(set.notes, ["Not read: three."]);
}

/// `count` stores that are not ready.
fn broken_stores(count: usize) -> Inventory {
    let stores = (0..count)
        .map(|n| store(&format!("s{n:03}"), false))
        .collect();
    inventory(Vec::new(), stores)
}

// covers UP-129: one member's broken stores do not push out another's.
#[test]
fn a_noisy_members_stores_do_not_push_out_the_next() {
    let model = set_model(&[
        fact("one", read("one", broken_stores(150))),
        fact("two", read("two", broken_stores(1))),
    ]);
    assert_eq!(model.stores.len(), MAX_ROWS);
    assert!(model.stores.iter().any(|store| store.cluster == "two"));
    assert_eq!(model.stores_left_out, [("one".to_owned(), 51)]);
}

// covers UP-129: a member with a target that could not be checked, or with rows from an
// earlier read, is no all-clear.
#[test]
fn a_member_unchecked_or_out_of_date_is_not_an_all_clear() {
    let mut unchecked = healthy();
    unchecked.secrets.insert(
        "shop",
        "web",
        external_secrets::TargetPresence::Unknown(ReadGap::Forbidden),
    );
    let set = set_model(&[fact("one", read("one", unchecked))]);
    assert_eq!(set.empty_text(), NOTHING_FOUND);
    assert!(set.notes[0].starts_with("one: 1 target Secret"), "{set:?}");

    let loaded = Loaded::new(healthy(), now());
    let stale = screen_of("one", Some(&loaded), |input| {
        input.read_error = Some("boom")
    });
    let set = set_model(&[fact(
        "one",
        Source::Screen {
            model: Box::new(stale),
            down: None,
        },
    )]);
    assert_eq!(set.empty_text(), NOTHING_FOUND);
    assert!(set.notes[0].contains("boom"), "{:?}", set.notes);
}

/// What `cluster` said when it was read, and is not connected any more.
fn lost(cluster: &str, inventory: Inventory) -> Source {
    let loaded = Loaded::new(
        inventory,
        Timestamp::from_second(now().as_second() - 300).unwrap(),
    );
    Source::Screen {
        model: Box::new(screen_of(cluster, Some(&loaded), |input| {
            input.connected = false
        })),
        down: Some("Reconnecting: boom".into()),
    }
}

// covers UP-129: the numbers of a member that went down are not current, and every total they are
// in says so.
#[test]
fn totals_with_a_lost_member_are_out_of_date() {
    let set = set_model(&[
        fact("one", read("one", healthy())),
        fact("two", lost("two", failing())),
    ]);
    assert_eq!(set.counts.len(), 4);
    for count in &set.counts {
        assert!(count.out_of_date, "{count:?}");
        assert!(count.text.contains("(out of date)"), "{count:?}");
    }
    let secrets = count(&set, EsKind::ExternalSecret).tile();
    assert_eq!(secrets.value, "4, 2 failing", "the number stands alone");
    let parents = count(&set, EsKind::ClusterExternalSecret).tile();
    assert_eq!((parents.value.as_str(), parents.tone), ("0", Tone::Unsure));
    let current = set_model(&[fact("one", read("one", healthy()))]);
    assert!(current.counts.iter().all(|count| !count.out_of_date));
    assert_eq!(
        count(&current, EsKind::ExternalSecret).tile().tone,
        Tone::Plain
    );
}

// covers UP-129: a member that had nothing and went down does not go on saying it has nothing.
#[test]
fn an_empty_member_that_went_down_says_when_it_was_read_and_why() {
    let empty = lost("one", inventory(Vec::new(), Vec::new()));
    let set = set_model(&[fact("one", empty)]);
    assert_eq!(set.members[0].state, MemberState::OutOfDate);
    assert_eq!(
        set.members[0].detail,
        "There were no ExternalSecrets or secret stores. Showing what was read 5m ago. The \
         cluster is not connected."
    );
    assert!(count(&set, EsKind::ExternalSecret).out_of_date);
}

// covers UP-129: the member with the most stores not ready comes first, and one that was not read
// says why in place of a zero.
#[test]
fn members_are_listed_worst_first_with_their_failures() {
    let mild = inventory(vec![es("db", "good", false)], vec![store("good", true)]);
    let set = set_model(&[
        fact("healthy", read("healthy", healthy())),
        fact(
            "waiting",
            Source::Closed(Closed::Waiting("Connecting…".into())),
        ),
        fact("mild", read("mild", mild)),
        fact("bad", read("bad", failing())),
    ]);
    let lines: Vec<_> = set
        .members
        .iter()
        .map(|line| (line.shown.as_str(), line.failures()))
        .collect();
    assert_eq!(
        lines,
        [
            (
                "bad",
                Some("1 store not ready, 2 External Secrets failing".to_owned())
            ),
            ("mild", Some("1 External Secret failing".to_owned())),
            ("healthy", None),
            ("waiting", None),
        ]
    );
    assert_eq!(set.members[3].detail, "Connecting…");
    // The rows still belong to the member they were read on.
    assert_eq!(set.attention[0].shown, "bad");
}

// covers UP-129: a total without a member that may have some does not look healthy, whatever kept
// the member from being read. One without the operator has none, so it changes nothing.
#[test]
fn a_total_without_a_member_does_not_look_healthy() {
    let tile = |source: Source| {
        let set = set_model(&[fact("one", read("one", healthy())), fact("two", source)]);
        count(&set, EsKind::ExternalSecret).tile()
    };
    let screen = |loaded: Option<&Loaded>, change: fn(&mut Input)| Source::Screen {
        model: Box::new(screen_of("two", loaded, change)),
        down: None,
    };
    let denied = Loaded::new(denied(), now());
    for (state, source) in [
        ("forbidden", screen(Some(&denied), |_| {})),
        ("loading", screen(None, |_| {})),
        ("never read", screen(None, |i| i.read_error = Some("boom"))),
        ("disconnected", screen(None, |i| i.connected = false)),
        (
            "changed",
            screen(None, |i| i.refused = Some(Refused::Changed)),
        ),
        ("waiting", Source::Closed(Closed::Waiting("…".into()))),
        ("blocked", Source::Closed(Closed::Blocked("…".into()))),
        (
            "unconfirmed",
            Source::Closed(Closed::NotConfirmed(String::new())),
        ),
    ] {
        let tile = tile(source);
        assert_eq!(tile.tone, Tone::Unsure, "{state}");
        assert_eq!(
            tile.coverage.as_deref(),
            Some("on 1 of 2 clusters; 1 cluster not read"),
            "{state}"
        );
    }
    let without = tile(Source::Closed(Closed::NoOperator));
    assert_eq!(without.tone, Tone::Plain);
    assert_eq!(without.coverage.as_deref(), Some("on 1 of 2 clusters"));
}

// covers UP-129: a kind a member serves and has not read yet is not folded in as none.
#[gpui_kit::test]
async fn a_kind_a_member_has_not_read_yet_does_not_look_healthy(cx: &mut TestAppContext) {
    let (_, view) = open_screen(
        cx,
        vec![
            readable("alpha", "https://alpha.example", None),
            readable("beta", "https://beta.example", None),
        ],
    );
    feed(cx, &view, "alpha", healthy());
    let mut partial = healthy();
    partial.secret_stores = KindRead::NotServed;
    feed(cx, &view, "beta", partial);
    let model = view.read_with(cx, |view, cx| view.model_at(now(), cx));
    let stores = count(&model, EsKind::SecretStore);
    assert_eq!(stores.text, "1 on 1 of 2 clusters; 1 cluster not read");
    assert_eq!(stores.tile().tone, Tone::Unsure);
}

// covers UP-129: narrowed to one cluster, the lists hold its rows alone; the counts, the clusters
// and the notes stay the whole set's. One that is not counted any more brings the others back.
#[test]
fn the_lists_narrow_to_one_cluster() {
    let mut partial = healthy();
    partial.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    let facts = [
        fact("one", read("one", failing())),
        fact("two", read("two", partial)),
        fact("three", Source::Closed(Closed::Waiting("…".into()))),
    ];
    let all = set_model(&facts);
    let of = |cluster: &str| SetModel::build(&facts, MAX_ROWS, MAX_ROWS, Some(&cluster.to_owned()));
    let two = of("two");
    assert!(two.attention.is_empty() && two.stores.is_empty());
    assert_eq!(two.empty_text(), NOTHING_FOUND, "what it could not list");
    assert_eq!(
        (&two.counts, &two.members, &two.notes),
        (&all.counts, &all.members, &all.notes)
    );
    assert_eq!(of("one").attention.len(), all.attention.len());
    let gone = of("three");
    assert_eq!(gone.only, None);
    assert_eq!(gone.attention.len(), all.attention.len());
}

// covers UP-129: a cluster's line narrows the lists to it and back.
#[gpui_kit::test]
async fn a_clusters_line_narrows_the_lists(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", true);
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = screen(cx, &t).unwrap();
    feed(cx, &view, "kind-alpha", failing());
    feed(cx, &view, "kind-beta", failing());
    let clusters = |cx: &mut TestAppContext| {
        let rows = state(cx, &view).stores;
        rows.into_iter()
            .map(|row| row.cluster)
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(clusters(cx).len(), 2);
    let beta = "external-secrets-set-member-1/only";
    t.click(cx, beta);
    assert_eq!(clusters(cx), ["kind-beta".to_owned()].into());
    assert_eq!(
        t.label(cx, "external-secrets-set-only").as_deref(),
        Some("The lists show only kind-beta.")
    );
    t.click(cx, beta);
    assert_eq!(clusters(cx).len(), 2);
}

// covers UP-129 (#1445): Read by and a tile open the combined list, narrowed to what they count.
#[gpui_kit::test]
async fn counts_open_the_combined_list_of_what_they_count(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", true);
    let open = |cx: &mut TestAppContext| {
        t.dispatch(cx, OPEN, Value::Null).unwrap();
        let view = screen(cx, &t).unwrap();
        feed(cx, &view, "kind-alpha", failing());
        feed(cx, &view, "kind-beta", healthy());
        cx.run_until_parked();
        view
    };
    let label = |cx: &mut TestAppContext| {
        assert!(screen(cx, &t).is_none(), "the list takes its place");
        t.workspace.read_with(cx, |ws, cx| {
            let list = ws.set_list_for_test().unwrap();
            list.read(cx).objects_label().map(str::to_owned)
        })
    };
    open(cx);
    t.click(
        cx,
        "external-secrets-set-store-1-secretstores/shop/good/read-by",
    );
    assert_eq!(
        label(cx).as_deref(),
        Some("External Secrets that read from SecretStore shop/good on kind-beta")
    );
    open(cx);
    t.click(
        cx,
        (
            "external-secrets-set-count",
            EsKind::ExternalSecret as usize,
        ),
    );
    assert_eq!(
        label(cx).as_deref(),
        Some("failing External Secrets on kind-alpha")
    );
    let view = open(cx);
    feed(cx, &view, "kind-alpha", healthy());
    cx.run_until_parked();
    t.click(
        cx,
        (
            "external-secrets-set-count",
            EsKind::ExternalSecret as usize,
        ),
    );
    assert_eq!(
        label(cx).as_deref(),
        Some("External Secrets on 2 clusters"),
        "none fails, so all it counts"
    );
    // The long note of a narrow pane leaves its button in it.
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(size(px(760.), px(1400.)));
    open(cx);
    t.click(
        cx,
        "external-secrets-set-store-1-secretstores/shop/good/read-by",
    );
    let show_all = t.find(cx, "combined-show-all").unwrap().bounds();
    assert!(show_all.right() <= px(760.), "{show_all:?}");
}

// covers UP-129 (#1445): where a set's stores have no Read by column, it is below its row, and the
// pointer and the keyboard both open its list.
#[gpui_kit::test]
async fn read_by_is_below_its_row_in_a_narrow_set(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", true);
    let row = "external-secrets-set-store-1-secretstores/shop/good";
    let read_by = format!("{row}/read-by");
    let open = |cx: &mut TestAppContext, height: f32| {
        t.dispatch(cx, OPEN, Value::Null).unwrap();
        let view = screen(cx, &t).unwrap();
        feed(cx, &view, "kind-alpha", failing());
        feed(cx, &view, "kind-beta", healthy());
        gpui_kit::VisualTestContext::from_window(t.window, cx)
            .simulate_resize(size(px(760.), px(height)));
        // The second frame knows the width.
        for _ in 0..2 {
            t.find(cx, row);
            cx.run_until_parked();
        }
    };
    let opened = |cx: &mut TestAppContext| {
        assert!(screen(cx, &t).is_none(), "the list takes its place");
        let label = t.workspace.read_with(cx, |ws, cx| {
            let list = ws.set_list_for_test().unwrap();
            list.read(cx).objects_label().map(str::to_owned)
        });
        assert_eq!(
            label.as_deref(),
            Some("External Secrets that read from SecretStore shop/good on kind-beta")
        );
    };

    open(cx, 1400.);
    let (store, button) = (
        t.find(cx, row).unwrap().bounds(),
        t.find(cx, read_by.clone()).unwrap().bounds(),
    );
    assert!(button.top() >= store.bottom(), "{button:?} {store:?}");
    assert!(button.right() <= px(760.), "{button:?}");
    t.click(cx, read_by.clone());
    opened(cx);

    open(cx, 600.);
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    t.focus_workspace(cx);
    assert!(
        (0..12).any(|_| {
            t.press(cx, "tab");
            t.find(cx, "external-secrets-set-focus-ring").is_some()
        }),
        "Tab reaches the screen"
    );
    let focused = |cx: &mut TestAppContext, id: &str| {
        t.find(cx, id.to_owned()).unwrap().focused() == Some(true)
    };
    assert!(
        (0..40).any(|_| {
            t.press(cx, "down");
            focused(cx, row)
        }),
        "Down reaches the row"
    );
    t.press(cx, "down");
    assert!(focused(cx, &read_by), "Read by comes after its row");
    let at = t.find(cx, read_by.clone()).unwrap().bounds();
    assert!(
        at.top() >= px(0.) && at.bottom() <= px(600.),
        "scrolled into view: {at:?}"
    );
    // The clusters' buttons above are scrolled back into view too.
    let only = "external-secrets-set-member-0/only";
    assert!(
        (0..40).any(|_| {
            t.press(cx, "up");
            focused(cx, only)
        }),
        "Up reaches Show Only"
    );
    let at = t.find(cx, only).unwrap().bounds();
    assert!(
        at.top() >= px(0.) && at.bottom() <= px(600.),
        "scrolled into view: {at:?}"
    );
    assert!(
        (0..40).any(|_| {
            t.press(cx, "down");
            focused(cx, &read_by)
        }),
        "Down comes back to Read by"
    );
    t.press(cx, "enter");
    opened(cx);
}

// covers UP-129: what a total leaves out is apart from its number.
#[test]
fn a_total_keeps_its_coverage_apart_from_its_number() {
    let mut partial = healthy();
    partial.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    let set = set_model(&[
        fact("one", read("one", healthy())),
        fact("two", read("two", partial)),
    ]);
    let tile = count(&set, EsKind::SecretStore).tile();
    assert_eq!(tile.value, "1");
    assert_eq!(
        tile.coverage.as_deref(),
        Some("on 1 of 2 clusters; 1 cluster cannot be read")
    );
    assert_eq!(tile.tone, Tone::Unsure);
}

// Views

// covers UP-129: a long cluster name does not push out that its rows are old, and the member's
// colour tag is on its line and its rows.
#[gpui_kit::test]
async fn a_row_shows_its_tag_and_that_it_is_old_beside_a_long_name(cx: &mut TestAppContext) {
    use gpui_kit::test::TestWindowExt as _;
    let mut member = readable("alpha", "https://alpha.example", None);
    member.shown = "a-very-long-cluster-name-".repeat(5);
    member.tag = Some(ClusterTag::Red);
    let (window, view) = open_screen(cx, vec![member.clone()]);
    feed(cx, &view, "alpha", failing());
    let Access::Readable { down, .. } = &mut member.access else {
        panic!("readable");
    };
    *down = Some("Not connected.".into());
    view.update(cx, |view, cx| view.set_members(vec![member], cx));
    cx.run_until_parked();
    let model = state(cx, &view);
    let rows = [model.attention[0].id.clone(), model.stores[0].id.clone()];
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for row in &rows {
            let find = |part: &str| {
                window
                    .find(gpui_kit::ElementId::Name(format!("{row}/{part}").into()))
                    .bounds()
            };
            let (cell, mark) = (find("cluster"), find("out-of-date"));
            assert!(mark.size.width >= gpui_kit::px(40.), "{mark:?}");
            assert!(mark.right() <= cell.right(), "{mark:?} in {cell:?}");
            assert!(find("tag").size.width > gpui_kit::px(0.));
        }
    })
    .unwrap();
    assert_eq!(
        label(cx, window, "external-secrets-set-member-0/tag").as_deref(),
        Some("Colour tag: Red")
    );
}

fn pin(server: &str) -> ReadPin {
    ReadPin {
        definition: 1,
        server: Some(server.into()),
    }
}

fn operator_kinds() -> flint_core::external_secrets::EsoKinds {
    match external_secrets::detect(&discovery(vec![operator_group()])) {
        Detection::Served(kinds) => kinds,
        other => panic!("not served: {other:?}"),
    }
}

fn operator_group() -> flint_core::NavSection {
    let kind = |plural: &str, kind: &str, label: &str, namespaced| {
        entry(GROUP, plural, kind, label, namespaced)
    };
    section(
        GROUP,
        SectionKind::ApiGroup,
        vec![
            kind(
                "externalsecrets",
                "ExternalSecret",
                "External Secrets",
                true,
            ),
            kind(
                "clusterexternalsecrets",
                "ClusterExternalSecret",
                "Cluster External Secrets",
                false,
            ),
            kind("secretstores", "SecretStore", "Secret Stores", true),
            kind(
                "clustersecretstores",
                "ClusterSecretStore",
                "Cluster Secret Stores",
                false,
            ),
        ],
    )
}

fn readable(cluster: &str, server: &str, down: Option<&str>) -> MemberInput {
    MemberInput {
        cluster: cluster.into(),
        shown: cluster.into(),
        tag: None,
        access: Access::Readable {
            pin: pin(server),
            kinds: operator_kinds(),
            down: down.map(str::to_owned),
        },
    }
}

fn closed(cluster: &str, why: Closed) -> MemberInput {
    MemberInput {
        cluster: cluster.into(),
        shown: cluster.into(),
        tag: None,
        access: Access::Closed(why),
    }
}

fn open_screen(
    cx: &mut TestAppContext,
    members: Vec<MemberInput>,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<ExternalSecretsSetView>,
) {
    cx.update(gpui_kit::init);
    let mut view = None;
    let window = cx
        .update(|cx| {
            gpui_kit::open_window(
                gpui_kit::WindowOptions {
                    window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds {
                        origin: gpui_kit::Point::default(),
                        size: gpui_kit::size(gpui_kit::px(1100.), gpui_kit::px(900.)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    let entity = cx.new(|cx| {
                        let mut v = ExternalSecretsSetView::new("prod regions".into(), None, cx);
                        v.set_members(members, cx);
                        v
                    });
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

fn feed(
    cx: &mut TestAppContext,
    view: &gpui_kit::Entity<ExternalSecretsSetView>,
    cluster: &str,
    inventory: Inventory,
) {
    let child = view
        .read_with(cx, |view, _| view.member_view(cluster))
        .expect("the member is read");
    child.update(cx, |child, cx| child.apply(Ok(inventory), now(), cx));
}

fn state(
    cx: &mut TestAppContext,
    view: &gpui_kit::Entity<ExternalSecretsSetView>,
) -> super::super::view_state::ExternalSecretsSetState {
    view.read_with(cx, |view, cx| view.model_at(now(), cx).view_state())
}

fn label(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    id: impl Into<gpui_kit::ElementId>,
) -> Option<String> {
    use gpui_kit::test::TestWindowExt as _;
    let id = id.into();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(id)
            .map(|found| found.label().unwrap_or_default().to_owned())
    })
    .unwrap()
}

// covers UP-129: the screen draws a line per member and a cluster on every row.
#[gpui_kit::test]
async fn the_screen_draws_each_member_and_a_cluster_on_each_row(cx: &mut TestAppContext) {
    let (window, view) = open_screen(
        cx,
        vec![
            readable("alpha", "https://alpha.example", None),
            readable("beta", "https://beta.example", None),
            closed("gamma", Closed::NoOperator),
            closed("delta", Closed::Waiting("Connecting…".into())),
        ],
    );
    feed(cx, &view, "alpha", failing());
    feed(cx, &view, "beta", denied());
    cx.run_until_parked();

    let state = state(cx, &view);
    let names: Vec<_> = state
        .members
        .iter()
        .map(|m| (m.cluster.as_str(), m.state))
        .collect();
    assert_eq!(
        names,
        [
            ("alpha", "counted"),
            ("beta", "forbidden"),
            ("gamma", "no_operator"),
            ("delta", "waiting"),
        ]
    );
    assert!(state.attention.iter().all(|row| row.cluster == "alpha"));
    assert_eq!(
        state.counts[0].text, "3, 2 failing on 1 of 4 clusters; 2 clusters not read",
        "the count says how many clusters it covers"
    );
    // Each member has its line, and a failing row is a button with its cluster in the label.
    for (index, expected) in [
        (
            0,
            "alpha: Read. 1 store not ready, 2 External Secrets failing",
        ),
        (
            1,
            "beta: No access. Not allowed to list External Secrets resources.",
        ),
        (
            2,
            "gamma: No operator. The External Secrets operator is not installed.",
        ),
        (3, "delta: Not available. Connecting…"),
    ] {
        assert_eq!(
            label(cx, window, format!("external-secrets-set-member-{index}")).as_deref(),
            Some(expected)
        );
    }
    let row = state.attention[0].id.clone();
    assert!(
        label(cx, window, row)
            .unwrap()
            .starts_with("Open alpha: SecretStore"),
        "the row names its cluster"
    );
}

// covers UP-129: a big group opens from its row, on the member it belongs to.
#[gpui_kit::test]
async fn a_big_group_opens_on_its_own_member(cx: &mut TestAppContext) {
    let (window, view) = open_screen(
        cx,
        vec![
            readable("alpha", "https://alpha.example", None),
            readable("beta", "https://beta.example", None),
        ],
    );
    let many: Vec<ExternalSecret> = (0..8)
        .map(|n| es(&format!("es{n:03}"), "vault", false))
        .collect();
    let big = inventory(many, vec![store("vault", false)]);
    feed(cx, &view, "alpha", big.clone());
    feed(cx, &view, "beta", big);
    cx.run_until_parked();
    assert_eq!(state(cx, &view).attention.len(), 2);
    let root = state(cx, &view).attention[1].id.clone();
    view.update(cx, |view, cx| view.toggle_group(&root, cx));
    cx.run_until_parked();
    let rows = state(cx, &view).attention;
    assert_eq!(rows.len(), 10);
    assert_eq!(rows.iter().filter(|row| row.cluster == "beta").count(), 9);
    assert!(label(cx, window, rows[2].id.clone()).is_some());
}

#[gpui_kit::test]
async fn an_empty_member_counts_zero_only_for_the_kinds_it_listed(cx: &mut TestAppContext) {
    // The cluster serves ExternalSecrets only.
    let only = discovery(vec![section(
        GROUP,
        SectionKind::ApiGroup,
        vec![entry(
            GROUP,
            "externalsecrets",
            "ExternalSecret",
            "External Secrets",
            true,
        )],
    )]);
    let Detection::Served(kinds) = external_secrets::detect(&only) else {
        panic!("served");
    };
    let mut member = readable("alpha", "https://alpha.example", None);
    if let Access::Readable { kinds: served, .. } = &mut member.access {
        *served = kinds;
    }
    let (window, view) = open_screen(cx, vec![member]);
    feed(
        cx,
        &view,
        "alpha",
        Inventory {
            external_secrets: KindRead::Listed(Vec::new()),
            cluster_external_secrets: KindRead::NotServed,
            secret_stores: KindRead::NotServed,
            cluster_secret_stores: KindRead::NotServed,
            secrets: SecretPresence::default(),
        },
    );

    assert_eq!(state(cx, &view).members[0].state, "empty");
    for kind in EsKind::ALL {
        let expected = (kind == EsKind::ExternalSecret).then_some("External Secrets: 0");
        assert_eq!(
            label(cx, window, ("external-secrets-set-count", kind as usize)).as_deref(),
            expected
        );
    }
}

// covers UP-129: a member that is no longer readable loses its rows, and one that stays on
// the same definition and server keeps what it read.
#[gpui_kit::test]
async fn a_member_that_stops_being_readable_loses_its_rows(cx: &mut TestAppContext) {
    let (_, view) = open_screen(
        cx,
        vec![
            readable("alpha", "https://alpha.example", None),
            readable("beta", "https://beta.example", None),
        ],
    );
    feed(cx, &view, "alpha", failing());
    feed(cx, &view, "beta", failing());
    assert_eq!(state(cx, &view).attention.len(), 6);

    // The same pin: a refresh of the members keeps what was read. A member that is down says so
    // and keeps its rows, out of date.
    view.update(cx, |view, cx| {
        view.set_members(
            vec![
                readable("alpha", "https://alpha.example", None),
                readable("beta", "https://beta.example", Some("Reconnecting: boom")),
            ],
            cx,
        )
    });
    let kept = state(cx, &view);
    assert_eq!(kept.attention.len(), 6);
    assert!(
        kept.attention
            .iter()
            .filter(|row| row.cluster == "beta")
            .all(|row| row.out_of_date)
    );
    assert!(
        kept.attention
            .iter()
            .filter(|row| row.cluster == "alpha")
            .all(|row| !row.out_of_date)
    );

    // Another server for alpha, and beta changed: neither keeps anything it read before.
    view.update(cx, |view, cx| {
        view.set_members(
            vec![
                readable("alpha", "https://elsewhere.example", None),
                closed(
                    "beta",
                    Closed::Blocked("beta changed since this set opened.".into()),
                ),
            ],
            cx,
        )
    });
    let after = state(cx, &view);
    assert!(after.attention.is_empty(), "{:?}", after.attention);
    assert_eq!(after.members[0].state, "loading");
    assert_eq!(after.members[1].state, "blocked");
    assert!(after.counts.is_empty());
}

// covers UP-129: the screen reads only while it is shown.
#[gpui_kit::test]
async fn the_screen_tells_its_members_whether_it_is_shown(cx: &mut TestAppContext) {
    let (_, view) = open_screen(cx, vec![readable("alpha", "https://alpha.example", None)]);
    view.update(cx, |view, cx| view.set_shown(false, cx));
    let child = view
        .read_with(cx, |view, _| view.member_view("alpha"))
        .unwrap();
    let shown = |cx: &mut TestAppContext| child.read_with(cx, |child, _| child.is_shown());
    assert!(!shown(cx));
    view.update(cx, |view, cx| view.set_shown(true, cx));
    assert!(shown(cx));
}

// In a running set

fn connected() -> ConnectionState {
    ConnectionState::Connected(ServerVersion {
        git_version: "v1.33.1".into(),
        platform: "linux/arm64".into(),
    })
}

fn discovered(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, operator: bool) {
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: cluster.into(),
            state: connected(),
        },
    );
    let mut sections = standard_sections();
    for section in &mut sections {
        if section.title == "Config" {
            section.title = "Config & Storage".into();
        }
    }
    if operator {
        sections.push(operator_group());
    }
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: cluster.into(),
            generation: CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(sections))),
            error: None,
        },
    );
}

/// The two clusters, neither ever answering: an attempt the server refuses is made again and
/// again, and each time takes down the member a test says is connected.
async fn open_workspace(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    open_workspace_with(cx, dir, |dir, servers| {
        let path = dir.join("kubeconfig");
        // Each its own server, so a row read on the other's is told apart.
        let beta = format!("{}/beta", servers.silent);
        let contexts = [
            ("kind-alpha", servers.silent.as_str()),
            ("kind-beta", beta.as_str()),
        ];
        std::fs::write(&path, kubeconfig_yaml(&contexts)).unwrap();
        vec![path]
    })
    .await
}

async fn open_set(cx: &mut TestAppContext, t: &TestWorkspace) {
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
    // The core's own attempts stay connecting. Said after the tests' `discovered`, that would
    // take the member down again, and what they feed it would be dropped.
    for cluster in ["kind-alpha", "kind-beta"] {
        t.wait_for_state(cx, cluster, |s| matches!(s, ConnectionState::Connecting))
            .await;
    }
}

const OPEN: &str = "workspace::OpenExternalSecrets";

fn screen(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
) -> Option<gpui_kit::Entity<ExternalSecretsSetView>> {
    t.workspace.read_with(cx, |ws, _| ws.set_external_secrets())
}

// covers UP-129: with the operator on one member only, the screen opens, says which member
// lacks it, and reads the one that has it, on the server the set admitted it on.
#[gpui_kit::test]
async fn the_screen_opens_in_a_set_and_names_the_member_without_the_operator(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    assert!(!t.available(cx).contains(&OPEN), "no member serves it yet");
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", false);
    cx.run_until_parked();
    assert!(t.available(cx).contains(&OPEN));

    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = screen(cx, &t).expect("the screen is open in the set");
    let first = state(cx, &view);
    let by: Vec<_> = first
        .members
        .iter()
        .map(|m| (m.cluster.as_str(), m.state))
        .collect();
    assert_eq!(
        by,
        [("kind-alpha", "loading"), ("kind-beta", "no_operator")],
        "the member without the operator is not read and not healthy"
    );

    feed(cx, &view, "kind-alpha", failing());
    let read = state(cx, &view);
    assert_eq!(read.members[0].state, "counted");
    assert!(read.attention.iter().all(|row| row.cluster == "kind-alpha"));
    // The member was admitted on its own server, which its rows are opened on.
    let server = t
        .workspace
        .read_with(cx, |ws, _| ws.set_member_server_for_test("kind-alpha"));
    let row = view
        .read_with(cx, |view, cx| view.model_at(now(), cx))
        .attention
        .into_iter()
        .find(|row| row.row.kind == EsKind::ExternalSecret)
        .unwrap();
    let open = row.row.open;
    assert_eq!(open.cluster.as_deref(), Some("kind-alpha"));
    assert_eq!(open.server, server);

    // one click opens the narrowed list before its rows arrive.
    t.click(cx, row.id);
    assert!(
        screen(cx, &t).is_none(),
        "the list takes the screen's place"
    );
    let label = t.workspace.read_with(cx, |ws, cx| {
        ws.set_list_for_test()
            .and_then(|list| list.read(cx).objects_label().map(str::to_owned))
    });
    assert!(
        label.as_deref().is_some_and(|l| l.contains("kind-alpha")),
        "{label:?}"
    );
    assert!(t.detail(cx).is_none());

    let namespace = open.namespace.as_deref().unwrap();
    let snapshot = objects(
        EsKind::ExternalSecret.id(),
        &[(namespace, &open.name, 0)],
        SyncState::Synced,
        1,
    );
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.feed_set_rows_for_test(vec![snapshot], window, cx)
        })
    })
    .unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).detail_view().is_some()
    })
    .await;
    t.workspace.read_with(cx, |ws, cx| {
        let list = ws.set_list_for_test().unwrap();
        let selected = list.read(cx).selected_object().unwrap();
        assert_eq!(selected.cluster, "kind-alpha");
        assert_eq!(selected.namespace.as_deref(), Some(namespace));
        assert_eq!(selected.name, open.name);
        let detail = ws.detail_view().unwrap();
        let detail = detail.read(cx);
        assert_eq!(detail.object().cluster, selected.cluster);
        assert_eq!(detail.object().namespace, selected.namespace);
        assert_eq!(detail.object().name, selected.name);
        assert_eq!(detail.row_server(), server.as_deref());
    });
}

// covers UP-129 (#1075): Tab reaches the screen, ringed while it has focus itself, Up and Down
// move through its rows and Enter opens the one that has focus.
#[gpui_kit::test]
async fn a_row_is_reached_and_opened_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", false);
    cx.run_until_parked();
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = screen(cx, &t).expect("the screen is open in the set");
    feed(cx, &view, "kind-alpha", failing());
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    t.focus_workspace(cx);

    const RING: &str = "external-secrets-set-focus-ring";
    assert!(
        (0..12).any(|_| {
            t.press(cx, "tab");
            t.find(cx, RING).is_some()
        }),
        "Tab reaches the screen"
    );
    let row = view
        .read_with(cx, |view, cx| view.model_at(now(), cx))
        .attention
        .remove(0);
    // Before the rows: alpha's Show Only and the four count tiles.
    for _ in 0..6 {
        t.press(cx, "down");
    }
    assert_eq!(t.find(cx, row.id.clone()).unwrap().focused(), Some(true));
    assert!(t.find(cx, RING).is_none(), "the row rings itself");

    t.press(cx, "enter");
    cx.run_until_parked();
    assert!(
        screen(cx, &t).is_none(),
        "the list takes the screen's place"
    );
    let label = t.workspace.read_with(cx, |ws, cx| {
        ws.set_list_for_test()
            .and_then(|list| list.read(cx).objects_label().map(str::to_owned))
    });
    assert!(
        label.as_deref().is_some_and(|l| l.contains("kind-alpha")),
        "{label:?}"
    );
}

// covers UP-129: the screen follows each member's connection and discovery.
#[gpui_kit::test]
async fn a_member_connecting_or_losing_its_connection_is_shown_as_such(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", true);
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = screen(cx, &t).unwrap();
    feed(cx, &view, "kind-alpha", failing());
    feed(cx, &view, "kind-beta", healthy());
    assert_eq!(state(cx, &view).members[1].state, "counted");

    // beta drops: it keeps what it read, marked out of date, and says so.
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-beta".into(),
            state: ConnectionState::Connecting,
        },
    );
    cx.run_until_parked();
    let down = state(cx, &view);
    assert_eq!(down.members[1].state, "out_of_date");
    assert!(down.members[1].detail.contains("not connected"));
    assert!(
        down.stores
            .iter()
            .filter(|s| s.cluster == "kind-beta")
            .all(|s| s.out_of_date)
    );
    assert!(
        down.stores
            .iter()
            .filter(|s| s.cluster == "kind-alpha")
            .all(|s| !s.out_of_date)
    );
}

// covers UP-129: Show List and closing the set end the screen.
#[gpui_kit::test]
async fn show_list_returns_to_the_combined_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", true);
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    assert!(screen(cx, &t).is_some());
    t.dispatch(cx, "cluster_sets::ShowClusterSetList", Value::Null)
        .unwrap();
    assert!(screen(cx, &t).is_none());
    assert!(t.workspace.read_with(cx, |ws, _| ws.set_is_open_for_test()));
}

#[gpui_kit::test]
async fn refreshing_set_kinds_keeps_external_secrets_selected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let nav = t.workspace.read_with(cx, |ws, _| ws.nav_view());
    let selected = |cx: &mut TestAppContext| {
        nav.read_with(cx, |nav, _| {
            nav.view_state()
                .unwrap()
                .sections
                .into_iter()
                .flat_map(|section| section.entries)
                .find(|entry| entry.selected)
                .map(|entry| entry.kind)
        })
    };
    assert_eq!(selected(cx).as_deref(), Some(EXTERNAL_SECRETS_ID));

    t.workspace
        .update(cx, |ws, cx| ws.refresh_set_kinds_for_test(cx));
    assert!(screen(cx, &t).is_some());
    assert_eq!(selected(cx).as_deref(), Some(EXTERNAL_SECRETS_ID));

    t.click(cx, "nav-pods");
    assert!(screen(cx, &t).is_none());
    assert_eq!(selected(cx).as_deref(), Some("pods"));

    t.dispatch(cx, OPEN, Value::Null).unwrap();
    t.click(cx, "nav-deployments.apps");
    assert!(screen(cx, &t).is_none());
    assert_eq!(selected(cx).as_deref(), Some("deployments.apps"));
}

// covers UP-129: a member the refresh finds changed is not read any more.
#[gpui_kit::test]
async fn a_member_that_left_its_server_is_not_read(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", true);
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = screen(cx, &t).unwrap();
    feed(cx, &view, "kind-beta", failing());
    t.workspace.update(cx, |ws, cx| {
        ws.discard_member_for_test("kind-beta", cx);
        ws.refresh_set_external_secrets_for_test(cx);
    });
    cx.run_until_parked();
    let after = state(cx, &view);
    assert_eq!(after.members[1].state, "blocked");
    assert!(after.attention.iter().all(|row| row.cluster != "kind-beta"));
    assert!(view.read_with(cx, |view, _| view.member_view("kind-beta").is_none()));
}

// covers UP-129: the group and "Show More" controls can be revealed as the rows are.
#[gpui_kit::test]
async fn the_group_and_more_controls_are_blocks_of_the_screen(cx: &mut TestAppContext) {
    let (window, view) = open_screen(cx, vec![readable("alpha", "https://alpha.example", None)]);
    let many = (0..150)
        .map(|n| es(&format!("es{n:03}"), "vault", false))
        .collect();
    let mut both = broken_stores(150);
    both.external_secrets = KindRead::Listed(many);
    both.secret_stores = KindRead::Listed(
        std::iter::once(store("vault", false))
            .chain((0..150).map(|n| store(&format!("z{n:03}"), false)))
            .collect(),
    );
    feed(cx, &view, "alpha", both);
    cx.run_until_parked();
    label(cx, window, "external-secrets-set-members");
    view.read_with(cx, |view, _| {
        for key in [
            "external-secrets-set-attention-0-secretstores/shop/vault/toggle",
            "external-secrets-set-attention-more",
            "external-secrets-set-stores-more",
        ] {
            assert!(view.blocks.handle(key).is_some(), "{key}");
        }
    });
}

// covers UP-129: "Show More" draws the rows left out.
#[gpui_kit::test]
async fn show_more_draws_the_rest_from_its_button(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_set(cx, &t).await;
    discovered(cx, &t, "kind-alpha", true);
    discovered(cx, &t, "kind-beta", false);
    cx.run_until_parked();
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = screen(cx, &t).expect("the screen is open in the set");
    let many = (0..150)
        .map(|n| es(&format!("es{n:03}"), "good", false))
        .collect();
    feed(cx, &view, "kind-alpha", inventory(many, Vec::new()));
    assert_eq!(state(cx, &view).attention.len(), MAX_ROWS);
    view.update(cx, |view, cx| {
        view.scroll.scroll_to_bottom();
        cx.notify();
    });
    let button = "external-secrets-set-attention-more/show";
    t.find(cx, button);
    t.click(cx, button);
    assert_eq!(state(cx, &view).attention.len(), 150);
}
