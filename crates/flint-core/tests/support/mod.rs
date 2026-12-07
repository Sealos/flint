//! Shared setup for integration tests against the dev cluster.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flint_core::handle::{Command, ConnectionState, CoreConfig, CoreHandle, Event};
use flint_core::{
    ExecSession, ExecSnapshot, KindSnapshot, LogSession, LogSnapshot, Settings, Subscription,
    cluster, kubeconfig,
};
use k8s_openapi::api::core::v1::{Namespace, Pod};
use kube::Client;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use kube::config::{Kubeconfig, NamedContext};

/// Runs `body` in `N` fresh namespaces named after `prefix`, with a client that may write, and
/// deletes them afterwards, also when it panics.
#[allow(dead_code, reason = "not every cluster test creates its own namespace")]
pub(super) async fn in_namespaces<const N: usize, F, Fut>(prefix: &str, body: F)
where
    F: FnOnce(Client, [String; N]) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let kube = client(&test_kubeconfig()).await;
    let names: [String; N] = std::array::from_fn(|_| unique_name(prefix));
    let body = body(kube.clone(), names.clone());
    // On its own task so the namespaces are deleted even when a check or a creation panics.
    let result = tokio::spawn({
        let kube = kube.clone();
        let names = names.clone();
        async move {
            for name in &names {
                create_namespace(&kube, name).await;
            }
            body.await
        }
    })
    .await;
    for name in &names {
        delete_namespace(&kube, name).await;
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e.into_panic());
    }
}

/// [`in_namespaces`] for a test that needs one.
#[allow(dead_code, reason = "not every cluster test creates its own namespace")]
pub(super) async fn in_namespace<F, Fut>(prefix: &str, body: F)
where
    F: FnOnce(Client, String) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    in_namespaces(prefix, |kube, [name]| body(kube, name)).await;
}

/// Creates a pod from its manifest, returning the namespace's pods.
#[allow(dead_code, reason = "not every cluster test creates pods")]
pub(super) async fn create_pod(
    client: &Client,
    namespace: &str,
    pod: serde_json::Value,
) -> Api<Pod> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pod = serde_json::from_value(pod).unwrap();
    pods.create(&PostParams::default(), &pod).await.unwrap();
    pods
}

/// How long a pod may take to get where a test needs it, image pull included.
const POD_WAIT: Duration = Duration::from_secs(180);

/// Waits until `pred` holds for the pod `name`, which must exist.
#[allow(dead_code, reason = "not every cluster test creates pods")]
pub(super) async fn wait_pod(pods: &Api<Pod>, name: &str, pred: impl Fn(&Pod) -> bool) {
    tokio::time::timeout(POD_WAIT, async {
        while !pred(&pods.get(name).await.unwrap()) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("pod {name} never got ready"));
}

/// Whether the pod is not terminating and all of its containers are ready.
#[allow(dead_code, reason = "not every cluster test creates pods")]
pub(super) fn is_ready(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
            .is_some_and(|cs| !cs.is_empty() && cs.iter().all(|c| c.ready))
}

/// Waits until `count` pods match `selector` and all are ready, and returns their names.
#[allow(dead_code, reason = "not every cluster test creates pods")]
pub(super) async fn ready_pods(
    client: &Client,
    namespace: &str,
    selector: &str,
    count: usize,
) -> Vec<String> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let params = ListParams::default().labels(selector);
    tokio::time::timeout(POD_WAIT, async {
        loop {
            let all = pods.list(&params).await.unwrap().items;
            if all.len() == count && all.iter().all(is_ready) {
                return all.into_iter().map(|p| p.metadata.name.unwrap()).collect();
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the pods of {selector} did not start"))
}

/// Creates the namespace a test works in.
#[allow(dead_code, reason = "not every cluster test creates its own namespace")]
pub(super) async fn create_namespace(client: &Client, namespace: &str) {
    let namespaces: Api<Namespace> = Api::all(client.clone());
    let ns = serde_json::from_value(serde_json::json!({"metadata": {"name": namespace}})).unwrap();
    namespaces
        .create(&PostParams::default(), &ns)
        .await
        .unwrap();
}

/// Deletes a namespace a test made, ignoring a failure so cleanup never hides the test's own.
#[allow(dead_code, reason = "not every cluster test creates its own namespace")]
pub(super) async fn delete_namespace(client: &Client, namespace: &str) {
    let namespaces: Api<Namespace> = Api::all(client.clone());
    if let Err(e) = namespaces
        .delete(namespace, &DeleteParams::background().grace_period(0))
        .await
    {
        eprintln!("warning: namespace {namespace} was not deleted and is left behind: {e}");
    }
}

/// The dev cluster's kubeconfig. Panics when unset: these tests only run when asked for.
pub(super) fn test_kubeconfig() -> PathBuf {
    match std::env::var_os("FLINT_TEST_KUBECONFIG") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => panic!(
            "FLINT_TEST_KUBECONFIG must point at the dev cluster's kubeconfig (scripts/dev-cluster.sh)"
        ),
    }
}

/// The name of the first context in the kubeconfig at `path`.
#[allow(dead_code, reason = "most cluster tests ask the core for the name")]
pub(super) fn context_of(path: &Path) -> String {
    kubeconfig::load(&[path.to_owned()]).contexts[0]
        .name
        .clone()
}

/// Copies the dev kubeconfig and adds a second context for the same cluster. With an explicit
/// alias, the current context is preserved. Otherwise the first context is selected and its
/// name gets a `-second` suffix for the copy. Returns the path and both context names.
#[allow(dead_code, reason = "not every cluster test needs a second context")]
pub(super) fn two_context_kubeconfig(dir: &Path, alias: Option<&str>) -> (PathBuf, String, String) {
    let mut config = Kubeconfig::read_from(test_kubeconfig()).unwrap();
    let first = config.contexts[0].clone();
    let second = match alias {
        Some(alias) => alias.to_owned(),
        None => {
            config.current_context = Some(first.name.clone());
            format!("{}-second", first.name)
        }
    };
    config.contexts.push(NamedContext {
        name: second.clone(),
        ..first.clone()
    });
    let path = dir.join("kubeconfig");
    // JSON is YAML, and kubeconfig is read as YAML.
    std::fs::write(&path, serde_json::to_string(&config).unwrap()).unwrap();
    (path, first.name, second)
}

/// A name for an object a test creates (a namespace), unique among the tests of this process and
/// of other test processes running at the same time: `prefix`, the process id and a counter. The
/// time in milliseconds keeps it apart from leftovers of an earlier run whose process had the same
/// id, and from a run in another PID namespace (a container) that got the same id and counter.
/// The clock alone is not enough: it may tick in microseconds (macOS), so tests starting
/// together could get the same name.
#[allow(dead_code, reason = "not every cluster test creates its own objects")]
pub(super) fn unique_name(prefix: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    name_of(prefix, millis, std::process::id(), n)
}

/// The name [`unique_name`] builds from its parts.
#[allow(
    dead_code,
    reason = "only logs_cluster's test of unique_name calls it directly"
)]
pub(super) fn name_of(prefix: &str, millis: u64, pid: u32, n: u32) -> String {
    format!("{prefix}-{millis}-{pid}-{n}")
}

pub(super) async fn client(path: &Path) -> Client {
    let loaded = kubeconfig::load(&[path.to_owned()]);
    let context = &loaded.contexts[0].name;
    // Sets up and cleans up fixtures, so it writes: what is under test uses Flint's own clients.
    cluster::connect_unrestricted_for_tests(&loaded.merged, context)
        .await
        .unwrap()
}

/// Sends core logs to stderr, filtered by `RUST_LOG`.
pub(super) fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();
}

pub(super) struct Core {
    pub(super) handle: CoreHandle,
    events: flint_core::events::Events,
}

impl Core {
    pub(super) fn start(kubeconfig: PathBuf, config_dir: PathBuf, settings: Settings) -> Self {
        let handle = CoreHandle::start(CoreConfig {
            config_dir,
            settings,
            settings_error: None,
            kubeconfig_base: vec![kubeconfig],
            home: None,
            watch_files: false,
            watch_timing: Default::default(),
        })
        .unwrap();
        let events = handle.events();
        Self { handle, events }
    }

    /// The first event for which `pick` returns something, failing on any connection error.
    pub(super) async fn wait_for<T>(
        &self,
        secs: u64,
        mut pick: impl FnMut(Event) -> Option<T>,
    ) -> T {
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                let event = self.events.recv().await.expect("core running");
                if let Event::ConnectionChanged {
                    state: ConnectionState::Failed(e),
                    ..
                } = &event
                {
                    panic!("connection failed: {e}");
                }
                if let Some(value) = pick(event) {
                    return value;
                }
            }
        })
        .await
        .expect("event arrived in time")
    }

    /// The name of the first context, once the core has listed the clusters.
    #[allow(dead_code, reason = "not every cluster test asks the core for a name")]
    pub(super) async fn first_cluster(&self) -> String {
        self.wait_for(10, |e| match e {
            Event::ClustersChanged(s) => Some(s.clusters[0].info.name.clone()),
            _ => None,
        })
        .await
    }

    /// Makes `name` the active cluster and waits until it is connected.
    #[allow(dead_code, reason = "not every cluster test waits for the connection")]
    pub(super) async fn connect(&self, name: &str) {
        self.handle.send(Command::Activate(name.to_owned()));
        self.wait_for(60, |e| match e {
            Event::ConnectionChanged {
                cluster,
                state: ConnectionState::Connected(_),
            } if cluster == name => Some(()),
            _ => None,
        })
        .await;
    }
}

/// A core with a config directory of its own, holding `settings`. Keep the directory alive as
/// long as the core.
#[allow(
    dead_code,
    reason = "some cluster tests keep the config beside their kubeconfig"
)]
pub(super) fn start(kubeconfig: PathBuf, settings: Settings) -> (tempfile::TempDir, Core) {
    init_logging();
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config");
    // On disk too, as the app would have it: settings writes edit the file.
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("settings.toml"),
        toml::to_string(&settings).unwrap(),
    )
    .unwrap();
    let core = Core::start(kubeconfig, config_dir, settings);
    (dir, core)
}

/// A session or subscription whose snapshots a test waits on.
#[allow(dead_code, reason = "not every cluster test waits on snapshots")]
pub(super) trait Watched {
    type Snapshot;
    fn latest(&mut self) -> Arc<Self::Snapshot>;
    fn changed(&mut self) -> impl Future<Output = bool> + Send;
    /// What a timeout prints.
    fn describe(&self) -> String;
}

macro_rules! watched {
    ($session:ty, $snapshot:ty, |$seen:ident| $describe:expr) => {
        impl Watched for $session {
            type Snapshot = $snapshot;

            fn latest(&mut self) -> Arc<$snapshot> {
                <$session>::latest(self)
            }

            async fn changed(&mut self) -> bool {
                <$session>::changed(self).await
            }

            fn describe(&self) -> String {
                let $seen = self.peek();
                $describe
            }
        }
    };
}

watched!(Subscription, KindSnapshot, |s| format!("{:?}", s.state));
watched!(LogSession, LogSnapshot, |s| format!("{:?}", s.state));
watched!(ExecSession, ExecSnapshot, |s| format!(
    "{:?}\n{}",
    s.state,
    s.terminal.text()
));

/// The first snapshot of `session` for which `pred` holds, within `secs`.
#[allow(dead_code, reason = "not every cluster test waits on snapshots")]
pub(super) async fn until<S: Watched>(
    session: &mut S,
    secs: u64,
    pred: impl Fn(&S::Snapshot) -> bool,
) -> Arc<S::Snapshot> {
    until_within(session, Duration::from_secs(secs), "the condition", pred).await
}

/// [`until`], naming `what` is waited for when it fails.
#[allow(dead_code, reason = "not every cluster test waits on snapshots")]
pub(super) async fn until_within<S: Watched>(
    session: &mut S,
    within: Duration,
    what: &str,
    pred: impl Fn(&S::Snapshot) -> bool,
) -> Arc<S::Snapshot> {
    tokio::time::timeout(within, async {
        loop {
            let snapshot = session.latest();
            if pred(&snapshot) {
                return snapshot;
            }
            assert!(
                session.changed().await,
                "the core stopped sending while waiting for {what}"
            );
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} not reached: {}", session.describe()))
}
