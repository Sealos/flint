//! Refreshing External Secrets from their screen (UP-131): what each row offers, what the
//! confirmation and the results say, and which refreshes the workspace takes.

use flint_core::SectionKind;
use flint_core::external_secrets::refresh::{MAX_TARGETS, RefreshResult, RefreshTarget};
use flint_core::external_secrets::{
    EsKind, ExternalSecret, GROUP, Inventory, KindRead, Readiness, SecretPresence, SecretStore,
    StoreKey, StoreScope,
};
use flint_core::handle::PinnedReadError;
use flint_core::write::WriteError;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    Entry, Phase, Place, StoreRun, nothing_to_refresh_text, result_text, results_text, review_text,
};
use crate::ui::detail::protected_reason;
use crate::ui::external_secrets::{Input, Loaded, OpenScope, Opened, ScreenModel};
use crate::ui::external_secrets_batches::Batch;
use crate::ui::resource_actions::WriteKey;
use crate::ui::support_tests::{
    TestWorkspace, WAIT, entry, open_workspace, open_workspace_with, section, standard_sections,
};
use crate::ui::write_confirm::Tone;
use crate::ui::write_notices::{self, Written};

fn now() -> Timestamp {
    "2026-11-30T12:00:00Z".parse().unwrap()
}

fn ago(seconds: i64) -> String {
    Timestamp::from_second(now().as_second() - seconds)
        .unwrap()
        .to_string()
}

fn es(name: &str, store: &str, ok: bool, synced_ago: i64) -> ExternalSecret {
    ExternalSecret::from_object(&json!({
        "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
        "spec": {"secretStoreRef": {"name": store}, "refreshInterval": "1h"},
        "status": {"refreshTime": ago(synced_ago), "conditions": [{"type": "Ready",
            "status": if ok { "True" } else { "False" }, "reason": "SecretSyncedError"}]},
    }))
    .unwrap()
}

fn store(name: &str) -> SecretStore {
    SecretStore::from_object(
        &json!({"metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
                "status": {"conditions": [{"type": "Ready", "status": "True"}]}}),
        false,
    )
    .unwrap()
}

/// `vault` has a failing and a stale reader and a healthy one; `quiet` has only a healthy one.
fn inventory() -> Inventory {
    let external = vec![
        es("api", "vault", false, 600),
        es("cache", "vault", true, 5 * 3600),
        es("db", "vault", true, 600),
        es("web", "quiet", true, 600),
    ];
    let mut secrets = SecretPresence::default();
    for target in &external {
        secrets.set("shop", target.target.clone(), true);
    }
    Inventory {
        external_secrets: KindRead::Listed(external),
        cluster_external_secrets: KindRead::Listed(Vec::new()),
        secret_stores: KindRead::Listed(vec![store("quiet"), store("vault")]),
        cluster_secret_stores: KindRead::Listed(Vec::new()),
        secrets,
    }
}

fn scope() -> OpenScope {
    OpenScope {
        cluster: "one".into(),
        server: Some("https://one.example".into()),
    }
}

fn model(change: impl FnOnce(&mut Input)) -> ScreenModel {
    let loaded = Loaded::new(inventory(), now());
    let scope = scope();
    let mut input = Input {
        loaded: Some(&loaded),
        read_error: None,
        refused: None,
        targets_pending: false,
        targets_error: None,
        batches: Box::leak(Box::default()),
        opened: &Opened::default(),
        connected: true,
        now: now(),
        scope: &scope,
    };
    change(&mut input);
    ScreenModel::build(&input)
}

// covers UP-131: each failing ExternalSecret offers its refresh, for the screen's cluster and
// server, and each store with something failing or stale behind it offers the refresh of them
// all, with how many.
#[test]
fn rows_offer_a_refresh_for_the_screens_cluster() {
    let model = model(|_| {});
    let offered: Vec<(&str, Option<&str>)> = model
        .attention
        .iter()
        .map(|row| {
            (
                row.name.as_str(),
                row.refresh.as_ref().map(|r| r.name.as_str()),
            )
        })
        .collect();
    assert_eq!(offered, [("api", Some("api")), ("cache", Some("cache"))]);
    let refresh = model.attention[0].refresh.clone().unwrap();
    assert_eq!(refresh.namespace, "shop");
    assert_eq!(refresh.cluster.as_deref(), Some("one"));
    assert_eq!(refresh.server.as_deref(), Some("https://one.example"));

    let stores: Vec<(&str, Option<usize>)> = model
        .stores
        .iter()
        .map(|row| {
            (
                row.name.as_str(),
                row.refresh.as_ref().map(|(takes, _)| takes.of),
            )
        })
        .collect();
    assert_eq!(stores, [("quiet", None), ("vault", Some(2))]);
    let (_, vault) = model.stores[1].refresh.clone().unwrap();
    assert_eq!(
        (
            vault.kind.as_str(),
            vault.namespace.as_deref(),
            vault.name.as_str()
        ),
        ("SecretStore", Some("shop"), "vault")
    );
}

// covers UP-131: a screen that is not reading (disconnected, or refused on its pin) offers no
// refresh.
#[test]
fn a_screen_that_does_not_read_offers_no_refresh() {
    for model in [
        model(|input| input.connected = false),
        model(|input| input.refused = Some(crate::ui::external_secrets::Refused::Changed)),
        model(|input| input.refused = Some(crate::ui::external_secrets::Refused::Paused)),
    ] {
        assert!(model.attention.iter().all(|row| row.refresh.is_none()));
        assert!(model.stores.iter().all(|row| row.refresh.is_none()));
    }
}

fn vault() -> StoreKey {
    StoreKey {
        scope: StoreScope::Namespaced("shop".into()),
        name: "vault".into(),
    }
}

fn place(store: &StoreKey) -> Place<'_> {
    Place {
        cluster: "prod",
        context: "prod",
        server: Some("https://prod.example:6443/path"),
        store,
    }
}

fn target(name: &str) -> RefreshTarget {
    RefreshTarget {
        namespace: "shop".into(),
        name: name.into(),
        uid: Some(format!("uid-{name}")),
    }
}

fn listed(name: &str, why: Option<&str>, warnings: &[&str]) -> Entry {
    Entry {
        target: target(name),
        why: why.map(str::to_owned),
        warnings: warnings.iter().map(|w| (*w).to_owned()).collect(),
    }
}

// covers UP-131: one confirmation lists every target, says why one will not be refreshed or what
// its review warns about, and keeps the cluster, server and store on show.
#[test]
fn the_confirmation_lists_every_target_and_where() {
    let store = vault();
    let entries = [
        listed("api", None, &[]),
        listed("gone", Some("the object no longer exists"), &[]),
        listed("worker", None, &["Managed by Argo CD app shop."]),
    ];
    let (text, pinned) = review_text(&place(&store), &entries, &batch(0, 0, 0));
    assert_eq!(
        text.title,
        "Refresh 2 ExternalSecrets behind vault on prod?"
    );
    assert_eq!(text.ok, "Refresh");
    assert_eq!(text.cancel, "Cancel");
    let lines: Vec<&str> = text.text.lines().collect();
    assert!(lines[0].contains("force-sync"), "{}", lines[0]);
    assert_eq!(lines[2], "2 of 3 ExternalSecrets will be refreshed:");
    assert_eq!(
        lines[3..6],
        [
            "shop/api",
            "shop/gone: not refreshed: the object no longer exists.",
            "shop/worker: Managed by Argo CD app shop.",
        ]
    );
    assert_eq!(pinned, 3);
    assert_eq!(
        lines[lines.len() - pinned..],
        [
            "Context: prod",
            "Server: https://prod.example:6443",
            "Store: SecretStore shop/vault",
        ]
    );

    let (more, _) = review_text(&place(&store), &entries[..1], &batch(7, 100, 0));
    assert_eq!(more.title, "Refresh 1 ExternalSecret behind vault on prod?");
    assert!(
        more.text.contains(&format!(
            "7 more behind this store are not included: one refresh covers at most {MAX_TARGETS}"
        )),
        "{}",
        more.text
    );
    assert!(
        more.text
            .contains("100 still failing or stale are not included: an earlier refresh"),
        "{}",
        more.text
    );
    assert!(!more.text.contains("an earlier try"), "{}", more.text);
    // Nothing was refreshed, so nothing says that it was; and one is not "are".
    let (failed, _) = review_text(&place(&store), &entries[..1], &batch(1, 0, 1));
    assert!(
        failed
            .text
            .contains("1 is not included: an earlier try from this screen could not refresh it."),
        "{}",
        failed.text
    );
    assert!(
        failed
            .text
            .contains("1 more behind this store is not included")
    );
    assert!(!failed.text.contains("covered"), "{}", failed.text);
}

/// A batch that leaves out `left_out`, after others that refreshed `refreshed` and could not
/// refresh `not_refreshed`.
fn batch(left_out: usize, refreshed: usize, not_refreshed: usize) -> Batch {
    Batch {
        targets: Vec::new(),
        left_out,
        refreshed,
        not_refreshed,
        starts_round: refreshed + not_refreshed == 0,
    }
}

// covers UP-131: a refresh none of whose targets could be reviewed is no confirmation, only why.
#[test]
fn nothing_to_refresh_says_why_with_only_ok() {
    let store = StoreKey {
        scope: StoreScope::Cluster,
        name: "aws".into(),
    };
    let text = nothing_to_refresh_text(
        &place(&store),
        &[listed("api", Some("cannot patch externalsecrets"), &[])],
        &batch(0, 0, 0),
    );
    assert_eq!(text.title, "Nothing behind aws on prod can be refreshed");
    assert_eq!(text.cancel, "", "a notice, not a confirmation");
    assert!(
        text.text
            .starts_with("shop/api: cannot patch externalsecrets.")
    );
    assert!(text.text.ends_with("Store: ClusterSecretStore aws"));

    // Only the first batch was refused: the rest is not said to be.
    let refused = [
        listed("api", Some("cannot patch externalsecrets"), &[]),
        listed("web", Some("cannot patch externalsecrets"), &[]),
    ];
    let text = nothing_to_refresh_text(&place(&store), &refused, &batch(50, 0, 0));
    assert_eq!(
        text.title,
        "None of these 2 ExternalSecrets behind aws on prod can be refreshed"
    );
    assert!(
        text.text
            .contains("50 more behind this store are not included"),
        "{}",
        text.text
    );
}

// covers UP-131: the results say what became of each target, a partial failure included.
#[test]
fn the_results_say_what_became_of_each_target() {
    let store = vault();
    let said: Vec<(RefreshTarget, String)> = [
        (target("cache"), RefreshResult::Failed(WriteError::Conflict)),
        (target("gone"), RefreshResult::NotReviewed(WriteError::Gone)),
        (target("worker"), RefreshResult::NotTried),
    ]
    .into_iter()
    .map(|(target, result)| (target, result_text(&result)))
    .collect();
    let text = results_text(&place(&store), &said, 0);
    assert_eq!(
        text.title,
        "Refresh requested for 0 of 3 ExternalSecrets behind vault on prod"
    );
    assert_eq!(text.cancel, "");
    let lines: Vec<&str> = text.text.lines().collect();
    assert_eq!(
        lines[..3],
        [
            "shop/cache: failed: the object changed since it was opened; reload it and review again.",
            "shop/gone: not refreshed: the object no longer exists.",
            "shop/worker: not tried: the run stopped when the cluster refused an earlier one.",
        ]
    );
}

// In the workspace

const ONE: &str = "workspace::RefreshExternalSecret";
const STORE: &str = "workspace::RefreshExternalSecretsBehindStore";

fn sections() -> Vec<flint_core::NavSection> {
    let mut sections = standard_sections();
    sections.push(section(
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
    ));
    sections
}

/// The screen open on `kind-alpha`, showing [`inventory`]; its cluster and server.
async fn screen(cx: &mut TestAppContext, t: &TestWorkspace) -> (String, Option<String>) {
    t.connect_alpha(cx, sections()).await;
    t.dispatch(cx, "workspace::OpenExternalSecrets", Value::Null)
        .unwrap();
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .expect("the screen");
    view.update(cx, |view, cx| view.apply(Ok(inventory()), now(), cx));
    view.read_with(cx, |view, _| {
        let (scope, _, _) = view.refresh_pin().expect("the screen reads");
        (scope.cluster.clone(), scope.server.clone())
    })
}

// covers UP-131: the workspace takes a refresh only of what the screen lists, drawn for the
// cluster and server the screen shows now, and none once the screen's pin was refused.
#[gpui_kit::test]
async fn a_refresh_is_taken_only_for_what_the_screen_shows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    assert!(!t.available(cx).contains(&ONE), "no screen, no refresh");
    let (cluster, server) = screen(cx, &t).await;
    assert!(t.available(cx).contains(&ONE));
    assert!(t.available(cx).contains(&STORE));
    let one = |name: &str, cluster: &str| json!({"namespace": "shop", "name": name, "cluster": cluster, "server": server});
    let check = |t: &TestWorkspace, cx: &mut TestAppContext, name: &str, args: Value| {
        t.workspace.read_with(cx, |ws, cx| match name {
            ONE => ws
                .refresh_one_target(&serde_json::from_value(args).unwrap(), cx)
                .map(drop),
            _ => ws
                .refresh_store_targets(&serde_json::from_value(args).unwrap(), cx)
                .map(drop),
        })
    };
    assert!(check(&t, cx, ONE, one("api", &cluster)).is_ok());
    assert!(
        check(&t, cx, ONE, one("db", &cluster)).is_err(),
        "db is healthy"
    );
    assert!(check(&t, cx, ONE, one("api", "kind-beta")).is_err());
    let mut other_server = one("api", &cluster);
    other_server["server"] = json!("https://elsewhere.invalid");
    assert!(check(&t, cx, ONE, other_server).is_err());

    let vault = json!({"kind": "SecretStore", "namespace": "shop", "name": "vault",
                       "cluster": cluster, "server": server});
    assert!(check(&t, cx, STORE, vault.clone()).is_ok());
    let quiet = json!({"kind": "SecretStore", "namespace": "shop", "name": "quiet",
                       "cluster": cluster, "server": server});
    assert!(
        check(&t, cx, STORE, quiet).is_err(),
        "nothing failing behind it"
    );
    let unscoped = json!({"kind": "ClusterSecretStore", "namespace": "shop", "name": "vault",
                          "cluster": cluster, "server": server});
    assert!(check(&t, cx, STORE, unscoped).is_err());

    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    view.update(cx, |view, cx| {
        view.apply(Err(PinnedReadError::Changed), now(), cx)
    });
    assert!(check(&t, cx, ONE, one("api", &cluster)).is_err());
    assert!(check(&t, cx, STORE, vault).is_err());
}

// covers UP-129: the controls that show a group and more rows are actions the workspace takes.
#[gpui_kit::test]
async fn the_workspace_opens_and_closes_a_group(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    screen(cx, &t).await;
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    // `vault` breaks, so what fails behind it is grouped under it.
    let mut broken = inventory();
    let KindRead::Listed(stores) = &mut broken.secret_stores else {
        panic!("stores are listed");
    };
    stores[1].ready = Readiness::NotReady {
        reason: None,
        since: None,
    };
    view.update(cx, |view, cx| view.apply(Ok(broken), now(), cx));
    let rows = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| view.model_at(now()).attention.len())
    };
    let root = view.read_with(cx, |view, _| {
        let model = view.model_at(now());
        let root = model.attention.iter().find(|row| row.group.is_some());
        root.expect("a root cause").id.clone()
    });
    let open = rows(cx);
    let toggle = |t: &TestWorkspace, cx: &mut TestAppContext| {
        t.dispatch(
            cx,
            "workspace::ToggleExternalSecretsGroup",
            json!({"row": root}),
        )
        .unwrap();
    };
    toggle(&t, cx);
    assert_eq!(rows(cx), open - 2, "the two behind vault are hidden");
    toggle(&t, cx);
    assert_eq!(rows(cx), open);

    let many = (0..150)
        .map(|n| es(&format!("es{n:03}"), "quiet", false, 600))
        .collect();
    let mut noisy = inventory();
    noisy.external_secrets = KindRead::Listed(many);
    view.update(cx, |view, cx| view.apply(Ok(noisy), now(), cx));
    assert_eq!(rows(cx), 100);
    t.dispatch(
        cx,
        "workspace::ShowMoreExternalSecrets",
        json!({"list": "attention"}),
    )
    .unwrap();
    assert_eq!(rows(cx), 150);
}

// covers UP-131: the screen draws each Refresh, named for what it refreshes, and a click takes
// the registered action.
#[gpui_kit::test]
async fn the_screen_draws_each_refresh(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (cluster, server) = screen(cx, &t).await;
    let label = |cx: &mut TestAppContext, id: &str| {
        t.find(cx, id.to_owned())
            .map(|found| found.label().unwrap_or_default().to_owned())
    };
    assert_eq!(
        label(
            cx,
            "external-secrets-attention-externalsecrets/shop/api/refresh"
        )
        .as_deref(),
        Some("Refresh ExternalSecret api in shop…")
    );
    assert_eq!(
        label(cx, "external-secrets-store-secretstores/shop/vault/refresh").as_deref(),
        Some("Refresh the 2 failing or stale ExternalSecrets behind SecretStore vault…")
    );
    assert_eq!(
        label(cx, "external-secrets-store-secretstores/shop/quiet/refresh"),
        None
    );
    // The action a click takes: its review is asked of the core, which has no connection here.
    t.dispatch(
        cx,
        ONE,
        json!({"namespace": "shop", "name": "api", "cluster": cluster, "server": server}),
    )
    .unwrap();
}

// covers UP-131: with more behind a store than one refresh covers, the next takes those left out,
// though all still fail.
#[gpui_kit::test]
async fn the_next_refresh_behind_a_store_takes_those_left_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (cluster, server) = screen(cx, &t).await;
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    let mut many = inventory();
    many.external_secrets = KindRead::Listed(
        (0..150)
            .map(|n| es(&format!("es{n:03}"), "vault", false, 600))
            .collect(),
    );
    view.update(cx, |view, cx| view.apply(Ok(many), now(), cx));
    let args = json!({"kind": "SecretStore", "namespace": "shop", "name": "vault",
                      "cluster": cluster, "server": server});
    let next = |cx: &mut TestAppContext| {
        let action = serde_json::from_value(args.clone()).unwrap();
        t.workspace.read_with(cx, |ws, cx| {
            ws.refresh_store_targets(&action, cx).unwrap().batch
        })
    };
    let first = next(cx);
    assert_eq!((first.targets.len(), first.left_out), (100, 50));
    let results: Vec<_> = first
        .targets
        .iter()
        .map(|target| (target.clone(), RefreshResult::Failed(WriteError::Conflict)))
        .collect();
    let run = |on: &str| StoreRun {
        cluster: on.into(),
        server: server.clone(),
        store: vault(),
    };
    let remember = |cx: &mut TestAppContext, on: &str| {
        t.workspace.update(cx, |ws, cx| {
            ws.remember_refresh(&run(on), &first, &results, cx)
        });
    };
    const BUTTON: &str = "external-secrets-store-secretstores/shop/vault/refresh";
    let offered = |cx: &mut TestAppContext| {
        view.read_with(cx, |view, _| {
            let stores = view.model_at(now()).stores;
            let vault = stores.into_iter().find(|row| row.name == "vault").unwrap();
            vault.refresh.unwrap().0.label()
        })
    };
    assert_eq!(offered(cx), "Refresh Next 100 of 150…");
    remember(cx, "elsewhere");
    assert_eq!(
        next(cx),
        first,
        "a run on another cluster says nothing here"
    );
    remember(cx, &cluster);
    let second = next(cx);
    assert_eq!((second.targets.len(), second.not_refreshed), (50, 100));
    assert_eq!(offered(cx), "Refresh Next 50 of 150…");
    let label = t.label(cx, BUTTON).unwrap();
    assert!(
        label.starts_with("Refresh the next 50 of 150 failing or stale"),
        "{label}"
    );
    assert!(second.targets.iter().all(|t| !first.targets.contains(t)));
}

// covers UP-131: on a protected cluster each Refresh is off and says why, once for all and on
// itself, and the action is refused with the same reason. Unlocking turns them on in place.
#[gpui_kit::test]
async fn a_protected_cluster_turns_each_refresh_off_until_it_is_unlocked(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "protect_local_clusters = true\n",
    )
    .unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (cluster, server) = screen(cx, &t).await;
    const NOTE: &str = "external-secrets-read-only";
    const BUTTONS: [&str; 2] = [
        "external-secrets-attention-externalsecrets/shop/api/refresh",
        "external-secrets-store-secretstores/shop/vault/refresh",
    ];
    let args = json!({"namespace": "shop", "name": "api", "cluster": cluster, "server": server});
    let why = protected_reason("kind-alpha");
    assert_eq!(
        t.label(cx, NOTE),
        Some(format!("Refresh is off: {why}.")),
        "said near the lists"
    );
    for id in BUTTONS {
        let button = t.find(cx, id).unwrap();
        assert_eq!(button.disabled(), Some(true), "{id}");
        assert!(button.label().unwrap().contains(&why), "{id}");
    }
    let refused = t.dispatch(cx, ONE, args).unwrap_err();
    assert!(format!("{refused:?}").contains(&why), "{refused:?}");

    t.model
        .update(cx, |m, cx| m.unlock("kind-alpha", &t.server, cx));
    cx.run_until_parked();
    assert_eq!(t.label(cx, NOTE), None);
    for id in BUTTONS {
        assert_ne!(t.find(cx, id).unwrap().disabled(), Some(true), "{id}");
    }
}

// covers UP-129: Tab reaches the screen, Down its rows and their Refresh, each scrolled into view,
// and Enter opens a row. Focus lost on the screen comes back to it.
#[gpui_kit::test]
async fn the_screen_is_walked_from_the_keyboard(cx: &mut TestAppContext) {
    use gpui_kit::px;

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    screen(cx, &t).await;
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    let mut many = inventory();
    many.external_secrets = KindRead::Listed(
        (0..60)
            .map(|n| es(&format!("es{n:03}"), "vault", false, 600))
            .collect(),
    );
    view.update(cx, |view, cx| view.apply(Ok(many), now(), cx));
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    t.focus_workspace(cx);

    const RING: &str = "external-secrets-focus-ring";
    let tab_to_screen = |cx: &mut TestAppContext| {
        (0..12).any(|_| {
            t.press(cx, "tab");
            t.find(cx, RING).is_some()
        })
    };
    assert!(tab_to_screen(cx), "Tab reaches the screen");
    let row = |n: usize| format!("external-secrets-attention-externalsecrets/shop/es{n:03}");
    // The four count tiles come first.
    for _ in 0..5 {
        t.press(cx, "down");
    }
    assert_eq!(t.find(cx, row(0)).unwrap().focused(), Some(true));
    t.press(cx, "down");
    let refresh = format!("{}/refresh", row(0));
    assert_eq!(t.find(cx, refresh).unwrap().focused(), Some(true));

    // Two stops a row: the last row is far below the window.
    for _ in 0..117 {
        t.press(cx, "down");
    }
    let last = t.find(cx, row(59)).unwrap();
    assert_eq!(last.focused(), Some(true));
    let height = cx
        .update_window(t.window, |_, window, _| window.viewport_size().height)
        .unwrap();
    let at = last.bounds();
    assert!(
        at.origin.y >= px(0.) && at.bottom() <= height,
        "scrolled into view: {at:?} in {height:?}"
    );

    // What had focus is gone, as after a refresh whose row recovered.
    view.update(cx, |view, cx| view.apply(Ok(inventory()), now(), cx));
    cx.update_window(t.window, |_, window, cx| {
        t.workspace
            .update(cx, |ws, cx| ws.recover_focus(window, cx));
    })
    .unwrap();
    cx.run_until_parked();
    assert!(t.find(cx, RING).is_some(), "focus comes back to the screen");

    // Past the four count tiles again.
    for _ in 0..5 {
        t.press(cx, "down");
    }
    t.press(cx, "enter");
    cx.run_until_parked();
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.external_secrets_view())
            .is_none(),
        "the object opens in its list"
    );
}

// covers UP-131: while writes are paused each Refresh is off and says so, though the cluster is not
// protected.
#[gpui_kit::test]
async fn paused_writes_turn_each_refresh_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (cluster, server) = screen(cx, &t).await;
    t.model.update(cx, |model, cx| {
        let alpha = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-alpha");
        alpha.unwrap().provisional = true;
        cx.notify();
    });
    cx.run_until_parked();
    let why = t
        .workspace
        .read_with(cx, |ws, cx| ws.writes_paused_why("kind-alpha", cx))
        .expect("writes are paused");
    assert_eq!(
        t.label(cx, "external-secrets-read-only"),
        Some(format!("Refresh is off: {why}."))
    );
    let button = t.find(
        cx,
        "external-secrets-attention-externalsecrets/shop/api/refresh",
    );
    assert_eq!(button.unwrap().disabled(), Some(true));
    let args = json!({"namespace": "shop", "name": "api", "cluster": cluster, "server": server});
    let refused = t.dispatch(cx, ONE, args).unwrap_err();
    assert!(format!("{refused:?}").contains(&why), "{refused:?}");
}

// covers UP-131: a confirmed refresh, over the fake API server. While it runs no other starts
// behind its store, and once it ran the next takes the target it left out.
#[gpui_kit::test]
async fn a_confirmed_refresh_is_remembered_and_runs_alone(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Options, Verb, fixtures};

    let dir = tempfile::tempdir().unwrap();
    let served = dir.path().join("fixtures");
    let committed = std::path::Path::new(fixtures::FIXTURES_DIR);
    fixtures::copy_with_external_secrets(committed, &served, "v1").unwrap();
    let api = FakeApiServer::start_blocking(Options {
        fixtures: served,
        ..Options::default()
    })
    .unwrap();
    let secrets = fixtures::external_secrets_gvr("v1", EsKind::ExternalSecret);
    let all = MAX_TARGETS + 1;
    for n in 0..all {
        let failed = json!({"conditions": [{"type": "Ready", "status": "False",
                                            "reason": "SecretSyncedError"}]});
        let name = format!("es{n:03}");
        let mut object =
            fixtures::external_secrets_object("v1", EsKind::ExternalSecret, &name, failed);
        object["spec"] = json!({"secretStoreRef": {"name": "vault"}, "refreshInterval": "1h"});
        api.set_object(&secrets, object);
    }
    api.set_object(
        &fixtures::external_secrets_gvr("v1", EsKind::SecretStore),
        fixtures::external_secrets_object(
            "v1",
            EsKind::SecretStore,
            "vault",
            json!({"conditions": [{"type": "Ready", "status": "True"}]}),
        ),
    );
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        api.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).can_open_external_secrets(cx)
    })
    .await;
    t.dispatch(cx, "workspace::OpenExternalSecrets", Value::Null)
        .unwrap();
    let button = "external-secrets-store-secretstores/demo/vault/refresh";
    t.wait_for_element(cx, button).await;
    let args = json!({"kind": "SecretStore", "namespace": "demo", "name": "vault",
                      "cluster": CONTEXT, "server": api.url()});
    let store = StoreKey {
        scope: StoreScope::Namespaced("demo".into()),
        name: "vault".into(),
    };

    // The row is below the window's edge, so the action is taken as a click there takes it.
    let lines = |t: &TestWorkspace, cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            let view = ws.external_secrets_view().unwrap();
            view.read(cx)
                .model_at(Timestamp::now())
                .view_state()
                .refreshes
        })
    };
    let (hold, reviewing) = Fault::hold();
    api.inject(hold.on(&secrets).verb(Verb::Other).times(1));
    t.dispatch(cx, STORE, args.clone()).unwrap();
    draw(cx, &t);
    assert_eq!(
        lines(&t, cx),
        ["Reviewing 100 ExternalSecrets behind SecretStore demo/vault…"]
    );
    let refused = t.dispatch(cx, STORE, args.clone()).unwrap_err();
    assert!(
        format!("{refused:?}").contains("is being reviewed"),
        "a second click starts nothing: {refused:?}"
    );
    assert_eq!(t.find(cx, button).unwrap().disabled(), Some(true));
    reviewing.release();
    t.wait_for_element(cx, "external-secrets-refresh-description")
        .await;
    // Earlier refreshes that did not end well: of one it covers, and of the one it leaves out.
    let covered = |name: String| Written {
        key: WriteKey::new(CONTEXT, &EsKind::ExternalSecret.id(), Some("demo"), &name),
        server: Some(api.url()),
    };
    for on in [
        covered("es000".into()),
        covered(format!("es{MAX_TARGETS:03}")),
    ] {
        cx.update(|cx| write_notices::keep(&on, "not kept.".to_owned(), Tone::Warning, cx));
    }
    let (hold, held) = Fault::hold();
    api.inject(hold.on(&secrets).verb(Verb::Other));
    t.click(cx, "ok");
    draw(cx, &t);
    assert_eq!(
        lines(&t, cx),
        ["Asking for a refresh behind SecretStore demo/vault: 0 of 100…"]
    );
    let refused = t.dispatch(cx, STORE, args.clone()).unwrap_err();
    assert!(
        format!("{refused:?}").contains("still running"),
        "{refused:?}"
    );
    let one = json!({"namespace": "demo", "name": "es000", "cluster": CONTEXT,
                     "server": api.url()});
    let refused = t.dispatch(cx, ONE, one.clone()).unwrap_err();
    assert!(
        format!("{refused:?}").contains("still running"),
        "one it covers is not refreshed beside it: {refused:?}"
    );
    held.release();
    t.wait_for_element(cx, "external-secrets-refresh-results")
        .await;

    let next = t.workspace.read_with(cx, |ws, cx| {
        let view = ws.external_secrets_view().unwrap();
        view.read(cx).behind_store(&store)
    });
    assert_eq!((next.targets.len(), next.refreshed), (1, MAX_TARGETS));
    assert_eq!(next.targets[0].name, format!("es{MAX_TARGETS:03}"));
    let kept = cx.update(|cx| {
        let (id, _) = write_notices::kept(cx)[0].clone();
        (write_notices::kept(cx).len(), write_notices::object(id, cx))
    });
    assert_eq!(kept.0, 1, "the notice of the one it refreshed is gone");
    assert_eq!(kept.1.unwrap().name, next.targets[0].name);
    let action = serde_json::from_value(args).unwrap();
    let one = serde_json::from_value(one).unwrap();
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.refresh_store_targets(&action, cx).is_ok(), "it ended");
        assert!(ws.refresh_one_target(&one, cx).is_ok());
    });

    // Asked for is all that is known until an ExternalSecret's own status shows a later sync.
    let said = lines(&t, cx);
    assert_eq!(said.len(), 1);
    assert!(
        said[0].ends_with("100 waiting for the operator."),
        "{said:?}"
    );
    let mut synced = api.object(&secrets, Some("demo"), "es000").unwrap();
    synced["status"] = json!({"refreshTime": "2026-11-30T12:00:00Z",
        "conditions": [{"type": "Ready", "status": "True", "reason": "SecretSynced"}]});
    api.set_object(&secrets, synced);
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.external_secrets_view())
        .unwrap();
    view.update(cx, |view, cx| view.read_again(cx));
    let seen = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        let model = seen.read(cx).model_at(Timestamp::now());
        model.outcomes[0].tally.synced == 1
    })
    .await;
    // The cluster goes away half way: nothing is known of the others.
    view.update(cx, |view, cx| view.set_connected(false, cx));
    let said = lines(&t, cx);
    assert!(
        said[0].ends_with("1 synced since, 99 not known."),
        "{said:?}"
    );
}

fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

// covers UP-131: a review that another one took the place of holds nothing up.
#[gpui_kit::test]
async fn a_replaced_review_is_not_under_way(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (cluster, server) = screen(cx, &t).await;
    let run = StoreRun {
        cluster: cluster.clone(),
        server: server.clone(),
        store: vault(),
    };
    let under_way = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, _| {
            ws.refreshes_under_way(&cluster, server.as_deref()).len()
        })
    };
    let alive = t
        .workspace
        .update(cx, |ws, _| ws.mark_refresh(&run, Phase::Reviewing(2)));
    assert_eq!(under_way(cx), 1);
    // Another review is asked for: this one says that it was not made.
    t.workspace.update(cx, |ws, cx| ws.replace_review(cx));
    assert_eq!(under_way(cx), 0);
    assert_eq!(
        t.workspace
            .read_with(cx, |ws, _| ws.action_error().map(str::to_owned))
            .as_deref(),
        Some("Nothing behind SecretStore shop/vault was refreshed: another review took its place.")
    );
    drop(alive);
    let alive = t
        .workspace
        .update(cx, |ws, _| ws.mark_refresh(&run, Phase::Reviewing(2)));
    assert_eq!(under_way(cx), 1);
    drop(alive);
    assert_eq!(under_way(cx), 0);
    t.workspace
        .read_with(cx, |ws, _| assert!(ws.busy_with(&run).is_none()));
}

// covers UP-129 (#1445): Read by opens exactly the ExternalSecrets it counts, healthy ones too, and
// a tile opens its kind: the failing ones when some fail, else all.
#[gpui_kit::test]
async fn counts_open_the_list_of_what_they_count(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let opened = |cx: &mut TestAppContext| {
        let list = t.list(cx).expect("the kind's list");
        list.read_with(cx, |list, _| {
            (
                list.kind().to_string(),
                list.only().map(|only| {
                    (
                        only.label.clone(),
                        only.objects.len(),
                        only.objects.namespaces().to_vec(),
                    )
                }),
            )
        })
    };
    screen(cx, &t).await;
    t.click(cx, "external-secrets-store-secretstores/shop/vault/read-by");
    let (kind, only) = opened(cx);
    assert_eq!(kind, "externalsecrets.external-secrets.io");
    assert_eq!(
        only,
        Some((
            "External Secrets that read from SecretStore shop/vault".to_owned(),
            3,
            vec!["shop".to_owned()]
        ))
    );

    screen(cx, &t).await;
    t.click(
        cx,
        ("external-secrets-count", EsKind::ExternalSecret as usize),
    );
    let (_, only) = opened(cx);
    assert_eq!(
        only.map(|(label, count, _)| (label, count)),
        Some(("failing External Secrets".to_owned(), 2))
    );

    screen(cx, &t).await;
    t.click(cx, ("external-secrets-count", EsKind::SecretStore as usize));
    let (kind, only) = opened(cx);
    assert_eq!(kind, "secretstores.external-secrets.io");
    assert_eq!(
        only.map(|(label, count, _)| (label, count)),
        Some(("Secret Stores".to_owned(), 2)),
        "none fails, so all it counts, whatever the namespace filter says"
    );

    screen(cx, &t).await;
    t.click(
        cx,
        (
            "external-secrets-count",
            EsKind::ClusterSecretStore as usize,
        ),
    );
    assert_eq!(
        opened(cx),
        ("clustersecretstores.external-secrets.io".to_owned(), None),
        "it counts none"
    );
}

// covers UP-129 (#1445): in a window at the minimum width, Read by stays beside its row, and the
// pointer and the keyboard both open its list.
#[gpui_kit::test]
async fn read_by_opens_its_list_in_a_narrow_window(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let row = "external-secrets-store-secretstores/shop/vault";
    let read_by = format!("{row}/read-by");
    let opened = |cx: &mut TestAppContext| {
        let list = t.list(cx).expect("the kind's list");
        let label = list.read_with(cx, |list, _| list.only().map(|only| only.label.clone()));
        assert_eq!(
            label.as_deref(),
            Some("External Secrets that read from SecretStore shop/vault")
        );
    };
    let narrow = |cx: &mut TestAppContext, height: f32| {
        gpui_kit::VisualTestContext::from_window(t.window, cx)
            .simulate_resize(gpui_kit::size(gpui_kit::px(760.), gpui_kit::px(height)));
        // The second frame knows the width.
        for _ in 0..2 {
            t.find(cx, row);
            cx.run_until_parked();
        }
    };

    screen(cx, &t).await;
    narrow(cx, 1400.);
    let (store, button) = (
        t.find(cx, row).unwrap().bounds(),
        t.find(cx, read_by.clone()).unwrap().bounds(),
    );
    assert!(button.left() >= store.right(), "{button:?} {store:?}");
    assert!(button.right() <= gpui_kit::px(760.), "{button:?}");
    t.click(cx, read_by.clone());
    opened(cx);

    screen(cx, &t).await;
    narrow(cx, 600.);
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    t.focus_workspace(cx);
    assert!(
        (0..12).any(|_| {
            t.press(cx, "tab");
            t.find(cx, "external-secrets-focus-ring").is_some()
        }),
        "Tab reaches the screen"
    );
    assert!(
        (0..40).any(|_| {
            t.press(cx, "down");
            t.find(cx, read_by.clone()).unwrap().focused() == Some(true)
        }),
        "Down reaches Read by"
    );
    t.press(cx, "enter");
    opened(cx);
}
