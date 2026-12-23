//! What the main area says while the selected cluster is connecting or waiting to try again.

use std::time::{Duration, Instant};

use flint_core::kubeconfig::ContextInfo;
use flint_core::{ClusterSummary, ConnectionProgress, RunningSignIn, SignInWait, display};
use gpui_kit::component::button::Button;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::*;

use super::connection_route::route_text;
use super::registry::{self, CancelConnection};
use super::workspace::server_text;

/// How long a connection runs before showing its elapsed time (and the notice over an open view).
const DETAIL_AFTER: Duration = Duration::from_secs(5);

/// `12s`, or `3m 05s` from a minute on.
fn elapsed_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

/// The line for an attempt under way, once it has run for [`DETAIL_AFTER`]. The server is
/// sanitized and kept on one line, since it comes from a kubeconfig.
fn connecting_text(server: Option<&str>, elapsed: Duration) -> Option<String> {
    (elapsed >= DETAIL_AFTER).then(|| {
        format!(
            "Connecting to {} · {}",
            display::single_line(&server_text(server)),
            elapsed_text(elapsed)
        )
    })
}

/// The connecting screen's own line: `Connecting to <server>…` for the first [`DETAIL_AFTER`],
/// then `Connecting to <server> · <elapsed>`. The server is sanitized and kept on one line, since
/// it comes from a kubeconfig.
fn connecting_label(server: Option<&str>, elapsed: Option<Duration>) -> String {
    elapsed
        .and_then(|elapsed| connecting_text(server, elapsed))
        .unwrap_or_else(|| {
            format!(
                "Connecting to {}…",
                display::single_line(&server_text(server))
            )
        })
}

/// What the connecting screen says, a line each.
#[derive(Debug, PartialEq, Eq)]
struct ConnectingLines {
    /// [`connecting_label`], whatever holds the attempt up.
    status: String,
    /// What it waits for before the server is asked: another sign-in, at once, or its own sign-in
    /// command, from [`DETAIL_AFTER`] on.
    wait: Option<String>,
    /// The way to the server ([`route_text`]), from [`DETAIL_AFTER`] on.
    route: Option<String>,
}

fn connecting_lines(
    info: &ContextInfo,
    progress: Option<&ConnectionProgress>,
    waiting: Option<&str>,
    elapsed: Option<Duration>,
) -> ConnectingLines {
    let slow = elapsed.is_some_and(|elapsed| elapsed >= DETAIL_AFTER);
    let command = progress
        .and_then(|progress| progress.sign_in.as_ref())
        .filter(|_| slow)
        .map(sign_in_command_phrase);
    ConnectingLines {
        status: connecting_label(info.server.as_deref(), elapsed),
        wait: waiting.or(command.as_deref()).map(sign_in_wait_text),
        route: slow.then(|| route_text(info)).flatten(),
    }
}

/// What an attempt says while its own sign-in command runs, lowercase. The command is named by its
/// program alone, which comes from a kubeconfig, so it is kept on one line.
fn sign_in_command_phrase(command: &RunningSignIn) -> String {
    match &command.program {
        Some(program) => format!(
            "waiting for the sign-in command {} to finish",
            display::single_line(program)
        ),
        None => "waiting for the sign-in command to finish".to_owned(),
    }
}

/// What `cluster`'s sign-in says while it waits, lowercase: for another cluster's sign-in (whose
/// name comes from a kubeconfig, so it is kept on one line), for its own earlier one, or for
/// background sign-ins already going.
pub(super) fn sign_in_wait_phrase(cluster: &str, wait: &SignInWait) -> String {
    match wait {
        SignInWait::Behind(holder) if holder == cluster => {
            "waiting for its earlier sign-in to finish".to_owned()
        }
        SignInWait::Behind(holder) => {
            format!(
                "waiting for the sign-in of {}",
                display::single_line(holder)
            )
        }
        SignInWait::Background => "waiting for background sign-ins to finish".to_owned(),
    }
}

/// A [`sign_in_wait_phrase`] as a line of its own.
pub(super) fn sign_in_wait_text(phrase: &str) -> String {
    let mut chars = phrase.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The one line for an attempt under way over an open view: at once while its sign-in waits
/// (`waiting`, a [`sign_in_wait_phrase`]), and once it has run for [`DETAIL_AFTER`] its server and
/// time, with what it waits for.
fn attempt_text(
    server: Option<&str>,
    progress: Option<&ConnectionProgress>,
    waiting: Option<&str>,
    elapsed: Option<Duration>,
) -> Option<String> {
    let Some(connecting) = elapsed.and_then(|elapsed| connecting_text(server, elapsed)) else {
        return waiting.map(sign_in_wait_text);
    };
    let command = progress
        .and_then(|progress| progress.sign_in.as_ref())
        .map(sign_in_command_phrase);
    Some(match waiting.or(command.as_deref()) {
        Some(phrase) => format!("{connecting} · {phrase}"),
        None => connecting,
    })
}

/// The line for a failure with an automatic retry waiting. Rounded up, so it never reads 0s
/// before the retry has started.
fn retry_text(progress: &ConnectionProgress, now: Instant) -> Option<String> {
    let left = progress.next_retry?.saturating_duration_since(now);
    let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    Some(format!(
        "Retrying in {} · retry {}",
        elapsed_text(Duration::from_secs(seconds)),
        progress.retries
    ))
}

fn cancel_button() -> impl IntoElement {
    Button::new("connection-cancel")
        .xsmall()
        .outline()
        .label("Cancel")
        .on_click(registry::on_click(CancelConnection))
}

/// The main area while the selected cluster connects. Its Cancel also ends a wait for the
/// sign-in slot (`waiting_for`, a [`sign_in_wait_phrase`]).
pub(super) fn connecting(
    cluster: &ClusterSummary,
    progress: Option<&ConnectionProgress>,
    waiting_for: Option<&str>,
    theme: &Theme,
) -> AnyElement {
    let elapsed = progress.map(|progress| progress.since.elapsed());
    let lines = connecting_lines(&cluster.info, progress, waiting_for, elapsed);
    let more = |id: &'static str, text: String| {
        div()
            .id(id)
            .aria_label(text.clone())
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(text)
            .test_support()
    };
    v_flex()
        .gap_2()
        .items_center()
        .max_w(px(640.))
        .child(
            h_flex()
                .id("connection-status")
                .aria_label(lines.status.clone())
                .gap_2()
                .items_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child(lines.status)
                .test_support(),
        )
        .children(lines.wait.map(|wait| more("connection-wait", wait)))
        .children(lines.route.map(|route| more("connection-route", route)))
        .child(cancel_button())
        .into_any_element()
}

/// A line above a view that stays open while the selected cluster connects, once there is
/// something to say.
pub(super) fn connecting_notice(
    cluster: &ClusterSummary,
    progress: Option<&ConnectionProgress>,
    waiting_for: Option<&str>,
    theme: &Theme,
) -> Option<AnyElement> {
    let elapsed = progress.map(|progress| progress.since.elapsed());
    let server = cluster.info.server.as_deref();
    let text = attempt_text(server, progress, waiting_for, elapsed)?;
    Some(
        h_flex()
            .px_3()
            .py_1()
            .gap_2()
            .items_center()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(text),
            )
            .child(cancel_button())
            .into_any_element(),
    )
}

/// The waiting retry under a failure, with its Cancel, if one is waiting.
pub(super) fn retry_notice(
    progress: Option<&ConnectionProgress>,
    theme: &Theme,
) -> Option<AnyElement> {
    let text = retry_text(progress?, Instant::now())?;
    Some(
        h_flex()
            .pt_1()
            .gap_2()
            .items_center()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(text),
            )
            .child(cancel_button())
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use flint_core::kubeconfig::ContextInfo;
    use flint_core::{ConnectionProgress, ConnectionState, ProxySource, RunningSignIn, SignInWait};
    use gpui_kit::TestAppContext;

    use super::super::support_tests::open_workspace;
    use super::{
        attempt_text, connecting_label, connecting_lines, connecting_text, elapsed_text,
        retry_text, sign_in_wait_phrase,
    };

    fn progress(now: Instant, next_retry: Option<Duration>) -> ConnectionProgress {
        ConnectionProgress {
            cluster: "prod".into(),
            generation: 1,
            since: now,
            retries: 3,
            next_retry: next_retry.map(|wait| now + wait),
            sign_in: None,
        }
    }

    #[test]
    fn the_server_and_time_appear_after_five_seconds() {
        let server = Some("https://user:secret@example.test:6443/");
        assert_eq!(connecting_text(server, Duration::from_millis(4_999)), None);
        let text = connecting_text(server, Duration::from_secs(5)).unwrap();
        assert_eq!(text, "Connecting to https://example.test:6443 · 5s");
    }

    // A sign-in waiting for another cluster's says whose at once, on one line; one waiting for
    // background sign-ins or its own earlier one says that.
    #[test]
    fn a_wait_for_another_sign_in_names_it_at_once() {
        let now = Instant::now();
        let started = progress(now, None);
        let server = Some("https://example.test:6443");
        let phrase = |wait| sign_in_wait_phrase("sel", &wait);
        let at = |seconds| Some(Duration::from_secs(seconds));
        assert_eq!(attempt_text(server, Some(&started), None, at(0)), None);
        let other = phrase(SignInWait::Behind("eks\nprod".into()));
        assert_eq!(
            attempt_text(server, Some(&started), Some(&other), at(0)).as_deref(),
            Some("Waiting for the sign-in of eks\\u{a}prod")
        );
        assert_eq!(
            attempt_text(server, Some(&started), Some(&other), at(12)).as_deref(),
            Some(
                "Connecting to https://example.test:6443 · 12s · waiting for the sign-in of \
                 eks\\u{a}prod"
            )
        );
        let background = phrase(SignInWait::Background);
        assert_eq!(
            attempt_text(server, None, Some(&background), None).as_deref(),
            Some("Waiting for background sign-ins to finish")
        );
        assert_eq!(
            phrase(SignInWait::Behind("sel".into())),
            "waiting for its earlier sign-in to finish"
        );
    }

    #[test]
    fn a_long_wait_reads_in_minutes() {
        assert_eq!(elapsed_text(Duration::from_secs(59)), "59s");
        assert_eq!(elapsed_text(Duration::from_secs(185)), "3m 05s");
    }

    #[test]
    fn the_retry_countdown_rounds_up() {
        let now = Instant::now();
        let waiting = progress(now, Some(Duration::from_millis(7_200)));
        assert_eq!(
            retry_text(&waiting, now).as_deref(),
            Some("Retrying in 8s · retry 3")
        );
    }

    #[test]
    fn no_waiting_retry_shows_nothing() {
        let now = Instant::now();
        assert_eq!(retry_text(&progress(now, None), now), None);
    }

    #[test]
    fn the_connecting_screen_names_the_server_at_once() {
        let server = Some("https://user:secret@example.test:6443/");
        assert_eq!(
            connecting_label(server, None),
            "Connecting to https://example.test:6443…"
        );
        assert_eq!(
            connecting_label(server, Some(Duration::ZERO)),
            "Connecting to https://example.test:6443…"
        );
        assert_eq!(
            connecting_label(server, Some(Duration::from_millis(4_999))),
            "Connecting to https://example.test:6443…"
        );
        assert_eq!(
            connecting_label(server, Some(Duration::from_secs(5))),
            "Connecting to https://example.test:6443 · 5s"
        );
    }

    fn proxied() -> ContextInfo {
        ContextInfo {
            name: "sel".into(),
            cluster: None,
            user: None,
            namespace: None,
            server: Some("https://user:secret@example.test:6443/".into()),
            proxy_url: Some("http://proxy.example:3128#00ff".into()),
            proxy_source: Some(ProxySource::Settings),
            source: "/kubeconfig".into(),
        }
    }

    // covers UP-03: a connection queued behind another sign-in still names its own server at once,
    // and its time and the way there after five seconds, beside what it waits for.
    #[test]
    fn a_queued_connection_keeps_its_server_and_time() {
        let started = progress(Instant::now(), None);
        let other = sign_in_wait_phrase("sel", &SignInWait::Behind("eks\nprod".into()));
        let lines = |seconds| {
            let elapsed = Some(Duration::from_secs(seconds));
            connecting_lines(&proxied(), Some(&started), Some(&other), elapsed)
        };
        let first = lines(0);
        assert_eq!(first.status, "Connecting to https://example.test:6443…");
        let wait = "Waiting for the sign-in of eks\\u{a}prod";
        assert_eq!(first.wait.as_deref(), Some(wait));
        assert_eq!(first.route, None);
        let later = lines(65);
        assert_eq!(
            later.status,
            "Connecting to https://example.test:6443 · 1m 05s"
        );
        assert_eq!(later.wait.as_deref(), Some(wait));
        assert_eq!(
            later.route.as_deref(),
            Some("Via http://proxy.example:3128 (from Flint's settings)")
        );
    }

    // covers UP-03, UP-04: a sign-in command that takes long is named as what the attempt waits
    // for, so the server is not taken for slow.
    #[test]
    fn a_slow_sign_in_command_is_named() {
        let mut signing_in = progress(Instant::now(), None);
        signing_in.sign_in = Some(RunningSignIn {
            program: Some("aws\nx".into()),
        });
        let wait = |progress: &ConnectionProgress, seconds| {
            let elapsed = Some(Duration::from_secs(seconds));
            connecting_lines(&proxied(), Some(progress), None, elapsed).wait
        };
        // Most answer at once: naming it then would only flicker.
        assert_eq!(wait(&signing_in, 4), None);
        assert_eq!(
            wait(&signing_in, 5).as_deref(),
            Some("Waiting for the sign-in command aws\\u{a}x to finish")
        );
        signing_in.sign_in = Some(RunningSignIn { program: None });
        assert_eq!(
            wait(&signing_in, 5).as_deref(),
            Some("Waiting for the sign-in command to finish")
        );
        assert_eq!(wait(&progress(Instant::now(), None), 5), None);
    }

    // covers UP-03: the connecting screen draws what the attempt waits for and the way there, each on
    // a line of its own, once it has run for a while.
    #[gpui_kit::test]
    async fn a_slow_attempt_draws_its_wait_and_its_route(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        t.activate(cx, "kind-alpha").await;
        t.wait_for_state(cx, "kind-alpha", |s| {
            matches!(s, ConnectionState::Connecting)
        })
        .await;
        assert!(t.find(cx, "connection-wait").is_none());
        assert!(t.find(cx, "connection-route").is_none());
        t.stop_core_events(cx);
        let generation = t.model.read_with(cx, |model, _| {
            model
                .active_cluster()
                .map_or(0, |cluster| cluster.generation)
        });
        let since = Instant::now()
            .checked_sub(Duration::from_secs(12))
            .expect("the machine has been up for longer");
        t.feed(
            cx,
            flint_core::Event::ConnectionProgress(Some(ConnectionProgress {
                cluster: "kind-alpha".into(),
                generation,
                sign_in: Some(RunningSignIn {
                    program: Some("aws".into()),
                }),
                ..progress(since, None)
            })),
        );
        assert_eq!(
            t.label(cx, "connection-wait").as_deref(),
            Some("Waiting for the sign-in command aws to finish")
        );
        assert_eq!(
            t.label(cx, "connection-route").as_deref(),
            Some("Direct connection, no proxy")
        );
    }

    // #1335: Cancel and the target server are on the connecting screen as soon as Connect starts,
    // without waiting for DETAIL_AFTER.
    #[gpui_kit::test]
    async fn cancel_is_present_immediately_after_connect(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        t.activate(cx, "kind-alpha").await;
        t.wait_for_state(cx, "kind-alpha", |s| {
            matches!(s, ConnectionState::Connecting)
        })
        .await;

        assert_eq!(
            t.label(cx, "connection-status").as_deref(),
            Some(format!("Connecting to {}…", t.server).as_str()),
        );
        assert_eq!(t.label(cx, "connection-cancel").as_deref(), Some("Cancel"));
        // Nothing is discovered before the server answered.
        assert_eq!(t.label(cx, "nav-status").as_deref(), Some("Connecting…"));

        t.click(cx, "connection-cancel");
        t.wait_for_state(cx, "kind-alpha", |s| {
            matches!(s, ConnectionState::Failed(_))
        })
        .await;
    }
}
