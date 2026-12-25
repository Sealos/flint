//! The External Secrets screen: its model for each state, its drawing, its entry in the
//! navigation. Covers UP-129 (see the screen) and, for the grouping of failures under a broken
//! store the screen shows, UP-130.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use flint_core::SectionKind;
use flint_core::external_secrets::{
    self, Detection, EsKind, ExternalSecret, GROUP, Inventory, KindRead, ReadGap, SecretPresence,
    SecretStore,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, Bounds, ElementId, Entity, Point, TestAppContext, WindowBounds, WindowOptions,
    px, size,
};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::*;
use crate::ui::external_secrets_rows::MAX_ROWS;
use crate::ui::nav::{NavEvent, NavPanel, NavRow};
use crate::ui::support_tests::{discovery, entry, section};
use crate::ui::view_state::ExternalSecretsStatus;
use core::prelude::v1::test;

fn now() -> Timestamp {
    "2026-11-30T12:00:00Z".parse().unwrap()
}

fn ago(seconds: i64) -> String {
    Timestamp::from_second(now().as_second() - seconds)
        .unwrap()
        .to_string()
}

fn scope() -> OpenScope {
    OpenScope {
        cluster: "one".into(),
        server: Some("https://one.example".into()),
    }
}

/// A synced, periodic `ExternalSecret` in `shop`, with `spec` and `status` merged over it.
fn es(name: &str, spec: Value, status: Value) -> ExternalSecret {
    let mut object = json!({
        "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
        "spec": {"secretStoreRef": {"name": "vault"}, "refreshInterval": "1h"},
        "status": {
            "refreshTime": ago(600),
            "conditions": [{"type": "Ready", "status": "True", "reason": "SecretSynced"}],
        },
    });
    for (key, extra) in [("spec", spec), ("status", status)] {
        if let (Some(into), Value::Object(from)) = (object[key].as_object_mut(), extra) {
            into.extend(from);
        }
    }
    ExternalSecret::from_object(&object).unwrap()
}

fn failed(reason: &str) -> Value {
    json!({"conditions": [{"type": "Ready", "status": "False", "reason": reason,
        "message": "upstream says: hunter2"}]})
}

fn store(name: &str, namespace: Option<&str>, ready: bool, provider: Option<&str>) -> SecretStore {
    let mut metadata = json!({"name": name, "uid": format!("uid-store-{name}")});
    if let Some(ns) = namespace {
        metadata["namespace"] = json!(ns);
    }
    let spec = provider.map_or_else(|| json!({}), |p| json!({"provider": {p: {}}}));
    SecretStore::from_object(
        &json!({"metadata": metadata, "spec": spec, "status": {"conditions": [
            {"type": "Ready", "status": if ready { "True" } else { "False" },
             "reason": "InvalidProviderConfig"}]}}),
        namespace.is_none(),
    )
    .unwrap()
}

/// An inventory whose target Secrets all exist.
fn inventory(external: Vec<ExternalSecret>, stores: Vec<SecretStore>) -> Inventory {
    let mut secrets = SecretPresence::default();
    for target in external.iter().filter(|e| e.checks_target()) {
        secrets.set("shop", target.target.clone(), true);
    }
    let (cluster, namespaced): (Vec<_>, Vec<_>) = stores
        .into_iter()
        .partition(|s| s.key.namespace().is_none());
    Inventory {
        external_secrets: KindRead::Listed(external),
        cluster_external_secrets: KindRead::Listed(Vec::new()),
        secret_stores: KindRead::Listed(namespaced),
        cluster_secret_stores: KindRead::Listed(cluster),
        secrets,
    }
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

fn build(loaded: Option<&Loaded>, read_error: Option<&str>, connected: bool) -> ScreenModel {
    build_with(loaded, |input| {
        input.read_error = read_error;
        input.connected = connected;
    })
}

/// The model of `loaded`, connected and current unless `change` says otherwise.
fn build_with<'a>(loaded: Option<&'a Loaded>, change: impl FnOnce(&mut Input<'a>)) -> ScreenModel {
    static SCOPE: std::sync::LazyLock<OpenScope> = std::sync::LazyLock::new(scope);
    static OPENED: std::sync::LazyLock<Opened> = std::sync::LazyLock::new(Opened::default);
    let mut input = Input {
        loaded,
        read_error: None,
        refused: None,
        targets_pending: false,
        batches: Box::leak(Box::default()),
        targets_error: None,
        opened: &OPENED,
        connected: true,
        now: now(),
        scope: &SCOPE,
    };
    change(&mut input);
    ScreenModel::build(&input)
}

fn read(inventory: Inventory) -> Loaded {
    Loaded::new(inventory, now())
}

/// A cluster with a broken store, a failing sync, a stale resource and a healthy one.
fn mixed() -> Inventory {
    inventory(
        vec![
            es("db", json!({}), failed("SecretSyncedError")),
            es(
                "cache",
                json!({"refreshInterval": "1h"}),
                json!({"refreshTime": ago(5 * 3600)}),
            ),
            es(
                "behind",
                json!({"secretStoreRef": {"name": "broken", "kind": "ClusterSecretStore"}}),
                failed("SecretSyncedError"),
            ),
            es("fine", json!({}), json!({})),
        ],
        vec![
            store("vault", Some("shop"), true, Some("vault")),
            store("broken", None, false, Some("aws")),
            store("bare", Some("shop"), true, None),
        ],
    )
}

// covers UP-129
#[test]
fn before_the_first_read_it_is_loading() {
    let model = build(None, None, true);
    assert_eq!(model.status, Status::Loading);
    assert!(model.counts.is_empty() && model.attention.is_empty() && model.stores.is_empty());
}

// covers UP-129
#[test]
fn a_cluster_that_is_not_connected_says_so() {
    assert_eq!(build(None, None, false).status, Status::Disconnected);
    // A failed first read is not "loading" forever.
    let model = build(None, Some("the API server refused"), true);
    assert_eq!(
        model.status,
        Status::Unreadable("the API server refused".into())
    );
}

// covers UP-129
#[test]
fn a_cluster_that_denies_every_list_is_forbidden() {
    let loaded = read(denied());
    let model = build(Some(&loaded), None, true);
    assert_eq!(model.status, Status::Forbidden);
    assert!(
        model.counts.is_empty(),
        "no counts from what could not be read"
    );
    // One kind allowed: the screen shows, and the denied kinds say so in their counts.
    let mut partly = inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    partly.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    partly.cluster_secret_stores = KindRead::Unreadable(ReadGap::TimedOut);
    let model = build(Some(&read(partly)), None, true);
    assert_eq!(model.status, Status::Ready);
    let text = |kind| {
        model
            .counts
            .iter()
            .find(|c| c.kind == kind)
            .map(|c| c.text.clone())
    };
    assert_eq!(text(EsKind::ExternalSecret).as_deref(), Some("1"));
    assert_eq!(text(EsKind::SecretStore).as_deref(), Some("No access"));
    assert_eq!(
        text(EsKind::ClusterSecretStore).as_deref(),
        Some("Cannot be read")
    );
}

// covers UP-129
#[test]
fn a_cluster_with_nothing_yet_is_empty() {
    let loaded = read(inventory(Vec::new(), Vec::new()));
    assert_eq!(build(Some(&loaded), None, true).status, Status::Empty);
}

// covers UP-129
#[test]
fn counts_attention_and_stores_come_from_the_assessment() {
    let loaded = read(mixed());
    let model = build(Some(&loaded), None, true);
    assert_eq!(model.status, Status::Ready);
    assert_eq!(model.stale, None);

    let count = |kind| model.counts.iter().find(|c| c.kind == kind).unwrap();
    assert_eq!(count(EsKind::ExternalSecret).text, "4, 3 failing");
    assert_eq!(count(EsKind::SecretStore).text, "2");
    assert_eq!(count(EsKind::ClusterSecretStore).text, "1, 1 failing");

    let rows: Vec<(&str, &str, Option<&str>, &str)> = model
        .attention
        .iter()
        .map(|r| {
            (
                r.kind.kind(),
                r.name.as_str(),
                r.namespace.as_deref(),
                r.failure.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("ClusterSecretStore", "broken", None, "Store not ready"),
            ("ExternalSecret", "behind", Some("shop"), "Sync failed"),
            ("ExternalSecret", "cache", Some("shop"), "Stale"),
            ("ExternalSecret", "db", Some("shop"), "Sync failed"),
        ],
        "the root cause first with what is behind it, then the rest"
    );

    let db = model.attention.iter().find(|r| r.name == "db").unwrap();
    assert_eq!(db.message, "The last sync failed (SecretSyncedError).");
    assert_eq!(db.last_synced, "10m");
    let cache = model.attention.iter().find(|r| r.name == "cache").unwrap();
    assert!(
        cache.message.starts_with("Last synced 5h ago;"),
        "{}",
        cache.message
    );
    let behind = model.attention.iter().find(|r| r.name == "behind").unwrap();
    assert!(
        behind
            .message
            .ends_with("Behind ClusterSecretStore broken."),
        "{}",
        behind.message
    );
    let broken = model.attention.iter().find(|r| r.name == "broken").unwrap();
    assert_eq!(broken.last_synced, NO_VALUE);
    assert!(!model.attention.iter().any(|r| r.name == "fine"));
    // Nothing from the operator's own messages reaches the screen.
    let all = format!("{model:?}");
    assert!(!all.contains("hunter2"), "{all}");
}

// covers UP-129
#[test]
fn a_row_opens_its_object_in_the_detail_view() {
    let loaded = read(mixed());
    let model = build(Some(&loaded), None, true);
    let db = model.attention.iter().find(|r| r.name == "db").unwrap();
    assert_eq!(
        db.open,
        OpenObject {
            kind: "externalsecrets.external-secrets.io".into(),
            namespace: Some("shop".into()),
            name: "db".into(),
            cluster: Some("one".into()),
            server: Some("https://one.example".into()),
        }
    );
    let store = model.stores.iter().find(|s| s.name == "broken").unwrap();
    assert_eq!(store.open.kind, "clustersecretstores.external-secrets.io");
    assert_eq!(store.open.namespace, None);
}

// covers UP-129
#[test]
fn stores_name_their_provider_and_how_many_resources_read_through_them() {
    let loaded = read(mixed());
    let model = build(Some(&loaded), None, true);
    let rows: Vec<(&str, &str, Option<usize>, &str)> = model
        .stores
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.provider.as_str(),
                s.readers,
                s.ready.label(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("broken", "aws", Some(1), "Not ready"),
            ("bare", NO_VALUE, Some(0), "Ready"),
            ("vault", "vault", Some(3), "Ready"),
        ]
    );
}

// covers UP-129
#[test]
fn stores_with_no_ready_condition_remain_unknown() {
    let mut unknown = store("unknown", None, false, None);
    unknown.ready = external_secrets::Readiness::Unknown;
    let model = build(Some(&read(inventory(vec![], vec![unknown]))), None, true);
    assert_eq!(model.stores[0].ready, StoreStatus::Unknown);
    assert_eq!(model.view_state().stores[0].ready, "Unknown");
}

#[test]
fn a_missing_target_secret_is_listed() {
    let mut inv = inventory(
        vec![es("db", json!({}), json!({"refreshTime": ago(3600)}))],
        Vec::new(),
    );
    inv.secrets.set("shop", "db", false);
    let model = build(Some(&read(inv)), None, true);
    assert_eq!(model.attention.len(), 1);
    assert_eq!(model.attention[0].failure, "Target Secret missing");
    assert_eq!(
        model.attention[0].message,
        "The target Secret db does not exist."
    );
}

// covers UP-129
#[test]
fn a_failed_read_keeps_the_rows_and_says_how_old_they_are() {
    let loaded = Loaded::new(
        mixed(),
        Timestamp::from_second(now().as_second() - 125).unwrap(),
    );
    let model = build(Some(&loaded), Some("the API server did not answer"), true);
    assert_eq!(model.status, Status::Ready);
    assert_eq!(model.attention.len(), 4, "the rows stay");
    assert_eq!(
        model.stale.as_deref(),
        Some(
            "Showing what was read 2m5s ago. The latest read failed: the API server did not answer."
        )
    );
    // Not connected any more: the same rows, and the reason.
    let model = build(Some(&loaded), None, false);
    assert_eq!(model.attention.len(), 4);
    assert!(
        model.stale.as_deref().unwrap().contains("not connected"),
        "{:?}",
        model.stale
    );
    // A current read says nothing.
    assert_eq!(build(Some(&read(mixed())), None, true).stale, None);
}

// covers UP-129
#[test]
fn text_from_the_cluster_is_one_line_and_cut_short() {
    let long = "x".repeat(MAX_TEXT_CHARS + 50);
    let cleaned = clean(&format!("a\nb\u{7}{long}"));
    assert!(cleaned.starts_with("a b "), "{cleaned:?}");
    assert!(cleaned.ends_with('…'));
    assert_eq!(cleaned.chars().count(), MAX_TEXT_CHARS + 1);
}

// covers UP-129
#[test]
fn unchecked_targets_are_noted_not_judged() {
    let mut inv = inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    inv.secrets.insert(
        "shop",
        "db",
        flint_core::external_secrets::TargetPresence::Unknown(ReadGap::TimedOut),
    );
    let model = build(Some(&read(inv)), None, true);
    assert!(model.attention.is_empty());
    assert_eq!(
        model.notes,
        ["1 target Secret could not be checked, so it is not judged missing."]
    );
}

// covers UP-129: the plain all-clear only when everything was listed and checked.
#[test]
fn nothing_needs_attention_only_when_everything_was_listed_and_checked() {
    let healthy = || inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    let loaded = read(healthy());
    let model = build(Some(&loaded), None, true);
    assert_eq!(model.empty_text(), NOTHING_TO_ATTEND);
    assert!(model.notes.is_empty(), "{:?}", model.notes);
    // A check running again over answers already had takes nothing back.
    let model = build_with(Some(&loaded), |input| input.targets_pending = true);
    assert_eq!(model.empty_text(), NOTHING_TO_ATTEND);

    let mut pending = healthy();
    pending.secrets = SecretPresence::default();
    let loaded = read(pending);
    let model = build_with(Some(&loaded), |input| input.targets_pending = true);
    assert_eq!(model.empty_text(), NOTHING_FOUND);
    assert_eq!(model.notes, [CHECKING_TARGETS]);

    let mut unchecked = healthy();
    unchecked.secrets.insert(
        "shop",
        "db",
        flint_core::external_secrets::TargetPresence::Unknown(ReadGap::Forbidden),
    );
    let loaded = read(unchecked);
    let model = build(Some(&loaded), None, true);
    assert_eq!(model.empty_text(), NOTHING_FOUND);

    let loaded = read(healthy());
    let model = build_with(Some(&loaded), |input| input.targets_error = Some("boom"));
    assert_eq!(model.empty_text(), NOTHING_FOUND);

    let mut denied_kind = healthy();
    denied_kind.external_secrets = KindRead::Unreadable(ReadGap::Forbidden);
    let loaded = read(denied_kind);
    let model = build(Some(&loaded), None, true);
    assert_eq!(model.empty_text(), NOTHING_FOUND);
    assert_eq!(
        model.notes,
        ["External Secrets could not be read: no access."]
    );

    // Rows from an earlier read are not an all-clear either.
    let loaded = read(healthy());
    let model = build(Some(&loaded), Some("boom"), true);
    assert_eq!(model.empty_text(), NOTHING_FOUND);
}

/// A broken `ClusterSecretStore` with `behind` failing `ExternalSecret`s reading from it.
fn broken_store(behind: usize) -> Inventory {
    let external = (0..behind)
        .map(|n| {
            es(
                &format!("es{n:03}"),
                json!({"secretStoreRef": {"name": "broken", "kind": "ClusterSecretStore"}}),
                failed("SecretSyncedError"),
            )
        })
        .collect();
    inventory(external, vec![store("broken", None, false, Some("aws"))])
}

// covers UP-129, UP-130: symptoms do not push the broken store out, and each stays reachable.
#[test]
fn a_broken_store_comes_first_and_every_resource_behind_it_is_reachable() {
    let loaded = read(broken_store(150));
    let model = build(Some(&loaded), None, true);
    assert_eq!(model.attention.len(), 1, "a big group starts closed");
    assert_eq!(model.attention[0].name, "broken");
    let group = model.attention[0].group.unwrap();
    assert_eq!((group.total, group.open), (150, false));
    assert_eq!(group.toggle_label(), "Show 150 ExternalSecrets");

    let mut opened = Opened::default();
    opened.groups.insert(model.attention[0].id.clone(), true);
    let draw = |opened: &Opened| {
        build_with(Some(&loaded), |input| {
            input.opened = Box::leak(Box::new(opened.clone()));
        })
    };
    let model = draw(&opened);
    assert_eq!(model.attention.len(), 1 + MAX_ROWS);
    assert!(model.attention[1..].iter().all(|row| row.child));
    assert_eq!(model.attention[0].group.unwrap().more, 50);
    opened.more(&model.attention[0].id);
    let model = draw(&opened);
    assert_eq!(model.attention.len(), 151);
    assert_eq!(model.attention[0].group.unwrap().more, 0);
}

// covers UP-129
#[test]
fn root_causes_beyond_the_cap_are_counted_and_can_be_drawn() {
    let many = (0..150)
        .map(|n| es(&format!("es{n:03}"), json!({}), failed("SecretSyncedError")))
        .collect();
    let loaded = read(inventory(many, Vec::new()));
    let model = build(Some(&loaded), None, true);
    assert_eq!(
        (model.attention.len(), model.attention_more),
        (MAX_ROWS, 50)
    );
    let mut opened = Opened::default();
    opened.more("attention");
    let model = build_with(Some(&loaded), |input| {
        input.opened = Box::leak(Box::new(opened));
    });
    assert_eq!((model.attention.len(), model.attention_more), (150, 0));
}

// covers UP-129: the coverage note is in the needs-attention section, above the stores.
#[gpui_kit::test]
async fn the_coverage_note_is_drawn_above_the_stores(cx: &mut TestAppContext) {
    let mut inventory = inventory(
        vec![es("db", json!({}), json!({}))],
        vec![store("vault", Some("shop"), true, Some("vault"))],
    );
    inventory.cluster_secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    let (window, _) = open(cx, Some(Ok(inventory)), true);
    assert_eq!(
        label(cx, window, "external-secrets-attention-empty").as_deref(),
        Some(NOTHING_FOUND)
    );
    assert_eq!(
        label(cx, window, ("external-secrets-note", 0usize)).as_deref(),
        Some("Cluster Secret Stores could not be read: no access.")
    );
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let note = window.find(("external-secrets-note", 0usize)).bounds();
        let stores = window
            .find("external-secrets-store-secretstores/shop/vault/status")
            .bounds();
        assert!(note.origin.y < stores.origin.y, "{note:?} {stores:?}");
    })
    .unwrap();
}

// covers UP-129
#[gpui_kit::test]
async fn a_big_group_opens_from_its_row(cx: &mut TestAppContext) {
    let (window, view) = open(cx, Some(Ok(broken_store(8))), true);
    let child = "external-secrets-attention-externalsecrets/shop/es000";
    assert_eq!(label(cx, window, child), None);
    view.update(cx, |view, cx| {
        view.toggle_group("external-secrets-attention-clustersecretstores//broken", cx)
    });
    cx.run_until_parked();
    assert!(label(cx, window, child).is_some());
}

// covers UP-129
#[test]
fn the_view_state_reports_each_status() {
    let state = |model: ScreenModel| model.view_state().status;
    assert_eq!(
        state(build(None, None, true)),
        ExternalSecretsStatus::Loading
    );
    assert_eq!(
        state(build(None, None, false)),
        ExternalSecretsStatus::Disconnected
    );
    assert_eq!(
        state(build(Some(&read(denied())), None, true)),
        ExternalSecretsStatus::Forbidden
    );
    assert_eq!(
        state(build(
            Some(&read(inventory(Vec::new(), Vec::new()))),
            None,
            true
        )),
        ExternalSecretsStatus::Empty
    );
    let ready = build(Some(&read(mixed())), None, true).view_state();
    assert_eq!(ready.status, ExternalSecretsStatus::Ready);
    assert_eq!(ready.attention.len(), 4);
    assert_eq!(ready.stores.len(), 3);
}

// Drawing

fn kinds() -> external_secrets::EsoKinds {
    let found = discovery(vec![section(
        GROUP,
        SectionKind::ApiGroup,
        vec![
            entry(
                GROUP,
                "externalsecrets",
                "ExternalSecret",
                "External Secrets",
                true,
            ),
            entry(GROUP, "secretstores", "SecretStore", "Secret Stores", true),
        ],
    )]);
    match external_secrets::detect(&found) {
        Detection::Served(kinds) => kinds,
        other => panic!("not served: {other:?}"),
    }
}

fn open(
    cx: &mut TestAppContext,
    result: Option<Result<Inventory, PinnedReadError>>,
    connected: bool,
) -> (AnyWindowHandle, Entity<ExternalSecretsView>) {
    open_with(cx, None, |view, cx| {
        if let Some(result) = result {
            view.apply(result, now(), cx);
        }
        view.connected = connected;
    })
}

/// The screen in a window, reading through `reads` (nothing when `None`), set up by `setup`.
fn open_with(
    cx: &mut TestAppContext,
    reads: Option<Rc<dyn Reads>>,
    setup: impl FnOnce(&mut ExternalSecretsView, &mut Context<ExternalSecretsView>),
) -> (AnyWindowHandle, Entity<ExternalSecretsView>) {
    cx.update(gpui_kit::init);
    let mut view = None;
    let window = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(1100.), px(800.)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    let entity = cx.new(|cx| {
                        let mut v = ExternalSecretsView::with_reads(
                            reads,
                            "one".into(),
                            Some("https://one.example".into()),
                            kinds(),
                            true,
                            cx,
                        );
                        setup(&mut v, cx);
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

// covers UP-129
#[gpui_kit::test]
async fn draws_the_loading_state(cx: &mut TestAppContext) {
    let (window, _) = open(cx, None, true);
    assert_eq!(
        label(cx, window, "external-secrets-status").as_deref(),
        Some(LOADING)
    );
    assert_eq!(label(cx, window, "external-secrets-counts"), None);
}

// covers UP-129
#[gpui_kit::test]
async fn draws_the_disconnected_state(cx: &mut TestAppContext) {
    let (window, _) = open(cx, None, false);
    assert_eq!(
        label(cx, window, "external-secrets-status").as_deref(),
        Some(DISCONNECTED)
    );
}

// covers UP-129
#[gpui_kit::test]
async fn draws_the_forbidden_state(cx: &mut TestAppContext) {
    let (window, _) = open(cx, Some(Ok(denied())), true);
    assert_eq!(
        label(cx, window, "external-secrets-status").as_deref(),
        Some(FORBIDDEN)
    );
    assert_eq!(label(cx, window, "external-secrets-attention-empty"), None);
}

// covers UP-129
#[gpui_kit::test]
async fn draws_the_empty_state(cx: &mut TestAppContext) {
    let (window, _) = open(cx, Some(Ok(inventory(Vec::new(), Vec::new()))), true);
    assert_eq!(
        label(cx, window, "external-secrets-status").as_deref(),
        Some(EMPTY)
    );
}

// covers UP-129
#[gpui_kit::test]
async fn draws_counts_the_needs_attention_list_and_the_stores(cx: &mut TestAppContext) {
    let (window, _) = open(cx, Some(Ok(mixed())), true);
    assert_eq!(label(cx, window, "external-secrets-status"), None);
    assert_eq!(
        label(
            cx,
            window,
            ("external-secrets-count", EsKind::ExternalSecret as usize)
        )
        .as_deref(),
        Some("External Secrets: 4, 3 failing")
    );
    let db = label(
        cx,
        window,
        "external-secrets-attention-externalsecrets/shop/db",
    )
    .unwrap();
    assert!(
        db.starts_with("Open ExternalSecret db in shop: Sync failed."),
        "{db}"
    );
    let store = label(
        cx,
        window,
        "external-secrets-store-clustersecretstores//broken",
    )
    .unwrap();
    assert_eq!(
        store,
        "Open ClusterSecretStore broken, aws, not ready, read by 1 ExternalSecrets"
    );
}

// covers UP-129
#[gpui_kit::test]
async fn draws_nothing_to_attend_when_everything_is_healthy(cx: &mut TestAppContext) {
    let healthy = inventory(
        vec![es("db", json!({}), json!({}))],
        vec![store("vault", Some("shop"), true, Some("vault"))],
    );
    let (window, _) = open(cx, Some(Ok(healthy)), true);
    assert_eq!(
        label(cx, window, "external-secrets-attention-empty").as_deref(),
        Some(NOTHING_TO_ATTEND)
    );
}

// covers UP-129
#[gpui_kit::test]
async fn draws_stale_data_with_a_warning_after_a_failed_read(cx: &mut TestAppContext) {
    let (window, view) = open(cx, Some(Ok(mixed())), true);
    view.update(cx, |view, cx| {
        view.apply(
            Err(PinnedReadError::Failed(
                "the API server did not answer".into(),
            )),
            now(),
            cx,
        )
    });
    cx.run_until_parked();
    let stale = label(cx, window, "external-secrets-stale").unwrap();
    assert!(stale.contains("The latest read failed"), "{stale}");
    assert!(
        label(
            cx,
            window,
            "external-secrets-attention-externalsecrets/shop/db"
        )
        .is_some(),
        "the rows stay"
    );
}

// covers UP-129
#[gpui_kit::test]
async fn coming_back_online_clears_the_disconnected_warning(cx: &mut TestAppContext) {
    let (window, view) = open(cx, Some(Ok(mixed())), true);
    view.update(cx, |view, cx| view.set_connected(false, cx));
    cx.run_until_parked();
    assert!(label(cx, window, "external-secrets-stale").is_some());
    // Nothing lands while it is not connected.
    let later = Timestamp::from_second(now().as_second() + 60).unwrap();
    view.update(cx, |view, cx| view.apply(Ok(mixed()), later, cx));
    assert_eq!(
        view.read_with(cx, |v, _| v.loaded.as_ref().unwrap().at),
        now()
    );
    view.update(cx, |view, cx| view.set_connected(true, cx));
    view.update(cx, |view, cx| view.apply(Ok(mixed()), later, cx));
    cx.run_until_parked();
    assert_eq!(label(cx, window, "external-secrets-stale"), None);
}

// The navigation's entry

fn nav_over(
    cx: &mut TestAppContext,
    sections: Vec<flint_core::NavSection>,
) -> (AnyWindowHandle, Entity<NavPanel>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::registry::init(cx);
    });
    let found = Arc::new(flint_core::ClusterDiscovery::new(discovery(sections).kinds));
    let mut nav = None;
    let window = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: size(px(260.), px(600.)),
                    })),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    let entity = cx.new(|cx| {
                        let mut panel = NavPanel::new(cx);
                        panel.set_cluster(Some("one".into()), Some(found), None, cx);
                        panel
                    });
                    nav = Some(entity.clone());
                    entity
                },
            )
        })
        .unwrap()
        .0;
    (window, nav.unwrap())
}

fn config_and_storage() -> flint_core::NavSection {
    section(
        "Config & Storage",
        SectionKind::BuiltIn,
        vec![entry("", "secrets", "Secret", "Secrets", true)],
    )
}

fn eso_group() -> flint_core::NavSection {
    section(
        GROUP,
        SectionKind::ApiGroup,
        vec![entry(
            GROUP,
            "externalsecrets",
            "ExternalSecret",
            "External Secrets",
            true,
        )],
    )
}

// covers UP-129
#[gpui_kit::test]
fn the_entry_shows_only_on_a_cluster_that_serves_the_kinds(cx: &mut TestAppContext) {
    let (_, without) = nav_over(cx, vec![config_and_storage()]);
    let (_, with) = nav_over(cx, vec![config_and_storage(), eso_group()]);
    let has = |cx: &mut TestAppContext, nav: &Entity<NavPanel>| {
        nav.update(cx, |nav, cx| {
            nav.open_section_for_tests("Config & Storage", cx)
        });
        nav.read_with(cx, |nav, _| nav.rows().contains(&NavRow::ExternalSecrets))
    };
    assert!(
        !has(cx, &without),
        "a cluster without the operator has no entry"
    );
    assert!(has(cx, &with));
    // The generic API group list stays.
    with.read_with(cx, |nav, _| {
        assert!(nav.rows().contains(&NavRow::Section(GROUP.into())));
    });
}

// covers UP-129
#[gpui_kit::test]
fn the_entry_opens_the_screen_by_click_and_by_enter(cx: &mut TestAppContext) {
    let (window, nav) = nav_over(cx, vec![config_and_storage(), eso_group()]);
    nav.update(cx, |nav, cx| {
        nav.open_section_for_tests("Config & Storage", cx)
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let record = events.clone();
    let _subscription = cx.update(|cx| {
        cx.subscribe(&nav, move |_, event: &NavEvent, _| {
            record.borrow_mut().push(event.clone());
        })
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("nav-external-secrets", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(*events.borrow(), [NavEvent::OpenExternalSecrets]);

    // The keyboard: the cursor reaches it and Enter opens it.
    events.borrow_mut().clear();
    nav.update(cx, |nav, _| {
        nav.put_cursor_on_for_tests(NavRow::ExternalSecrets)
    });
    nav.update(cx, |nav, cx| nav.press_enter_for_tests(cx));
    assert_eq!(*events.borrow(), [NavEvent::OpenExternalSecrets]);
}

// covers UP-129
#[gpui_kit::test]
fn the_open_screen_marks_its_entry_in_the_navigation_state(cx: &mut TestAppContext) {
    let (_, nav) = nav_over(cx, vec![config_and_storage(), eso_group()]);
    nav.update(cx, |nav, cx| nav.set_external_secrets_open(true, cx));
    let state = nav.read_with(cx, |nav, _| nav.view_state()).unwrap();
    let section = state
        .sections
        .iter()
        .find(|s| s.title == "Config & Storage")
        .unwrap();
    assert!(!section.collapsed, "opening it shows its section");
    let entry = section
        .entries
        .iter()
        .find(|e| e.kind == "external-secrets")
        .expect("the entry");
    assert!(entry.selected);
    assert_eq!(entry.label, "External Secrets");
}

// The screen in the workspace

const OPEN: &str = "workspace::OpenExternalSecrets";

/// The standard sections, with Secrets under the section the entry joins.
fn sections_with_operator() -> Vec<flint_core::NavSection> {
    let mut sections = crate::ui::support_tests::standard_sections();
    for section in &mut sections {
        if section.title == "Config" {
            section.title = "Config & Storage".into();
        }
    }
    sections.push(eso_group());
    sections
}

fn shown(cx: &mut TestAppContext, t: &crate::ui::support_tests::TestWorkspace) -> bool {
    t.workspace
        .read_with(cx, |ws, _| ws.external_secrets_view().is_some())
}

// covers UP-129
#[gpui_kit::test]
async fn the_entry_opens_the_screen_and_another_view_closes_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    cx.run_until_parked();
    assert!(!shown(cx, &t));
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    assert!(shown(cx, &t), "the screen is open");
    assert!(t.available(cx).contains(&OPEN));

    // The overview, a list or another cluster takes its place.
    t.dispatch(cx, "workspace::OpenClusterOverview", Value::Null)
        .unwrap();
    assert!(!shown(cx, &t));
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    t.dispatch(cx, "workspace::OpenView", json!({"kind": "pods"}))
        .unwrap();
    assert!(!shown(cx, &t));
}

// covers UP-129
#[gpui_kit::test]
async fn a_cluster_without_the_operator_has_no_screen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    cx.run_until_parked();
    assert!(t.dispatch(cx, OPEN, Value::Null).is_err());
    assert!(!shown(cx, &t));
    assert!(!t.available(cx).contains(&OPEN));
}

// What a read keeps, and what it says

// covers UP-129: a kind that cannot be listed any more keeps the rows read before, out of date.
#[gpui_kit::test]
async fn a_kind_that_turns_unreadable_keeps_its_last_rows_marked_out_of_date(
    cx: &mut TestAppContext,
) {
    let (_, view) = open(cx, Some(Ok(mixed())), true);
    let later = Timestamp::from_second(now().as_second() + 60).unwrap();
    let mut denied_stores = mixed();
    denied_stores.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    view.update(cx, |view, cx| view.apply(Ok(denied_stores), later, cx));
    let model = view.read_with(cx, |view, _| view.model_at(later));
    assert_eq!(model.status, Status::Ready);
    assert!(
        model.stores.iter().any(|s| s.name == "vault"),
        "the store read before stays"
    );
    let stores = model
        .counts
        .iter()
        .find(|c| c.kind == EsKind::SecretStore)
        .unwrap();
    assert_eq!(stores.text, "2 (out of date)");
    assert_eq!(
        model.stale.as_deref(),
        Some(
            "Secret Stores could not be read just now (no access); showing what was read 60s ago."
        )
    );

    // Every list failing, through the same Ok path: still the last good rows, not "no access".
    let even_later = Timestamp::from_second(now().as_second() + 120).unwrap();
    view.update(cx, |view, cx| view.apply(Ok(denied()), even_later, cx));
    let model = view.read_with(cx, |view, _| view.model_at(even_later));
    assert_eq!(model.status, Status::Ready);
    assert_eq!(model.attention.len(), 4);
    assert_eq!(model.stores.len(), 3);
    let stale = model.stale.unwrap();
    assert!(
        stale.ends_with("showing what was read 2m ago."),
        "the oldest rows say how old they are: {stale}"
    );
    // A later good read clears it.
    view.update(cx, |view, cx| view.apply(Ok(mixed()), even_later, cx));
    assert_eq!(
        view.read_with(cx, |view, _| view.model_at(even_later).stale),
        None
    );
}

// covers UP-129
#[test]
fn read_by_is_unknown_when_the_external_secrets_cannot_be_listed() {
    let mut inv = mixed();
    inv.external_secrets = KindRead::Unreadable(ReadGap::Forbidden);
    let model = build(Some(&read(inv)), None, true);
    let vault = model.stores.iter().find(|s| s.name == "vault").unwrap();
    assert_eq!(vault.readers, None);
    assert_eq!(vault.readers_text(), UNKNOWN);
    assert!(
        vault
            .description()
            .ends_with("read by an unknown number of ExternalSecrets"),
        "{}",
        vault.description()
    );
    assert_eq!(model.view_state().stores[0].readers, None);
}

// covers UP-129
#[test]
fn row_ids_never_collide() {
    assert_ne!(
        row_id("p", EsKind::SecretStore, Some("a-b"), "c"),
        row_id("p", EsKind::SecretStore, Some("a"), "b-c")
    );
    assert_ne!(
        row_id("p", EsKind::ClusterSecretStore, None, "_-x"),
        row_id("p", EsKind::ClusterSecretStore, Some("_"), "x")
    );
    assert_eq!(
        row_id("p", EsKind::SecretStore, Some("shop"), "db"),
        "p-secretstores/shop/db"
    );
}

// covers UP-129: a store shares its name and namespace with an ExternalSecret, whose last sync
// is not the store's.
#[test]
fn only_an_external_secret_shows_a_last_sync() {
    let inv = inventory(
        vec![es("db", json!({}), json!({}))],
        vec![store("db", Some("shop"), false, Some("vault"))],
    );
    let model = build(Some(&read(inv)), None, true);
    let store = model
        .attention
        .iter()
        .find(|r| r.kind == EsKind::SecretStore)
        .unwrap();
    assert_eq!(store.last_synced, NO_VALUE);
}

// covers UP-129
#[test]
fn a_refused_read_says_the_cluster_changed() {
    let loaded = read(mixed());
    let changed = build_with(Some(&loaded), |input| {
        input.refused = Some(Refused::Changed)
    });
    assert_eq!(changed.status, Status::Ready);
    assert!(changed.stale.as_deref().unwrap().ends_with(CHANGED));
    let before = build_with(None, |input| input.refused = Some(Refused::Paused));
    assert_eq!(before.status, Status::Refused(Refused::Paused));
    assert_eq!(before.view_state().status, ExternalSecretsStatus::Paused);
    let mut unanswered = mixed();
    unanswered.secrets = SecretPresence::default();
    let unanswered = read(unanswered);
    let pending = build_with(Some(&unanswered), |input| input.targets_pending = true);
    assert_eq!(pending.notes, [CHECKING_TARGETS]);
}

// Reading

/// An answer a test gives by hand, and whether the read waiting for it was dropped.
struct Slot<T>(Rc<RefCell<SlotState<T>>>);

struct SlotState<T> {
    value: Option<T>,
    waker: Option<Waker>,
    dropped: bool,
}

impl<T> Clone for Slot<T> {
    fn clone(&self) -> Self {
        Slot(self.0.clone())
    }
}

impl<T: 'static> Slot<T> {
    fn new() -> Self {
        Slot(Rc::new(RefCell::new(SlotState {
            value: None,
            waker: None,
            dropped: false,
        })))
    }

    fn give(&self, value: T) {
        let mut state = self.0.borrow_mut();
        state.value = Some(value);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn dropped(&self) -> bool {
        self.0.borrow().dropped
    }

    fn future(&self) -> Waiting<T> {
        Waiting(self.clone())
    }
}

struct Waiting<T>(Slot<T>);

impl<T> std::future::Future for Waiting<T> {
    type Output = T;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<T> {
        let mut state = (self.0).0.borrow_mut();
        match state.value.take() {
            Some(value) => Poll::Ready(value),
            None => {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<T> Drop for Waiting<T> {
    fn drop(&mut self) {
        (self.0).0.borrow_mut().dropped = true;
    }
}

/// Reads that answer from a queue; with the queue empty a read waits for [`Slot::give`].
#[derive(Default)]
struct FakeReads {
    lists: RefCell<VecDeque<Result<Inventory, PinnedReadError>>>,
    list_calls: Cell<usize>,
    waiting_list: RefCell<Option<Slot<Result<Inventory, PinnedReadError>>>>,
    target_calls: Cell<usize>,
    waiting_targets: RefCell<Option<Slot<Result<SecretPresence, PinnedReadError>>>>,
}

impl FakeReads {
    fn answering(lists: Vec<Result<Inventory, PinnedReadError>>) -> Rc<Self> {
        let reads = Rc::new(FakeReads::default());
        reads.lists.borrow_mut().extend(lists);
        reads
    }
}

impl Reads for FakeReads {
    fn kinds(&self, _: external_secrets::EsoKinds) -> Answer<Inventory> {
        self.list_calls.set(self.list_calls.get() + 1);
        match self.lists.borrow_mut().pop_front() {
            Some(answer) => Box::pin(std::future::ready(answer)),
            None => {
                let slot = Slot::new();
                *self.waiting_list.borrow_mut() = Some(slot.clone());
                Box::pin(slot.future())
            }
        }
    }

    fn targets(&self, _: std::collections::BTreeSet<(String, String)>) -> Answer<SecretPresence> {
        self.target_calls.set(self.target_calls.get() + 1);
        let slot = Slot::new();
        *self.waiting_targets.borrow_mut() = Some(slot.clone());
        Box::pin(slot.future())
    }
}

fn reading(
    cx: &mut TestAppContext,
    reads: &Rc<FakeReads>,
) -> (AnyWindowHandle, Entity<ExternalSecretsView>) {
    open_with(cx, Some(reads.clone()), |_, _| {})
}

/// Stores only: nothing to check after the lists.
fn stores_only() -> Inventory {
    inventory(
        Vec::new(),
        vec![store("vault", Some("shop"), true, Some("vault"))],
    )
}

fn advance(cx: &mut TestAppContext, by: Duration) {
    cx.executor().advance_clock(by);
    cx.run_until_parked();
}

// covers UP-129: read on opening, every 30 s while shown, none while hidden, at once when shown
// again.
#[gpui_kit::test]
async fn reads_every_30_seconds_only_while_shown(cx: &mut TestAppContext) {
    let reads = FakeReads::answering((0..4).map(|_| Ok(stores_only())).collect());
    let (_, view) = reading(cx, &reads);
    assert_eq!(reads.list_calls.get(), 1, "read on opening");
    advance(cx, READ_EVERY - Duration::from_secs(1));
    assert_eq!(reads.list_calls.get(), 1);
    advance(cx, Duration::from_secs(1));
    assert_eq!(reads.list_calls.get(), 2, "again after 30 s");

    view.update(cx, |view, cx| view.set_shown(false, cx));
    advance(cx, READ_EVERY * 3);
    assert_eq!(reads.list_calls.get(), 2, "nothing while hidden");
    view.update(cx, |view, cx| view.set_shown(true, cx));
    cx.run_until_parked();
    assert_eq!(reads.list_calls.get(), 3, "at once when shown again");
}

// covers UP-129: a disconnect drops the read in flight, and what it would answer never lands; a
// reconnect reads again at once.
#[gpui_kit::test]
async fn a_disconnect_stops_the_read_in_flight_and_a_reconnect_reads_again(
    cx: &mut TestAppContext,
) {
    let reads = FakeReads::answering(Vec::new());
    let (_, view) = reading(cx, &reads);
    let first = reads.waiting_list.borrow().clone().expect("a read waits");
    view.update(cx, |view, cx| view.set_connected(false, cx));
    cx.run_until_parked();
    assert!(first.dropped(), "the read in flight is stopped");
    first.give(Ok(stores_only()));
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.model_at(now()).status),
        Status::Disconnected,
        "nothing lands while disconnected"
    );

    reads.lists.borrow_mut().push_back(Ok(stores_only()));
    view.update(cx, |view, cx| view.set_connected(true, cx));
    cx.run_until_parked();
    assert_eq!(reads.list_calls.get(), 2, "reconnecting reads at once");
    assert_eq!(
        view.read_with(cx, |view, _| view.model_at(now()).status),
        Status::Ready
    );
}

// covers UP-129: the lists show while their target Secrets are still being checked.
#[gpui_kit::test]
async fn the_lists_show_before_their_targets_are_checked(cx: &mut TestAppContext) {
    let mut lists = inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    lists.secrets = SecretPresence::default();
    let reads = FakeReads::answering(vec![Ok(lists)]);
    let (window, view) = reading(cx, &reads);
    assert_eq!(label(cx, window, "external-secrets-status"), None);
    assert!(
        label(
            cx,
            window,
            ("external-secrets-count", EsKind::ExternalSecret as usize)
        )
        .is_some()
    );
    assert_eq!(
        label(cx, window, ("external-secrets-note", 0usize)).as_deref(),
        Some(CHECKING_TARGETS)
    );
    let targets = reads
        .waiting_targets
        .borrow()
        .clone()
        .expect("a check waits");
    let mut found = SecretPresence::default();
    found.set("shop", "db", true);
    targets.give(Ok(found));
    cx.run_until_parked();
    assert_eq!(label(cx, window, ("external-secrets-note", 0usize)), None);
    view.read_with(cx, |view, _| {
        let loaded = view.loaded.as_ref().unwrap();
        assert_eq!(loaded.inventory.secrets.exists("shop", "db"), Some(true));
    });
}

// covers UP-129 (ADR-0023): once the context is repointed, the next read is refused before
// anything is sent; the rows read before stay, marked out of date, and nothing more is read. A
// paused context is read again once it is confirmed.
#[gpui_kit::test]
async fn a_repointed_cluster_refuses_reads_and_keeps_the_rows_out_of_date(cx: &mut TestAppContext) {
    let reads = FakeReads::answering(vec![
        Ok(stores_only()),
        Err(PinnedReadError::Paused),
        Ok(stores_only()),
        Err(PinnedReadError::Changed),
        Ok(inventory(
            Vec::new(),
            vec![store("elsewhere", Some("other"), true, None)],
        )),
    ]);
    let (window, view) = reading(cx, &reads);
    advance(cx, READ_EVERY);
    assert!(
        label(cx, window, "external-secrets-stale")
            .unwrap()
            .ends_with(PAUSED)
    );
    advance(cx, READ_EVERY);
    assert_eq!(label(cx, window, "external-secrets-stale"), None);

    advance(cx, READ_EVERY);
    assert_eq!(reads.list_calls.get(), 4);
    let stale = label(cx, window, "external-secrets-stale").unwrap();
    assert!(stale.ends_with(CHANGED), "{stale}");
    assert!(
        label(cx, window, "external-secrets-store-secretstores/shop/vault").is_some(),
        "the rows read before stay"
    );
    advance(cx, READ_EVERY * 3);
    assert_eq!(reads.list_calls.get(), 4, "nothing more is read");
    assert_eq!(
        label(
            cx,
            window,
            "external-secrets-store-secretstores/other/elsewhere"
        ),
        None
    );
    let state = view.read_with(cx, |view, _| view.view_state());
    assert_eq!(state.status, ExternalSecretsStatus::Ready);
    assert!(state.stale.unwrap().ends_with(CHANGED));
}

// covers UP-129: the ages shown keep up while nothing is read.
#[gpui_kit::test]
async fn the_screen_draws_again_as_its_ages_grow(cx: &mut TestAppContext) {
    let (_, view) = open(cx, Some(Ok(mixed())), false);
    let draws = Rc::new(Cell::new(0));
    let counted = draws.clone();
    let _observe = cx.update(|cx| cx.observe(&view, move |_, _| counted.set(counted.get() + 1)));
    advance(cx, AGE_EVERY);
    assert!(draws.get() >= 1, "it asks to be drawn again");
}

// The screen in the workspace, continued

// covers UP-129: the screen goes, on to the overview, when the cluster stops serving the kinds;
// a discovery that cannot vouch for their group leaves it open.
#[gpui_kit::test]
async fn the_screen_closes_when_the_kinds_go_away(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    assert!(shown(cx, &t));

    let mut unsure = discovery(crate::ui::support_tests::standard_sections());
    unsure.incomplete_groups = vec![GROUP.into()];
    t.feed(
        cx,
        flint_core::Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(Arc::new(unsure)),
            error: None,
        },
    );
    assert!(shown(cx, &t), "not known yet is not gone");

    t.feed(
        cx,
        flint_core::Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(
                crate::ui::support_tests::standard_sections(),
            ))),
            error: None,
        },
    );
    assert!(!shown(cx, &t), "the kinds are gone");
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.dashboard_view().is_some()),
        "the overview takes its place"
    );
}

// covers UP-129: a new discovery's version of the kinds is what the next read asks for.
#[gpui_kit::test]
async fn the_screen_reads_the_kinds_at_the_version_discovery_serves_now(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let mut sections = sections_with_operator();
    for entry in sections.iter_mut().flat_map(|s| s.entries.iter_mut()) {
        if entry.id.group() == GROUP {
            entry.api_version = format!("{GROUP}/v1beta1");
        }
    }
    t.feed(
        cx,
        flint_core::Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(sections))),
            error: None,
        },
    );
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    let version = view.read_with(cx, |view, _| {
        view.kinds
            .get(EsKind::ExternalSecret)
            .map(|k| k.resource.version.clone())
    });
    assert_eq!(version.as_deref(), Some("v1beta1"));
}

// covers UP-129: opening the screen is a step Go Back undoes and Go Forward repeats.
#[gpui_kit::test]
async fn go_back_leaves_the_screen_and_go_forward_returns(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.open_kind(
        cx,
        "pods",
        crate::ui::support_tests::pods(&[("demo", "web", 0)]),
    )
    .await;
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    assert!(shown(cx, &t));
    t.dispatch(cx, "workspace::GoBack", Value::Null).unwrap();
    assert!(!shown(cx, &t));
    let list = t.list(cx).expect("the list shown before");
    assert_eq!(
        list.read_with(cx, |l, _| l.kind().clone()),
        flint_core::KindId::pods()
    );
    t.dispatch(cx, "workspace::GoForward", Value::Null).unwrap();
    assert!(shown(cx, &t), "Go Forward opens it again");
}

/// Whether the open screen reads: shown in the main area and connected.
fn screen_reads(cx: &mut TestAppContext, t: &crate::ui::support_tests::TestWorkspace) -> bool {
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    view.read_with(cx, |view, _| view.shown && view.connected)
}

fn draw(cx: &mut TestAppContext, t: &crate::ui::support_tests::TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

// covers UP-129: under Home the screen reads nothing; back in front it reads again. A
// disconnect stops it too, and a reconnect restarts it.
#[gpui_kit::test]
async fn the_screen_reads_only_while_shown_and_connected(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    draw(cx, &t);
    assert!(screen_reads(cx, &t));
    t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap();
    draw(cx, &t);
    assert!(!screen_reads(cx, &t), "hidden under Home");
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    draw(cx, &t);
    assert!(screen_reads(cx, &t), "in front again");

    let state = |state| flint_core::Event::ConnectionChanged {
        cluster: "kind-alpha".into(),
        state,
    };
    t.feed(cx, state(flint_core::ConnectionState::Disconnected));
    assert!(!screen_reads(cx, &t), "disconnected");
    t.feed(
        cx,
        state(flint_core::ConnectionState::Connected(
            flint_core::ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            },
        )),
    );
    assert!(screen_reads(cx, &t), "reconnected");
}

// covers UP-129: in a window at the minimum width, the stores table keeps Status and Read by in
// view.
#[gpui_kit::test]
async fn the_stores_table_fits_the_minimum_window_width(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    view.update(cx, |view, cx| view.apply(Ok(mixed()), now(), cx));
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(size(px(760.), px(600.)));
    draw(cx, &t);
    draw(cx, &t);
    for cell in ["status", "read-by"] {
        let id = format!("external-secrets-store-clustersecretstores//broken/{cell}");
        let at = cx
            .update_window(t.window, |_, window, _| {
                window.find(ElementId::Name(id.clone().into())).bounds()
            })
            .unwrap();
        assert!(
            at.origin.x >= px(0.) && at.right() <= px(760.),
            "{id} is in the window: {at:?}"
        );
        assert!(at.size.width >= px(40.), "{id} is readable: {at:?}");
    }
    // Too narrow for every column: the ones left have the width, and the name says its place.
    let (row, id) = (
        "external-secrets-store-secretstores/shop/vault",
        ElementId::Name,
    );
    let name = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, _| {
            window.find(id(format!("{row}/name").into())).bounds()
        })
        .unwrap()
    };
    assert!(name(cx).size.width >= px(90.), "{:?}", name(cx));
    let narrow = name(cx).left();
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(size(px(1400.), px(600.)));
    draw(cx, &t);
    draw(cx, &t);
    let sidebar_moved = name(cx).left() - narrow;
    assert!(
        sidebar_moved >= px(84.),
        "the Kind column is back before it"
    );
}

#[test]
fn a_name_says_its_place_where_no_column_does() {
    use super::super::external_secrets_draw::placed_name;
    assert_eq!(placed_name(Some("shop"), "vault"), "shop/vault");
    assert_eq!(placed_name(None, "vault"), "vault");
}

// covers UP-129: rows read before a disconnect are no all-clear until they are read again.
#[gpui_kit::test]
async fn rows_from_before_a_disconnect_are_not_an_all_clear(cx: &mut TestAppContext) {
    let healthy = || inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    let (_, view) = open(cx, Some(Ok(healthy())), true);
    view.update(cx, |view, cx| view.set_connected(false, cx));
    view.update(cx, |view, cx| view.set_connected(true, cx));
    let model = view.read_with(cx, |view, _| view.model_at(now()));
    assert!(model.stale.is_some(), "the rows count as old");
    view.update(cx, |view, cx| view.apply(Ok(healthy()), now(), cx));
    let model = view.read_with(cx, |view, _| view.model_at(now()));
    assert_eq!(model.stale, None, "read again in full");
    assert_eq!(model.empty_text(), NOTHING_TO_ATTEND);
}

// covers UP-129: a kind discovery adds is read at once.
#[gpui_kit::test]
async fn a_kind_discovery_adds_is_read_at_once(cx: &mut TestAppContext) {
    let mut before = stores_only();
    before.cluster_external_secrets = KindRead::NotServed;
    before.cluster_secret_stores = KindRead::NotServed;
    let reads = FakeReads::answering(vec![Ok(before)]);
    let (_, view) = reading(cx, &reads);
    assert_eq!(reads.list_calls.get(), 1);
    let more = discovery(vec![section(
        GROUP,
        SectionKind::ApiGroup,
        vec![
            entry(
                GROUP,
                "externalsecrets",
                "ExternalSecret",
                "External Secrets",
                true,
            ),
            entry(GROUP, "secretstores", "SecretStore", "Secret Stores", true),
            entry(
                GROUP,
                "clustersecretstores",
                "ClusterSecretStore",
                "Cluster Secret Stores",
                false,
            ),
        ],
    )]);
    let Detection::Served(more) = external_secrets::detect(&more) else {
        panic!("served");
    };
    view.update(cx, |view, cx| {
        view.set_kinds(more);
        view.set_connected(true, cx);
    });
    cx.run_until_parked();
    assert_eq!(reads.list_calls.get(), 2);
}

// covers UP-129: a failed target check is over once there is no target to check.
#[gpui_kit::test]
async fn a_failed_target_check_ends_with_its_external_secrets(cx: &mut TestAppContext) {
    let (_, view) = open(cx, Some(Ok(stores_only())), true);
    view.update(cx, |view, cx| {
        view.targets_error = Some("boom".into());
        view.apply(Ok(stores_only()), now(), cx);
    });
    let model = view.read_with(cx, |view, _| view.model_at(now()));
    assert_eq!(model.empty_text(), NOTHING_TO_ATTEND, "{:?}", model.notes);
}

// covers UP-129: a group that was open stays open as it grows.
#[gpui_kit::test]
async fn an_open_group_stays_open_when_one_more_fails(cx: &mut TestAppContext) {
    let (_, view) = open(cx, Some(Ok(broken_store(5))), true);
    let rows = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| view.model_at(now()).attention.len())
    };
    assert_eq!(rows(cx), 6);
    view.update(cx, |view, cx| view.apply(Ok(broken_store(6)), now(), cx));
    assert_eq!(rows(cx), 7);
}

// covers UP-129: the stale gap is said in the needs-attention section, under the counts.
#[gpui_kit::test]
async fn the_stale_gap_is_drawn_in_needs_attention(cx: &mut TestAppContext) {
    let (window, view) = open(cx, Some(Ok(mixed())), true);
    view.update(cx, |view, cx| {
        view.apply(Err(PinnedReadError::Failed("boom".into())), now(), cx)
    });
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let stale = window.find("external-secrets-stale").bounds();
        let count = window
            .find(("external-secrets-count", EsKind::ExternalSecret as usize))
            .bounds();
        assert!(stale.origin.y > count.origin.y, "{stale:?} {count:?}");
    })
    .unwrap();
}

// covers UP-129: the view tree says how many rows a closed group hides.
#[test]
fn the_view_state_counts_the_rows_a_closed_group_hides() {
    let model = build(Some(&read(broken_store(8))), None, true);
    let state = serde_json::to_value(model.view_state()).unwrap();
    assert_eq!(state["attention"][0]["hidden_behind"], json!(8));
}

// covers UP-129: nothing is read from the cluster now, so no count passes for a current one; a
// kind that cannot be read and one that is old do not look healthy.
#[test]
fn a_count_that_is_not_current_or_not_read_does_not_look_healthy() {
    let count = |model: &ScreenModel, kind: EsKind| {
        let found = model.counts.iter().find(|count| count.kind == kind);
        found.unwrap().tile()
    };
    let healthy = || inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    let mut partial = healthy();
    partial.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);

    let model = build(Some(&read(partial)), None, true);
    let stores = count(&model, EsKind::SecretStore);
    assert_eq!(
        (stores.value.as_str(), stores.tone),
        ("No access", Tone::Unsure)
    );
    assert_eq!(count(&model, EsKind::ExternalSecret).tone, Tone::Plain);

    for model in [
        build(Some(&read(healthy())), None, false),
        build(Some(&read(healthy())), Some("boom"), true),
    ] {
        let secrets = count(&model, EsKind::ExternalSecret);
        assert_eq!((secrets.value.as_str(), secrets.tone), ("1", Tone::Unsure));
        assert!(secrets.out_of_date);
        assert_eq!(secrets.description, "External Secrets: 1 (out of date)");
    }
    let failing = build(Some(&read(mixed())), None, false);
    let secrets = count(&failing, EsKind::ExternalSecret);
    assert_eq!(secrets.tone, Tone::Failing);
    assert!(secrets.out_of_date, "and still says it is old");
}

// covers UP-129: a tile says in words that its number is old, below the number.
#[gpui_kit::test]
async fn an_old_count_says_so_below_its_number(cx: &mut TestAppContext) {
    const OLD: &str = "external-secrets-count-externalsecrets-out-of-date";
    let (window, view) = open(cx, Some(Ok(mixed())), true);
    assert_eq!(label(cx, window, OLD), None);
    view.update(cx, |view, cx| view.set_connected(false, cx));
    cx.run_until_parked();
    assert_eq!(label(cx, window, OLD).as_deref(), Some("Out of date"));
}

// covers UP-129, UP-130: how long a store has not been ready and a sync has failed, where the
// operator says; never a time ahead of now.
#[test]
fn rows_say_since_when_they_fail() {
    let since = |seconds: i64| {
        json!({"conditions": [{"type": "Ready", "status": "False",
            "reason": "SecretSyncedError", "lastTransitionTime": ago(seconds)}]})
    };
    let model = |seconds: i64| {
        let store = SecretStore::from_object(
            &json!({"metadata": {"name": "vault", "namespace": "shop"}, "status": since(seconds)}),
            false,
        )
        .unwrap();
        let external = es(
            "db",
            json!({"secretStoreRef": {"name": "other"}}),
            since(seconds),
        );
        build(
            Some(&read(inventory(vec![external], vec![store]))),
            None,
            true,
        )
    };
    let dated = model(300);
    assert_eq!(dated.stores[0].status_text(), "Not ready 5m");
    assert_eq!(
        dated
            .attention
            .iter()
            .map(|row| row.message.as_str())
            .collect::<Vec<_>>(),
        [
            "The store is not ready (SecretSyncedError). Failing for 5m.",
            "The last sync failed (SecretSyncedError). Failing for 5m.",
        ]
    );
    // The cluster's clock is ahead: it started now.
    let ahead = model(-300);
    assert_eq!(ahead.stores[0].status_text(), "Not ready 0s");
    assert!(
        ahead
            .attention
            .iter()
            .all(|row| row.message.ends_with("Failing for 0s."))
    );
}

// covers UP-129: the screen shows every namespace, so the header names the screen and does not
// offer, or show, the filter saved for the lists.
#[gpui_kit::test]
async fn the_header_names_the_screen_and_no_namespace(cx: &mut TestAppContext) {
    const FILTER: &str = "namespace-filter-button";
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.open_kind(
        cx,
        "pods",
        crate::ui::support_tests::pods(&[("demo", "web-1", 0)]),
    )
    .await;
    t.dispatch(
        cx,
        "workspace::SetNamespaces",
        json!({"namespaces": ["payments"]}),
    )
    .unwrap();
    assert_eq!(t.label(cx, FILTER).as_deref(), Some("payments"));
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let filter = t.find(cx, FILTER).unwrap();
    assert_eq!(filter.label(), Some("All namespaces"));
    assert_eq!(filter.disabled(), Some(true));
    assert!(!t.available(cx).contains(&"workspace::OpenNamespaceFilter"));
    let crumb = |cx: &mut TestAppContext, n: usize| t.label(cx, ("crumb", n));
    assert_eq!(crumb(cx, 0).as_deref(), Some("kind-alpha"));
    assert_eq!(crumb(cx, 1).as_deref(), Some("External Secrets"));
    // The lists keep the filter.
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.saved_namespace_filter("kind-alpha"), ["payments"]);
    });
}

// covers UP-129: right after a reconnect every count is from before it, also beside a kind that
// could not be read earlier; once the lists are read again, only what that read did not cover is.
#[gpui_kit::test]
async fn after_a_reconnect_every_count_is_old_until_its_kind_is_read(cx: &mut TestAppContext) {
    let mut partial = mixed();
    partial.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    let (_, view) = open(cx, Some(Ok(mixed())), true);
    view.update(cx, |view, cx| view.apply(Ok(partial.clone()), now(), cx));
    let old = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| {
            let model = view.model_at(now());
            assert!(model.stale.is_some());
            model
                .counts
                .iter()
                .filter(|count| count.out_of_date)
                .map(|count| count.kind)
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(old(cx), [EsKind::SecretStore]);
    view.update(cx, |view, cx| view.set_connected(false, cx));
    view.update(cx, |view, cx| view.set_connected(true, cx));
    assert_eq!(old(cx).len(), 4, "nothing was read since");
    view.update(cx, |view, cx| view.apply(Ok(partial), now(), cx));
    assert!(old(cx).contains(&EsKind::SecretStore));
    assert!(!old(cx).contains(&EsKind::ClusterSecretStore));
}

// covers UP-129: that there is nothing is not said from an old answer.
#[gpui_kit::test]
async fn an_old_empty_answer_is_said_in_the_past(cx: &mut TestAppContext) {
    let empty = inventory(Vec::new(), Vec::new());
    let (window, view) = open(cx, Some(Ok(empty)), true);
    assert_eq!(
        label(cx, window, "external-secrets-status").as_deref(),
        Some(EMPTY)
    );
    view.update(cx, |view, cx| view.set_connected(false, cx));
    cx.run_until_parked();
    assert_eq!(
        label(cx, window, "external-secrets-status").as_deref(),
        Some(WAS_EMPTY)
    );
}

// covers UP-129: a target Secret not checked yet, or whose check failed, may be missing: the tile
// says so, not only the note.
#[test]
fn a_tile_says_when_target_secrets_were_not_checked() {
    let healthy = || inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    let tile = |model: ScreenModel| {
        let count = model.counts.into_iter();
        count
            .filter(|count| count.kind == EsKind::ExternalSecret)
            .map(|count| count.tile())
            .next()
            .unwrap()
    };
    let checked = tile(build(Some(&read(healthy())), None, true));
    assert_eq!(
        (checked.targets_unchecked, checked.tone),
        (false, Tone::Plain)
    );
    let mut pending = healthy();
    pending.secrets = SecretPresence::default();
    let pending = read(pending);
    let done = read(healthy());
    for model in [
        build_with(Some(&pending), |input| input.targets_pending = true),
        build_with(Some(&done), |input| input.targets_error = Some("boom")),
    ] {
        let tile = tile(model);
        assert_eq!((tile.targets_unchecked, tile.tone), (true, Tone::Unsure));
    }
}

// covers UP-129: after a reconnect the old answers about target Secrets count as old until they are
// asked for again, also when the list they came with failed first. The other kinds are current.
#[gpui_kit::test]
async fn old_target_checks_stay_old_until_asked_again(cx: &mut TestAppContext) {
    let (_, view) = open(cx, Some(Ok(mixed())), true);
    view.update(cx, |view, cx| view.set_connected(false, cx));
    view.update(cx, |view, cx| view.set_connected(true, cx));
    let mut failed = mixed();
    failed.external_secrets = KindRead::Unreadable(ReadGap::TimedOut);
    failed.secrets = SecretPresence::default();
    // As the lists arrive: no target Secret checked with them.
    let mut listed = mixed();
    listed.secrets = SecretPresence::default();
    view.update(cx, |view, cx| {
        view.take_lists(Ok(failed), now(), cx);
        view.take_lists(Ok(listed), now(), cx);
    });
    let old = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| {
            let model = view.model_at(now());
            let counts = model.counts.iter().filter(|count| count.out_of_date);
            (
                model.stale.is_some(),
                counts.map(|count| count.kind).collect::<Vec<_>>(),
            )
        })
    };
    assert_eq!(old(cx), (true, vec![EsKind::ExternalSecret]));
    view.update(cx, |view, cx| {
        view.take_targets(Ok(mixed().secrets), cx);
    });
    assert_eq!(old(cx), (false, Vec::new()));
}

// covers UP-129: at the narrowest window the name and the reason of a failure can be read without
// opening its row, and nothing of the row is outside the window.
#[gpui_kit::test]
async fn a_narrow_window_shows_the_name_and_the_reason(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = crate::ui::support_tests::open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, sections_with_operator()).await;
    t.dispatch(cx, OPEN, Value::Null).unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    view.update(cx, |view, cx| view.apply(Ok(mixed()), now(), cx));
    gpui_kit::VisualTestContext::from_window(t.window, cx)
        .simulate_resize(size(px(760.), px(900.)));
    draw(cx, &t);
    draw(cx, &t);
    let row = "external-secrets-attention-externalsecrets/shop/db";
    let bounds = |cx: &mut TestAppContext, id: String| {
        cx.update_window(t.window, |_, window, _| {
            window.find(ElementId::Name(id.into())).bounds()
        })
        .unwrap()
    };
    let at = bounds(cx, row.to_owned());
    let message = bounds(cx, format!("{row}/message"));
    let name = bounds(cx, format!("{row}/name"));
    assert!(at.right() <= px(760.), "{at:?}");
    assert!(name.size.width >= px(90.), "{name:?}");
    assert!(message.origin.y >= name.bottom(), "{message:?} {name:?}");
    // More than a line high: the message wraps and is not cut after the first words.
    assert!(message.size.height > name.size.height, "{message:?}");
    assert!(message.bottom() <= at.bottom() && message.right() <= at.right());
}

// covers UP-131: while the operator's answer to a refresh is waited for, the lists are read every
// 10 s; each target Secret is not asked for again each time.
#[gpui_kit::test]
async fn a_followed_refresh_reads_the_lists_more_often(cx: &mut TestAppContext) {
    use crate::ui::external_secrets_follow::{Asked, FOLLOW_EVERY, Subject};
    use flint_core::external_secrets::refresh::RefreshTarget;

    let failing = || {
        inventory(
            vec![es("db", json!({}), failed("SecretSyncedError"))],
            Vec::new(),
        )
    };
    let reads = FakeReads::answering((0..4).map(|_| Ok(failing())).collect());
    let (_, view) = reading(cx, &reads);
    let answer = |cx: &mut TestAppContext| {
        let waiting = reads.waiting_targets.borrow_mut().take();
        if let Some(waiting) = waiting {
            waiting.give(Ok(SecretPresence::default()));
        }
        cx.run_until_parked();
    };
    answer(cx);
    let (lists, checks) = (reads.list_calls.get(), reads.target_calls.get());
    view.update(cx, |view, cx| {
        let target = RefreshTarget {
            namespace: "shop".into(),
            name: "db".into(),
            uid: view
                .loaded
                .as_ref()
                .unwrap()
                .inventory
                .external_secrets
                .items()[0]
                .uid
                .clone(),
        };
        let asked = Asked {
            target,
            at: Timestamp::now(),
            before: Some(Timestamp::now()),
        };
        view.follow(Subject::One, vec![asked], Timestamp::now());
        view.read_again(cx);
    });
    cx.run_until_parked();
    assert_eq!(reads.list_calls.get(), lists + 1, "at once");
    advance(cx, FOLLOW_EVERY);
    assert_eq!(reads.list_calls.get(), lists + 2);
    assert_eq!(reads.target_calls.get(), checks, "checked a moment ago");
    let row = view.read_with(cx, |view, _| {
        view.model_at(Timestamp::now()).attention.remove(0)
    });
    assert!(row.message.contains("Refresh asked for"), "{}", row.message);
}
