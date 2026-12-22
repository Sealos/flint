//! Refreshing External Secrets from their screen (UP-131): what each row offers, what the
//! confirmation and the results say, and which refreshes the workspace takes.

use flint_core::SectionKind;
use flint_core::external_secrets::refresh::{MAX_TARGETS, RefreshResult, RefreshTarget};
use flint_core::external_secrets::{
    ExternalSecret, GROUP, Inventory, KindRead, Readiness, SecretPresence, SecretStore, StoreKey,
    StoreScope,
};
use flint_core::handle::PinnedReadError;
use flint_core::write::WriteError;
use gpui_kit::TestAppContext;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{Entry, Place, nothing_to_refresh_text, result_text, results_text, review_text};
use crate::ui::external_secrets::{Input, Loaded, OpenScope, Opened, ScreenModel};
use crate::ui::support_tests::{TestWorkspace, entry, open_workspace, section, standard_sections};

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
        .map(|row| (row.name.as_str(), row.refresh.as_ref().map(|(n, _)| *n)))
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
    let (text, pinned) = review_text(&place(&store), &entries, 0);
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

    let (more, _) = review_text(&place(&store), &entries[..1], 7);
    assert_eq!(more.title, "Refresh 1 ExternalSecret behind vault on prod?");
    assert!(
        more.text.contains(&format!(
            "7 more behind this store are not included: one refresh covers at most {MAX_TARGETS}"
        )),
        "{}",
        more.text
    );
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
    );
    assert_eq!(text.title, "Nothing behind aws on prod can be refreshed");
    assert_eq!(text.cancel, "", "a notice, not a confirmation");
    assert!(
        text.text
            .starts_with("shop/api: cannot patch externalsecrets.")
    );
    assert!(text.text.ends_with("Store: ClusterSecretStore aws"));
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
    stores[1].ready = Readiness::NotReady { reason: None };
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
