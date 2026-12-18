//! One app-wide status item, independent of the lifetime of any window. GPUI has no
//! status item API. Native callbacks only send menu choices back to the GPUI thread.

use flint_core::keep_watching::KeepWatching;
use gpui_kit::{App, Entity};

use super::clusters::{ClustersModel, ProblemBadge, problem_count_label};
use super::{alert_center, background, registry};
use crate::notifications::distinct_labels;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Icon {
    Watching,
    Warning,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct State {
    icon: Icon,
    count: String,
    summary: String,
    sign_in: Vec<String>,
}

#[cfg(any(target_os = "macos", test))]
fn rebuild_sign_in_rows(previous: &[String], next: &State) -> bool {
    previous != next.sign_in
}

fn state(
    watching: usize,
    problems: impl Iterator<Item = ProblemBadge>,
    sign_in: Vec<String>,
) -> Option<State> {
    if watching == 0 {
        return None;
    }
    let mut total = ProblemBadge::default();
    for badge in problems {
        total.critical += badge.critical;
        total.warning += badge.warning;
        total.incomplete |= badge.incomplete;
    }
    let (icon, severity) = if total.critical > 0 {
        (Icon::Critical, "Critical")
    } else if total.warning > 0 {
        (Icon::Warning, "Warning")
    } else {
        (Icon::Watching, "Watching")
    };
    let qualifier = if total.incomplete { "at least " } else { "" };
    Some(State {
        icon,
        count: total.text(),
        summary: format!(
            "Flint · {severity} · {qualifier}{}",
            problem_count_label(total.count())
        ),
        sign_in,
    })
}

fn snapshot(model: &ClustersModel) -> Option<State> {
    let views = model.keep_watching_views();
    let watching = background::kept_watching(&views);
    if watching == 0 {
        return None;
    }
    let problems = model.clusters.iter().filter_map(|cluster| {
        let view = model.keep_watching(&cluster.info.name)?;
        if view.status != KeepWatching::Watching {
            return None;
        }
        model.sidebar_problems(cluster, &model.coverage(cluster))
    });
    let names = std::cell::LazyCell::new(|| model.names());
    let pending: Vec<_> = views
        .iter()
        .filter(|(_, view)| {
            matches!(
                view.status,
                KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
            )
        })
        .map(|(id, _)| (id.as_ref(), names.with_real(id)))
        .collect();
    state(watching, problems, distinct_labels(&pending))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Open,
    Alerts,
    Quit,
}

impl Choice {
    fn perform(self, cx: &mut App) {
        match self {
            Self::Open => background::show_window(cx),
            Self::Alerts => alert_center::open_inbox(cx),
            Self::Quit => {
                // Bring any confirmation forward without opening a window just to quit.
                if !cx.windows().is_empty() {
                    background::show_window(cx);
                }
                cx.dispatch_action(&registry::Quit);
            }
        }
    }
}

const ACTIONS: [(Choice, &str); 3] = [
    (Choice::Open, "Open Flint"),
    (Choice::Alerts, "Alerts"),
    (Choice::Quit, "Quit"),
];

pub(super) fn install(model: &Entity<ClustersModel>, cx: &mut App) {
    let (send, choices) = async_channel::unbounded();
    #[cfg(target_os = "macos")]
    let update = macos::start(send);
    #[cfg(target_os = "linux")]
    let update = linux::start(send, cx);
    observe(model, update, cx);
    cx.spawn(async move |cx| {
        while let Ok(choice) = choices.recv().await {
            cx.update(|cx| choice.perform(cx));
        }
    })
    .detach();
}

fn observe(
    model: &Entity<ClustersModel>,
    mut update: impl FnMut(Option<State>) + 'static,
    cx: &mut App,
) {
    let mut previous = snapshot(model.read(cx));
    if previous.is_some() {
        update(previous.clone());
    }
    cx.observe(model, move |model, cx| {
        let next = snapshot(model.read(cx));
        if next != previous {
            update(next.clone());
            previous = next;
        }
    })
    .detach();
}

#[cfg(test)]
#[path = "tray_tests.rs"]
mod tests;
