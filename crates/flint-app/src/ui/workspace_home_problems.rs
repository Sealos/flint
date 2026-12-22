//! Opening a problem from a dashboard that spans clusters: whether its row may still open, and
//! the wait until its cluster is active and discovered.
//!
//! The core answers a pinned activation apart from the commands sent after it, so
//! [`ProblemActivation`] counts the activations out: a later pick is asked for again after the
//! last answer, and an object opens only once none is left to move the cluster.

// module-tests: workspace_home_problems_tests.rs

use std::collections::HashMap;
use std::sync::Arc;

use flint_core::SlotBinding;
use flint_core::dashboard::ProblemCategory;
use flint_core::handle::{ClusterSummary, ReadPin};
use flint_core::problem_list::{self, ClusterInput};
use flint_core::problems::{Problem, ProblemSeverity};
use flint_core::telemetry::{Availability, TelemetrySnapshot};
use gpui_kit::*;

use super::super::Workspace;
use super::super::forwards::{Confirmed, SWITCH_QUESTION};
use crate::ui::clusters::{CoverageView as _, PickedCluster};
use crate::ui::dashboard::cluster_card::counted_problems;
use crate::ui::dashboard::cross_cluster::problem_target;
use crate::ui::dashboard::{
    HELM_RELEASES_KIND, ProblemList, counted_list, held, set::category_named,
};
use crate::ui::palette::Choice;
use crate::ui::problem_coverage::{NotChecked, ProblemCoverage, cluster_value, is_cluster};
use crate::ui::registry::{
    ActionError, OpenCrossClusterProblem, OpenHomeProblemList, OpenObject, OpenSetMember,
    OpenWriteNotice, SelectCluster, SelectProblem, ShowHelmReleases,
};
use crate::ui::write_notices;

#[cfg(test)]
#[path = "workspace_home_problems_tests.rs"]
mod tests;

/// How long a click waits for a discovery that vouches for its kind, after one that could not.
pub(in crate::ui::workspace) const PARTIAL_DISCOVERY_WAIT: std::time::Duration =
    std::time::Duration::from_secs(20);

/// The problem click being opened, and the activations asked for it.
#[derive(Default)]
pub(in crate::ui) struct ProblemActivation {
    /// The problem a click is waiting to open, until its cluster is active and discovered.
    pub(in crate::ui::workspace) opening_problem: Option<PendingProblem>,
    /// Moves on with every navigation by the person (a pick, Disconnect, Home, a set, the list,
    /// another problem click). A waiting click and an answer to it count only in the epoch they
    /// were made in.
    pub(in crate::ui) epoch: u64,
    /// Pinned activations asked for and not answered yet. The core reads them apart from the
    /// commands, so while any is out, a later selection may be undone by its arrival.
    pub(in crate::ui) activations_out: usize,
    /// The cluster picked in the sidebar while an activation was out: asked for again once the
    /// last answer is in, so the later choice wins.
    pub(in crate::ui) reselect: Option<Reselect>,
    /// Home was opened while an activation was out: the cluster it moves to is no one's
    /// navigation, so Home stays, until the next navigation.
    pub(in crate::ui) adopt: bool,
    /// The last accepted keyboard pick. The open object alone cannot distinguish
    /// containers in one Pod, and a Helm tab can leave a different object selected.
    cursor: Option<String>,
    _activate_problem: Vec<Task<()>>,
    /// Ends the wait for a fuller discovery.
    _partial_wait: Option<Task<()>>,
}

/// A cluster the person picked, asked for again (pinned to what they picked) once the
/// activations out are answered.
#[derive(Debug, Clone)]
pub(in crate::ui) struct Reselect {
    pub(in crate::ui) cluster: String,
    pub(in crate::ui) pin: ReadPin,
    pub(in crate::ui) generation: u64,
}

#[derive(Clone)]
enum ProblemClick {
    Row(OpenCrossClusterProblem),
    Watched(SelectProblem),
    /// A cluster not checked in full, by its row in Go to Problem and its name.
    Cluster(SelectProblem, String),
    Count(OpenHomeProblemList),
    /// The card's name on a large set's dashboard.
    Member(OpenSetMember),
    /// The notice of a write that did not end well: its object.
    Write(OpenWriteNotice),
}

#[derive(Debug, Clone)]
pub(in crate::ui::workspace) enum Destination {
    Object(OpenObject),
    List(ProblemList),
    Helm,
    /// A count spanning several workload kinds has no single resource list.
    Overview,
    /// The cluster itself, as selecting it in the sidebar shows it.
    Cluster,
}

impl Destination {
    fn resource_kind(&self) -> Option<&str> {
        match self {
            Self::Object(object) if object.kind != HELM_RELEASES_KIND => Some(&object.kind),
            Self::List(list) => Some(list.kind),
            _ => None,
        }
    }
}

/// A problem click waiting for its cluster.
#[derive(Debug, Clone)]
pub(in crate::ui) struct PendingProblem {
    cluster: String,
    server: Option<String>,
    destination: Destination,
    pub(in crate::ui) slot: SlotBinding,
    pub(in crate::ui) epoch: u64,
    /// The running set at the click. A different one opened since is not this click's.
    pub(in crate::ui) set: Option<EntityId>,
    /// Return focus to the workspace after a keyboard pick.
    keyboard: bool,
    /// The discovery that could not vouch for every API group and left the object unopened: the
    /// click waits for the next one, and is refused if that fails as well.
    pub(in crate::ui) partial: Option<Arc<flint_core::ClusterDiscovery>>,
}

impl ProblemActivation {
    /// The person navigated: a waiting click and any pick to ask again are over.
    pub(super) fn navigated(&mut self) {
        self.epoch += 1;
        self.opening_problem = None;
        self.reselect = None;
        self.adopt = false;
        self._partial_wait = None;
    }

    /// Whether the waiting click only selects its cluster, and opens nothing in it.
    pub(in crate::ui) fn only_selects(&self) -> bool {
        self.opening_problem
            .as_ref()
            .is_some_and(|pending| matches!(pending.destination, Destination::Cluster))
    }

    /// `cluster` is about to be the selection by the person's last navigation: if activations
    /// are still out, it is asked for again after them, so it wins.
    pub(in crate::ui) fn activating(&mut self, picked: &PickedCluster) {
        self.reselect = (self.activations_out > 0).then(|| Reselect {
            cluster: picked.name.clone(),
            pin: picked.pin.clone(),
            generation: picked.generation,
        });
    }
}

/// Its connection is up, and its feed has read nothing yet.
const STARTING: &str = "starting";

/// Why a feed's `snapshot` says nothing of its cluster's problems, if so.
fn unread(snapshot: &TelemetrySnapshot, carried: bool) -> Option<&'static str> {
    if carried || snapshot.availability == Availability::Starting {
        return Some(STARTING);
    }
    // It has answered, and no kind that can hold a problem could be read.
    snapshot.problem_badge().is_none().then_some("unavailable")
}

/// The problems read from one watched cluster.
struct ReadProblems {
    problems: Arc<[Problem]>,
    /// Every kind was read.
    complete: bool,
    suppressed: usize,
}

struct WatchedProblem {
    choice: Choice,
    object: OpenObject,
}

impl Workspace {
    /// What is known of the problems of `summary`'s cluster now, whether all its kinds were read,
    /// and how many suppressions hide. `Err` says why nothing is.
    ///
    /// Home stops refreshing its cards while a resource is open, so this reads the current feed.
    fn read_problems(
        &self,
        summary: &ClusterSummary,
        cx: &App,
    ) -> Result<ReadProblems, &'static str> {
        let model = self.model.read(cx);
        let cluster = summary.info.name.as_str();
        let coverage = model.coverage(summary);
        if summary.paused || !coverage.watching() {
            return Err(coverage.word());
        }
        if summary.info.server.is_none() {
            return Err("no API server");
        }
        #[cfg(test)]
        if self.home.frozen {
            let status = model
                .keep_watching(cluster)
                .map_or(flint_core::keep_watching::KeepWatching::Off, |view| {
                    view.status
                });
            let card = &self.home_card(cluster, status, cx).ok_or(STARTING)?.card;
            if Some(&card.server) != summary.info.server.as_ref() {
                return Err(STARTING);
            }
            return Ok(ReadProblems {
                problems: card.problems.clone().ok_or(STARTING)?,
                complete: card.complete,
                suppressed: card.suppressed,
            });
        }
        let status = model.core().cluster_status(cluster).ok_or(STARTING)?;
        if status.generation != summary.generation || !status.presence.watching() {
            return Err(STARTING);
        }
        let feed = status.telemetry.ok_or(STARTING)?;
        let snapshot = &feed.snapshot;
        if let Some(why) = unread(snapshot, feed.carried) {
            return Err(why);
        }
        Ok(ReadProblems {
            problems: counted_problems(snapshot),
            complete: snapshot.unchecked.is_empty() && snapshot.unverified.is_empty(),
            suppressed: snapshot.suppressed_count,
        })
    }

    /// The problems of every watched cluster, with Home's settling filter and without its display
    /// cap, and how those clusters were covered.
    fn watched_problems(&self, cx: &App) -> (Vec<WatchedProblem>, ProblemCoverage) {
        let names = self.model.read(cx).names();
        let mut coverage = ProblemCoverage::default();
        let mut sources = HashMap::new();
        for (cluster, _) in self.home_plan(cx).watched {
            let Some(summary) = self.cluster_summary(&cluster, cx) else {
                continue;
            };
            coverage.watched += 1;
            let read = self.read_problems(summary, cx);
            if !read.as_ref().is_ok_and(|read| read.complete) {
                coverage.not_checked.push(NotChecked {
                    shown: names.exact(&cluster),
                    why: read.as_ref().err().copied(),
                    slot: summary.slot_binding(),
                    cluster,
                });
            }
            if let Ok(read) = read {
                coverage.suppressed += read.suppressed;
                sources.insert(summary.info.name.as_str(), (summary, read.problems));
            }
        }
        let inputs = sources
            .iter()
            .map(|(&cluster, (_, problems))| ClusterInput::Covered { cluster, problems });
        let rows = problem_list::build_capped(inputs, jiff::Timestamp::now(), usize::MAX)
            .rows
            .into_iter()
            .map(|row| {
                let summary = sources[row.cluster.as_str()].0;
                let (label, object) = problem_target(&row, summary.info.server.clone());
                let severity = match row.severity {
                    ProblemSeverity::Critical => "Critical",
                    ProblemSeverity::Warning => "Warning",
                };
                let shown = names.exact(&row.cluster);
                // Use the grouped owner when present, so a change of representative
                // Pod does not move the cursor. A bare container includes its Pod uid.
                let subject = match &row.owner {
                    Some(owner) if row.count > 1 => format!("{owner:?}"),
                    _ => format!("{:?}", row.subject),
                };
                let value = format!(
                    "{:?}/{:?}/{:?}/{:?}/{subject}",
                    row.cluster,
                    summary.slot_binding(),
                    row.kind,
                    object.namespace
                );
                let choice = Choice {
                    value,
                    label: format!("{shown} · {label}"),
                    detail: Some(format!("{severity} · {}", row.summary)),
                    aliases: vec![format!(
                        "{} {label} {severity} {}",
                        row.cluster, row.summary
                    )],
                    bound: None,
                };
                WatchedProblem { choice, object }
            })
            .collect();
        (rows, coverage)
    }

    /// Go to Problem's rows, the problems and then each cluster not checked in full, and what
    /// it says under them.
    pub(in crate::ui::workspace) fn problem_choices(&self, cx: &App) -> (Vec<Choice>, String) {
        let (rows, coverage) = self.watched_problems(cx);
        let covers = if rows.is_empty() {
            coverage.without_problems()
        } else {
            coverage.line()
        };
        let problems = rows.into_iter().map(|row| row.choice);
        (problems.chain(coverage.choices()).collect(), covers)
    }

    pub(in crate::ui::workspace) fn step_problem(
        &mut self,
        step: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (rows, coverage) = self.watched_problems(cx);
        if rows.is_empty() {
            self.refuse(coverage.without_problems(), cx);
            return;
        }
        let current = rows
            .iter()
            .position(|row| Some(&row.choice.value) == self.home.cursor.as_ref());
        let index = match current {
            Some(at) => crate::ui::palette_model::step(at, rows.len(), step),
            None if step < 0 => rows.len() - 1,
            None => 0,
        };
        let row = rows.into_iter().nth(index).expect("wrapped index");
        self.open_watched_problem(row, &Confirmed::none(), window, cx);
    }

    pub(in crate::ui::workspace) fn select_problem(
        &mut self,
        pick: &SelectProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(
            &ProblemClick::Watched(pick.clone()),
            &Confirmed::none(),
            window,
            cx,
        );
    }

    fn open_watched_problem(
        &mut self,
        row: WatchedProblem,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = row.object.cluster.as_deref().expect("a watched cluster");
        let summary = self
            .cluster_summary(cluster, cx)
            .expect("from watched clusters");
        let checked = (
            summary.read_pin(),
            summary.slot_binding(),
            Destination::Object(row.object),
        );
        self.open_problem_checked(
            &ProblemClick::Watched(SelectProblem {
                problem: row.choice.value,
            }),
            checked,
            confirmed,
            window,
            cx,
        );
    }

    /// A row can only open while the dashboard still shows data from its cluster and server.
    pub(in crate::ui::workspace) fn check_cross_cluster_problem(
        &self,
        action: &OpenCrossClusterProblem,
        cx: &App,
    ) -> Result<(ReadPin, SlotBinding), ActionError> {
        let refused = || {
            ActionError::rejected::<OpenCrossClusterProblem>(
                "this problem is no longer on the dashboard",
            )
        };
        let cluster = action.object.cluster.as_deref().ok_or_else(refused)?;
        let summary = self.cluster_summary(cluster, cx).ok_or_else(refused)?;
        if summary.paused
            || summary.info.server.is_none()
            || summary.info.server != action.object.server
        {
            return Err(refused());
        }
        let shown = if self.home_shown(cx) && self.home.dashboard.is_none() {
            self.home_view(cx).problems.contains(action)
        } else if let Some(view) = self.set_dashboard() {
            self.card_is_current(&view, cluster, cx)
                && view.read(cx).model.problems.contains(action)
        } else {
            false
        };
        if !shown {
            return Err(refused());
        }
        Ok((summary.read_pin(), summary.slot_binding()))
    }

    /// Recheck the visible card and the feed behind its count after any confirmation.
    pub(in crate::ui::workspace) fn check_home_problem_list(
        &self,
        action: &OpenHomeProblemList,
        cx: &App,
    ) -> Result<(ReadPin, SlotBinding, Destination), ActionError> {
        let refused =
            || ActionError::rejected::<OpenHomeProblemList>("this count is no longer on Home");
        let of_held = action.category == held::HELD;
        let category = category_named(&action.category);
        if !of_held && category.is_none() {
            return Err(refused());
        }
        let summary = self
            .cluster_summary(&action.cluster, cx)
            .ok_or_else(refused)?;
        if !self.home_shown(cx) || summary.paused {
            return Err(refused());
        }
        let dashboard_lists;
        let (card, lists) = if let Some(dashboard) = &self.home.dashboard {
            let card = dashboard
                .view
                .read(cx)
                .model
                .card(&action.cluster)
                .ok_or_else(refused)?;
            dashboard_lists = self
                .lists_of_feed(&card.cluster, card.feed.as_ref().ok_or_else(refused)?, cx)
                .ok_or_else(refused)?;
            (card, &dashboard_lists)
        } else {
            let home = self
                .home_view(cx)
                .watched
                .into_iter()
                .find(|watched| watched.cluster == action.cluster)
                .and_then(|watched| watched.card)
                .ok_or_else(refused)?;
            (&home.card, &home.lists)
        };
        if summary.info.server.as_ref() != Some(&card.server)
            || action
                .server
                .as_ref()
                .is_some_and(|server| server != &card.server || action.feed != card.feed)
            || !card.state.counts()
        {
            return Err(refused());
        }
        let Some(category) = category else {
            let kind = action.kind.as_deref().ok_or_else(refused)?;
            let list = held::list(&card.held, kind).ok_or_else(refused)?;
            return Ok((
                summary.read_pin(),
                summary.slot_binding(),
                Destination::List(list),
            ));
        };
        if card.counts.get(category).unwrap_or_default() == 0 {
            return Err(refused());
        }
        let destination = match (category, action.kind.as_deref()) {
            (ProblemCategory::HelmReleases, None) => Destination::Helm,
            (ProblemCategory::ShortWorkloads, None) if card.short_kinds.len() > 1 => {
                Destination::Overview
            }
            (_, kind) => Destination::List(
                counted_list(lists, category, kind)
                    .ok_or_else(refused)?
                    .clone(),
            ),
        };
        Ok((summary.read_pin(), summary.slot_binding(), destination))
    }

    pub(in crate::ui::workspace) fn open_home_problem_list(
        &mut self,
        action: &OpenHomeProblemList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(
            &ProblemClick::Count(action.clone()),
            &Confirmed::none(),
            window,
            cx,
        );
    }

    /// Selects a member from its card on a large set's dashboard, on the endpoint it was
    /// admitted on.
    pub(in crate::ui::workspace) fn open_dashboard_member(
        &mut self,
        action: &OpenSetMember,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(
            &ProblemClick::Member(action.clone()),
            &Confirmed::none(),
            window,
            cx,
        );
    }

    /// Opens the object of a write that did not end well, as a click on its problem would.
    pub(in crate::ui::workspace) fn open_write_notice(
        &mut self,
        action: &OpenWriteNotice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(
            &ProblemClick::Write(action.clone()),
            &Confirmed::none(),
            window,
            cx,
        );
    }

    /// The object a write's notice names, while its cluster is still at the server it was
    /// written on; or why it can't open.
    fn check_write_notice(
        &self,
        action: &OpenWriteNotice,
        cx: &App,
    ) -> Result<(ReadPin, SlotBinding, OpenObject), String> {
        let object = write_notices::object(action.id, cx)
            .ok_or_else(|| "its notice was dismissed".to_owned())?;
        let cluster = object.cluster.as_deref().unwrap_or_default();
        let summary = self
            .cluster_summary(cluster, cx)
            .ok_or_else(|| format!("{cluster} is no longer in your kubeconfig files"))?;
        if summary.paused {
            return Err(format!("the kubeconfig file of {cluster} can't be read"));
        }
        if summary.info.server.is_none() || summary.info.server != object.server {
            return Err(format!(
                "{cluster} points at another server than the change was made on"
            ));
        }
        Ok((summary.read_pin(), summary.slot_binding(), object))
    }

    pub(in crate::ui::workspace) fn open_cross_cluster_problem(
        &mut self,
        action: &OpenCrossClusterProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(
            &ProblemClick::Row(action.clone()),
            &Confirmed::none(),
            window,
            cx,
        );
    }

    /// [`Self::open_cross_cluster_problem`], again after `confirmed` was: the row must still be
    /// on the dashboard shown, for its cluster and server, and only a forward the question did
    /// not name asks again.
    fn open_problem_confirmed(
        &mut self,
        action: &ProblemClick,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let checked = match action {
            ProblemClick::Row(row) => self
                .check_cross_cluster_problem(row, cx)
                .map(|(pin, slot)| (pin, slot, Destination::Object(row.object.clone()))),
            ProblemClick::Watched(pick) if is_cluster(&pick.problem) => {
                // Its value holds the slot it was listed on, so a replacement is another row.
                let clusters = &self.model.read(cx).clusters;
                let listed = |c: &&ClusterSummary| {
                    cluster_value(&c.info.name, c.slot_binding()) == pick.problem
                };
                let Some(summary) = clusters.iter().find(listed) else {
                    let why = "This cluster changed since it was listed. Try again.";
                    self.refuse(why.into(), cx);
                    return;
                };
                let (pin, slot) = (summary.read_pin(), summary.slot_binding());
                let click = ProblemClick::Cluster(pick.clone(), summary.info.name.clone());
                self.with_confirmed(confirmed, |ws| {
                    let checked = (pin, slot, Destination::Cluster);
                    ws.open_problem_checked(&click, checked, confirmed, window, cx)
                });
                return;
            }
            // Asked again behind a question: checked as it was picked.
            ProblemClick::Cluster(pick, _) => {
                let again = ProblemClick::Watched(pick.clone());
                self.open_problem_confirmed(&again, confirmed, window, cx);
                return;
            }
            ProblemClick::Watched(pick) => {
                let Some(row) = self
                    .watched_problems(cx)
                    .0
                    .into_iter()
                    .find(|row| row.choice.value == pick.problem)
                else {
                    self.refuse("This problem is no longer on a watched cluster.".into(), cx);
                    return;
                };
                self.with_confirmed(confirmed, |ws| {
                    ws.open_watched_problem(row, confirmed, window, cx)
                });
                return;
            }
            ProblemClick::Count(count) => self.check_home_problem_list(count, cx),
            ProblemClick::Write(notice) => match self.check_write_notice(notice, cx) {
                Ok((pin, slot, object)) => Ok((pin, slot, Destination::Object(object))),
                Err(why) => {
                    self.refuse(format!("Can't open it: {why}."), cx);
                    return;
                }
            },
            ProblemClick::Member(member) => match self.check_dashboard_member(member, cx) {
                Ok((pin, slot)) => Ok((pin, slot, Destination::Cluster)),
                // It may have changed behind a question just answered: say why nothing opens.
                Err(error) => {
                    self.refuse(error.for_person(), cx);
                    self.refresh_set_dashboard(cx);
                    return;
                }
            },
        };
        if let Ok(checked) = checked {
            self.with_confirmed(confirmed, |ws| {
                ws.open_problem_checked(action, checked, confirmed, window, cx)
            });
        }
    }

    fn open_problem_checked(
        &mut self,
        action: &ProblemClick,
        (pin, slot, destination): (ReadPin, SlotBinding, Destination),
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = match (&destination, action) {
            (Destination::Object(object), _) => object.cluster.clone().expect("checked above"),
            (_, ProblemClick::Count(count)) => count.cluster.clone(),
            (_, ProblemClick::Member(member)) => member.cluster.clone(),
            (_, ProblemClick::Cluster(_, cluster)) => cluster.clone(),
            _ => unreachable!("problem rows open objects"),
        };
        // Only selecting a cluster leaves what selecting it in the sidebar leaves.
        let (leaves, leaves_set) = match destination {
            Destination::Cluster => self.selecting_leaves(&cluster, cx),
            _ => (true, self.sets.is_open()),
        };
        let again = action.clone();
        if leaves
            && self.asks_before_leaving(window, cx, move |ws, window, cx| {
                ws.open_problem_confirmed(&again, &Confirmed::none(), window, cx);
            })
        {
            return;
        }
        let again = action.clone();
        if leaves_set
            && self.asks_before_leaving_set(window, cx, move |ws, window, cx| {
                ws.open_problem_confirmed(&again, &Confirmed::none(), window, cx);
            })
        {
            return;
        }
        let mv = self.switch_move(&cluster, leaves_set);
        let again = action.clone();
        if self.asks_before_ending_forwards(
            &mv,
            &SWITCH_QUESTION,
            confirmed,
            window,
            cx,
            move |ws, confirmed, window, cx| {
                ws.open_problem_confirmed(&again, confirmed, window, cx);
            },
        ) {
            return;
        }
        self.expect_forward_ends(&mv, cx);
        if let ProblemClick::Cluster(..) = action {
            // As a click in the sidebar, which also opens a cluster that is paused.
            self.pick_cluster(&SelectCluster { cluster }, window, cx);
            return;
        }
        let keyboard = if let ProblemClick::Watched(pick) = action {
            self.home.cursor = Some(pick.problem.clone());
            true
        } else {
            false
        };
        self.begin_destination(&cluster, (pin, slot, destination), keyboard, window, cx);
    }

    /// The click on a problem, once the dashboard it is on and anything open have agreed.
    pub(in crate::ui::workspace) fn begin_problem(
        &mut self,
        object: OpenObject,
        slot: SlotBinding,
        pin: ReadPin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = object
            .cluster
            .clone()
            .expect("a problem row names its cluster");
        self.begin_destination(
            &cluster,
            (pin, slot, Destination::Object(object)),
            false,
            window,
            cx,
        );
    }

    fn begin_destination(
        &mut self,
        cluster: &str,
        (pin, slot, destination): (ReadPin, SlotBinding, Destination),
        keyboard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigated(cx);
        let epoch = self.home.epoch;
        self.home.opening_problem = Some(PendingProblem {
            cluster: cluster.to_owned(),
            server: match &destination {
                Destination::Object(object) => object.server.clone(),
                _ => pin.server.clone(),
            },
            destination,
            slot,
            epoch,
            set: self.sets.running.as_ref().map(|r| r.list.entity_id()),
            keyboard,
            partial: None,
        });
        // Opened at once only with no activation out: a later answer to an earlier one would
        // move the cluster away from the object just opened. With one out, this click's own
        // activation is asked for behind it, and the object opens when that is answered.
        if self.home.activations_out == 0 && self.finish_cross_cluster_problem(false, window, cx) {
            return;
        }
        self.activate_for_problem(cluster, pin, slot.generation, epoch, window, cx);
    }

    /// Asks the core to activate the click's cluster, if it is still the slot and identity the
    /// row was drawn for. The answer comes apart from the commands after it, so a pick made
    /// since is asked again once the answer is in.
    fn activate_for_problem(
        &mut self,
        cluster: &str,
        pin: ReadPin,
        generation: u64,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(picked) = self.picked(cluster, cx) {
            self.model
                .update(cx, |model, _| model.picked = Some(picked));
        }
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(cluster, pin, generation)
        });
        if self.home.activations_out == 0 {
            self.home._activate_problem.clear();
        }
        self.home.activations_out += 1;
        let refused_cluster = cluster.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.home.activations_out -= 1;
                if let Err(error) = answer
                    && ws
                        .home
                        .opening_problem
                        .as_ref()
                        .is_some_and(|pending| pending.epoch == epoch)
                {
                    let refused = match ws.home.only_selects() {
                        true => "The cluster could not be selected.",
                        false => "The problem's cluster could not be selected.",
                    };
                    ws.home.opening_problem = None;
                    tracing::warn!(?error, "problem's cluster could not be selected");
                    // It ends no forward after all.
                    let doing = ws.switch_move(&refused_cluster, false).doing;
                    ws.withdraw_forward_ends(&doing, cx);
                    ws.refuse(refused.to_owned(), cx);
                }
                if ws.home.activations_out == 0 {
                    if let Some(again) = ws.home.reselect.take() {
                        ws.reselect(again, cx);
                    } else {
                        // The cluster may already be the active one, with nothing else to say
                        // it changed.
                        ws.finish_cross_cluster_problem(false, window, cx);
                    }
                }
            });
        });
        self.home._activate_problem.push(task);
    }

    /// Whether a problem click is waiting for its cluster.
    #[cfg(test)]
    pub(in crate::ui) fn problem_waiting_for_test(&self) -> bool {
        self.home.opening_problem.is_some()
    }

    /// A click on a problem of `cluster`'s pod `demo/web`, as a row of the dashboard would make it.
    #[cfg(test)]
    pub(in crate::ui) fn begin_problem_for_test(
        &mut self,
        cluster: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = self
            .cluster_summary(cluster, cx)
            .expect("cluster is listed");
        let (pin, slot, server) = (
            summary.read_pin(),
            summary.slot_binding(),
            summary.info.server.clone(),
        );
        let object = OpenObject {
            kind: "pods".into(),
            namespace: Some("demo".into()),
            name: "web".into(),
            cluster: Some(cluster.to_owned()),
            server,
        };
        self.begin_problem(object, slot, pin, window, cx);
    }

    /// Asks again for the cluster the person picked while activations were out. Pinned to what
    /// they picked: if that changed since, or was disconnected, nothing moves.
    fn reselect(&mut self, again: Reselect, cx: &mut Context<Self>) {
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(&again.cluster, again.pin, again.generation)
        });
        cx.spawn(async move |_, _| {
            if let Err(error) = answer.await {
                tracing::warn!(?error, "the picked cluster was not selected again");
            }
        })
        .detach();
    }

    /// Wait for pinned activation and discovery before opening the object, list or dashboard.
    pub(in crate::ui::workspace) fn finish_cross_cluster_problem(
        &mut self,
        moved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(PendingProblem {
            cluster,
            server,
            destination,
            slot,
            set,
            ..
        }) = self.home.opening_problem.as_ref()
        else {
            return false;
        };
        let current = self.cluster_summary(cluster, cx).is_some_and(|summary| {
            !summary.paused && summary.slot_binding() == *slot && summary.info.server == *server
        });
        let active = self.cluster.as_deref() == Some(cluster);
        // Another set opened since the click is not the click's to close.
        let other_set = self
            .sets
            .running
            .as_ref()
            .is_some_and(|running| Some(running.list.entity_id()) != *set);
        // The cluster moves to one that is not the click's while its own activation, or an
        // earlier click's, is still out.
        let moved_away = moved && !active && self.home.activations_out == 0;
        if !current || other_set || moved_away {
            self.home.opening_problem = None;
            return false;
        }
        // An activation still out moves the cluster when it is answered: wait for the last.
        if self.home.activations_out > 0 {
            return false;
        }
        let selects = matches!(destination, Destination::Cluster);
        if !active
            || (!selects
                && self
                    .model
                    .read(cx)
                    .discovered(cluster)
                    .is_none_or(|found| found.discovery.is_none()))
        {
            return false;
        }
        // A discovery that could not vouch for every API group proves nothing about a kind it
        // lacks: the click waits for the next one, and is refused if that lacks it too.
        // A Helm release is no discovered kind: its tab opens whatever discovery holds.
        if let Some(kind) = destination.resource_kind()
            && self.nav_entry(kind, cx).is_none()
            && let Some(found) = self
                .model
                .read(cx)
                .discovered(cluster)
                .and_then(|found| found.discovery.clone())
            && !found.incomplete_groups.is_empty()
            && let Some(pending) = self.home.opening_problem.as_mut()
            && pending
                .partial
                .as_ref()
                .is_none_or(|seen| Arc::ptr_eq(seen, &found))
        {
            let epoch = pending.epoch;
            let first = pending.partial.is_none();
            pending.partial = Some(found);
            if first {
                self.give_up_on_partial_discovery(epoch, window, cx);
            }
            return false;
        }
        let pending = self.home.opening_problem.take().expect("checked above");
        if let Err(error) = self.check_destination(&pending, cx) {
            self.refuse(error.for_person(), cx);
            return true;
        }
        self.sidebar_cursor = Some(pending.cluster.clone());
        self.leave_home();
        self.list_in_front = false;
        // A member of the open set, only selected, keeps the set open.
        if self.sets.is_open() && !(selects && self.sets.has_member(Some(&pending.cluster))) {
            self.close_list(cx);
            if selects {
                // Back to what the cluster showed before the set.
                self.sync(window, cx);
            }
        }
        match pending.destination {
            Destination::Cluster => crate::ui::palette::note_cluster(&pending.cluster, cx),
            Destination::Object(object) => self.open_object(&object, window, cx),
            Destination::List(list) => self.open_problem_list(list, window, cx),
            Destination::Overview => self.open_dashboard(window, cx),
            Destination::Helm => {
                self.show_helm_releases(&ShowHelmReleases::of(pending.cluster), window, cx);
                self.on_helm(cx, |view, cx| view.show_problems(window, cx));
            }
        }
        if pending.keyboard {
            // Again once the opened tab or list has settled: an existing tab claims focus
            // when it is shown.
            cx.defer_in(window, |ws, window, cx| {
                window.focus(&ws.focus, cx);
                crate::ui::focus::release_unfocused_input(window, cx);
            });
        }
        cx.notify();
        true
    }

    fn check_destination(&self, pending: &PendingProblem, cx: &App) -> Result<(), ActionError> {
        match &pending.destination {
            Destination::Object(object) => self.check_open_object_alone(object, cx),
            Destination::List(list) if self.nav_entry(list.kind, cx).is_none() => {
                Err(ActionError::rejected::<OpenHomeProblemList>(format!(
                    "This cluster does not list {}.",
                    list.filter.label
                )))
            }
            _ => Ok(()),
        }
    }

    /// Bounds the wait for a fuller discovery: the click is refused when none came in time,
    /// instead of waiting silently for good. Moves on with the next navigation or click.
    fn give_up_on_partial_discovery(
        &mut self,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.home._partial_wait = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PARTIAL_DISCOVERY_WAIT).await;
            let _ = this.update_in(cx, |ws, window, cx| {
                let waiting = ws
                    .home
                    .opening_problem
                    .as_ref()
                    .is_some_and(|pending| pending.epoch == epoch && pending.partial.is_some());
                if !waiting {
                    return;
                }
                let pending = ws.home.opening_problem.take().expect("checked above");
                match ws.check_destination(&pending, cx) {
                    Err(error) => ws.refuse(error.for_person(), cx),
                    // The kind arrived without a change that said so: open it now.
                    Ok(()) => {
                        ws.home.opening_problem = Some(PendingProblem {
                            partial: None,
                            ..pending
                        });
                        ws.finish_cross_cluster_problem(false, window, cx);
                    }
                }
            });
        }));
    }
}
