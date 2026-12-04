//! Read-only Helm paths against the dev cluster, through the public `CoreHandle` API, on releases
//! made by the real `helm`. Ignored by default; run with `--include-ignored` and
//! `FLINT_TEST_KUBECONFIG` pointing at the throwaway kind cluster (`scripts/dev-cluster.sh`).
//! The releases are made by
//! the test with `helm` itself (Flint never writes), from small charts of ConfigMaps that need
//! no image, in namespaces prefixed `helm-test-` that are deleted again (also when a check
//! fails). Without `helm` on `PATH` the tests skip with a message, unless `CI` is set.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use flint_core::handle::{Command, ConnectionState, Event};
use flint_core::helm::{HelmError, HelmOutput, HelmQuery, REASON_MASKED, ReleaseRef};
use kube::Client;

mod support;

use support::{
    Core, client, create_namespace, delete_namespace, init_logging, test_kubeconfig, unique_name,
};

/// A value set by the upgrade that Flint must hide, and that a template copies under a key not
/// named like a secret.
const PASSWORD: &str = "s3cr3t-value-12";
/// Set in the child process of the missing-helm test.
const NO_HELM_CHILD: &str = "FLINT_HELM_TEST_NO_PATH";

/// Whether this machine has `helm`. CI must have it: missing there fails the test.
fn have_helm() -> bool {
    if Process::new("helm").arg("version").output().is_ok() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "helm is not installed on this CI runner"
    );
    eprintln!("skipped: helm is not on PATH (install it from https://helm.sh/docs/intro/install/)");
    false
}

/// A chart of one ConfigMap holding the values it is given. `broken` puts in a key the API
/// server refuses, so the install is rejected after Helm has recorded the release.
fn write_chart(dir: &Path, name: &str, broken: bool) -> PathBuf {
    let chart = dir.join(name);
    std::fs::create_dir_all(chart.join("templates")).unwrap();
    std::fs::write(
        chart.join("Chart.yaml"),
        format!("apiVersion: v2\nname: {name}\nversion: 0.1.0\nappVersion: \"1.0\"\n"),
    )
    .unwrap();
    std::fs::write(
        chart.join("values.yaml"),
        "greeting: hello\ndbPassword: initial-placeholder\nnote: \"\"\n",
    )
    .unwrap();
    let key = if broken {
        "not a valid key!"
    } else {
        "greeting"
    };
    std::fs::write(
        chart.join("templates/config.yaml"),
        format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: {{{{ .Release.Name }}}}-config\n\
             data:\n  \"{key}\": {{{{ .Values.greeting | quote }}}}\n  password: {{{{ \
             .Values.dbPassword | quote }}}}\n  note: {{{{ .Values.note | quote }}}}\n"
        ),
    )
    .unwrap();
    chart
}

/// Runs `helm` on the dev cluster alone, returning whether it succeeded.
fn helm(context: &str, args: &[&str]) -> bool {
    let kubeconfig = test_kubeconfig();
    let output = Process::new("helm")
        .args(["--kubeconfig", kubeconfig.to_str().unwrap()])
        .args(["--kube-context", context])
        .args(args)
        .env("KUBECONFIG", &kubeconfig)
        .env_remove("HELM_KUBECONTEXT")
        .env_remove("HELM_NAMESPACE")
        .env_remove("HELM_DRIVER")
        .output()
        .expect("helm starts");
    if !output.status.success() {
        eprintln!(
            "helm {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output.status.success()
}

impl Core {
    async fn activate(&self, name: &str) {
        self.handle.send(Command::Activate(name.to_owned()));
        self.wait_for_event(60, |event| match event {
            Event::ConnectionChanged { cluster, state } if cluster == name => match state {
                ConnectionState::Connected(_) => Some(()),
                ConnectionState::Failed(e) => panic!("connection failed: {e}"),
                _ => None,
            },
            _ => None,
        })
        .await
        .expect("connected within 60 s");
    }
}

async fn read(core: &Core, context: &str, query: HelmQuery) -> Result<HelmOutput, HelmError> {
    let pin = core.handle.helm_pin(context).await.unwrap();
    core.handle.helm_read(context, &pin, query).await
}

fn text(output: HelmOutput) -> String {
    let HelmOutput::Text(text) = output else {
        panic!("not text");
    };
    text.to_string()
}

fn release(name: &str, namespace: &str) -> ReleaseRef {
    ReleaseRef::new(name, namespace).unwrap()
}

fn context_of(path: &Path) -> String {
    flint_core::kubeconfig::load(&[path.to_owned()]).contexts[0]
        .name
        .clone()
}

async fn listing(core: &Core, context: &str, namespaces: [&str; 2]) {
    let HelmOutput::Releases { releases, .. } = read(core, context, HelmQuery::List).await.unwrap()
    else {
        panic!("a list");
    };
    let ours: Vec<_> = releases
        .iter()
        .filter(|r| namespaces.contains(&r.namespace.as_str()))
        .map(|r| (r.name.as_str(), r.namespace.as_str(), r.status.as_str()))
        .collect();
    // Releases of two namespaces in one list, the failed one included with its status.
    assert!(
        ours.contains(&("web", namespaces[0], "deployed")),
        "{ours:?}"
    );
    assert!(
        ours.contains(&("api", namespaces[1], "deployed")),
        "{ours:?}"
    );
    assert!(
        ours.contains(&("broken", namespaces[0], "failed")),
        "{ours:?}"
    );
    assert_eq!(ours.len(), 3, "{ours:?}");
}

async fn details_and_history(core: &Core, context: &str, namespace: &str) {
    let HelmOutput::Details(details) =
        read(core, context, HelmQuery::Details(release("web", namespace)))
            .await
            .unwrap()
    else {
        panic!("details");
    };
    assert_eq!(details.name, "web");
    assert_eq!(details.namespace, namespace);
    assert_eq!(details.revision, 2);
    assert_eq!(details.status, "deployed");
    // The chart comes from `helm get metadata`, which older Helm does not have.
    if Process::new("helm")
        .args(["get", "metadata", "--help"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        assert_eq!(details.chart, "web");
        assert_eq!(details.chart_version, "0.1.0");
        assert_eq!(details.app_version, "1.0");
    } else {
        eprintln!("note: this helm has no `get metadata`: the chart is not checked");
    }

    let HelmOutput::History {
        revisions: history, ..
    } = read(core, context, HelmQuery::History(release("web", namespace)))
        .await
        .unwrap()
    else {
        panic!("history");
    };
    let shown: Vec<_> = history
        .iter()
        .map(|r| (r.revision, r.status.as_str()))
        .collect();
    assert_eq!(shown, [(2, "deployed"), (1, "superseded")]);
}

async fn values_and_manifest(core: &Core, context: &str, namespace: &str) {
    let values = text(
        read(core, context, HelmQuery::Values(release("web", namespace)))
            .await
            .unwrap(),
    );
    // Only what the upgrade set; Helm leaves the chart's own defaults out.
    // Values hides by key name: the password is masked. A plain key keeps the value it was
    // given, and the manifest is where copies of hidden values are hidden.
    assert!(values.contains("changed"), "{values}");
    assert!(
        values.contains("dbPassword: \u{2022}") || values.contains("dbPassword: \"\u{2022}"),
        "{values}"
    );

    let manifest = text(
        read(
            core,
            context,
            HelmQuery::Manifest(release("web", namespace)),
        )
        .await
        .unwrap(),
    );
    assert!(manifest.contains("kind: ConfigMap"), "{manifest}");
    assert!(manifest.contains("web-config"), "{manifest}");
    assert!(manifest.contains("changed"), "{manifest}");
    // The password the template copied is hidden, also under a key that is not named like one.
    assert!(!manifest.contains(PASSWORD), "{manifest}");
    for key in ["password", "note"] {
        assert!(
            manifest.contains(&format!("{key}: \u{2022}"))
                || manifest.contains(&format!("{key}: \"\u{2022}")),
            "{manifest}"
        );
    }
}

// A release that failed says why: its status and the reason Helm recorded.
async fn failed_release(core: &Core, context: &str, namespace: &str) {
    let HelmOutput::Details(details) = read(
        core,
        context,
        HelmQuery::Details(release("broken", namespace)),
    )
    .await
    .unwrap() else {
        panic!("details");
    };
    assert_eq!(details.status, "failed");
    // Helm's stored reason (the API server's refusal), with its quoted values hidden.
    assert!(
        details.description.starts_with("Failed: "),
        "the reason is not a failure"
    );
    assert!(
        details.description.contains("invalid"),
        "the reason lost the server's words"
    );
    assert!(
        details.description.ends_with(REASON_MASKED),
        "the reason is not masked"
    );
}

async fn unknown_release(core: &Core, context: &str, namespace: &str) {
    assert_eq!(
        read(
            core,
            context,
            HelmQuery::Details(release("nothing", namespace))
        )
        .await,
        Err(HelmError::NotFound)
    );
}

async fn checks(core: &Core, context: &str, namespaces: [&str; 2], charts: &Path) {
    let [one, two] = namespaces;
    let chart = |name: &str| charts.join(name).to_str().unwrap().to_owned();
    assert!(helm(context, &["install", "web", &chart("web"), "-n", one]));
    assert!(helm(context, &["install", "api", &chart("api"), "-n", two]));
    assert!(helm(
        context,
        &[
            "upgrade",
            "web",
            &chart("web"),
            "-n",
            one,
            "--set",
            "greeting=changed",
            "--set",
            &format!("dbPassword={PASSWORD}"),
            "--set",
            &format!("note={PASSWORD}"),
        ]
    ));
    // The API server refuses the ConfigMap: Helm records the release as failed.
    assert!(!helm(
        context,
        &["install", "broken", &chart("broken"), "-n", one]
    ));

    core.activate(context).await;
    listing(core, context, namespaces).await;
    details_and_history(core, context, one).await;
    values_and_manifest(core, context, one).await;
    failed_release(core, context, one).await;
    unknown_release(core, context, one).await;
}

// covers UP-71, UP-72
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the dev cluster: set FLINT_TEST_KUBECONFIG and pass --include-ignored"]
async fn up_71_72_helm_reads() {
    if !have_helm() {
        return;
    }
    init_logging();
    let dir = tempfile::tempdir().unwrap();
    let path = test_kubeconfig();
    let context = context_of(&path);
    let admin: Client = client(&path).await;
    let namespaces = [unique_name("helm-test"), unique_name("helm-test")];
    let charts = dir.path().join("charts");
    for (name, broken) in [("web", false), ("api", false), ("broken", true)] {
        write_chart(&charts, name, broken);
    }
    let core = Core::start(path, dir.path().join("config"), Default::default());
    // Run the checks on their own task so the namespaces are deleted even when one fails.
    let result = tokio::spawn({
        let admin = admin.clone();
        let namespaces = namespaces.clone();
        async move {
            for namespace in &namespaces {
                create_namespace(&admin, namespace).await;
            }
            let refs = [namespaces[0].as_str(), namespaces[1].as_str()];
            checks(&core, &context, refs, &charts).await;
        }
    })
    .await;
    for namespace in &namespaces {
        delete_namespace(&admin, namespace).await;
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e.into_panic());
    }
}

// covers UP-72: releases are read without `helm` on `PATH`: Flint reads Helm's records itself.
// The check runs in a child of this test binary with no `PATH`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the dev cluster: set FLINT_TEST_KUBECONFIG and pass --include-ignored"]
async fn up_72_releases_read_without_helm() {
    if std::env::var_os(NO_HELM_CHILD).is_none() {
        let output = Process::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "up_72_releases_read_without_helm",
                "--include-ignored",
            ])
            .env(NO_HELM_CHILD, "1")
            .env("PATH", "/nonexistent")
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "the child without PATH failed: {report}"
        );
        assert!(
            report.contains("1 passed"),
            "the child ran no test: {report}"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = test_kubeconfig();
    let context = context_of(&path);
    let core = Core::start(path, dir.path().join("config"), Default::default());
    core.activate(&context).await;
    let listed = read(&core, &context, HelmQuery::List).await;
    assert!(
        matches!(listed, Ok(HelmOutput::Releases { .. })),
        "{listed:?}"
    );
}
