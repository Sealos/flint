//! One app-wide status item, independent of the lifetime of any window. GPUI has no
//! status item API. Native callbacks only send menu choices back to the GPUI thread.

use std::cell::RefCell;
use std::rc::Rc;

use flint_core::ClusterId;
use flint_core::keep_watching::KeepWatching;
use flint_core::problem_objects::SeverityCounts;
use gpui_kit::{App, Entity};

use super::clusters::{ClustersModel, ProblemBadge, problem_count_label};
use super::watch_gaps::SettingsProblem;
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
    /// Clusters are meant to be kept watching, and none is until someone acts.
    Blocked,
    Warning,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct State {
    icon: Icon,
    count: String,
    summary: String,
    sign_in: Vec<SignInRow>,
}

/// A kept watch that waits for a sign-in. Choosing it goes to the cluster on Home and signs in to
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SignInRow {
    cluster: ClusterId,
    label: String,
}

impl SignInRow {
    fn text(&self) -> String {
        format!("Sign in needed: {}", self.label)
    }
}

#[cfg(any(target_os = "macos", test))]
fn rebuild_sign_in_rows(previous: &[SignInRow], next: &State) -> bool {
    previous != next.sign_in
}

/// What stops watches until someone acts, besides sign-ins.
#[derive(Clone, Copy, Debug, Default)]
struct Stopped {
    /// Watches whose context left kubeconfig.
    missing: usize,
    /// Those not listed while a kubeconfig file that may define them can't be read.
    unlisted: usize,
    /// Why no saved watch is in force, if `settings.toml` is not and there were some, or nobody
    /// knows.
    settings: Option<SettingsProblem>,
    /// How many watches [`Self::settings`] stopped, if that is known.
    by_settings: Option<usize>,
}

/// What `settings.toml` does to the watches, in a few words.
fn settings_words(problem: SettingsProblem) -> &'static str {
    match problem {
        SettingsProblem::Invalid => "settings.toml can't be read",
        SettingsProblem::RestartNeeded => "restart Flint to apply settings.toml",
    }
}

fn clusters(count: usize) -> String {
    match count {
        1 => "1 cluster".to_owned(),
        n => format!("{n} clusters"),
    }
}

/// The item while nothing is watched and something is meant to be. `None` when nothing is.
fn blocked(sign_in: Vec<SignInRow>, stopped: Stopped) -> Option<State> {
    let waits = stopped.missing + stopped.unlisted + sign_in.len();
    if waits == 0
        && stopped.by_settings.is_none()
        && let Some(problem) = stopped.settings
    {
        // Whether anything was meant to be watched is in the file that can't be read.
        return Some(State {
            icon: Icon::NotChecked,
            count: "?".to_owned(),
            summary: format!("Flint · {}", settings_words(problem)),
            sign_in,
        });
    }
    let mut why = Vec::new();
    why.extend(
        stopped
            .settings
            .map(|problem| settings_words(problem).to_owned()),
    );
    match sign_in.len() {
        0 => {}
        1 => why.push("1 cluster needs sign-in".to_owned()),
        n => why.push(format!("{n} clusters need sign-in")),
    }
    if stopped.missing > 0 {
        why.push(format!("{} not in kubeconfig", clusters(stopped.missing)));
    }
    if stopped.unlisted > 0 {
        why.push(format!("{} not listed", clusters(stopped.unlisted)));
    }
    (!why.is_empty()).then(|| State {
        icon: Icon::Blocked,
        count: "!".to_owned(),
        summary: format!("Flint · Monitoring blocked · {}", why.join(" · ")),
        sign_in,
    })
}

/// The item for `watching` kept watches, of which `checked` gave counts. Raw counts, so a zero
/// count still carries its incomplete flag. A kept watch with no counts (paused, unreachable or
/// not read yet, carried values included) is not checked, so the total is a lower bound.
fn state(
    watching: usize,
    checked: impl Iterator<Item = SeverityCounts>,
    sign_in: Vec<SignInRow>,
    stopped: Stopped,
) -> Option<State> {
    if watching == 0 {
        return blocked(sign_in, stopped);
    }
    // One that waits for a sign-in, is not listed, or was stopped by settings.toml is checked by
    // nothing either.
    let by_settings = stopped.by_settings.unwrap_or(0);
    let watching = watching + sign_in.len() + stopped.missing + stopped.unlisted + by_settings;
    let mut total = ProblemBadge::default();
    let mut read = 0;
    for counts in checked {
        read += 1;
        total.critical += counts.critical as usize;
        total.warning += counts.warning as usize;
        total.incomplete |= counts.incomplete;
    }
    let not_checked = watching.saturating_sub(read);
    // Nobody knows how many a settings.toml unreadable since launch stopped.
    let unknown = stopped.settings.is_some() && stopped.by_settings.is_none();
    let unchecked = not_checked > 0 || unknown;
    total.incomplete |= unchecked;
    let (icon, severity) = if total.critical > 0 {
        (Icon::Critical, "Critical")
    } else if total.warning > 0 {
        (Icon::Warning, "Warning")
    } else if unchecked {
        (Icon::NotChecked, "Not checked")
    } else {
        (Icon::Watching, "Watching")
    };
    let mut summary = format!("Flint · {severity}");
    // "At least 0 problems" says nothing when no read cluster shows one.
    if total.count() > 0 || !unchecked {
        let qualifier = if total.incomplete { "at least " } else { "" };
        summary.push_str(&format!(
            " · {qualifier}{}",
            problem_count_label(total.count())
        ));
    }
    if not_checked > 0 {
        summary.push_str(&format!(" · {} not checked", clusters(not_checked)));
    }
    // Only watches for this session are left.
    if let Some(problem) = stopped.settings {
        summary.push_str(&format!(" · {}", settings_words(problem)));
    }
    let count = if total.count() == 0 && unchecked {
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
    let sign_in = (pending.iter())
        .zip(distinct_labels(&pending))
        .map(|((id, _), label)| SignInRow {
            cluster: (*id).to_owned(),
            label,
        })
        .collect();
    let missing = model.missing_watches();
    let unlisted = missing
        .iter()
        .filter(|missing| missing.unreadable())
        .count();
    let by_settings = model.stopped_by_settings();
    let stopped = Stopped {
        missing: missing.len() - unlisted,
        unlisted,
        settings: (model.settings_problem()).filter(|_| by_settings != Some(0)),
        by_settings,
    };
    state(watching, checked, sign_in, stopped)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Choice {
    Open,
    /// The row of a cluster that needs a sign-in, on Home.
    SignIn(ClusterId),
    Alerts,
    Quit,
}

impl Choice {
    fn perform(self, cx: &mut App) {
        match self {
            Self::Open => background::show_window(cx),
            Self::SignIn(cluster) => show_sign_in(cluster, cx),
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

/// Shows `cluster`'s row on Home, where its sign-in is asked for. Nothing connects or signs in: that
/// takes a click there.
fn show_sign_in(cluster: ClusterId, cx: &mut App) {
    background::show_window(cx);
    for handle in cx.windows() {
        let shown = handle.update(cx, |_, window, cx| {
            let workspace = super::closing::workspace(window, cx)?;
            workspace.update(cx, |ws, cx| ws.show_home_cluster(&cluster, window, cx));
            Some(())
        });
        if matches!(shown, Ok(Some(()))) {
            return;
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
