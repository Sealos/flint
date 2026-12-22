//! Helm releases read from Helm's own records on a real core and a fake API server, with no
//! `helm` program: every read goes through the cluster's read client and is held to the
//! connection admitted, lists ask for metadata only, records are fetched by name and only for a
//! release's own panes, a list out of time shows what it found, a cluster that
//! can't list Secrets across the cluster gets a limited view, and what is shown is masked.

use std::time::Duration;

use flint_core::helm::{Driver, HelmError, HelmOutput, HelmPin, HelmQuery, MASK, ReleaseRef};
use flint_core::{Command, Settings};
use flint_e2e::fake_api::{
    CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb, helm_release_config_map, helm_release_secret,
};
use serde_json::{Value, json};

#[allow(dead_code)]
mod core_support;

use core_support::Core;

const PASSWORD: &str = "q9-hunter-value";

fn secrets() -> Gvr {
    Gvr::core("secrets")
}

fn config_maps() -> Gvr {
    Gvr::core("configmaps")
}

/// A record of `release` at `version`, whose values hold [`PASSWORD`] and whose manifest copies
/// it into a ConfigMap.
fn record(release: &str, namespace: &str, version: u64, status: &str, description: &str) -> Value {
    json!({
        "name": release,
        "namespace": namespace,
        "version": version,
        "info": {
            "status": status,
            "description": description,
            "first_deployed": "2026-11-20T10:00:00Z",
            "last_deployed": format!("2026-11-2{version}T10:00:00Z"),
            "notes": format!("The admin password is {PASSWORD}"),
        },
        "chart": {
            "metadata": {"name": release, "version": format!("1.{version}.0"), "appVersion": "2"},
            "templates": [{"name": "templates/cm.yaml", "data": "a2luZDogQ29uZmlnTWFw"}],
        },
        "config": {"auth": {"password": PASSWORD}, "replicas": version},
        "manifest": format!(
            "---\n# Source: {release}/templates/cm.yaml\napiVersion: v1\nkind: ConfigMap\n\
             metadata:\n  name: {release}\ndata:\n  login: {PASSWORD}\n  replicas: \"{version}\"\n"
        ),
    })
}

/// `web` in `apps` at revision 2 over a replaced revision 1, `db` in `data` failed, `old` in
/// `apps` uninstalled with its history kept, and a Secret that is not Helm's.
fn seed(server: &FakeApiServer) {
    let releases = [
        ("apps", "web", 1, "superseded", "Install complete"),
        ("apps", "web", 2, "deployed", "Upgrade complete"),
        (
            "data",
            "db",
            1,
            "failed",
            "timed out waiting for the condition",
        ),
        ("apps", "old", 1, "uninstalled", "Uninstallation complete"),
    ];
    for (namespace, release, version, status, description) in releases {
        server.set_object(
            &secrets(),
            helm_release_secret(
                namespace,
                release,
                version,
                status,
                &record(release, namespace, version, status, description),
            ),
        );
    }
    server.set_object(
        &secrets(),
        json!({
            "apiVersion": "v1", "kind": "Secret", "type": "Opaque",
            "metadata": {"name": "db-password", "namespace": "data", "uid": "db-password",
                         "resourceVersion": "1", "labels": {"owner": "me", "name": "db"}},
            "data": {"password": "cTktb3RoZXI="},
        }),
    );
}

async fn started(server: &FakeApiServer) -> Core {
    Core::start_with(server, Some("demo"), Settings::default()).await
}

async fn read(core: &Core, query: HelmQuery) -> Result<HelmOutput, HelmError> {
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();
    core.handle.helm_read(CONTEXT, &pin, query).await
}

fn web() -> ReleaseRef {
    ReleaseRef::new("web", "apps").unwrap()
}

/// The requests the server saw about Secrets since `from`.
fn secret_requests(server: &FakeApiServer, from: usize) -> Vec<flint_e2e::fake_api::RequestRecord> {
    server.requests()[from..]
        .iter()
        .filter(|r| r.is_about(&secrets()) && !r.is_problem_feed_helm_read())
        .cloned()
        .collect()
}

// covers UP-71, UP-72: the list comes from Helm's records with no `helm` installed: each
// release's newest revision, one uninstalled left out, all from the records' metadata, so one
// whose data can't be read (the fixtures' recorded `podinfo`) is listed like any other and no
// Secret is read.
#[tokio::test]
async fn releases_are_listed_from_their_records() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    let core = started(&server).await;
    let from = server.requests().len();

    let HelmOutput::Releases {
        releases,
        truncated,
        timed_out,
        limited,
        ..
    } = read(&core, HelmQuery::List).await.unwrap()
    else {
        panic!("a list");
    };
    assert!(!truncated && !timed_out);
    assert_eq!(limited, []);
    let rows: Vec<_> = releases
        .iter()
        .map(|r| {
            (
                r.name.as_str(),
                r.namespace.as_str(),
                r.revision,
                r.status.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("db", "data", 1, "failed"),
            ("podinfo", "demo", 2, "deployed"),
            ("web", "apps", 2, "deployed"),
        ]
    );

    // Messages give counts only: a request's path names Secrets.
    let requests = secret_requests(&server, from);
    let lists_of_data = requests
        .iter()
        .filter(|r| r.verb == Verb::List && !r.accept.contains("PartialObjectMetadataList"))
        .count();
    assert_eq!(lists_of_data, 0, "Secret lists that asked for data");
    let gets = requests.iter().filter(|r| r.verb == Verb::Get).count();
    assert_eq!(gets, 0, "Secrets read for the list");
    let other_verbs = requests.iter().filter(|r| r.verb != Verb::List).count();
    assert_eq!(other_verbs, 0, "Secret requests that are not lists");
}

// Details, values and the manifest come from the newest record, masked against its own values;
// history lists every revision, newest first, with no failure reason it can't scrub.
#[tokio::test]
async fn one_release_reads_masked_from_its_newest_record() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    let core = started(&server).await;

    let HelmOutput::Details(details) = read(&core, HelmQuery::Details(web())).await.unwrap() else {
        panic!("details");
    };
    assert_eq!((details.revision, details.status.as_str()), (2, "deployed"));
    assert_eq!(
        (details.chart.as_str(), details.chart_version.as_str()),
        ("web", "1.2.0")
    );
    assert_eq!(details.description, "Deployed.");
    assert!(!format!("{details:?}").contains(PASSWORD));

    let HelmOutput::Text { text: values, .. } =
        read(&core, HelmQuery::Values(web())).await.unwrap()
    else {
        panic!("values");
    };
    assert!(!values.contains(PASSWORD), "{values}");
    assert!(values.contains(MASK), "{values}");
    assert!(values.contains("replicas: 2"), "{values}");

    let HelmOutput::Text { text: manifest, .. } =
        read(&core, HelmQuery::Manifest(web())).await.unwrap()
    else {
        panic!("manifest");
    };
    assert!(!manifest.contains(PASSWORD), "{manifest}");
    assert!(
        manifest.contains("# Source: web/templates/cm.yaml"),
        "{manifest}"
    );

    let HelmOutput::History {
        revisions: history,
        truncated,
    } = read(&core, HelmQuery::History(web())).await.unwrap()
    else {
        panic!("history");
    };
    assert!(!truncated);
    let revisions: Vec<_> = history
        .iter()
        .map(|r| (r.revision, r.status.as_str(), r.chart.as_str()))
        .collect();
    assert_eq!(
        revisions,
        [(2, "deployed", "web-1.2.0"), (1, "superseded", "web-1.1.0")]
    );

    let failed = ReleaseRef::new("db", "data").unwrap();
    let HelmOutput::Details(details) = read(&core, HelmQuery::Details(failed)).await.unwrap()
    else {
        panic!("details");
    };
    assert_eq!(
        details.description,
        "Failed: timed out waiting for the condition"
    );

    let missing = ReleaseRef::new("nope", "apps").unwrap();
    assert_eq!(
        read(&core, HelmQuery::Details(missing)).await,
        Err(HelmError::NotFound)
    );
}

// Helm's ConfigMap driver is read too.
#[tokio::test]
async fn a_release_kept_in_config_maps_is_read() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(
        &Gvr::core("configmaps"),
        helm_release_config_map(
            "tools",
            "cm-app",
            3,
            "pending-upgrade",
            &record("cm-app", "tools", 3, "pending-upgrade", ""),
        ),
    );
    let core = started(&server).await;
    let HelmOutput::Releases { releases, .. } = read(&core, HelmQuery::List).await.unwrap() else {
        panic!("a list");
    };
    let row = releases
        .iter()
        .find(|r| r.name == "cm-app")
        .expect("the ConfigMap release");
    assert_eq!((row.revision, row.status.as_str()), (3, "pending-upgrade"));
    let release = ReleaseRef::new("cm-app", "tools").unwrap();
    let HelmOutput::Text { text: values, .. } =
        read(&core, HelmQuery::Values(release)).await.unwrap()
    else {
        panic!("values");
    };
    assert!(!values.contains(PASSWORD), "{values}");
}

// Secrets that can't be listed across the cluster are read namespace by namespace, and the list
// says it is limited, never that there are no releases.
#[tokio::test]
async fn secrets_refused_across_the_cluster_give_a_limited_view() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    for namespace in ["apps", "data"] {
        server.set_object(
            &Gvr::core("namespaces"),
            json!({"apiVersion": "v1", "kind": "Namespace",
                   "metadata": {"name": namespace, "uid": namespace, "resourceVersion": "1"}}),
        );
    }
    server.inject(Fault::forbidden().on(&secrets()).cluster_wide());
    for namespace in [
        "data",
        "default",
        "kube-node-lease",
        "kube-public",
        "kube-system",
    ] {
        server.inject(Fault::forbidden().on(&secrets()).in_namespace(namespace));
    }
    let core = started(&server).await;
    let HelmOutput::Releases {
        releases, limited, ..
    } = read(&core, HelmQuery::List).await.unwrap()
    else {
        panic!("a list");
    };
    assert_eq!(limited.len(), 1, "ConfigMaps are listed across the cluster");
    let limited = &limited[0];
    assert_eq!(limited.driver, Driver::Secrets);
    assert!(limited.read.contains(&"apps".to_owned()), "{limited:?}");
    assert!(!limited.read.contains(&"data".to_owned()), "{limited:?}");
    assert!(limited.unread >= 5, "{limited:?}");
    let names: Vec<_> = releases.iter().map(|r| r.name.as_str()).collect();
    assert!(names.contains(&"web"), "{names:?}");
    assert!(!names.contains(&"db"), "{names:?}");
    assert!(
        limited.note().starts_with("Limited view"),
        "{}",
        limited.note()
    );
}

// Credentials that may list neither Secrets across the cluster nor namespaces read the
// context's own namespace.
#[tokio::test]
async fn without_namespaces_the_contexts_own_is_read() {
    let server = FakeApiServer::start().await.unwrap();
    server.inject(Fault::forbidden().on(&secrets()).cluster_wide());
    server.inject(Fault::forbidden().on(&Gvr::core("namespaces")));
    let core = started(&server).await;
    let HelmOutput::Releases {
        releases, limited, ..
    } = read(&core, HelmQuery::List).await.unwrap()
    else {
        panic!("a list");
    };
    assert_eq!(
        limited.into_iter().map(|l| l.read).collect::<Vec<_>>(),
        [vec!["demo".to_owned()]],
        "the kubeconfig's namespace"
    );
    assert!(releases.iter().any(|r| r.name == "podinfo"), "{releases:?}");
}

// Each driver falls back to reading namespace by namespace apart from the other: ConfigMaps
// that may be read where Secrets may not still show their releases, and ConfigMaps that may be
// read nowhere are said as such while Secrets show.
#[tokio::test]
async fn each_driver_is_read_as_far_as_it_may_be() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.set_object(
        &Gvr::core("configmaps"),
        helm_release_config_map(
            "tools",
            "cm-app",
            3,
            "deployed",
            &record("cm-app", "tools", 3, "deployed", ""),
        ),
    );
    server.set_object(
        &Gvr::core("namespaces"),
        json!({"apiVersion": "v1", "kind": "Namespace",
               "metadata": {"name": "tools", "uid": "tools", "resourceVersion": "1"}}),
    );
    // Secrets nowhere, ConfigMaps only namespace by namespace.
    server.inject(Fault::forbidden().on(&secrets()));
    server.inject(Fault::forbidden().on(&config_maps()).cluster_wide());
    let core = started(&server).await;
    let HelmOutput::Releases {
        releases, limited, ..
    } = read(&core, HelmQuery::List).await.unwrap()
    else {
        panic!("a list");
    };
    let names: Vec<_> = releases.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["cm-app"]);
    let drivers: Vec<_> = limited
        .iter()
        .map(|l| (l.driver, l.read.is_empty()))
        .collect();
    assert_eq!(
        drivers,
        [(Driver::Secrets, true), (Driver::ConfigMaps, false)]
    );
    assert!(limited[1].read.contains(&"tools".to_owned()), "{limited:?}");

    // ConfigMaps readable nowhere: Secrets' releases show, and the list says what it missed.
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.inject(Fault::forbidden().on(&config_maps()));
    let core = started(&server).await;
    let HelmOutput::Releases {
        releases, limited, ..
    } = read(&core, HelmQuery::List).await.unwrap()
    else {
        panic!("a list");
    };
    assert!(releases.iter().any(|r| r.name == "web"), "{releases:?}");
    assert_eq!(limited.len(), 1, "{limited:?}");
    assert_eq!(limited[0].driver, Driver::ConfigMaps);
    assert!(limited[0].read.is_empty());
    assert!(
        limited[0].note().contains("may not read ConfigMaps"),
        "{}",
        limited[0].note()
    );
}

// A release not in Secrets is "not found" only when ConfigMaps were read and hold none: a
// refused or failed ConfigMap list is said as it is.
#[tokio::test]
async fn a_failed_config_map_lookup_is_not_a_missing_release() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.inject(
        Fault::forbidden()
            .on(&config_maps())
            .in_namespace("apps")
            .verb(Verb::List)
            .times(1),
    );
    let core = started(&server).await;
    let missing = || ReleaseRef::new("nope", "apps").unwrap();
    assert_eq!(
        read(&core, HelmQuery::Details(missing())).await,
        Err(HelmError::ConfigMapsForbidden)
    );
    server.inject(
        Fault::status(500)
            .on(&config_maps())
            .in_namespace("apps")
            .verb(Verb::List)
            .times(1),
    );
    assert_eq!(
        read(&core, HelmQuery::History(missing())).await,
        Err(HelmError::Failed(500))
    );
    assert_eq!(
        read(&core, HelmQuery::Details(missing())).await,
        Err(HelmError::NotFound)
    );
    // A release kept in Secrets never asks ConfigMaps.
    server.inject(Fault::status(500).on(&config_maps()));
    assert!(read(&core, HelmQuery::Details(web())).await.is_ok());
}

// A release found in both drivers is read from its Secrets in the list and in its panes, even
// where a ConfigMap holds a higher revision.
#[tokio::test]
async fn a_release_in_both_drivers_is_read_from_its_secrets() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.set_object(
        &Gvr::core("configmaps"),
        helm_release_config_map(
            "apps",
            "web",
            7,
            "failed",
            &record("web", "apps", 7, "failed", "stale"),
        ),
    );
    let core = started(&server).await;
    let HelmOutput::Releases { releases, .. } = read(&core, HelmQuery::List).await.unwrap() else {
        panic!("a list");
    };
    let row = releases.iter().find(|r| r.name == "web").expect("web");
    assert_eq!((row.revision, row.status.as_str()), (2, "deployed"));
    let HelmOutput::Details(details) = read(&core, HelmQuery::Details(web())).await.unwrap() else {
        panic!("details");
    };
    assert_eq!((details.revision, details.status.as_str()), (2, "deployed"));
}

// An error answer is said by its status alone and never read: one whose body never ends does
// not hold the read. A 500, which the read client does not retry, so the one answer is seen.
#[tokio::test]
async fn an_endless_error_answer_is_not_read() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.inject(
        Fault::endless_error_status(500)
            .on(&secrets())
            .verb(Verb::Get),
    );
    let core = started(&server).await;
    let refused = tokio::time::timeout(
        Duration::from_secs(10),
        read(&core, HelmQuery::Values(web())),
    )
    .await
    .expect("the error ends the read");
    assert_eq!(refused, Err(HelmError::Failed(500)));
}

// A server that answers a metadata-only list with whole objects, Secrets' data included, is
// refused: nothing it sent is used, and no record is fetched.
#[tokio::test]
async fn whole_objects_for_a_metadata_list_are_refused() {
    let server = FakeApiServer::start_with(Options {
        whole_metadata_lists: true,
        ..Options::default()
    })
    .await
    .unwrap();
    seed(&server);
    let core = started(&server).await;
    let from = server.requests().len();
    assert_eq!(
        read(&core, HelmQuery::List).await,
        Err(HelmError::NotMetadata)
    );
    assert_eq!(
        read(&core, HelmQuery::Values(web())).await,
        Err(HelmError::NotMetadata)
    );
    assert!(
        secret_requests(&server, from)
            .iter()
            .all(|r| r.verb == Verb::List),
        "no record was fetched"
    );
}

// With no Secrets readable anywhere, the list says why rather than showing none.
#[tokio::test]
async fn no_readable_secrets_say_so() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.inject(Fault::forbidden().on(&secrets()));
    let core = started(&server).await;
    let refused = read(&core, HelmQuery::List).await;
    assert_eq!(refused, Err(HelmError::Forbidden));
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("may not read Secrets"),
    );
}

// A record that expands past the cap is refused without being read whole, and the list still
// shows the release by its labels.
#[tokio::test]
async fn a_huge_record_is_refused() {
    let server = FakeApiServer::start().await.unwrap();
    let mut bomb = record("bomb", "apps", 1, "deployed", "");
    bomb["manifest"] = Value::String("a".repeat(40 * 1024 * 1024));
    server.set_object(
        &secrets(),
        helm_release_secret("apps", "bomb", 1, "deployed", &bomb),
    );
    let core = started(&server).await;
    let release = ReleaseRef::new("bomb", "apps").unwrap();
    assert_eq!(
        read(&core, HelmQuery::Manifest(release)).await,
        Err(HelmError::OutputTooLarge)
    );
    let HelmOutput::Releases { releases, .. } = read(&core, HelmQuery::List).await.unwrap() else {
        panic!("a list");
    };
    let row = releases.iter().find(|r| r.name == "bomb").expect("listed");
    assert_eq!(row.status, "deployed");
}

// A server error is said in Flint's words: nothing the server sent is quoted.
#[tokio::test]
async fn a_server_error_is_not_quoted() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    server.inject(Fault::status(500).on(&secrets()).verb(Verb::Get));
    let core = started(&server).await;
    let refused = read(&core, HelmQuery::Values(web())).await;
    assert_eq!(refused, Err(HelmError::Failed(500)));
}

#[tokio::test]
async fn a_repointed_context_reads_nothing() {
    let server = FakeApiServer::start().await.unwrap();
    let elsewhere = FakeApiServer::start().await.unwrap();
    seed(&elsewhere);
    let core = started(&server).await;
    let file = core.dir.path().join("kubeconfig");
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();

    elsewhere.write_kubeconfig(&file, Some("demo")).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();

    let refused = core.handle.helm_read(CONTEXT, &pin, HelmQuery::List).await;
    assert_eq!(refused, Err(HelmError::Changed));
    assert!(
        secret_requests(&elsewhere, 0).is_empty(),
        "nothing was read"
    );

    // Put back, the same URL is still not the definition the view was opened on.
    server.write_kubeconfig(&file, Some("demo")).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let refused = core.handle.helm_read(CONTEXT, &pin, HelmQuery::List).await;
    assert_eq!(refused, Err(HelmError::Changed));
    assert!(secret_requests(&server, 0).is_empty(), "nothing was read");
}

// A read already under way on the old server ends when the context moves.
#[tokio::test]
async fn a_repoint_ends_a_running_read() {
    let server = FakeApiServer::start().await.unwrap();
    let elsewhere = FakeApiServer::start().await.unwrap();
    let (hold, held) = Fault::hold();
    server.inject(hold.on(&secrets()));
    let core = started(&server).await;
    let file = core.dir.path().join("kubeconfig");
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();
    let read = tokio::spawn(core.handle.helm_read(CONTEXT, &pin, HelmQuery::List));
    held.reached().await;

    elsewhere.write_kubeconfig(&file, Some("demo")).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();

    let ended = tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .expect("the read ends with the re-point")
        .unwrap();
    assert_eq!(ended, Err(HelmError::Changed));
}

#[tokio::test]
async fn another_user_on_the_same_server_reads_nothing() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    let core = started(&server).await;
    let file = core.dir.path().join("kubeconfig");
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();
    let from = server.requests().len();

    let mut config = serde_json::to_value(server.kubeconfig(Some("demo"))).unwrap();
    config["users"][0]["user"]["token"] = "another-identity".into();
    std::fs::write(&file, config.to_string()).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();

    let refused = core.handle.helm_read(CONTEXT, &pin, HelmQuery::List).await;
    assert_eq!(refused, Err(HelmError::Changed));
    assert!(
        secret_requests(&server, from).is_empty(),
        "nothing was read"
    );

    // The same credential again is still not the binding the view opened on.
    server.write_kubeconfig(&file, Some("demo")).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let refused = core.handle.helm_read(CONTEXT, &pin, HelmQuery::List).await;
    assert_eq!(refused, Err(HelmError::Changed));
    assert!(
        secret_requests(&server, from).is_empty(),
        "nothing was read"
    );
}

/// Disconnects the cluster, and waits until a list at `pin` no longer reads.
async fn disconnect(core: &Core, pin: &HelmPin) -> HelmError {
    core.handle
        .send(Command::DisconnectCluster(CONTEXT.to_owned()));
    tokio::time::timeout(core_support::WAIT, async {
        loop {
            if let Err(error) = core.handle.helm_read(CONTEXT, pin, HelmQuery::List).await {
                return error;
            }
        }
    })
    .await
    .expect("the reads end with the disconnect")
}

// covers UP-72: a disconnect ends a view's pin, for good, and says that and not that kubeconfig
// changed. A person may ask for a new pin, on the same definition alone, connected or not.
#[tokio::test]
async fn a_disconnect_ends_the_pin_and_says_so() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    let core = started(&server).await;
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();
    let handle = &core.handle;
    let list = |pin: HelmPin| async move {
        handle
            .helm_read(CONTEXT, &pin, HelmQuery::List)
            .await
            .map(drop)
    };
    assert_eq!(list(pin.clone()).await, Ok(()));
    let ended = disconnect(&core, &pin).await;
    assert_eq!(ended.to_string(), "This cluster was disconnected.");

    let fresh = core.handle.helm_pin_again(CONTEXT, &pin).await.unwrap();
    assert_eq!(list(fresh.clone()).await, Err(HelmError::NotConnected));
    core.activate(CONTEXT).await;
    assert_eq!(list(fresh.clone()).await, Ok(()));
    assert_eq!(list(pin).await, Err(ended), "the old pin stays refused");

    // Each disconnect ends the pin of the time.
    let ended = disconnect(&core, &fresh).await;
    assert_eq!(ended.to_string(), "This cluster was disconnected.");
}

// covers UP-72: a definition that changed while the cluster was disconnected gives no new pin,
// nor does one that was put back.
#[tokio::test]
async fn a_change_while_disconnected_gives_no_new_pin() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    let core = started(&server).await;
    let file = core.dir.path().join("kubeconfig");
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();
    disconnect(&core, &pin).await;

    let mut config = serde_json::to_value(server.kubeconfig(Some("demo"))).unwrap();
    config["users"][0]["user"]["token"] = "another-identity".into();
    let another_user = config.to_string();
    let elsewhere = FakeApiServer::start().await.unwrap();
    let put_back = || server.write_kubeconfig(&file, Some("demo")).unwrap();
    for change in [
        Box::new(|| std::fs::write(&file, &another_user).unwrap()) as Box<dyn Fn()>,
        Box::new(put_back),
        Box::new(|| elsewhere.write_kubeconfig(&file, Some("demo")).unwrap()),
        Box::new(put_back),
    ] {
        change();
        core.handle.reload_kubeconfig().await.unwrap();
        let read = core.handle.helm_read(CONTEXT, &pin, HelmQuery::List).await;
        assert_eq!(read, Err(HelmError::Changed));
        let again = core.handle.helm_pin_again(CONTEXT, &pin).await;
        assert_eq!(again, Err(HelmError::Changed));
    }
    core.activate(CONTEXT).await;
    let read = core.handle.helm_read(CONTEXT, &pin, HelmQuery::List).await;
    assert_eq!(read, Err(HelmError::Changed));
}

/// How many releases the slow cluster of the tests below holds: four pages of a metadata list.
const MANY: usize = 1000;

/// [`MANY`] releases `r0000`, `r0001`… in `apps`, each with a record of some size that does not
/// compress away.
fn seed_many(server: &FakeApiServer) {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let filler: String = (0..1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            format!("{state:016x}")
        })
        .collect();
    for n in 0..MANY {
        let name = format!("r{n:04}");
        let mut large = record(&name, "apps", 1, "deployed", "");
        large["manifest"] = Value::String(filler.clone());
        server.set_object(
            &secrets(),
            helm_release_secret("apps", &name, 1, "deployed", &large),
        );
    }
}

// A thousand large releases a quarter of a second away: the list comes from the records' labels,
// so every row shows well within the read's limit, and no record is fetched. The cut keeps the
// failed release, last by name.
#[tokio::test]
async fn many_releases_on_a_slow_cluster_list_without_their_records() {
    let server = FakeApiServer::start().await.unwrap();
    seed_many(&server);
    let failed = record("zz-last", "apps", 1, "failed", "");
    server.set_object(
        &secrets(),
        helm_release_secret("apps", "zz-last", 1, "failed", &failed),
    );
    let core = started(&server).await;
    server.inject(Fault::delay(Duration::from_millis(250)).on(&secrets()));
    let from = server.requests().len();

    let listed = tokio::time::timeout(Duration::from_secs(20), read(&core, HelmQuery::List))
        .await
        .expect("rows well within the read's limit");
    let HelmOutput::Releases {
        releases,
        truncated,
        ..
    } = listed.unwrap()
    else {
        panic!("a list");
    };
    assert!(
        truncated,
        "the fixtures' own release is one past the rows shown"
    );
    assert_eq!(releases.len(), 1000);
    assert!(releases.iter().any(|r| r.name == "r0000"));
    assert!(releases.iter().any(|r| r.name == "zz-last"));
    let records_read = secret_requests(&server, from)
        .iter()
        .filter(|r| r.verb == Verb::Get)
        .count();
    assert_eq!(records_read, 0, "records fetched for the list");
}

// A read that runs out of time gives the releases it has and says so: here every Secret is
// listed and the ConfigMaps never answer. With nothing at all it says it timed out, never that
// there are no releases.
#[tokio::test]
async fn a_list_out_of_time_shows_what_it_found() {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server);
    let core = started(&server).await;
    let pin = core.handle.helm_pin(CONTEXT).await.unwrap();
    let within = |limit| {
        core.handle
            .helm_read_within(CONTEXT, &pin, HelmQuery::List, limit)
    };

    let (hold, _held) = Fault::hold();
    server.inject(hold.on(&config_maps()));
    let HelmOutput::Releases {
        releases,
        truncated,
        timed_out,
        limited,
        ..
    } = within(Duration::from_secs(5)).await.unwrap()
    else {
        panic!("a list");
    };
    assert!(truncated && timed_out);
    assert_eq!(limited, []);
    let names: Vec<_> = releases.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["db", "podinfo", "web"]);

    let (hold, _held_too) = Fault::hold();
    server.inject(hold.on(&secrets()));
    assert_eq!(
        within(Duration::from_secs(1)).await,
        Err(HelmError::TimedOut)
    );
}
