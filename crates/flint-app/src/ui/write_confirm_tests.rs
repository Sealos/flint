//! View tests for the write confirmation's flow, over a real review and a small local API server:
//! what Cancel and Confirm send, and that a write that started always reports back.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use flint_core::protection::WriteRefusal;
use flint_core::rollout_follow::{RolloutEnd, RolloutFailure};
use flint_core::write::{WriteError, WriteOutcome, WriteProposal, WriteTarget};
use flint_core::{ConnectionState, KindId};
use flint_e2e::fake_api::{
    CONTEXT, FakeApiServer, Fault, Gvr, Options, Rollouts, Verb, WriteRecord,
};
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::resource_actions_tests::{LocalApi, connected};
use crate::ui::registry;
use crate::ui::support_tests::{TestWorkspace, WAIT, kubeconfig_yaml, open_workspace_with};
use crate::ui::write_confirm;
use crate::ui::write_follow;
use crate::ui::write_notices::{self, Written};

/// Long enough for a second write, had one been sent, to reach the local server.
const SETTLE: Duration = Duration::from_millis(150);

/// What one open confirmation has done so far.
#[derive(Default)]
struct Flow {
    /// Times `begin` was asked.
    begun: Cell<usize>,
    /// Every result `on_done` was called with.
    done: RefCell<Vec<Result<WriteOutcome, WriteError>>>,
}

impl Flow {
    fn done_count(&self) -> usize {
        self.done.borrow().len()
    }

    /// The one result reported.
    fn result(&self) -> Result<WriteOutcome, WriteError> {
        let done = self.done.borrow();
        assert_eq!(done.len(), 1, "on_done runs exactly once: {done:?}");
        done[0].clone()
    }
}

fn web(api: &LocalApi) -> WriteTarget {
    WriteTarget {
        cluster: "kind-alpha".into(),
        server: Some(api.url.clone()),
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
        uid: Some("uid-web".to_owned()),
        resource_version: Some("7".to_owned()),
    }
}

fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.run_until_parked();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

/// Opens the confirmation of a real review of `proposal` on `web`. `begin` is what the caller's
/// claim answers.
async fn open(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    api: &LocalApi,
    proposal: WriteProposal,
    begin: bool,
) -> Rc<Flow> {
    open_on(cx, t, web(api), proposal, begin).await
}

/// Opens the confirmation of a real review of `proposal` on `target`.
async fn open_on(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    target: WriteTarget,
    proposal: WriteProposal,
    begin: bool,
) -> Rc<Flow> {
    let (core, names) = t
        .workspace
        .read_with(cx, |ws, cx| (ws.core(cx).clone(), ws.cluster_names(cx)));
    let review = core
        .review_write(target, proposal)
        .await
        .expect("the review");
    let flow = Rc::new(Flow::default());
    let (asked, finished) = (flow.clone(), flow.clone());
    cx.update_window(t.window, |_, window, cx| {
        write_confirm::open_noted(
            window,
            cx,
            core,
            review,
            &names,
            None,
            crate::ui::write_binding::ConnectionGuard::always(),
            None,
            move |_| {
                asked.begun.set(asked.begun.get() + 1);
                begin
            },
            |_, _| {},
            move |result, _| finished.done.borrow_mut().push(result),
        );
    })
    .unwrap();
    t.wait_for_element(cx, "write-confirm-description").await;
    draw(cx, t);
    flow
}

/// Waits for `on_done`, without a window: the one it opened in may have closed.
fn wait_done(cx: &mut TestAppContext, flow: &Flow) {
    let start = Instant::now();
    while flow.done_count() == 0 {
        assert!(start.elapsed() < WAIT, "on_done never ran");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }
    // A second write or a second report would land now.
    std::thread::sleep(SETTLE);
    cx.run_until_parked();
}

fn wait_patches(api: &LocalApi, wanted: usize) {
    let start = Instant::now();
    while api.patches() < wanted {
        assert!(start.elapsed() < WAIT, "{wanted} writes never arrived");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn assert_nothing_ran(cx: &mut TestAppContext, t: &TestWorkspace, api: &LocalApi, flow: &Flow) {
    std::thread::sleep(SETTLE);
    draw(cx, t);
    assert!(!t.has_dialog(cx), "the dialog closed");
    assert_eq!(flow.begun.get(), 0, "begin is not asked");
    assert_eq!(flow.done_count(), 0, "on_done is not called");
    assert_eq!(api.patches(), 0, "no write");
}

const SCALE: WriteProposal = WriteProposal::Scale { to: 5 };

/// The workspace connected to `api` on a protected cluster that is unlocked for now.
async fn connected_unlocked(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    api: &LocalApi,
) -> TestWorkspace {
    std::fs::write(dir.join("settings.toml"), "protect_local_clusters = true\n").unwrap();
    let url = api.url.clone();
    let t = open_workspace_with(cx, dir, move |dir, _| {
        let path = dir.join("kubeconfig");
        std::fs::write(&path, kubeconfig_yaml(&[("kind-alpha", &url)])).unwrap();
        vec![path]
    })
    .await;
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    core.unlock("kind-alpha", &api.url);
    t.activate(cx, "kind-alpha").await;
    t.wait_for_state(cx, "kind-alpha", |s| {
        matches!(s, ConnectionState::Connected(_))
    })
    .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered("kind-alpha")
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t
}

const ACT_PATH: &str = "/apis/apps/v1/namespaces/demo/deployments/act";

fn deployments() -> Gvr {
    Gvr::new("apps", "v1", "deployments")
}

/// The fake API server with a Deployment `act` of 2 replicas.
fn fake_api() -> FakeApiServer {
    fake_api_with(Options::default())
}

fn fake_api_with(options: Options) -> FakeApiServer {
    let server = FakeApiServer::start_blocking(options).unwrap();
    server.set_object(
        &deployments(),
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "act", "namespace": "demo", "uid": "uid-act",
                         "resourceVersion": "5000", "generation": 1},
            "spec": {"replicas": 2, "template": {"metadata": {}}},
        }),
    );
    server
}

/// `act` as it is live: the server sets its own `resourceVersion`.
fn act(server: &FakeApiServer) -> WriteTarget {
    let live = server
        .object(&deployments(), Some("demo"), "act")
        .expect("the workload");
    let version = live["metadata"]["resourceVersion"].as_str().unwrap();
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "act".to_owned(),
        uid: Some("uid-act".to_owned()),
        resource_version: Some(version.to_owned()),
    }
}

/// The workspace connected to the fake API server.
async fn connected_to_fake(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    server: &FakeApiServer,
) -> TestWorkspace {
    let t = open_workspace_with(cx, dir, |dir, _| {
        let path = dir.join("kubeconfig");
        server.write_kubeconfig(&path, Some("demo")).unwrap();
        vec![path]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
        .await;
    let model = t.model.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        model
            .read(cx)
            .discovered(CONTEXT)
            .is_some_and(|d| d.discovery.is_some())
    })
    .await;
    t
}

/// The text of the open confirmation, as drawn.
fn shown_confirmation(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    cx.update_window(t.window, |_, window, _| {
        window
            .find_all("write-confirm-description")
            .iter()
            .find_map(|e| e.label().map(str::to_owned))
    })
    .unwrap()
    .expect("the confirmation")
}

/// The one write the server received.
fn only_write(server: &FakeApiServer) -> WriteRecord {
    let writes = server.writes();
    assert_eq!(writes.len(), 1, "exactly one write: {writes:?}");
    writes[0].clone()
}

/// A confirmation of a real review, not in a dialog, so a test can run it again after its first
/// attempt ended, as a handler left in an old frame could.
async fn handler(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    api: &LocalApi,
    begin: bool,
) -> (Rc<Flow>, impl Fn(&mut gpui_kit::App) + 'static) {
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    let review = core
        .review_write(web(api), SCALE)
        .await
        .expect("the review");
    let flow = Rc::new(Flow::default());
    let (asked, finished) = (flow.clone(), flow.clone());
    let confirmed = write_confirm::confirmation(
        core,
        review,
        write_confirm::Following::default(),
        move |_| {
            asked.begun.set(asked.begun.get() + 1);
            begin
        },
        |_, _| {},
        move |result, _| finished.done.borrow_mut().push(result),
    );
    (flow, confirmed)
}

/// Runs `confirmed` again once its first attempt ended: nothing more may happen.
fn assert_runs_once(
    cx: &mut TestAppContext,
    api: &LocalApi,
    flow: &Flow,
    confirmed: &impl Fn(&mut gpui_kit::App),
) {
    let (begun, done, writes) = (flow.begun.get(), flow.done_count(), api.patches());
    cx.update(|cx| confirmed(cx));
    std::thread::sleep(SETTLE);
    cx.run_until_parked();
    assert_eq!(flow.begun.get(), begun, "begin is not asked again");
    assert_eq!(flow.done_count(), done, "on_done is not called again");
    assert_eq!(api.patches(), writes, "no second write");
}

// covers UP-53: Cancel and Escape send nothing, and report nothing.
#[gpui_kit::test]
async fn cancelling_sends_no_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, SCALE, true).await;
    t.click(cx, "cancel");
    assert_nothing_ran(cx, &t, &api, &flow);

    let flow = open(cx, &t, &api, SCALE, true).await;
    t.press(cx, "escape");
    assert_nothing_ran(cx, &t, &api, &flow);
}

// covers UP-53: Enter does not run an action that cannot be got back.
#[gpui_kit::test]
async fn enter_sends_no_delete(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, WriteProposal::Delete, true).await;
    t.press(cx, "enter");
    assert_nothing_ran(cx, &t, &api, &flow);
}

// covers UP-53: Confirm sends the reviewed write once, and reports it once.
#[gpui_kit::test]
async fn confirming_sends_exactly_one_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, SCALE, true).await;
    assert_eq!(api.patches(), 0, "nothing runs before Confirm");
    t.click(cx, "ok");
    wait_done(cx, &flow);

    assert_eq!(api.patches(), 1);
    assert_eq!(flow.begun.get(), 1);
    flow.result().expect("the write went through");
    draw(cx, &t);
    assert!(!t.has_dialog(cx));
}

// covers UP-53: Confirm sends the reviewed change to the reviewed object, and nothing before it.
#[gpui_kit::test]
async fn confirming_sends_the_reviewed_change_to_the_reviewed_object(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;

    let flow = open_on(cx, &t, act(&server), SCALE, true).await;
    assert!(server.writes().is_empty(), "nothing runs before Confirm");
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the write went through");

    let write = only_write(&server);
    assert_eq!(write.method.as_str(), "PATCH");
    assert_eq!(write.path, format!("{ACT_PATH}/scale"));
    assert_eq!(write.query, "fieldManager=flint");
    assert_eq!(write.content_type, "application/json-patch+json");
    assert_eq!(
        write.json(),
        Some(json!([
            {"op": "test", "path": "/metadata/uid", "value": "uid-act"},
            {"op": "test", "path": "/spec/replicas", "value": 2},
            {"op": "replace", "path": "/spec/replicas", "value": 5},
        ]))
    );
    assert_eq!(write.status, Some(200));
    let live = server.object(&deployments(), Some("demo"), "act");
    assert_eq!(live.unwrap()["spec"]["replicas"], 5);
}

// covers UP-53: Enter on Delete sends no mutating request of any method; Confirm then sends the
// one delete, bound to the reviewed uid.
#[gpui_kit::test]
async fn enter_on_delete_sends_no_mutating_request(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;

    let flow = open_on(cx, &t, act(&server), WriteProposal::Delete, true).await;
    t.press(cx, "enter");
    std::thread::sleep(SETTLE);
    draw(cx, &t);
    assert_eq!(flow.begun.get(), 0, "begin is not asked");
    assert_eq!(flow.done_count(), 0, "on_done is not called");
    let writes = server.writes();
    assert!(writes.is_empty(), "no mutating request: {writes:?}");
    assert!(server.object(&deployments(), Some("demo"), "act").is_some());

    if t.has_dialog(cx) {
        t.press(cx, "escape");
        draw(cx, &t);
    }
    let reviewed = act(&server).resource_version;
    let flow = open_on(cx, &t, act(&server), WriteProposal::Delete, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the delete went through");

    let write = only_write(&server);
    assert_eq!(write.method.as_str(), "DELETE");
    assert_eq!(write.path, ACT_PATH);
    assert!(!write.is_dry_run());
    assert_eq!(write.json().unwrap()["preconditions"]["uid"], "uid-act");
    assert_eq!(
        write.json().unwrap()["preconditions"]["resourceVersion"].as_str(),
        reviewed.as_deref(),
        "the delete is for the version reviewed"
    );
    assert!(server.object(&deployments(), Some("demo"), "act").is_none());
}

// covers UP-53: an object changed while its delete's confirmation was open, a status update too,
// is not deleted: Confirm sends no delete and reports a conflict, for a new review.
#[gpui_kit::test]
async fn a_delete_of_an_object_changed_since_review_sends_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;

    let flow = open_on(cx, &t, act(&server), WriteProposal::Delete, true).await;
    let mut changed = server.object(&deployments(), Some("demo"), "act").unwrap();
    changed["metadata"]["resourceVersion"] = json!("5999");
    changed["status"] = json!({"observedGeneration": 2});
    server.set_object(&deployments(), changed);
    t.click(cx, "ok");
    wait_done(cx, &flow);

    assert_eq!(flow.result(), Err(WriteError::Conflict));
    let writes = server.writes();
    assert!(
        writes.is_empty(),
        "no delete reached the server: {writes:?}"
    );
    assert!(server.object(&deployments(), Some("demo"), "act").is_some());
}

// covers UP-53: an apply whose reviewed object sets the workload's replicas to 0 says so, and
// Enter cancels it as on a scale to 0; an apply to another count keeps Enter.
#[gpui_kit::test]
async fn enter_cancels_an_apply_to_zero_replicas(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let live = server.object(&deployments(), Some("demo"), "act").unwrap();
    let apply = |replicas: u32| {
        let mut edited = live.clone();
        edited["spec"]["replicas"] = json!(replicas);
        WriteProposal::ApplyYaml {
            yaml: serde_saphyr::to_string(&edited).unwrap(),
        }
    };
    let default_cancels = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            crate::ui::confirm::shown(window, cx).map(|dialog| dialog.default_cancel)
        })
        .unwrap()
    };

    let flow = open_on(cx, &t, act(&server), apply(0), true).await;
    let text = shown_confirmation(cx, &t);
    assert!(text.contains(write_confirm::STOPS_WORKLOAD), "{text}");
    assert_eq!(default_cancels(cx), Some(true));
    t.press(cx, "enter");
    std::thread::sleep(SETTLE);
    draw(cx, &t);
    assert_eq!(flow.begun.get(), 0, "Enter does not apply it");
    let writes = server.writes();
    assert!(writes.iter().all(|w| w.is_dry_run()), "{writes:?}");
    if t.has_dialog(cx) {
        t.press(cx, "escape");
        draw(cx, &t);
    }

    let flow = open_on(cx, &t, act(&server), apply(3), true).await;
    let text = shown_confirmation(cx, &t);
    assert!(!text.contains(write_confirm::STOPS_WORKLOAD), "{text}");
    assert_eq!(default_cancels(cx), Some(false));
    t.click(cx, "cancel");
    draw(cx, &t);
    assert_eq!(flow.begun.get(), 0);
    let live = server.object(&deployments(), Some("demo"), "act").unwrap();
    assert_eq!(live["spec"]["replicas"], 2);
}

// covers UP-53: Confirm twice before the dialog redraws is still one write.
#[gpui_kit::test]
async fn confirming_twice_sends_one_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, SCALE, true).await;
    cx.update_window(t.window, |_, window, cx| {
        registry::dispatch("ui::Confirm", Value::Null, window, cx).unwrap();
        // The dialog may already be gone, and then nothing answers.
        let _ = registry::dispatch("ui::Confirm", Value::Null, window, cx);
    })
    .unwrap();
    wait_done(cx, &flow);

    assert_eq!(api.patches(), 1);
    assert_eq!(flow.begun.get(), 1);
    flow.result().expect("the write went through");
}

// covers UP-52, UP-53: a failed write is reported once and never sent again, even on a status a
// client's retry policy would retry.
#[gpui_kit::test]
async fn a_failed_write_is_reported_and_not_retried(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[503, 409]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, SCALE, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    assert_eq!(api.patches(), 1);
    let error = flow.result().expect_err("a server error");
    assert!(
        matches!(error, WriteError::Failed(_) | WriteError::Rejected(_)),
        "{error:?}"
    );

    draw(cx, &t);
    let flow = open(cx, &t, &api, SCALE, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    assert_eq!(api.patches(), 2);
    assert_eq!(flow.result(), Err(WriteError::Conflict));
}

// covers UP-54: confirming does not authorize: a cluster locked while the dialog is open refuses
// the write, and the refusal is reported.
#[gpui_kit::test]
async fn a_refused_write_is_reported_and_not_sent(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected_unlocked(cx, dir.path(), &api).await;
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());

    let flow = open(cx, &t, &api, SCALE, true).await;
    assert!(core.lock("kind-alpha"), "it was unlocked");
    t.click(cx, "ok");
    wait_done(cx, &flow);

    assert_eq!(api.patches(), 0, "the gate refused before any write");
    assert_eq!(
        flow.result(),
        Err(WriteError::Refused(WriteRefusal::Protected {
            cluster: "kind-alpha".to_owned()
        }))
    );
}

// covers UP-53: when `begin` says no (another write holds the object), nothing is sent, and the
// caller, which already knows, is not called.
#[gpui_kit::test]
async fn a_refused_begin_sends_no_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, SCALE, false).await;
    t.click(cx, "ok");
    std::thread::sleep(SETTLE);
    draw(cx, &t);

    assert_eq!(flow.begun.get(), 1);
    assert_eq!(flow.done_count(), 0);
    assert_eq!(api.patches(), 0);
}

// covers UP-53: a write still running when its window closes reports back, so its caller can
// release the object it claimed.
#[gpui_kit::test]
async fn a_write_reports_back_after_its_window_closed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;

    let flow = open(cx, &t, &api, SCALE, true).await;
    api.hold(true);
    t.click(cx, "ok");
    wait_patches(&api, 1);
    cx.update_window(t.window, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(flow.done_count(), 0, "it is still running");

    api.hold(false);
    wait_done(cx, &flow);
    assert_eq!(api.patches(), 1);
    flow.result().expect("the write went through");
}

// covers UP-52, UP-53: a confirmation runs once however its first attempt ended; only a new
// review can ask again.
#[gpui_kit::test]
async fn a_confirmation_runs_once_after_any_outcome(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[500, 409]);
    let t = connected(cx, dir.path(), &api).await;

    // `begin` said no.
    let (flow, confirmed) = handler(cx, &t, &api, false).await;
    cx.update(|cx| confirmed(cx));
    assert_eq!((flow.begun.get(), flow.done_count()), (1, 0));
    assert_runs_once(cx, &api, &flow, &confirmed);
    assert_eq!(api.patches(), 0);

    // The server failed it, then found a conflict, then took it.
    for writes in 1..=3 {
        let (flow, confirmed) = handler(cx, &t, &api, true).await;
        cx.update(|cx| confirmed(cx));
        wait_done(cx, &flow);
        assert_eq!(api.patches(), writes);
        assert_eq!(flow.result().is_ok(), writes == 3);
        assert_runs_once(cx, &api, &flow, &confirmed);
    }
}

// covers UP-54: a confirmation the gate refused does not run again once the cluster is unlocked.
#[gpui_kit::test]
async fn a_refused_confirmation_does_not_run_after_an_unlock(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected_unlocked(cx, dir.path(), &api).await;
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());

    let (flow, confirmed) = handler(cx, &t, &api, true).await;
    assert!(core.lock("kind-alpha"));
    cx.update(|cx| confirmed(cx));
    wait_done(cx, &flow);
    assert!(matches!(flow.result(), Err(WriteError::Refused(_))));

    core.unlock("kind-alpha", &api.url);
    assert_runs_once(cx, &api, &flow, &confirmed);
    assert_eq!(api.patches(), 0);
}

// covers UP-51: what a live object's marker says reaches the drawn confirmation, named when it
// can be read and as an unknown manager when it cannot, and nothing is written.
#[gpui_kit::test]
async fn a_marked_object_is_warned_about_in_the_dialog(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;

    for (marker, value, expected) in [
        (
            "kustomize.toolkit.fluxcd.io/name",
            "apps",
            "Managed by Flux: apps. This change will likely be reverted on the next sync.",
        ),
        (
            "argocd.argoproj.io/instance",
            "team/shop",
            "Managed by Argo CD: unknown application. This change will likely be reverted on \
             the next sync.",
        ),
    ] {
        let mut object = server.object(&deployments(), Some("demo"), "act").unwrap();
        object["metadata"]["labels"] = json!({marker: value});
        server.set_object(&deployments(), object);

        let flow = open_on(cx, &t, act(&server), SCALE, true).await;
        let text = shown_confirmation(cx, &t);
        assert!(text.starts_with(expected), "{text}");
        assert!(!text.contains("team/shop"), "{text}");
        t.click(cx, "cancel");
        draw(cx, &t);
        assert_eq!(flow.begun.get(), 0);
    }
    assert!(server.writes().is_empty());
}

// A reloaded edit's note is in its drawn confirmation, once, and the default button cancels it.
#[gpui_kit::test]
async fn a_reloaded_edit_says_what_it_overwrites(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let target = act(&server);
    let live = server.object(&deployments(), Some("demo"), "act").unwrap();
    let edit = || WriteProposal::ApplyYaml {
        yaml: serde_saphyr::to_string(&live).unwrap(),
    };
    let note = "1 field changed on the cluster: spec.replicas.";
    cx.update(|cx| write_confirm::set_edit_note(&target, Some(note.to_owned()), cx));

    let flow = open_on(cx, &t, target.clone(), edit(), true).await;
    let text = shown_confirmation(cx, &t);
    assert!(text.starts_with(note), "{text}");
    let default_cancels = cx
        .update_window(t.window, |_, window, cx| {
            crate::ui::confirm::shown(window, cx).map(|dialog| dialog.default_cancel)
        })
        .unwrap();
    assert_eq!(default_cancels, Some(true));
    t.click(cx, "cancel");
    draw(cx, &t);
    assert_eq!(flow.begun.get(), 0);

    let again = open_on(cx, &t, target, edit(), true).await;
    let text = shown_confirmation(cx, &t);
    assert!(!text.contains("spec.replicas"), "{text}");
    t.click(cx, "cancel");
    draw(cx, &t);
    assert_eq!(again.begun.get(), 0);
}

// covers UP-51: a Secret marked by an annotation is warned about in the drawn confirmation,
// without the annotation's value.
#[gpui_kit::test]
async fn a_marked_secret_is_warned_about_without_its_value(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let secrets = Gvr::core("secrets");
    server.set_object(
        &secrets,
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "creds", "namespace": "demo", "uid": "uid-creds",
                         "resourceVersion": "5001",
                         "annotations": {"argocd.argoproj.io/instance": "marker-value"}},
            "data": {},
        }),
    );
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let live = server.object(&secrets, Some("demo"), "creds").unwrap();
    let target = WriteTarget {
        kind: KindId::new("", "secrets"),
        name: "creds".to_owned(),
        uid: Some("uid-creds".to_owned()),
        resource_version: live["metadata"]["resourceVersion"]
            .as_str()
            .map(str::to_owned),
        ..act(&server)
    };

    let flow = open_on(cx, &t, target, WriteProposal::Delete, true).await;
    let text = shown_confirmation(cx, &t);
    assert!(
        text.starts_with("Managed by GitOps. This change will likely be reverted"),
        "{text}"
    );
    assert!(!text.contains("marker-value"), "{text}");
    t.click(cx, "cancel");
    draw(cx, &t);
    assert_eq!(flow.begun.get(), 0);
    assert!(server.writes().is_empty());
}

/// Says that the rollout of a write to `target` failed, as its follow does.
fn fail_rollout(cx: &mut TestAppContext, t: &TestWorkspace, target: &WriteTarget, done: &str) {
    cx.update(|cx| {
        let window = Some(t.window.window_id());
        let followed = write_follow::start(Written::of(target), done.to_owned(), window, cx);
        let why = RolloutFailure::Failed("it timed out progressing.".to_owned());
        write_follow::say_followed(&followed, &RolloutEnd::Failed(why), cx);
    });
    draw(cx, t);
}

/// What the notices kept say, the newest first, as drawn.
fn kept_rows(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    draw(cx, t);
    let kept = cx.update(|cx| write_notices::kept(cx));
    kept.into_iter()
        .map(|(id, text)| {
            let drawn = t.label(cx, ("write-notice", id));
            assert_eq!(drawn.as_deref(), Some(text.as_str()), "it is drawn");
            text
        })
        .collect()
}

// covers #1416: a write that goes through elsewhere neither removes nor covers a failed rollout's
// notice, which outlasts every timer; its Open and Dismiss name the object and its cluster, Tab
// reaches both and Enter works them.
#[gpui_kit::test]
async fn a_failed_rollout_stays_until_it_is_dismissed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api_with(Options {
        rollouts: Rollouts::Finished,
        ..Options::default()
    });
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let failed = WriteTarget {
        name: "checkout".to_owned(),
        ..act(&server)
    };
    fail_rollout(cx, &t, &failed, "Restart of demo/checkout requested.");
    let failure = "Deployment: Restart of demo/checkout requested. Rollout failed: it timed out \
                   progressing.";
    assert_eq!(kept_rows(cx, &t), [failure]);

    // A restart of another object that goes through, its rollout not followed.
    let flow = open_on(cx, &t, act(&server), WriteProposal::RolloutRestart, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the write went through");
    cx.update(|cx| write_follow::stop_in(t.window.window_id(), cx));
    let went = "Scaled demo/act.".to_owned();
    let done = write_confirm::Tone::Done;
    cx.update(|cx| write_confirm::show(went, done, Some(write_confirm::DONE_SHOWN), cx));
    assert_eq!(kept_rows(cx, &t), [failure]);
    let (id, _) = cx.update(|cx| write_notices::kept(cx)[0].clone());
    let (row, done) = cx
        .update_window(t.window, |_, window, _| {
            (
                window.find(("write-notice", id)).bounds(),
                window.find("write-done").bounds(),
            )
        })
        .unwrap();
    assert!(
        row.bottom() <= done.origin.y || done.bottom() <= row.origin.y,
        "{done:?} covers {row:?}"
    );
    cx.executor().advance_clock(Duration::from_secs(600));
    assert_eq!(kept_rows(cx, &t), [failure]);
    assert!(t.find(cx, "write-done").is_none(), "a success goes");

    let on = format!("Deployment demo/checkout on {CONTEXT}");
    let (open, dismiss) = (("write-notice-open", id), ("write-notice-dismiss", id));
    assert_eq!(t.label(cx, open), Some(format!("Open {on}")));
    assert_eq!(
        t.label(cx, dismiss),
        Some(format!("Dismiss the notice about {on}"))
    );
    t.focus_workspace(cx);
    let tab_to = |cx: &mut TestAppContext, id: (&'static str, u64)| {
        for _ in 0..24 {
            if t.find(cx, id).unwrap().focused() == Some(true) {
                return;
            }
            t.press(cx, "tab");
            draw(cx, &t);
        }
        panic!("Tab does not reach {id:?}");
    };
    tab_to(cx, open);
    t.press(cx, "tab");
    draw(cx, &t);
    assert_eq!(t.find(cx, dismiss).unwrap().focused(), Some(true));
    t.press(cx, "enter");
    assert_eq!(kept_rows(cx, &t), Vec::<String>::new());
}

// covers #1416: Open selects the object on its cluster, and refuses, saying why, once the cluster
// points at another server than the change was made on.
#[gpui_kit::test]
async fn a_write_notice_opens_its_object_on_its_server_only(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let elsewhere = WriteTarget {
        server: Some("https://other.example.invalid".to_owned()),
        ..act(&server)
    };
    fail_rollout(cx, &t, &elsewhere, "Scaled demo/act.");
    let open = |cx: &mut TestAppContext| {
        let (id, _) = cx.update(|cx| write_notices::kept(cx)[0].clone());
        t.click(cx, ("write-notice-open", id));
        draw(cx, &t);
    };
    open(cx);
    assert!(t.detail(cx).is_none());
    let refused = t.workspace.read_with(cx, |ws, _| ws.action_error.clone());
    assert_eq!(
        refused,
        Some(format!(
            "Can't open it: {CONTEXT} points at another server than the change was made on."
        ))
    );

    fail_rollout(cx, &t, &act(&server), "Scaled demo/act.");
    open(cx);
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).detail_view().is_some_and(|detail| {
            let object = detail.read(cx).object().clone();
            (object.kind.as_str(), &*object.name) == ("deployments.apps", "act")
        })
    })
    .await;
    assert_eq!(
        kept_rows(cx, &t).len(),
        2,
        "opening it keeps the notice, as does the other server's"
    );
}

// covers #1416: a change the cluster stored otherwise stays, and goes once the same object is
// written again; a write the cluster refused leaves it.
#[gpui_kit::test]
async fn an_altered_write_stays_until_its_object_is_written_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api_with(Options {
        revert_webhook: Some("/spec/replicas"),
        rollouts: Rollouts::Finished,
        ..Options::default()
    });
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let mut edited = server.object(&deployments(), Some("demo"), "act").unwrap();
    edited["spec"]["replicas"] = json!(5);
    let edit = WriteProposal::ApplyYaml {
        yaml: serde_saphyr::to_string(&edited).unwrap(),
    };
    let flow = open_on(cx, &t, act(&server), edit, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the write went through");
    let rows = kept_rows(cx, &t);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        rows[0].starts_with(&format!("Deployment: Sent to demo/act on {CONTEXT}, but ")),
        "{rows:?}"
    );
    cx.executor().advance_clock(Duration::from_secs(600));
    assert_eq!(kept_rows(cx, &t), rows);

    // Refused by the server: the object is not written.
    let flow = open_on(cx, &t, act(&server), SCALE, true).await;
    server.inject(
        Fault::forbidden()
            .on(&deployments())
            .subresource("scale")
            .verb(Verb::Other)
            .times(1),
    );
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect_err("the server refuses it");
    assert_eq!(kept_rows(cx, &t), rows);

    let flow = open_on(cx, &t, act(&server), SCALE, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the scale went through");
    assert_eq!(kept_rows(cx, &t), Vec::<String>::new());
}

// covers #1417: while a Secret is edited its notice says what data and stringData take; plain
// text typed under data that is base64 too is warned about at Review and in the confirmation,
// with no value in either.
#[gpui_kit::test]
async fn plain_text_under_a_secrets_data_is_warned_about(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let secrets = Gvr::core("secrets");
    server.set_object(
        &secrets,
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "creds", "namespace": "demo", "uid": "uid-creds",
                         "resourceVersion": "5001"},
            "data": {"token": "aHVudGVyMg=="},
        }),
    );
    let t = connected_to_fake(cx, dir.path(), &server).await;
    t.dispatch(
        cx,
        "workspace::OpenObject",
        json!({"kind": "secrets", "namespace": "demo", "name": "creds"}),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .detail_view()
            .is_some_and(|detail| detail.read(cx).can_start_edit())
    })
    .await;
    t.dispatch(cx, "detail::ShowYaml", Value::Null).unwrap();
    draw(cx, &t);
    let notice = t.label(cx, "detail-secret-yaml").unwrap();
    assert!(!notice.contains("base64"), "{notice}");
    t.dispatch(cx, "detail::EditYaml", Value::Null).unwrap();
    draw(cx, &t);
    let notice = t.label(cx, "detail-secret-yaml").unwrap();
    assert!(
        notice.contains("Put plain text under stringData; data takes base64."),
        "{notice}"
    );

    let editor = cx
        .update_window(t.window, |_, window, cx| {
            use gpui_kit::component::WindowExt as _;
            window.focused_input(cx)
        })
        .unwrap()
        .and_then(|input| input.as_editor().cloned())
        .expect("the YAML editor has focus");
    let mask = flint_core::secret_edit::MASK;
    let typed = editor.read_with(cx, |e, _| {
        let text = e.value().to_string();
        assert!(text.contains(mask), "{text}");
        text.replace(mask, "password")
    });
    cx.update_window(t.window, |_, window, cx| {
        editor.update(cx, |e, cx| e.replace_all(typed, window, cx));
    })
    .unwrap();
    t.dispatch(cx, "detail::ReviewYamlEdit", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "detail-secret-data").await;
    draw(cx, &t);
    let warning = "data \"token\" was read as base64: 6 bytes once decoded, which are not text.";
    let reviewed = t.label(cx, "detail-secret-data").unwrap();
    assert!(reviewed.starts_with(warning), "{reviewed}");
    t.dispatch(cx, "detail::ApplyYamlEdit", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "write-confirm-description").await;
    draw(cx, &t);
    let confirmation = shown_confirmation(cx, &t);
    assert!(confirmation.contains(warning), "{confirmation}");
    for text in [&reviewed, &confirmation] {
        assert!(!text.contains("password"), "{text}");
    }
    assert!(server.writes().iter().all(WriteRecord::is_dry_run));
}

/// Sends one key event: pressed, repeated while held, or let go.
fn key_event(cx: &mut TestAppContext, t: &TestWorkspace, key: &'static str, what: &str) {
    use gpui_kit::{InputEvent as _, KeyDownEvent, KeyUpEvent, Keystroke};
    let keystroke = Keystroke::parse(key).unwrap();
    let event = match what {
        "up" => KeyUpEvent { keystroke }.to_platform_input(),
        what => KeyDownEvent {
            keystroke,
            is_held: what == "repeat",
            prefer_character_input: false,
        }
        .to_platform_input(),
    };
    cx.update_window(t.window, |_, window, cx| window.dispatch_event(event, cx))
        .unwrap();
    draw(cx, t);
}

// covers #1404: a confirmation that opens by itself over a focused terminal is confirmed neither by
// a Space or Enter that was down already, repeated and let go, nor by one pressed right after it
// was drawn; later one confirms it. Escape and the mouse answer at once.
#[gpui_kit::test]
async fn a_key_meant_for_a_terminal_confirms_no_write(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let api = LocalApi::start(&[]);
    let t = connected(cx, dir.path(), &api).await;
    let _shell = crate::ui::support_tests::open_fake_shell(cx, &t);
    draw(cx, &t);
    let mut sent = 0;
    for key in ["space", "enter"] {
        // Down in the terminal before the dialog, repeated and let go long after it was drawn.
        key_event(cx, &t, key, "down");
        let flow = open(cx, &t, &api, SCALE, true).await;
        cx.executor().advance_clock(Duration::from_secs(2));
        key_event(cx, &t, key, "repeat");
        key_event(cx, &t, key, "up");
        assert_eq!(flow.begun.get(), 0, "{key}: held from before");
        assert!(t.has_confirmation(cx), "{key}: it stays open");
        t.press(cx, "escape");
        draw(cx, &t);

        // The next key typed, pressed just after the dialog was drawn, then held.
        let flow = open(cx, &t, &api, SCALE, true).await;
        cx.executor().advance_clock(Duration::from_millis(400));
        key_event(cx, &t, key, "down");
        assert_eq!(flow.begun.get(), 0, "{key}: pressed too early");
        cx.executor().advance_clock(Duration::from_secs(2));
        key_event(cx, &t, key, "repeat");
        key_event(cx, &t, key, "up");
        assert_eq!(flow.begun.get(), 0, "{key}: pressed too early, then held");
        assert_eq!(api.patches(), sent);

        // Pressed for this dialog.
        crate::ui::confirm_keys::settle(cx, t.window);
        key_event(cx, &t, key, "down");
        key_event(cx, &t, key, "up");
        wait_done(cx, &flow);
        sent += 1;
        assert_eq!((flow.begun.get(), api.patches()), (1, sent), "{key}");
        draw(cx, &t);
    }
    // Escape and a click answer the frame they see.
    let flow = open(cx, &t, &api, SCALE, true).await;
    t.press(cx, "escape");
    draw(cx, &t);
    assert!(!t.has_confirmation(cx));
    assert_eq!(flow.begun.get(), 0);
    let flow = open(cx, &t, &api, SCALE, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    assert_eq!(api.patches(), sent + 1);
}

// covers #1416: a write that goes through on a context pointed at another server since does not
// clear what happened on the server before.
#[gpui_kit::test]
async fn a_write_on_another_server_keeps_the_notice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api_with(Options {
        rollouts: Rollouts::Finished,
        ..Options::default()
    });
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let before = WriteTarget {
        server: Some("https://before.example.invalid".to_owned()),
        ..act(&server)
    };
    fail_rollout(cx, &t, &before, "Scaled demo/act.");
    let rows = kept_rows(cx, &t);
    let flow = open_on(cx, &t, act(&server), SCALE, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the scale went through");
    assert_eq!(kept_rows(cx, &t), rows);
}

// covers #1416: Trigger Now creates a Job and writes nothing of its CronJob, so it keeps the
// notice of an earlier write to that.
#[gpui_kit::test]
async fn a_trigger_keeps_its_cron_jobs_notice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api_with(Options {
        accept_creates: true,
        ..Options::default()
    });
    let cron_jobs = Gvr::new("batch", "v1", "cronjobs");
    server.set_object(
        &cron_jobs,
        json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "nightly", "namespace": "demo", "uid": "uid-nightly",
                         "resourceVersion": "500"},
            "spec": {
                "schedule": "0 3 * * *",
                "concurrencyPolicy": "Forbid",
                "jobTemplate": {"spec": {"template": {"spec": {
                    "restartPolicy": "Never",
                    "containers": [{"name": "report", "image": "busybox"}],
                }}}},
            },
        }),
    );
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let nightly = WriteTarget {
        kind: KindId::new("batch", "cronjobs"),
        name: "nightly".to_owned(),
        uid: None,
        resource_version: None,
        ..act(&server)
    };
    fail_rollout(cx, &t, &nightly, "Suspended demo/nightly.");
    let rows = kept_rows(cx, &t);
    // A Job the cluster stored otherwise is named itself, not as its CronJob.
    let core = t.workspace.read_with(cx, |ws, cx| ws.core(cx).clone());
    let review = core
        .review_write(nightly.clone(), WriteProposal::TriggerNow)
        .await
        .expect("the review");
    let altered = flint_core::write::Stored::Altered("the cluster changed it".to_owned());
    let (said, _) = write_confirm::done_text(review.target(), review.action(), &altered);
    assert!(
        said.starts_with("Sent to demo/nightly-manual-")
            && said.ends_with(&format!(" on {CONTEXT}, but the cluster changed it.")),
        "{said}"
    );
    let flow = open_on(cx, &t, nightly, WriteProposal::TriggerNow, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect("the Job was created");
    assert_eq!(kept_rows(cx, &t), rows);
}

// covers #1416: past five notices the newest are drawn and the rest counted, until Show All;
// Dismiss All takes them all down. Tab reaches those controls and the followed rollouts' Stop all.
#[gpui_kit::test]
async fn many_notices_fold_and_dismiss_together(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api();
    let t = connected_to_fake(cx, dir.path(), &server).await;
    for n in 0..7 {
        let on = WriteTarget {
            name: format!("web-{n}"),
            ..act(&server)
        };
        fail_rollout(cx, &t, &on, &format!("Scaled demo/web-{n}."));
    }
    let drawn = |cx: &mut TestAppContext| {
        draw(cx, &t);
        let kept = cx.update(|cx| write_notices::kept(cx));
        let shown = |cx: &mut TestAppContext, id| t.find(cx, ("write-notice", id)).is_some();
        kept.into_iter().filter(|(id, _)| shown(cx, *id)).count()
    };
    assert_eq!(drawn(cx), 5);
    assert_eq!(
        t.label(cx, "write-notices-more").as_deref(),
        Some("2 more did not end well.")
    );
    cx.update(|cx| {
        for name in ["one", "two"] {
            let on = WriteTarget {
                name: name.to_owned(),
                ..act(&server)
            };
            let window = Some(t.window.window_id());
            write_follow::start(Written::of(&on), format!("Scaled {name}."), window, cx);
        }
    });
    draw(cx, &t);
    t.focus_workspace(cx);
    let mut reached = Vec::new();
    for _ in 0..40 {
        t.press(cx, "tab");
        for id in [
            "write-notices-toggle",
            "write-notices-dismiss-all",
            "write-stop-following-all",
        ] {
            if t.find(cx, id).is_some_and(|e| e.focused() == Some(true)) && !reached.contains(&id) {
                reached.push(id);
            }
        }
    }
    assert_eq!(
        reached,
        [
            "write-notices-toggle",
            "write-notices-dismiss-all",
            "write-stop-following-all"
        ]
    );
    t.dispatch(cx, "workspace::ToggleWriteNotices", Value::Null)
        .unwrap();
    assert_eq!(drawn(cx), 7);
    t.dispatch(cx, "workspace::DismissWriteNotices", Value::Null)
        .unwrap();
    assert_eq!(drawn(cx), 0);
    assert!(t.find(cx, "write-notices-more").is_none());
}

// covers #1416: a newer write the cluster refuses leaves the rollout of the one before followed,
// so its failure is still told; one that goes through takes its place.
#[gpui_kit::test]
async fn a_refused_write_keeps_the_earlier_follow(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_api_with(Options {
        rollouts: Rollouts::Started,
        ..Options::default()
    });
    let t = connected_to_fake(cx, dir.path(), &server).await;
    let written = Written::of(&act(&server));
    let earlier = cx.update(|cx| {
        let window = Some(t.window.window_id());
        write_follow::start(written, "Restarted demo/act.".to_owned(), window, cx)
    });
    let failed = RolloutEnd::Failed(RolloutFailure::Failed("it gave up.".to_owned()));
    server.inject(
        Fault::forbidden()
            .on(&deployments())
            .subresource("scale")
            .verb(Verb::Other)
            .times(1),
    );
    let flow = open_on(cx, &t, act(&server), SCALE, true).await;
    t.click(cx, "ok");
    wait_done(cx, &flow);
    flow.result().expect_err("the server refuses it");
    assert!(cx.update(|cx| write_follow::is_following(cx)));
    cx.update(|cx| write_follow::say_followed(&earlier, &failed, cx));
    assert_eq!(kept_rows(cx, &t).len(), 1, "its failure is told");
}
