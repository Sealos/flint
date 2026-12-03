//! Port-forwards through the public `CoreHandle` API against the fake API server: the same gate
//! as a shell, bytes across a real WebSocket, and a forward that ends with its permission.

use std::net::Ipv4Addr;
use std::time::Duration;

use flint_core::Settings;
use flint_core::handle::{Command, ConnectionState, Event, SlotBinding};
use flint_core::port_forward::{
    ForwardFailureKind, ForwardRequest, ForwardSnapshot, ForwardState, ForwardTarget, PortForward,
    wait_for,
};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

/// A pod of the fixtures' web deployment, the first by name behind the `web` Service.
const WEB: &str = "web-69c6f74b8b-qv4xv";

fn request(target: ForwardTarget, remote_port: u16) -> ForwardRequest {
    ForwardRequest {
        cluster: CONTEXT.into(),
        namespace: "demo".into(),
        target,
        remote_port,
        local_port: None,
        server: None,
        uid: None,
        on: None,
    }
}

async fn until(forward: &PortForward, check: impl Fn(&ForwardSnapshot) -> bool) -> ForwardSnapshot {
    let mut updates = forward.updates();
    tokio::time::timeout(WAIT, wait_for(&mut updates, check))
        .await
        .expect("the forward's state")
}

async fn listening(forward: &PortForward) -> u16 {
    let shown = until(forward, |s| s.state != ForwardState::Starting).await;
    assert_eq!(shown.state, ForwardState::Listening, "{shown:?}");
    shown.local_port.expect("a local port")
}

async fn echoes(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    stream.write_all(b"ping").await.unwrap();
    let mut back = [0; 4];
    tokio::time::timeout(WAIT, stream.read_exact(&mut back))
        .await
        .expect("an answer")
        .unwrap();
    assert_eq!(&back, b"ping");
    stream
}

// covers UP-70, UP-73.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_forward_carries_bytes_and_stop_closes_it() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let mut stream = echoes(port).await;
    let shown = until(&forward, |s| s.pod.is_some()).await;
    assert_eq!(shown.pod.as_deref(), Some(WEB));
    assert!(server.forward_requests()[0].path.contains(WEB));

    forward.stop();
    until(&forward, |s| s.state == ForwardState::Stopped).await;
    let mut buf = [0; 8];
    let read = tokio::time::timeout(WAIT, stream.read(&mut buf))
        .await
        .expect("the connection ended");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
    );
}

// covers UP-74: a Service forward reaches a ready pod behind it, at the port it maps to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_forward_goes_through_a_ready_pod() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Service("web".into()), 80));
    let port = listening(&forward).await;
    let _stream = echoes(port).await;
    let requests = server.forward_requests();
    assert!(requests[0].path.contains(WEB), "{:?}", requests[0].path);
}

// covers UP-54: protected means nothing listens and nothing reaches the cluster; locking again
// ends a running forward.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_takes_no_forward_and_locking_ends_one() {
    let server = FakeApiServer::start().await.unwrap();
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let refused = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let shown = until(&refused, |s| s.state.is_finished()).await;
    let ForwardState::Failed(failure) = shown.state else {
        panic!("{shown:?}");
    };
    assert_eq!(failure.kind, ForwardFailureKind::Refused);
    assert_eq!(shown.local_port, None, "nothing listened");
    assert!(server.forward_requests().is_empty());

    core.handle.unlock(CONTEXT, &server.url());
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _stream = echoes(port).await;
    assert!(core.handle.lock(CONTEXT));
    let shown = until(&forward, |s| s.state.is_finished()).await;
    assert!(
        matches!(&shown.state, ForwardState::Failed(f) if f.kind == ForwardFailureKind::Refused),
        "{shown:?}"
    );
    let sent = server.forward_requests().len();
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.forward_requests().len(), sent);
}

// covers UP-06: a context pointed elsewhere ends the forward.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_pointed_context_ends_the_forward() {
    let server = FakeApiServer::start().await.unwrap();
    let other = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _stream = echoes(port).await;

    let kubeconfig = core.dir.path().join("kubeconfig");
    other.write_kubeconfig(&kubeconfig, Some("demo")).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let shown = until(&forward, |s| s.state.is_finished()).await;
    assert!(
        matches!(&shown.state, ForwardState::Failed(f) if f.kind == ForwardFailureKind::Refused),
        "{shown:?}"
    );
    assert!(other.forward_requests().is_empty());
}

/// Reloads kubeconfig and waits until [`CONTEXT`] is connected; the slot and definition the
/// cluster list then shows for it, as the app pins a forward to.
async fn reload_connected(core: &Core) -> SlotBinding {
    let events = core.handle.events();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        let mut on = None;
        let mut connected = false;
        loop {
            match events.recv().await.expect("core running") {
                Event::ClustersChanged(snapshot) => {
                    if let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == CONTEXT)
                    {
                        on = Some(SlotBinding {
                            generation: cluster.generation,
                            definition: cluster.definition,
                        });
                        connected = matches!(cluster.state, ConnectionState::Connected(_));
                    }
                }
                Event::ConnectionChanged { cluster, state } if cluster.as_str() == CONTEXT => {
                    connected = matches!(state, ConnectionState::Connected(_));
                }
                _ => {}
            }
            if connected && let Some(on) = on {
                break on;
            }
        }
    })
    .await
    .expect("connected in time")
}

// A forward asked for on the definition it first started on (a restart) is refused once the
// context was moved, also after a move back to the same server, before anything reaches either
// server; the same request without a definition takes the context as it is now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_on_a_moved_context_is_refused() {
    let server = FakeApiServer::start().await.unwrap();
    let other = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let on = Some(reload_connected(&core).await);
    let pinned = || ForwardRequest {
        on,
        ..request(ForwardTarget::Pod(WEB.into()), 8080)
    };
    // On its slot it starts.
    let first = core.handle.port_forward(pinned());
    listening(&first).await;
    first.stop();
    until(&first, |s| s.state.is_finished()).await;

    let kubeconfig = core.dir.path().join("kubeconfig");
    other.write_kubeconfig(&kubeconfig, Some("demo")).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    server.write_kubeconfig(&kubeconfig, Some("demo")).unwrap();
    assert_ne!(Some(reload_connected(&core).await), on, "moved back");
    let sent = server.forward_requests().len();

    let again = core.handle.port_forward(pinned());
    let shown = until(&again, |s| s.state.is_finished()).await;
    assert!(ended_as(&shown, ForwardFailureKind::Refused), "{shown:?}");
    assert!(
        matches!(&shown.state, ForwardState::Failed(f) if f.message.contains("connection changed")),
        "refused for its slot, not for a missing connection: {shown:?}"
    );
    assert_eq!(shown.local_port, None, "it never listened");
    assert_eq!(
        server.forward_requests().len(),
        sent,
        "nothing reached the server"
    );
    assert!(other.forward_requests().is_empty());

    let fresh = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    listening(&fresh).await;
}

/// `WEB` deleted and created again under its name, with another uid.
fn recreate_web(server: &FakeApiServer) {
    let again = server.pod("demo", WEB).unwrap().sibling(WEB);
    server.replace_pod("demo", WEB, again);
}

fn ended_as(shown: &ForwardSnapshot, kind: ForwardFailureKind) -> bool {
    matches!(&shown.state, ForwardState::Failed(f) if f.kind == kind)
}

// A pod recreated under its name is another pod: no new connection reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_recreated_under_its_name_ends_the_forward() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _first = echoes(port).await;
    let opened = server.forward_requests().len();

    recreate_web(&server);
    let _second = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let shown = until(&forward, |s| s.state.is_finished()).await;
    assert!(
        ended_as(&shown, ForwardFailureKind::TargetGone),
        "{shown:?}"
    );
    assert_eq!(
        server.forward_requests().len(),
        opened,
        "nothing was opened"
    );
}

// The pod is replaced while its upgrade is on the way: the tunnel carries nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_replaced_during_the_upgrade_gets_no_bytes() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _first = echoes(port).await;

    let (fault, hold) = Fault::hold();
    server.inject(fault.subresource("portforward").times(1));
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    stream.write_all(b"ping").await.unwrap();
    tokio::time::timeout(WAIT, hold.reached())
        .await
        .expect("the upgrade reached the server");
    recreate_web(&server);
    hold.release();
    let shown = until(&forward, |s| s.state.is_finished()).await;
    assert!(
        ended_as(&shown, ForwardFailureKind::TargetGone),
        "{shown:?}"
    );
    let mut buf = [0; 4];
    let read = tokio::time::timeout(WAIT, stream.read(&mut buf))
        .await
        .expect("the connection ended");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

// A slice that still names a replaced pod's uid: the Service forward takes the pod that matches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_forward_skips_an_endpoint_of_a_replaced_pod() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    recreate_web(&server);
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Service("web".into()), 80));
    let port = listening(&forward).await;
    let _stream = echoes(port).await;
    let requests = server.forward_requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].path.contains(WEB), "{:?}", requests[0].path);
}

// A refused upgrade is sent once, whatever the status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_upgrade_is_not_sent_again() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    server.inject(Fault::status(503).subresource("portforward"));
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    until(&forward, |s| s.warning.is_some()).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(server.forward_requests().len(), 1);
}

// An error body that never ends is not read: the connection fails at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endless_error_body_is_not_read() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    server.inject(Fault::endless_error().subresource("portforward"));
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let mut updates = forward.updates();
    tokio::time::timeout(
        Duration::from_secs(3),
        wait_for(&mut updates, |s| s.warning.is_some()),
    )
    .await
    .expect("the refusal was seen without reading its body");
}

// A role without `create` on a server enforcing it: the forward says so and ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_requiring_create_ends_the_forward_as_forbidden() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    server.inject(Fault::forbidden_as("create").subresource("portforward"));
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 8080));
    let port = listening(&forward).await;
    let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let shown = until(&forward, |s| s.state.is_finished()).await;
    assert!(ended_as(&shown, ForwardFailureKind::Forbidden), "{shown:?}");
}

// A pod that is gone ends the forward, saying so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_pod_ends_the_forward_on_its_first_connection() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let forward = core
        .handle
        .port_forward(request(ForwardTarget::Pod("no-such-pod".into()), 8080));
    let port = listening(&forward).await;
    let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let shown = until(&forward, |s| s.state.is_finished()).await;
    assert!(
        matches!(&shown.state, ForwardState::Failed(f) if f.kind == ForwardFailureKind::TargetGone),
        "{shown:?}"
    );
}

/// Waits until the server has stopped receiving requests, then returns how many it has seen.
async fn settled(server: &FakeApiServer) -> usize {
    let mut seen = server.requests().len();
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let now = server.requests().len();
        if now == seen {
            return now;
        }
        seen = now;
    }
}

// covers UP-70, UP-73: a local port already in use, by a loopback or a wildcard listener, is
// refused before any request reaches the cluster, for a pod and for a Service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_in_use_is_refused_before_anything_reaches_the_cluster() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let loopback = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let wildcard = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let before = settled(&server).await;
    for taken in [
        loopback.local_addr().unwrap().port(),
        wildcard.local_addr().unwrap().port(),
    ] {
        for target in [
            ForwardTarget::Pod(WEB.into()),
            ForwardTarget::Service("web".into()),
        ] {
            let mut asked = request(target, 8080);
            asked.local_port = Some(taken);
            let forward = core.handle.port_forward(asked);
            let shown = until(&forward, |s| s.state.is_finished()).await;
            assert!(
                matches!(&shown.state, ForwardState::Failed(f) if f.kind == ForwardFailureKind::PortInUse),
                "{shown:?}"
            );
            assert_eq!(shown.local_port, None);
        }
    }
    let after = server.requests();
    assert_eq!(
        after.len(),
        before,
        "requests after the refusals: {:?}",
        &after[before.min(after.len())..]
    );
}

/// The remote ports the server was asked to forward, in order.
fn forwarded_ports(server: &FakeApiServer) -> Vec<String> {
    server
        .forward_requests()
        .into_iter()
        .filter_map(|r| {
            r.query
                .split('&')
                .find_map(|pair| pair.strip_prefix("ports=").map(str::to_owned))
        })
        .collect()
}

// covers UP-70, UP-73: a chosen port is the one that listens, and two ports of one pod are
// forwarded at once, each asking the cluster for its own remote port, the first connection
// staying alive after the second tunnel is up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_port_listens_and_two_ports_of_one_pod_work_together() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    // A probed port can be taken before the forward binds it, so a refusal tries a new one.
    let mut chosen = None;
    let mut first = None;
    for _ in 0..5 {
        let probe = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let mut asked = request(ForwardTarget::Pod(WEB.into()), 8080);
        asked.local_port = Some(port);
        let forward = core.handle.port_forward(asked);
        let shown = until(&forward, |s| s.state != ForwardState::Starting).await;
        if shown.state == ForwardState::Listening {
            assert_eq!(shown.local_port, Some(port));
            chosen = Some(port);
            first = Some(forward);
            break;
        }
        assert!(
            matches!(&shown.state, ForwardState::Failed(f) if f.kind == ForwardFailureKind::PortInUse),
            "{shown:?}"
        );
    }
    let (chosen, first) = (chosen.expect("a free port"), first.unwrap());
    let mut a = echoes(chosen).await;
    let second = core
        .handle
        .port_forward(request(ForwardTarget::Pod(WEB.into()), 9090));
    let other = listening(&second).await;
    assert_ne!(other, chosen);
    let mut b = echoes(other).await;
    assert_eq!(forwarded_ports(&server), ["8080", "9090"]);
    for stream in [&mut a, &mut b] {
        stream.write_all(b"pong").await.unwrap();
        let mut back = [0; 4];
        tokio::time::timeout(WAIT, stream.read_exact(&mut back))
            .await
            .expect("an answer")
            .unwrap();
        assert_eq!(&back, b"pong");
    }
    first.stop();
    second.stop();
}
