//! What the main area says while the selected cluster is connecting or waiting to try again.

use std::time::{Duration, Instant};

use flint_core::{ClusterSummary, ConnectionProgress, SignInWait, display};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::*;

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

/// The line on the connecting screen: the sign-in wait if one is holding it up, else
/// [`connecting_label`].
fn connecting_screen_text(
    server: Option<&str>,
    progress: Option<&ConnectionProgress>,
    waiting: Option<&str>,
) -> String {
    match waiting {
        Some(phrase) => sign_in_wait_text(phrase),
        None => connecting_label(server, progress.map(|p| p.since.elapsed())),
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

/// The line for an attempt under way: at once while its sign-in waits (`waiting`, a
/// [`sign_in_wait_phrase`]), else once it has run for [`DETAIL_AFTER`].
fn attempt_text(
    server: Option<&str>,
    progress: Option<&ConnectionProgress>,
    waiting: Option<&str>,
) -> Option<String> {
    match waiting {
        Some(phrase) => Some(sign_in_wait_text(phrase)),
        None => connecting_text(server, progress?.since.elapsed()),
    }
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
        .small()
        .ghost()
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
    let detail = connecting_screen_text(cluster.info.server.as_deref(), progress, waiting_for);
    v_flex()
        .gap_2()
        .items_center()
        .max_w(px(640.))
        .child(
            h_flex()
                .id("connection-status")
                .aria_label(detail.clone())
                .gap_2()
                .items_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child(detail)
                .test_support(),
        )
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
    let text = attempt_text(cluster.info.server.as_deref(), progress, waiting_for)?;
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

    use flint_core::{ConnectionProgress, ConnectionState, SignInWait};
    use gpui_kit::TestAppContext;

    use super::super::support_tests::open_workspace;
    use super::{
        attempt_text, connecting_label, connecting_screen_text, connecting_text, elapsed_text,
        retry_text, sign_in_wait_phrase,
    };

    fn progress(now: Instant, next_retry: Option<Duration>) -> ConnectionProgress {
        ConnectionProgress {
            cluster: "prod".into(),
            generation: 1,
            since: now,
            retries: 3,
            next_retry: next_retry.map(|wait| now + wait),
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
        assert_eq!(attempt_text(server, Some(&started), None), None);
        let other = phrase(SignInWait::Behind("eks\nprod".into()));
        assert_eq!(
            attempt_text(server, Some(&started), Some(&other)).as_deref(),
            Some("Waiting for the sign-in of eks\\u{a}prod")
        );
        let background = phrase(SignInWait::Background);
        assert_eq!(
            attempt_text(server, None, Some(&background)).as_deref(),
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

        let started = progress(Instant::now(), None);
        assert_eq!(
            connecting_screen_text(server, Some(&started), None),
            "Connecting to https://example.test:6443…"
        );
        let other = sign_in_wait_phrase("sel", &SignInWait::Behind("eks\nprod".into()));
        assert_eq!(
            connecting_screen_text(server, Some(&started), Some(&other)),
            "Waiting for the sign-in of eks\\u{a}prod"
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

        t.click(cx, "connection-cancel");
        t.wait_for_state(cx, "kind-alpha", |s| {
            matches!(s, ConnectionState::Failed(_))
        })
        .await;
    }
}
