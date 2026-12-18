//! One app-wide status item, independent of the lifetime of any window. GPUI has no
//! status item API. Native callbacks only send menu choices back to the GPUI thread.

use std::cell::RefCell;
use std::rc::Rc;

use flint_core::keep_watching::KeepWatching;
use flint_core::problem_objects::SeverityCounts;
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
    /// Some kept watch is not read now, and nothing read shows a problem.
    NotChecked,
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

/// The item for `watching` kept watches, of which `checked` gave counts. Raw counts, so a zero
/// count still carries its incomplete flag. A kept watch with no counts (paused, unreachable or
/// not read yet, carried values included) is not checked, so the total is a lower bound.
fn state(
    watching: usize,
    checked: impl Iterator<Item = SeverityCounts>,
    sign_in: Vec<String>,
) -> Option<State> {
    if watching == 0 {
        return None;
    }
    let mut total = ProblemBadge::default();
    let mut read = 0;
    for counts in checked {
        read += 1;
        total.critical += counts.critical as usize;
        total.warning += counts.warning as usize;
        total.incomplete |= counts.incomplete;
    }
    let not_checked = watching.saturating_sub(read);
    total.incomplete |= not_checked > 0;
    let (icon, severity) = if total.critical > 0 {
        (Icon::Critical, "Critical")
    } else if total.warning > 0 {
        (Icon::Warning, "Warning")
    } else if not_checked > 0 {
        (Icon::NotChecked, "Not checked")
    } else {
        (Icon::Watching, "Watching")
    };
    let mut summary = format!("Flint · {severity}");
    // "At least 0 problems" says nothing when no read cluster shows one.
    if total.count() > 0 || not_checked == 0 {
        let qualifier = if total.incomplete { "at least " } else { "" };
        summary.push_str(&format!(
            " · {qualifier}{}",
            problem_count_label(total.count())
        ));
    }
    if not_checked > 0 {
        let noun = if not_checked == 1 {
            "cluster"
        } else {
            "clusters"
        };
        summary.push_str(&format!(" · {not_checked} {noun} not checked"));
    }
    let count = if total.count() == 0 && not_checked > 0 {
        "?".to_owned()
    } else {
        total.text()
    };
    Some(State {
        icon,
        count,
        summary,
        sign_in,
    })
}

fn snapshot(model: &ClustersModel) -> Option<State> {
    let views = model.keep_watching_views();
    let watching = background::kept_watching(&views);
    if watching == 0 {
        return None;
    }
    let checked = model.clusters.iter().filter_map(|cluster| {
        let view = model.keep_watching(&cluster.info.name)?;
        if view.status != KeepWatching::Watching {
            return None;
        }
        // Carried values are an earlier feed's: not checked by the one serving it now.
        model.problem_counts(cluster, &model.coverage(cluster), true)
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
    state(watching, checked, distinct_labels(&pending))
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

/// Recomputes the item from the model and passes it on when it changed.
type Refresh = Rc<RefCell<dyn FnMut(&ClustersModel)>>;

/// Follows the kept watches, which the model notifies about, and their problems, which arrive
/// with the core's telemetry updates and notify nothing in the model.
fn observe(
    model: &Entity<ClustersModel>,
    mut update: impl FnMut(Option<State>) + 'static,
    cx: &mut App,
) {
    let mut previous = None;
    let refresh: Refresh = Rc::new(RefCell::new(move |model: &ClustersModel| {
        let next = snapshot(model);
        if next != previous {
            update(next.clone());
            previous = next;
        }
    }));
    (refresh.borrow_mut())(model.read(cx));
    let on_model = refresh.clone();
    cx.observe(model, move |model, cx| {
        (on_model.borrow_mut())(model.read(cx))
    })
    .detach();
    let mut updates = model.read(cx).core().telemetry_updates();
    let model = model.downgrade();
    cx.spawn(async move |cx| {
        while updates.changed().await {
            let Some(model) = model.upgrade() else { return };
            cx.update(|cx| (refresh.borrow_mut())(model.read(cx)));
        }
    })
    .detach();
}

#[cfg(test)]
#[path = "tray_tests.rs"]
mod tests;
