//! Port-forwards against the dev cluster, through the public `CoreHandle` API. Ignored by
//! default; run with `--include-ignored` and `FLINT_TEST_KUBECONFIG` pointing at the throwaway
//! kind cluster (`scripts/dev-cluster.sh`). They use that file alone, create their pods in a
//! namespace prefixed `pf-test-`, and delete it again (also when the test fails).

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, UdpSocket};
use std::time::{Duration, Instant};

use flint_core::handle::{Command, ConnectionState, Event};
use flint_core::port_forward::{
    ForwardFailureKind, ForwardRequest, ForwardSnapshot, ForwardState, ForwardTarget, PortForward,
    wait_for,
};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Namespace, Pod, Service};
use kube::Client;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

mod support;

use support::{Core, client, init_logging, two_context_kubeconfig, unique_name};

const WAIT: Duration = Duration::from_secs(30);

/// A pod with two containers that both serve HTTP: nginx on 80 and podinfo on 9898.
const TWO_PORTS: &str = "two-ports";
/// A pod that a test deletes.
const DOOMED: &str = "doomed";
/// A Service in front of the two pods of the `web` Deployment, on port 80.
const WEB: &str = "web";

async fn create_namespace(client: &Client, namespace: &str) {
    let namespaces: Api<Namespace> = Api::all(client.clone());
    let ns = serde_json::from_value(json!({"metadata": {"name": namespace}})).unwrap();
    namespaces
        .create(&PostParams::default(), &ns)
        .await
        .unwrap();
}

async fn delete_namespace(client: &Client, namespace: &str) {
    let namespaces: Api<Namespace> = Api::all(client.clone());
    if let Err(e) = namespaces
        .delete(namespace, &DeleteParams::background().grace_period(0))
        .await
    {
        eprintln!("WARNING: namespace {namespace} was not deleted and is left behind: {e}");
    }
}

fn pod(name: &str, containers: serde_json::Value) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"name": name, "labels": {"app": name}},
        "spec": {"terminationGracePeriodSeconds": 0, "containers": containers}
    }))
    .unwrap()
}

fn nginx() -> serde_json::Value {
    json!({"name": "nginx", "image": "nginx:1.27", "imagePullPolicy": "IfNotPresent",
           "readinessProbe": {"httpGet": {"port": 80}, "periodSeconds": 1}})
}

fn podinfo() -> serde_json::Value {
    json!({"name": "podinfo", "image": "ghcr.io/stefanprodan/podinfo:6.17.0",
           "imagePullPolicy": "IfNotPresent", "command": ["./podinfo", "--port=9898"],
           "readinessProbe": {"httpGet": {"port": 9898}, "periodSeconds": 1}})
}

fn is_ready(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && pod
            .status
            .as_ref()
            .and_then(|s| s.container_statuses.as_ref())
            .is_some_and(|cs| !cs.is_empty() && cs.iter().all(|c| c.ready))
}

/// Waits until `count` pods matching `selector` are ready and none is terminating.
async fn ready_pods(client: &Client, namespace: &str, selector: &str, count: usize) -> Vec<String> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let all = tokio::time::timeout(left, pods.list(&ListParams::default().labels(selector)))
            .await
            .unwrap_or_else(|_| panic!("listing the pods of {selector} timed out"))
            .unwrap()
            .items;
        if all.len() == count && all.iter().all(is_ready) {
            return all.into_iter().map(|p| p.metadata.name.unwrap()).collect();
        }
        assert!(
            Instant::now() < deadline,
            "the pods of {selector} did not start"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn create_fixtures(client: &Client, namespace: &str) {
    create_namespace(client, namespace).await;
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    pods.create(
        &PostParams::default(),
        &pod(TWO_PORTS, json!([nginx(), podinfo()])),
    )
    .await
    .unwrap();
    pods.create(&PostParams::default(), &pod(DOOMED, json!([nginx()])))
        .await
        .unwrap();
    let deployments: Api<Deployment> = Api::namespaced(client.clone(), namespace);
    let deployment = serde_json::from_value(json!({
        "metadata": {"name": WEB},
        "spec": {
            "replicas": 2,
            "selector": {"matchLabels": {"app": WEB}},
            "template": {
                "metadata": {"labels": {"app": WEB}},
                "spec": {"terminationGracePeriodSeconds": 0, "containers": [{
                    "name": "nginx", "image": "nginx:1.27", "imagePullPolicy": "IfNotPresent",
                    "readinessProbe": {"httpGet": {"port": 80}, "periodSeconds": 1}
                }]}
            }
        }
    }))
    .unwrap();
    deployments
        .create(&PostParams::default(), &deployment)
        .await
        .unwrap();
    let services: Api<Service> = Api::namespaced(client.clone(), namespace);
    let service = serde_json::from_value(json!({
        "metadata": {"name": WEB},
        "spec": {"selector": {"app": WEB}, "ports": [{"port": 80, "targetPort": 80}]}
    }))
    .unwrap();
    services
        .create(&PostParams::default(), &service)
        .await
        .unwrap();
    for selector in [format!("app={TWO_PORTS}"), format!("app={DOOMED}")] {
        ready_pods(client, namespace, &selector, 1).await;
    }
    ready_pods(client, namespace, &format!("app={WEB}"), 2).await;
}

impl Core {
    async fn connect(&self, name: &str) {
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

fn request(
    context: &str,
    namespace: &str,
    target: ForwardTarget,
    remote_port: u16,
    local_port: Option<u16>,
) -> ForwardRequest {
    ForwardRequest {
        cluster: context.into(),
        namespace: namespace.into(),
        target,
        remote_port,
        local_port,
        server: None,
        uid: None,
        definition: None,
    }
}

async fn until(forward: &PortForward, check: impl Fn(&ForwardSnapshot) -> bool) -> ForwardSnapshot {
    let mut updates = forward.updates();
    tokio::time::timeout(WAIT, wait_for(&mut updates, check))
        .await
        .expect("the forward's state")
}

/// The local port of a forward once it listens.
async fn listening(forward: &PortForward) -> u16 {
    let shown = until(forward, |s| s.state != ForwardState::Starting).await;
    assert_eq!(shown.state, ForwardState::Listening, "{shown:?}");
    shown.local_port.expect("a local port")
}

/// The first line of the answer to `GET /` on `address`, or why there is none.
async fn http_status(address: SocketAddr) -> Result<String, String> {
    let work = async {
        let mut stream = TcpStream::connect(address)
            .await
            .map_err(|e| format!("connect: {e}"))?;
        stream
            .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut answer = Vec::new();
        stream
            .read_to_end(&mut answer)
            .await
            .map_err(|e| format!("read: {e}"))?;
        let text = String::from_utf8_lossy(&answer);
        text.lines()
            .next()
            .map(str::to_owned)
            .ok_or_else(|| "an empty answer".to_owned())
    };
    tokio::time::timeout(Duration::from_secs(10), work)
        .await
        .map_err(|_| "no answer in time".to_owned())?
}

fn local(port: u16) -> SocketAddr {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into()
}

async fn answers_http(port: u16) {
    let line = http_status(local(port)).await.expect("an HTTP answer");
    assert!(
        line.starts_with("HTTP/1.") && line.contains(" 200"),
        "{line}"
    );
}

/// An address of this computer that is not loopback, if it has one.
fn outbound_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // A datagram socket's `connect` sends nothing: it only picks the route.
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

// Which local ports a forward takes: a chosen one, a free one shown once bound, and a port in
// use refused before anything starts.
async fn local_ports(core: &Core, context: &str, namespace: &str) {
    let target = || ForwardTarget::Pod(TWO_PORTS.into());

    // A chosen port works.
    let chosen = {
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        probe.local_addr().unwrap().port()
    };
    let forward = core
        .handle
        .port_forward(request(context, namespace, target(), 80, Some(chosen)));
    assert_eq!(listening(&forward).await, chosen);
    answers_http(chosen).await;

    // It listens on 127.0.0.1 only.
    match outbound_address() {
        Some(ip) => assert!(
            TcpStream::connect(SocketAddrV4::new(ip, chosen))
                .await
                .is_err(),
            "{ip}:{chosen} answered"
        ),
        None => eprintln!(
            "WARNING: this computer has no non-loopback IPv4 address: the check that the \
             forward does not answer on it was NOT run"
        ),
    }
    assert!(
        TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, chosen))
            .await
            .is_err(),
        "[::1]:{chosen} answered"
    );

    // Without a port, a free one is picked and shown.
    let free = core
        .handle
        .port_forward(request(context, namespace, target(), 80, None));
    let picked = listening(&free).await;
    assert_ne!(picked, 0);
    assert_ne!(picked, chosen);
    answers_http(picked).await;

    // A port in use, by a forward or by anything else, is refused with nothing started.
    // Not covered: that no request reached the cluster before the refusal (the cluster's own
    // request log is not readable here); the snapshot shows no pod and no connection.
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    // A listener on every address: a loopback bind beside it must be refused too.
    let wildcard = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    for taken in [
        chosen,
        other.local_addr().unwrap().port(),
        wildcard.local_addr().unwrap().port(),
    ] {
        let refused =
            core.handle
                .port_forward(request(context, namespace, target(), 80, Some(taken)));
        let shown = until(&refused, |s| s.state.is_finished()).await;
        let ForwardState::Failed(failure) = &shown.state else {
            panic!("{shown:?}");
        };
        assert_eq!(failure.kind, ForwardFailureKind::PortInUse, "{shown:?}");
        assert_eq!(shown.connections, 0);
        assert_eq!(shown.pod, None, "nothing reached the cluster: {shown:?}");
    }

    // The first forward still answers after the refusals.
    answers_http(chosen).await;
    forward.stop();
    let stopped = until(&forward, |s| s.state.is_finished()).await;
    assert_eq!(stopped.state, ForwardState::Stopped, "{stopped:?}");
    free.stop();
}

// Several ports of one target, each to its own local port, each answering HTTP.
async fn several_ports(core: &Core, context: &str, namespace: &str) {
    let nginx = core.handle.port_forward(request(
        context,
        namespace,
        ForwardTarget::Pod(TWO_PORTS.into()),
        80,
        None,
    ));
    let info = core.handle.port_forward(request(
        context,
        namespace,
        ForwardTarget::Pod(TWO_PORTS.into()),
        9898,
        None,
    ));
    let (a, b) = (listening(&nginx).await, listening(&info).await);
    assert_ne!(a, b);
    let line = http_status(local(a)).await.unwrap();
    assert!(line.contains(" 200"), "{line}");
    let line = http_status(local(b)).await.unwrap();
    assert!(line.contains(" 200"), "{line}");
    // The two are told apart by who answers.
    let header = |port: u16| async move {
        let work = async {
            let mut stream = TcpStream::connect(local(port)).await.unwrap();
            stream.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).await.unwrap();
            String::from_utf8_lossy(&answer).to_lowercase()
        };
        tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .expect("an answer in time")
    };
    assert!(header(a).await.contains("server: nginx"));
    assert!(!header(b).await.contains("server: nginx"));
    nginx.stop();
    info.stop();
    for forward in [&nginx, &info] {
        let stopped = until(forward, |s| s.state.is_finished()).await;
        assert_eq!(stopped.state, ForwardState::Stopped, "{stopped:?}");
    }
}

// A pod that dies ends its forward with a clear error on the next connection.
async fn pod_death(core: &Core, admin: &Client, context: &str, namespace: &str) {
    let forward = core.handle.port_forward(request(
        context,
        namespace,
        ForwardTarget::Pod(DOOMED.into()),
        80,
        None,
    ));
    let port = listening(&forward).await;
    answers_http(port).await;
    let pods: Api<Pod> = Api::namespaced(admin.clone(), namespace);
    pods.delete(DOOMED, &DeleteParams::background().grace_period(0))
        .await
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let shown = loop {
        // Each connection asks the cluster; the forward may also notice on its own.
        let _ = http_status(local(port)).await;
        let shown = forward.snapshot();
        if shown.state.is_finished() {
            break shown;
        }
        assert!(
            Instant::now() < deadline,
            "the forward never ended: {shown:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let ForwardState::Failed(failure) = &shown.state else {
        panic!("{shown:?}");
    };
    assert_eq!(failure.kind, ForwardFailureKind::TargetGone, "{shown:?}");
    assert!(
        failure.message.contains(DOOMED) && failure.message.contains("no longer exists"),
        "{failure:?}"
    );
    assert!(
        TcpStream::connect(local(port)).await.is_err(),
        "the port is released"
    );
}

// A Service forward carries on through another ready pod when the one it used is deleted.
async fn service_survives_its_pod(core: &Core, admin: &Client, context: &str, namespace: &str) {
    // The two pods ready now: the one left must be the other of them, not a replacement.
    let ready = ready_pods(admin, namespace, &format!("app={WEB}"), 2).await;
    let forward = core.handle.port_forward(request(
        context,
        namespace,
        ForwardTarget::Service(WEB.into()),
        80,
        None,
    ));
    let port = listening(&forward).await;
    answers_http(port).await;
    let used = until(&forward, |s| s.pod.is_some())
        .await
        .pod
        .expect("the pod it went through");

    let pods: Api<Pod> = Api::namespaced(admin.clone(), namespace);
    pods.delete(&used, &DeleteParams::background().grace_period(0))
        .await
        .unwrap();
    // Until the endpoints catch up a connection may meet the deleted pod first: it moves on to
    // the next ready one, or the next try does.
    let deadline = Instant::now() + WAIT;
    loop {
        if http_status(local(port))
            .await
            .is_ok_and(|l| l.contains(" 200"))
            && forward
                .snapshot()
                .pod
                .is_some_and(|p| p != used && ready.contains(&p))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no answer from another pod: {:?}",
            forward.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let shown = forward.snapshot();
    assert_eq!(shown.state, ForwardState::Listening, "{shown:?}");
    forward.stop();
}

async fn forwards(core: &Core, admin: &Client, context: &str, namespace: &str) {
    core.connect(context).await;
    local_ports(core, context, namespace).await;
    several_ports(core, context, namespace).await;
    service_survives_its_pod(core, admin, context, namespace).await;
    pod_death(core, admin, context, namespace).await;
}

// covers UP-70, UP-73, UP-74
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the dev cluster: set FLINT_TEST_KUBECONFIG and pass --include-ignored"]
async fn up_70_73_74_port_forward() {
    init_logging();
    let dir = tempfile::tempdir().unwrap();
    let (path, context, _) = two_context_kubeconfig(dir.path(), None);
    let admin = client(&path).await;
    let namespace = unique_name("pf-test");
    let core = Core::start(path, dir.path().join("config"), Default::default());
    // Run the checks on their own task so the namespace is deleted even when one fails.
    let result = tokio::spawn({
        let namespace = namespace.clone();
        let admin = admin.clone();
        async move {
            create_fixtures(&admin, &namespace).await;
            forwards(&core, &admin, &context, &namespace).await
        }
    })
    .await;
    delete_namespace(&admin, &namespace).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e.into_panic());
    }
}
