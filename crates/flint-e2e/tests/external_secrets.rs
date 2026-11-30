//! External Secrets health (#939) against the fake API server: the feature exists only where
//! discovery serves the operator's kinds, every kind is read at its preferred version, a kind
//! RBAC hides is unreadable rather than healthy, and no Secret value is ever requested or parsed.

use std::path::Path;
use std::time::Duration;

use flint_core::cluster;
use flint_core::external_secrets::{
    self, Detection, EsKind, Failure, KindCount, KindRead, ReadGap, read_inventory,
};
use flint_core::read;
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb, fixtures};
use k8s_openapi::jiff::SignedDuration;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);
const GROUP: &str = "external-secrets.io";
/// What the test Secrets hold, in values and in an annotation. Must never be parsed.
const SENTINEL: &str = "do-not-read-7f3a";
const SENTINEL_B64: &str = "ZG8tbm90LXJlYWQtN2YzYQ==";

fn gvr(plural: &str) -> Gvr {
    Gvr::new(GROUP, "v1", plural)
}

/// The committed fixtures plus the operator's four kinds, served at `v1` (preferred) and
/// `v1beta1`, as a cluster with the operator's CRDs installed.
fn fixtures_with_operator(dir: &Path) {
    copy_dir(Path::new(fixtures::FIXTURES_DIR), dir);
    let resource = |plural: &str, kind: &str, scope: &str, version: &str| {
        json!({
            "resource": plural,
            "responseKind": {"group": GROUP, "kind": kind, "version": version},
            "scope": scope,
            "singularResource": kind.to_lowercase(),
            "verbs": ["delete", "deletecollection", "get", "list", "patch", "create",
                "update", "watch"],
        })
    };
    let version = |version: &str| {
        json!({
            "freshness": "Current",
            "version": version,
            "resources": [
                resource("externalsecrets", "ExternalSecret", "Namespaced", version),
                resource("clusterexternalsecrets", "ClusterExternalSecret", "Cluster", version),
                resource("secretstores", "SecretStore", "Namespaced", version),
                resource("clustersecretstores", "ClusterSecretStore", "Cluster", version),
            ],
        })
    };
    let path = dir.join("discovery/apis.json");
    let mut groups = fixtures::read_json(&path).unwrap();
    groups["items"].as_array_mut().unwrap().push(json!({
        "metadata": {"name": GROUP},
        "versions": [version("v1"), version("v1beta1")],
    }));
    fixtures::write_json(&path, &groups).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

async fn start_with_operator(dir: &Path) -> FakeApiServer {
    let fixtures = dir.join("fixtures");
    fixtures_with_operator(&fixtures);
    let server = FakeApiServer::start_with(Options {
        fixtures,
        ..Options::default()
    })
    .await
    .unwrap();
    seed(&server);
    server
}

fn ready(status: bool, reason: &str) -> Value {
    json!([{"type": "Ready", "status": if status { "True" } else { "False" },
        "reason": reason, "message": format!("provider said {SENTINEL}")}])
}

/// `shop/vault` is broken and two `ExternalSecret`s fail behind it; `shop/cache` is synced but
/// its target Secret is gone; `shop/db` is healthy; the `shared` ClusterExternalSecret fails in
/// one namespace.
fn seed(server: &FakeApiServer) {
    let refreshed = "2026-11-30T11:00:00Z";
    let es = |name: &str, store: &str, ok: bool| {
        json!({
            "apiVersion": "external-secrets.io/v1",
            "kind": "ExternalSecret",
            "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
            "spec": {"secretStoreRef": {"name": store}, "refreshInterval": "1h",
                "target": {"name": format!("{name}-creds")}},
            "status": {"refreshTime": refreshed,
                "conditions": ready(ok, if ok { "SecretSynced" } else { "SecretSyncedError" })},
        })
    };
    let es_gvr = gvr("externalsecrets");
    server.set_object(&es_gvr, es("api", "vault", false));
    server.set_object(&es_gvr, es("worker", "vault", false));
    server.set_object(&es_gvr, es("db", "good", true));
    server.set_object(&es_gvr, es("cache", "good", true));
    let store = |name: &str, ok: bool| {
        json!({
            "apiVersion": "external-secrets.io/v1",
            "kind": "SecretStore",
            "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
            "status": {"conditions": ready(ok, if ok { "Valid" } else { "InvalidProviderConfig" })},
        })
    };
    server.set_object(&gvr("secretstores"), store("vault", false));
    server.set_object(&gvr("secretstores"), store("good", true));
    server.set_object(
        &gvr("clusterexternalsecrets"),
        json!({
            "apiVersion": "external-secrets.io/v1",
            "kind": "ClusterExternalSecret",
            "metadata": {"name": "shared", "uid": "uid-shared"},
            "status": {"failedNamespaces": [{"namespace": "team-b", "reason": "x"}],
                "provisionedNamespaces": ["team-a"]},
        }),
    );
    // The targets that exist, holding values that must never be read.
    for name in ["api-creds", "worker-creds", "db-creds"] {
        server.set_object(
            &Gvr::core("secrets"),
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"name": name, "namespace": "shop",
                    "annotations": {"note": SENTINEL}},
                "type": "Opaque",
                "data": {"password": SENTINEL_B64},
                "stringData": {"password": SENTINEL},
            }),
        );
    }
}

async fn connect(server: &FakeApiServer, dir: &Path) -> kube::Client {
    let path = dir.join("kubeconfig");
    server.write_kubeconfig(&path, None).unwrap();
    let loaded = flint_core::kubeconfig::load(&[path]);
    cluster::connect_and_check(&loaded.merged, CONTEXT, WAIT)
        .await
        .unwrap()
        .0
}

async fn detection(client: &kube::Client) -> Detection {
    let found = read::discover_kinds(client).await.unwrap();
    external_secrets::detect_kinds(&found.kinds, &found.incomplete_groups())
}

// covers UP-129
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_a_cluster_without_the_operator_has_no_feature_and_is_not_asked() {
    let server = FakeApiServer::start().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let client = connect(&server, dir.path()).await;
    assert!(matches!(detection(&client).await, Detection::NotServed));
    assert!(
        server
            .requests()
            .iter()
            .all(|r| !r.path.contains(GROUP) && r.path != "/api/v1/secrets"),
        "{:?}",
        server.requests()
    );
}

// covers UP-129, UP-130
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_130_reads_and_judges_the_operator_s_resources() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    let client = connect(&server, dir.path()).await;
    let Detection::Served(kinds) = detection(&client).await else {
        panic!("the operator's kinds were not detected");
    };
    for kind in EsKind::ALL {
        assert_eq!(
            kinds.get(kind).unwrap().api_version(),
            "external-secrets.io/v1",
            "{kind:?} at its preferred version"
        );
    }

    let inventory = read_inventory(&client, &kinds).await;
    assert_eq!(inventory.external_secrets.items().len(), 4);
    let synced = inventory.external_secrets.items()[0].refresh_time.unwrap();
    // Ten minutes after the last sync: nothing is stale yet.
    let assessment = inventory.assess(synced.checked_add(SignedDuration::from_mins(10)).unwrap());

    let problems: Vec<(EsKind, &str, usize)> = assessment
        .problems
        .iter()
        .map(|p| (p.subject.kind, p.subject.name.as_str(), p.affected))
        .collect();
    assert_eq!(
        problems,
        [
            (EsKind::ExternalSecret, "cache", 0),
            (EsKind::ClusterExternalSecret, "shared", 0),
            (EsKind::SecretStore, "vault", 2),
        ]
    );
    let cache = &assessment.problems[0];
    assert_eq!(
        cache.failures,
        [Failure::TargetMissing {
            secret: "cache-creds".into()
        }]
    );
    // The screen still lists each resource behind the broken store.
    assert_eq!(
        assessment
            .findings
            .iter()
            .filter(|f| f.behind_store.is_some())
            .count(),
        2
    );
    assert_eq!(
        assessment.counts[&EsKind::ExternalSecret],
        KindCount::Counted {
            total: 4,
            failing: 3
        }
    );

    // Three hours on, every periodic resource is stale as well.
    let later = inventory.assess(synced.checked_add(SignedDuration::from_hours(3)).unwrap());
    let db = later
        .findings
        .iter()
        .find(|f| f.subject.name == "db")
        .unwrap();
    assert!(matches!(db.failures[..], [Failure::Stale(_)]));
}

// covers UP-129
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_no_secret_value_is_requested_or_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    let client = connect(&server, dir.path()).await;
    let kinds = detection(&client).await.kinds().cloned().unwrap();
    let inventory = read_inventory(&client, &kinds).await;

    let secrets = Gvr::core("secrets");
    let asked: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.is_about(&secrets))
        .collect();
    assert!(!asked.is_empty(), "the targets were never checked");
    for request in &asked {
        // Lists of one namespace, never a Secret by name, and only metadata asked for.
        assert_eq!(request.verb, Verb::List, "{request}");
        assert_eq!(request.path, "/api/v1/namespaces/shop/secrets", "{request}");
        assert!(
            request.accept.contains("as=PartialObjectMetadataList"),
            "{request}: {}",
            request.accept
        );
    }
    // The fake server answers with whole Secrets; none of what they hold was kept.
    let kept = format!("{inventory:?}");
    assert!(!kept.contains(SENTINEL), "{kept}");
    assert!(!kept.contains(SENTINEL_B64), "{kept}");
    let assessment = inventory.assess(k8s_openapi::jiff::Timestamp::now());
    let judged = format!("{assessment:?}");
    assert!(!judged.contains(SENTINEL), "{judged}");
}

// covers UP-129
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_a_kind_rbac_hides_is_unreadable_not_healthy() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    server.inject(
        Fault::forbidden()
            .on(&gvr("secretstores"))
            .verb(Verb::List)
            .cluster_wide(),
    );
    server.inject(
        Fault::forbidden()
            .on(&Gvr::core("secrets"))
            .verb(Verb::List)
            .in_namespace("shop"),
    );
    let client = connect(&server, dir.path()).await;
    let kinds = detection(&client).await.kinds().cloned().unwrap();
    let inventory = read_inventory(&client, &kinds).await;
    assert_eq!(
        inventory.secret_stores,
        KindRead::Unreadable(ReadGap::Forbidden)
    );
    let synced = inventory.external_secrets.items()[0].refresh_time.unwrap();
    let assessment = inventory.assess(synced.checked_add(SignedDuration::from_mins(10)).unwrap());
    assert_eq!(
        assessment.counts[&EsKind::SecretStore],
        KindCount::Unreadable(ReadGap::Forbidden)
    );
    // Without the stores, nothing is grouped; without the Secrets, nothing is missing.
    assert!(assessment.findings.iter().all(|f| f.behind_store.is_none()));
    assert!(
        assessment
            .findings
            .iter()
            .flat_map(|f| &f.failures)
            .all(|f| !matches!(f, Failure::TargetMissing { .. }))
    );
    assert_eq!(
        assessment.targets_unchecked,
        [("shop".to_owned(), ReadGap::Forbidden)]
    );
}
