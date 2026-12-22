//! External Secrets health (#939) against the fake API server: the feature exists only where
//! discovery serves the operator's kinds, every kind is read at its preferred version, a kind
//! RBAC hides is unreadable rather than healthy, and no Secret value is ever requested or parsed.

use std::path::Path;
use std::time::Duration;

use flint_core::cluster;
use flint_core::external_secrets::{
    self, Detection, EsKind, Failure, KindCount, KindRead, ReadGap, check_targets_within,
    read_inventory, read_inventory_within, read_kinds_within, targets_to_check,
};
use flint_core::handle::{Command, Event, PinnedReadError, ReadPin};
use flint_core::{Settings, read};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb};

#[allow(dead_code)]
mod core_support;
mod eso_support;
use eso_support::fixtures_with_operator;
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
            .filter(|f| f.behind.is_some())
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
    // One check per target, none for anything else.
    assert_eq!(asked.len(), 4, "{asked:?}");
    for request in &asked {
        // Lists of one namespace narrowed to one name, never a Secret by name, and only
        // metadata asked for.
        assert_eq!(request.verb, Verb::List, "{request}");
        assert_eq!(request.path, "/api/v1/namespaces/shop/secrets", "{request}");
        assert!(
            request.query.contains("fieldSelector=metadata.name%3D"),
            "{request}"
        );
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
    assert!(assessment.findings.iter().all(|f| f.behind.is_none()));
    assert!(
        assessment
            .findings
            .iter()
            .flat_map(|f| &f.failures)
            .all(|f| !matches!(f, Failure::TargetMissing { .. }))
    );
    let unchecked: Vec<&str> = assessment
        .targets_unchecked
        .iter()
        .map(|u| u.secret.as_str())
        .collect();
    assert_eq!(
        unchecked,
        ["api-creds", "cache-creds", "db-creds", "worker-creds"]
    );
    assert!(
        assessment
            .targets_unchecked
            .iter()
            .all(|u| u.gap == ReadGap::Forbidden)
    );
}

type Logs = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

/// A tracing subscriber for this thread that keeps everything logged, at every level.
fn capture_logs() -> (tracing::subscriber::DefaultGuard, Logs) {
    #[derive(Clone)]
    struct Writer(Logs);
    impl std::io::Write for Writer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let logs = Logs::default();
    let writer = Writer(logs.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    (tracing::subscriber::set_default(subscriber), logs)
}

// covers UP-129
// A single-threaded runtime, so every task of the read logs to this thread's subscriber.
#[tokio::test(flavor = "current_thread")]
async fn up_129_an_answer_that_does_not_parse_is_neither_logged_nor_kept() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    // Cut short in the middle of a value, as a broken proxy might.
    let broken = format!(
        "{{\"kind\":\"SecretList\",\"items\":[{{\"metadata\":{{\"name\":\"api-creds\"}},\
         \"data\":{{\"password\":\"{SENTINEL_B64}\"}},\"stringData\":{{\"password\":\"{SENTINEL}"
    );
    server.inject(
        Fault::body(&broken)
            .on(&Gvr::core("secrets"))
            .verb(Verb::List)
            .in_namespace("shop"),
    );
    server.inject(
        Fault::body(&broken)
            .on(&gvr("clustersecretstores"))
            .verb(Verb::List)
            .cluster_wide(),
    );
    let client = connect(&server, dir.path()).await;
    let kinds = detection(&client).await.kinds().cloned().unwrap();
    let (guard, logs) = capture_logs();
    let inventory = read_inventory(&client, &kinds).await;
    drop(guard);

    let KindRead::Unreadable(ReadGap::Failed(text)) = &inventory.cluster_secret_stores else {
        panic!("ClusterSecretStores were not an unreadable failure");
    };
    assert!(
        !text.as_str().contains(SENTINEL),
        "the failure text carries the sentinel"
    );
    let assessment = inventory.assess(k8s_openapi::jiff::Timestamp::now());
    assert_eq!(assessment.targets_unchecked.len(), 4);
    for kept in [format!("{inventory:?}"), format!("{assessment:?}")] {
        assert!(!kept.contains(SENTINEL), "{kept}");
        assert!(!kept.contains(SENTINEL_B64), "{kept}");
    }
    let logged = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    // Logging was captured, so a logged answer would be too.
    assert!(logged.contains("TRACE"), "nothing captured: {logged}");
    assert!(!logged.contains(SENTINEL), "{logged}");
    assert!(!logged.contains(SENTINEL_B64), "{logged}");
}

// covers UP-129
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_a_stalled_list_leaves_only_its_kind_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    let (stall, hold) = Fault::hold();
    server.inject(
        stall
            .on(&gvr("secretstores"))
            .verb(Verb::List)
            .cluster_wide(),
    );
    let client = connect(&server, dir.path()).await;
    let kinds = detection(&client).await.kinds().cloned().unwrap();
    let inventory = read_inventory_within(&client, &kinds, Duration::from_secs(1)).await;
    hold.release();
    assert_eq!(
        inventory.secret_stores,
        KindRead::Unreadable(ReadGap::TimedOut)
    );
    assert_eq!(inventory.external_secrets.items().len(), 4);
    assert!(inventory.cluster_external_secrets.is_listed());
    let synced = inventory.external_secrets.items()[0].refresh_time.unwrap();
    let assessment = inventory.assess(synced.checked_add(SignedDuration::from_mins(10)).unwrap());
    assert_eq!(
        assessment.counts[&EsKind::SecretStore],
        KindCount::Unreadable(ReadGap::TimedOut)
    );
    // The targets were still checked.
    assert!(assessment.targets_unchecked.is_empty());
}

// covers UP-129: all the target checks of one read together stop at their own deadline, and
// what was not checked by then is unknown rather than missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_target_checks_stop_at_their_total_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    let (stall, hold) = Fault::hold();
    server.inject(stall.on(&Gvr::core("secrets")).verb(Verb::List));
    let client = connect(&server, dir.path()).await;
    let kinds = detection(&client).await.kinds().cloned().unwrap();
    let lists = read_kinds_within(&client, &kinds, WAIT).await;
    let targets = targets_to_check(&lists.external_secrets);
    assert!(!targets.is_empty());
    let started = std::time::Instant::now();
    let secrets =
        check_targets_within(&client, targets.clone(), WAIT, Duration::from_secs(1)).await;
    hold.release();
    assert!(
        started.elapsed() < WAIT,
        "the total deadline ended the checks"
    );
    for (namespace, name) in &targets {
        assert_eq!(secrets.exists(namespace, name), None, "{namespace}/{name}");
    }
    assert_eq!(secrets.unknown().count(), targets.len());
}

/// The core's pin for `CONTEXT`, from the cluster list a reload sends.
async fn pin_of(core: &core_support::Core) -> ReadPin {
    let events = core.handle.events();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                && let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == CONTEXT)
            {
                break cluster.read_pin();
            }
        }
    })
    .await
    .expect("the cluster list")
}

// covers UP-129 (ADR-0023): the screen's reads are pinned to the definition it opened on. Once the
// context points at another server, they are refused before any request, so nothing of the new
// server's is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_a_repointed_context_refuses_the_pinned_reads() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_with_operator(dir.path()).await;
    let core = core_support::Core::start_with(&server, None, Settings::default()).await;
    let pin = pin_of(&core).await;
    let discovery = core.handle.discovery(CONTEXT).await.expect("discovery");
    let kinds = external_secrets::detect(&discovery)
        .kinds()
        .cloned()
        .unwrap();
    // The core reads the operator's kinds and their targets on each server it connects to, for its
    // problems. Once its watches run, every new list of them is a pinned read's, and it never asks
    // for a Secret no ExternalSecret names.
    watching_the_operator(&server).await;
    const ONLY_PINNED: &str = "asked-for-by-the-pinned-read-only";
    let pinned = |server: &FakeApiServer| {
        server
            .requests()
            .iter()
            .filter(|r| {
                (r.verb == Verb::List && r.path.contains(GROUP)) || r.query.contains(ONLY_PINNED)
            })
            .count()
    };

    let before = pinned(&server);
    let lists = core
        .handle
        .external_secrets(CONTEXT, &pin, kinds.clone())
        .await
        .unwrap();
    assert_eq!(lists.external_secrets.items().len(), 4);
    assert_eq!(pinned(&server), before + EsKind::ALL.len());
    let mut targets = targets_to_check(&lists.external_secrets);
    targets.insert(("shop".to_owned(), ONLY_PINNED.to_owned()));
    let secrets = core
        .handle
        .external_secret_targets(CONTEXT, &pin, targets.clone())
        .await
        .unwrap();
    assert_eq!(secrets.unknown().count(), 0);
    assert_eq!(pinned(&server), before + EsKind::ALL.len() + 1);

    let other = start_with_operator(&dir.path().join("other")).await;
    other
        .write_kubeconfig(&core.dir.path().join("kubeconfig"), None)
        .unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    // The new server is connected and read by now, so a read that ignored its pin would reach it.
    watching_the_operator(&other).await;
    let asked = (pinned(&server), pinned(&other));
    assert_eq!(
        core.handle
            .external_secrets(CONTEXT, &pin, kinds)
            .await
            .unwrap_err(),
        PinnedReadError::Changed
    );
    assert_eq!(
        core.handle
            .external_secret_targets(CONTEXT, &pin, targets)
            .await
            .unwrap_err(),
        PinnedReadError::Changed
    );
    assert_eq!((pinned(&server), pinned(&other)), asked, "nothing was sent");
}

/// The core's pin for `context`, from the cluster list a reload sends.
async fn pin_for(core: &core_support::Core, context: &str) -> ReadPin {
    let events = core.handle.events();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                && let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == context)
            {
                break cluster.read_pin();
            }
        }
    })
    .await
    .expect("the cluster list")
}

// covers UP-129 (ADR-0023, #943): each member of a set is read through its own pin, on the server
// it was admitted on. One member repointed to another server is refused before any request is
// sent, and the other member is still read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_129_set_members_are_read_on_their_own_servers_and_a_repointed_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let a = start_with_operator(&dir.path().join("a")).await;
    let b = start_with_operator(&dir.path().join("b")).await;
    let moved_to = start_with_operator(&dir.path().join("moved")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let path = config_dir.path().join("kubeconfig");
    flint_e2e::fake_api::write_kubeconfigs(&path, &[(&a, "a", None), (&b, "b", None)]).unwrap();
    let core = core_support::Core::start_on_context(
        config_dir,
        vec![path.clone()],
        Settings::default(),
        "a",
    )
    .await;
    let client = connect(&a, dir.path()).await;
    let kinds = detection(&client).await.kinds().cloned().unwrap();
    core.handle
        .send(Command::SetRunningSet(vec!["a".into(), "b".into()]));
    tokio::time::timeout(WAIT, async {
        loop {
            let reports = core.handle.running_set().await;
            if ["a", "b"].iter().all(|name| {
                reports.iter().any(|r| {
                    r.cluster == *name && r.status == flint_core::handle::MemberStatus::Live
                })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both members connect");
    let (pin_a, pin_b) = (pin_for(&core, "a").await, pin_for(&core, "b").await);
    assert_ne!(pin_a.server, pin_b.server, "each member has its own server");

    // The core watches the operator's kinds on each member for its problems. Once those watches
    // run, every new list of them on a server is a pinned read's.
    watching_the_operator(&a).await;
    watching_the_operator(&b).await;
    let lists = |server: &FakeApiServer| {
        server
            .requests()
            .iter()
            .filter(|r| r.verb == Verb::List && r.path.contains(GROUP))
            .count()
    };
    let operator = |server: &FakeApiServer| {
        server
            .requests()
            .iter()
            .filter(|r| r.path.contains(GROUP))
            .count()
    };
    let (listed_a, listed_b) = (lists(&a), lists(&b));
    let read_a = core
        .handle
        .external_secrets("a", &pin_a, kinds.clone())
        .await
        .unwrap();
    assert_eq!(read_a.external_secrets.items().len(), 4);
    assert!(lists(&a) > listed_a);
    assert_eq!(lists(&b), listed_b, "a's read asked nothing of b");
    let read_b = core
        .handle
        .external_secrets("b", &pin_b, kinds.clone())
        .await
        .unwrap();
    assert_eq!(read_b.external_secrets.items().len(), 4);
    assert!(lists(&b) > listed_b);

    // b is repointed at another server: its pinned reads are refused, a's are not.
    flint_e2e::fake_api::write_kubeconfigs(&path, &[(&a, "a", None), (&moved_to, "b", None)])
        .unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let (listed_a, asked_b) = (lists(&a), operator(&b));
    assert_eq!(
        core.handle
            .external_secrets("b", &pin_b, kinds.clone())
            .await
            .unwrap_err(),
        PinnedReadError::Changed
    );
    assert_eq!(
        operator(&moved_to),
        0,
        "nothing was asked of the new server"
    );
    assert_eq!(operator(&b), asked_b);
    assert!(
        core.handle
            .external_secrets("a", &pin_a, kinds)
            .await
            .is_ok(),
        "the other member is still read"
    );
    assert!(lists(&a) > listed_a);
}

/// Waits until `server` has been asked to watch each of the operator's four kinds.
async fn watching_the_operator(server: &FakeApiServer) {
    tokio::time::timeout(WAIT, async {
        loop {
            let watched: std::collections::BTreeSet<String> = server
                .requests()
                .into_iter()
                .filter(|r| r.verb == Verb::Watch && r.path.contains(GROUP))
                .map(|r| r.path)
                .collect();
            if watched.len() == EsKind::ALL.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the core watches the operator's kinds");
}
