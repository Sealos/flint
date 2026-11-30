//! The External Secrets screen: its model for each state, its drawing, its entry in the
//! navigation. Covers UP-129 (see the screen) and, for the grouping of failures under a broken
//! store the screen shows, UP-130.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::external_secrets::{
    self, Detection, EsKind, ExternalSecret, GROUP, Inventory, KindRead, ReadGap, SecretPresence,
    SecretStore,
};
use flint_core::{CoreConfig, CoreHandle, SectionKind, Settings};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, Bounds, ElementId, Entity, Point, TestAppContext, WindowBounds, WindowOptions,
    px, size,
};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::*;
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
    let scope = scope();
    ScreenModel::build(&Input {
        loaded,
        read_error,
        connected,
        now: now(),
        scope: &scope,
    })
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
            ("ExternalSecret", "behind", Some("shop"), "Sync failed"),
            ("ExternalSecret", "cache", Some("shop"), "Stale"),
            ("ExternalSecret", "db", Some("shop"), "Sync failed"),
            ("ClusterSecretStore", "broken", None, "Store not ready"),
        ],
        "every failing resource, grouped or not, in kind order"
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
    let rows: Vec<(&str, &str, usize, &str)> = model
        .stores
        .iter()
        .map(|s| (s.name.as_str(), s.provider.as_str(), s.readers, s.ready))
        .collect();
    assert_eq!(
        rows,
        [
            ("bare", NO_VALUE, 0, "Ready"),
            ("vault", "vault", 3, "Ready"),
            ("broken", "aws", 1, "Not ready"),
        ]
    );
}

// covers UP-129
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
    result: Option<Result<Inventory, String>>,
    connected: bool,
) -> (AnyWindowHandle, Entity<ExternalSecretsView>) {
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
                        let mut v = ExternalSecretsView::without_reads(
                            core,
                            "one".into(),
                            Some("https://one.example".into()),
                            kinds(),
                            cx,
                        );
                        v.connected = connected;
                        v
                    });
                    view = Some(entity.clone());
                    entity
                },
            )
        })
        .unwrap()
        .0;
    let view = view.unwrap();
    if let Some(result) = result {
        view.update(cx, |view, cx| view.apply(result, now(), cx));
    }
    cx.run_until_parked();
    // The core's runtime stops with its handle, which the view keeps.
    std::mem::forget(dir);
    (window, view)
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
        "external-secrets-attention-externalsecrets-shop-db",
    )
    .unwrap();
    assert!(
        db.starts_with("Open ExternalSecret db in shop: Sync failed."),
        "{db}"
    );
    let store = label(
        cx,
        window,
        "external-secrets-store-clustersecretstores-_-broken",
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
        view.apply(Err("the API server did not answer".into()), now(), cx)
    });
    cx.run_until_parked();
    let stale = label(cx, window, "external-secrets-stale").unwrap();
    assert!(stale.contains("The latest read failed"), "{stale}");
    assert!(
        label(
            cx,
            window,
            "external-secrets-attention-externalsecrets-shop-db"
        )
        .is_some(),
        "the rows stay"
    );
}

// covers UP-129
#[gpui_kit::test]
async fn coming_back_online_clears_the_disconnected_warning(cx: &mut TestAppContext) {
    let (window, view) = open(cx, Some(Ok(mixed())), true);
    view.update(cx, |view, cx| {
        view.connected = false;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(label(cx, window, "external-secrets-stale").is_some());
    view.update(cx, |view, cx| view.apply(Ok(mixed()), now(), cx));
    view.update(cx, |view, _| view.connected = true);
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
