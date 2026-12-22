//! The port-forward panel (UP-70, UP-73, UP-74): one dock tab per window with a form for the
//! selected pod or service and every forward of the window, under its cluster, each with its
//! local address, state and actions (Stop, Restart, Copy Address, Open in Browser) in buttons
//! and a context menu.
//!
//! The core owns the forwarding and its gate ([`flint_core::port_forward`]). A row holds its
//! forward, so closing the tab or the window, or quitting, stops it. The core ends a forward
//! when a change of cluster, connection or keep watching calls for it, and its row says so.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use flint_core::handle::{AdmittedMember, SlotBinding};
use flint_core::port_forward::{
    DeclaredPort, ForwardRequest, ForwardSnapshot, ForwardState, ForwardTarget, PortForward,
};
use flint_core::{ClusterId, CoreHandle};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_chip::{ClusterChip, cluster_chip};
use super::cluster_tag::ClusterMark;
use super::confirm::DialogText;
use super::dock::{DockItem, TabKey, TabStatus};
use super::dock_model::{self, TabCluster};
use super::port_forward_row::{EndedBy, Expected, ForwardFailed, Row, Tally};
use super::registry::{
    self, ClearEndedForwards, CopyForwardAddress, CopyForwardUrl, OpenForwardedPort,
    RestartPortForward, SelectFirst, SelectLast, SelectNext, SelectPrev, ShowRowMenu,
    StartPortForward, StopPortForward,
};
use super::row_menu::{self, RowMenu, RowMenuHost, RowMenus};

/// What the panel says before anything is forwarded.
pub const EMPTY: &str =
    "No port forwards. Select a pod or service and choose Forward Port from its menu.";
/// The most rows the panel keeps of one context, so a long session's ended forwards stay bounded.
const MAX_ROWS: usize = 32;

/// How long after Stop its row's Dismiss ignores a press: a double click's second one.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(500);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Why a Forward Port did not open.
pub fn refused(why: &str) -> String {
    format!(
        "Can't forward a port: {}.",
        why.trim_end().trim_end_matches('.')
    )
}

/// A typed port: `Ok(None)` when left empty.
pub fn parse_port(text: &str) -> Result<Option<u16>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u16>() {
        Ok(port) if port > 0 => Ok(Some(port)),
        _ => Err(format!("\"{text}\" is not a port from 1 to 65535")),
    }
}

/// The running forwards that would end, by cluster, as a sentence part: `on "prod":
/// default/web (127.0.0.1:8080 → 80); on "dev": …`. Each context is quoted and escaped, so no
/// name can be written to read as another cluster or forward. Empty without any.
pub fn describe_forwards(groups: &[(String, Vec<String>)]) -> String {
    groups
        .iter()
        .filter(|(_, lines)| !lines.is_empty())
        .map(|(cluster, lines)| format!("on {cluster:?}: {}", lines.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}

/// How many forwards `groups` hold.
pub fn count_forwards(groups: &[(String, Vec<String>)]) -> usize {
    groups.iter().map(|(_, lines)| lines.len()).sum()
}

/// The question before ending the running forwards in `groups` by `doing` (a clause such as
/// "Closing this tab"). Enter cancels.
pub fn ending_dialog(
    title: &str,
    doing: &str,
    ok: &str,
    id: &'static str,
    groups: &[(String, Vec<String>)],
) -> DialogText {
    let n = count_forwards(groups);
    let forwards = match n {
        1 => "1 running port forward".to_owned(),
        n => format!("{n} running port forwards"),
    };
    DialogText {
        title: title.into(),
        text: format!(
            "{doing} stops {forwards}, {}. They do not come back by themselves.",
            describe_forwards(groups)
        ),
        ok: ok.into(),
        cancel: "Cancel".into(),
        id,
        default_cancel: true,
    }
}

/// What the form forwards to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormTarget {
    pub cluster: ClusterId,
    pub namespace: String,
    pub target: ForwardTarget,
    /// For a pod, the uid of the one selected.
    pub uid: Option<String>,
    pub ports: Vec<DeclaredPort>,
}

/// The connection a form's target was selected on: what its forward starts through.
#[derive(Clone)]
pub struct FormBinding {
    pub core: CoreHandle,
    pub server: Option<String>,
    /// The context's slot and confirmed definition when the target was selected: a restart
    /// starts only while the context is still on both. `None` for a context not listed.
    pub on: Option<SlotBinding>,
    pub member: Option<AdmittedMember>,
}

/// The ports a target declares, as the form's hint says them.
fn ports_hint(ports: &[DeclaredPort]) -> String {
    let named: Vec<String> = ports
        .iter()
        .map(|p| match &p.name {
            Some(name) => format!("{} ({name})", p.port),
            None => p.port.to_string(),
        })
        .collect();
    if named.is_empty() {
        "It declares no ports: type the one to reach.".to_owned()
    } else {
        format!("Declared: {}", named.join(", "))
    }
}

pub struct PortForwardsView {
    /// The chip of each cluster listed or in the form, as the dock names them.
    chips: Vec<(TabCluster, ClusterChip)>,
    /// The dock shows this panel now ([`Self::set_on_screen`]).
    on_screen: Cell<bool>,
    focus: FocusHandle,
    form: Option<FormTarget>,
    /// Set and cleared with `form`.
    binding: Option<FormBinding>,
    remote: Entity<InputState>,
    local: Entity<InputState>,
    error: Option<String>,
    /// Those of one cluster stand together, in the order the clusters were first used.
    rows: Vec<Row>,
    selected: Option<u64>,
    scroll: ScrollHandle,
    row_menus: RowMenus<u64>,
    menu_unfocused: bool,
    _inputs: [Subscription; 3],
}

impl PortForwardsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let remote = cx.new(|cx| InputState::new(window, cx).placeholder("Port"));
        let local = cx.new(|cx| InputState::new(window, cx).placeholder("Any free port"));
        // Through the action, so Enter takes the workspace's checks as the button does.
        let on_enter = |_: &mut Self,
                        _: &Entity<InputState>,
                        event: &InputEvent,
                        window: &mut Window,
                        cx: &mut Context<Self>| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                window.dispatch_action(Box::new(StartPortForward), cx);
            }
        };
        let focus = cx.focus_handle();
        let inputs = [
            cx.subscribe_in(&remote, window, on_enter),
            cx.subscribe_in(&local, window, on_enter),
            // Focus arriving in the panel while a row menu is open means it left the menu
            // (the form or the panel was focused by an action): the menu closes.
            cx.on_focus_in(&focus, window, |view, _, cx| {
                row_menu::dismiss_open_menu(view, cx);
            }),
        ];
        PortForwardsView {
            chips: Vec::new(),
            on_screen: Cell::new(false),
            focus,
            form: None,
            binding: None,
            remote,
            local,
            error: None,
            rows: Vec::new(),
            selected: None,
            scroll: ScrollHandle::new(),
            row_menus: RowMenus::default(),
            menu_unfocused: false,
            _inputs: inputs,
        }
    }

    /// The clusters the panel names: those of its forwards, in order, then the form's.
    pub fn clusters(&self) -> Vec<TabCluster> {
        let mut clusters: Vec<TabCluster> = Vec::new();
        let rows = self.rows.iter().map(|row| row.cluster.clone());
        for cluster in rows.chain(self.form_cluster()) {
            if !clusters.contains(&cluster) {
                clusters.push(cluster);
            }
        }
        clusters
    }

    /// Sets the chips of [`Self::clusters`] (the dock calls it as their clusters change).
    pub fn set_chips(&mut self, chips: Vec<(TabCluster, ClusterChip)>, cx: &mut Context<Self>) {
        if chips != self.chips {
            self.chips = chips;
            cx.notify();
        }
    }

    /// `cluster`'s chip, by its context alone until the dock has said more.
    pub fn chip(&self, cluster: &TabCluster) -> ClusterChip {
        if let Some((_, chip)) = self.chips.iter().find(|(of, _)| of == cluster) {
            return chip.clone();
        }
        let context = &cluster.context;
        ClusterChip {
            label: dock_model::chip_labels(std::slice::from_ref(context))
                .remove(context)
                .unwrap_or_default()
                .into(),
            tooltip: dock_model::chip_tooltip(cluster).into(),
            ..ClusterChip::default()
        }
    }

    /// What each of `clusters` shows in a question about its forwards.
    pub fn marks(&self, clusters: &[TabCluster]) -> Vec<ClusterMark> {
        clusters
            .iter()
            .filter_map(|cluster| self.chip(cluster).mark.mark)
            .collect()
    }

    /// Whether the dock shows this panel: a forward that fails as it starts then says so in
    /// its row alone.
    pub fn set_on_screen(&self, on_screen: bool) {
        self.on_screen.set(on_screen);
    }

    /// Points the form at `target`, selected on `binding`, with its first declared port filled
    /// in, and focuses it.
    pub fn set_target(
        &mut self,
        target: FormTarget,
        binding: FormBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let first = target.ports.first().map(|p| p.port.to_string());
        self.remote.update(cx, |input, cx| {
            input.set_value(first.unwrap_or_default(), window, cx);
            input.focus(window, cx);
        });
        self.local
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.form = Some(target);
        self.binding = Some(binding);
        self.error = None;
        cx.notify();
    }

    /// Whether the form's target was selected on `member` (`None`: outside a set).
    pub fn form_bound_to(&self, member: Option<&AdmittedMember>) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| binding.member.as_ref() == member)
    }

    /// Forgets the form's target: it has to be selected again.
    pub fn clear_form(&mut self, cx: &mut Context<Self>) {
        self.form = None;
        self.binding = None;
        cx.notify();
    }

    /// The cluster the form's target was selected on.
    pub fn form_cluster(&self) -> Option<TabCluster> {
        let (form, binding) = (self.form.as_ref()?, self.binding.as_ref()?);
        Some(TabCluster::new(
            form.cluster.clone(),
            binding.server.as_deref(),
        ))
    }

    /// The context forward `id` was started on.
    pub fn row_context(&self, id: u64) -> Option<&ClusterId> {
        let row = self.rows.iter().find(|row| row.id == id)?;
        Some(&row.cluster.context)
    }

    pub fn can_start(&self) -> bool {
        self.form.is_some()
    }

    /// Starts a forward from the form. A wrong port stays in the form, saying why.
    pub fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(form), Some(binding)) = (self.form.clone(), self.binding.clone()) else {
            return;
        };
        let typed = parse_port(&self.remote.read(cx).value()).and_then(|remote| {
            let remote = remote.ok_or("type the port to reach")?;
            Ok((remote, parse_port(&self.local.read(cx).value())?))
        });
        let (remote_port, local_port) = match typed {
            Ok(ports) => ports,
            Err(why) => {
                self.error = Some(why);
                cx.notify();
                return;
            }
        };
        if !self.make_room(&form.cluster, window, cx) {
            self.error = Some("too many forwards on this cluster: stop one first".to_owned());
            cx.notify();
            return;
        }
        self.error = None;
        let declared = form.ports.iter().find(|p| p.port == remote_port).cloned();
        let forward = binding.core.port_forward(ForwardRequest {
            cluster: form.cluster,
            namespace: form.namespace,
            target: form.target,
            remote_port,
            local_port,
            server: Some(binding.server.clone()),
            uid: form.uid,
            on: binding.on,
        });
        self.add_row(forward, declared, Some(binding), None, window, cx);
    }

    /// Forgets `context`'s oldest ended row if it has all it may; `false` if all are running.
    fn make_room(
        &mut self,
        context: &ClusterId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let on_it = |row: &Row| row.cluster.context == *context;
        if self.rows.iter().filter(|row| on_it(row)).count() < MAX_ROWS {
            return true;
        }
        let ended = |row: &Row| on_it(row) && !row.is_running();
        match self.rows.iter().position(ended) {
            Some(ix) => {
                self.remove_row(ix, window, cx);
                true
            }
            None => false,
        }
    }

    /// Closes the open row menu, if any.
    pub(in crate::ui) fn dismiss_menu(&self, cx: &mut App) {
        row_menu::dismiss_open_menu(self, cx);
    }

    /// Adds `forward` as a row at `at`, else after the others of its cluster, and brings it
    /// into view; focus stays where it is. Its id.
    fn add_row(
        &mut self,
        forward: PortForward,
        declared: Option<DeclaredPort>,
        binding: Option<FormBinding>,
        at: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut updates = forward.updates();
        let shown = forward.snapshot();
        let task = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                let snapshot = updates.latest();
                let kept = this.update(cx, |view, cx| {
                    if let Some(row) = view.rows.iter_mut().find(|r| r.id == id) {
                        // What its menu offers: Open in Browser and Stop or Dismiss.
                        // Compared between the old and the new snapshot: `url` reads the live
                        // state, which is the same on both sides here.
                        let offers = |s: &ForwardSnapshot| {
                            (
                                s.state == ForwardState::Listening && s.local_port.is_some(),
                                s.state.is_finished(),
                            )
                        };
                        let changed = offers(&row.shown) != offers(&snapshot);
                        if row.is_running() && snapshot.state.is_finished() {
                            let expected = row.expected.take().map(|e| EndedBy::Move(e.doing));
                            row.ended_by = row.ended_by.take().or(expected);
                            // One refused as it was started here is on screen already.
                            let seen = snapshot.local_port.is_none() && view.on_screen.get();
                            let failed = matches!(snapshot.state, ForwardState::Failed(_));
                            row.announced = (failed && row.ended_by.is_none() && !seen)
                                .then(|| NEXT_ID.fetch_add(1, Ordering::Relaxed));
                        }
                        row.shown = snapshot;
                        if changed && view.row_menus.open_row() == Some(&id) {
                            row_menu::dismiss_open_menu(view, cx);
                        }
                        cx.notify();
                    }
                });
                if kept.is_err() {
                    return;
                }
            }
        });
        let focus = cx.focus_handle().tab_stop(true);
        let focused = cx.on_focus_in(&focus, window, move |view, _, cx| {
            if let Some(ix) = view.rows.iter().position(|row| row.id == id) {
                view.select_index(ix, cx);
            }
        });
        let request = forward.request();
        let cluster = TabCluster::new(
            request.cluster.clone(),
            request.server.as_ref().and_then(|server| server.as_deref()),
        );
        let ix = at.unwrap_or_else(|| {
            let last = self.rows.iter().rposition(|row| row.cluster == cluster);
            last.map_or(self.rows.len(), |last| last + 1)
        });
        let row = Row {
            id,
            focus,
            cluster,
            forward,
            declared,
            restarted: false,
            stopped_at: None,
            binding,
            ended_by: None,
            expected: None,
            announced: None,
            shown,
            _updates: task,
            _focused: focused,
        };
        self.rows.insert(ix, row);
        self.scroll.scroll_to_item(ix);
        cx.notify();
        id
    }

    pub fn has_row(&self, id: u64) -> bool {
        self.rows.iter().any(|r| r.id == id)
    }

    pub(super) fn has_rows(&self) -> bool {
        !self.rows.is_empty()
    }

    pub(super) fn can_show_row_menu(&self) -> bool {
        self.selected.is_some() && !self.row_menus.is_open()
    }

    /// The panel's answer for Show Row Menu when invoked from inside it.
    pub(super) fn row_menu_available_in(
        &self,
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Option<bool> {
        self.focus
            .contains(focus, window)
            .then(|| self.can_show_row_menu() && !self.is_form_input(focus, window, cx))
    }

    /// The panel's answer for the row-navigation actions when invoked from inside it.
    pub(super) fn row_navigation_available_in(
        &self,
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Option<bool> {
        self.focus.contains(focus, window).then(|| {
            self.has_rows() && !self.row_menus.is_open() && !self.is_form_input(focus, window, cx)
        })
    }

    fn is_form_input(&self, focus: &FocusHandle, window: &Window, cx: &App) -> bool {
        [&self.remote, &self.local]
            .iter()
            .any(|input| input.read(cx).focus_handle(cx).contains(focus, window))
    }

    fn selected_index(&self) -> Option<usize> {
        let id = self.selected?;
        self.rows.iter().position(|row| row.id == id)
    }

    fn select_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.selected = Some(self.rows[ix].id);
        // Gone to, by its notice or by itself.
        self.rows[ix].announced = None;
        self.scroll.scroll_to_item(ix);
        cx.notify();
    }

    fn focus_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get(ix) {
            window.focus(&row.focus, cx);
            self.select_index(ix, cx);
        }
    }

    fn navigate_to_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.row_menus.is_open() {
            return;
        }
        if window
            .focused(cx)
            .is_some_and(|focus| self.is_form_input(&focus, window, cx))
        {
            cx.propagate();
            return;
        }
        self.focus_row(ix, window, cx);
    }

    fn show_selected_row_menu(
        &mut self,
        _: &ShowRowMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            cx.propagate();
            return;
        }
        if !window
            .focused(cx)
            .is_some_and(|focus| self.row_menu_available_in(&focus, window, cx) == Some(true))
        {
            return;
        }
        let Some(ix) = self.selected_index() else {
            return;
        };
        let shown = self.scroll.bounds();
        let bottom = self.scroll.bounds_for_item(ix).map_or(shown.top(), |row| {
            (row.bottom() + self.scroll.offset().y)
                .max(shown.top())
                .min(shown.bottom())
        });
        self.show_row_menu(ix, point(shown.left() + px(32.), bottom), window, cx);
    }

    fn show_row_menu(
        &mut self,
        ix: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_row(ix, window, cx);
        let row = &self.rows[ix];
        let id = row.id;
        let can_open = row.url().is_some();
        let can_copy = row.address().is_some();
        let has_url = can_open && row.declares_http();
        let stop_label = row.stop_label();
        let can_restart = row.can_restart();
        let focus = self.focus.clone();
        let build: RowMenu =
            Rc::new(move |menu, _, _| {
                menu.when(can_open, |menu| {
                    menu.item(PopupMenuItem::new("Open in Browser").on_click(
                        registry::on_click_in(focus.clone(), OpenForwardedPort { id }),
                    ))
                })
                .when(can_copy, |menu| {
                    menu.item(
                        PopupMenuItem::new("Copy Address").on_click(registry::on_click_in(
                            focus.clone(),
                            CopyForwardAddress { id },
                        )),
                    )
                })
                .when(has_url, |menu| {
                    menu.item(
                        PopupMenuItem::new("Copy URL")
                            .on_click(registry::on_click_in(focus.clone(), CopyForwardUrl { id })),
                    )
                })
                .when(can_restart, |menu| {
                    menu.item(
                        PopupMenuItem::new("Restart").on_click(registry::on_click_in(
                            focus.clone(),
                            RestartPortForward { id },
                        )),
                    )
                })
                .item(
                    PopupMenuItem::new(stop_label)
                        .on_click(registry::on_click_in(focus.clone(), StopPortForward { id })),
                )
            });
        row_menu::show_row_menu_with(self, id, position, build, window, cx);
    }

    /// Takes `forward` as a row, as Start would; its id.
    #[cfg(test)]
    pub fn adopt_for_tests(
        &mut self,
        forward: PortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.add_row(forward, None, None, None, window, cx)
    }

    /// What the form forwards to, as it shows it.
    #[cfg(test)]
    pub fn form_target(&self) -> Option<String> {
        let form = self.form.as_ref()?;
        Some(format!("{}/{}", form.namespace, form.target))
    }

    /// The port typed in the form.
    #[cfg(test)]
    pub fn remote_text(&self, cx: &App) -> String {
        self.remote.read(cx).value().to_string()
    }

    /// Stops forward `id`, whose row stays with Restart and Dismiss; once it has ended, takes
    /// the row away.
    pub fn stop(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.rows.iter().position(|row| row.id == id) else {
            return;
        };
        let now = cx.background_executor().now();
        let row = &mut self.rows[ix];
        if row.stopped_at.is_some_and(|at| now - at < DOUBLE_CLICK) {
            return;
        }
        if row.is_running() {
            row.stopped_at = Some(now);
            row.ended_by = Some(EndedBy::Panel);
            row.forward.stop();
            cx.notify();
        } else {
            self.remove_row(ix, window, cx);
        }
    }

    /// Whether any forward listed has ended.
    pub fn has_ended(&self) -> bool {
        self.rows.iter().any(|row| !row.is_running())
    }

    /// Takes the rows of every ended forward away; running ones stay as they are.
    pub fn clear_ended(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.focus.contains_focused(window, cx);
        while let Some(ix) = self.rows.iter().position(|row| !row.is_running()) {
            self.remove_row(ix, window, cx);
        }
        // Its button goes with the last ended row, and must not take the focus out of the dock.
        if had_focus {
            window.focus(&self.focus, cx);
        }
    }

    /// The forward to look at first on `cluster`: one that failed, else one that runs, else its
    /// first.
    pub fn first_on(&self, cluster: &TabCluster) -> Option<u64> {
        let on_it = |row: &&Row| row.cluster == *cluster;
        let failed = |row: &&Row| on_it(row) && matches!(row.shown.state, ForwardState::Failed(_));
        let runs = |row: &&Row| on_it(row) && row.is_running();
        let mut row = self.rows.iter().find(failed);
        row = row.or_else(|| self.rows.iter().find(runs));
        row.or_else(|| self.rows.iter().find(on_it))
            .map(|row| row.id)
    }

    fn remove_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let row = self.rows.remove(ix);
        let selected = self.selected == Some(row.id);
        if selected {
            self.selected = None;
        }
        if row.focus.contains_focused(window, cx)
            || (selected && self.row_menus.is_open() && self.focus.contains_focused(window, cx))
        {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// Stops every forward. The rows stay and say so.
    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        for row in &mut self.rows {
            if !row.shown.state.is_finished() {
                row.ended_by = Some(EndedBy::Panel);
            }
            row.forward.stop();
        }
        cx.notify();
    }

    /// Says on each running row whose context `ends` says so that `doing` (`switching to
    /// "prod"`), going ahead now, ends it: once the core reports it stopped, the row says so. A
    /// move that does not end a row leaves what an earlier one said on it, and one already ending
    /// by itself stays so. Its id, for
    /// [`Self::move_over`].
    pub fn expect_end(&mut self, doing: &str, ends: impl Fn(&str) -> bool) -> u64 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        for row in self
            .rows
            .iter_mut()
            .filter(|r| r.is_running() && ends(&r.cluster.context))
            .filter(|r| r.shown.state != ForwardState::Stopping || r.expected.is_some())
        {
            row.expected = Some(Expected {
                doing: doing.to_owned(),
                id,
            });
        }
        id
    }

    /// The move `id` is over: a row it did not end no longer expects it to, so a later failure
    /// is not taken for something asked for.
    pub fn move_over(&mut self, id: u64) {
        for row in &mut self.rows {
            row.expected
                .take_if(|e| e.id == id && row.shown.state != ForwardState::Stopping);
        }
    }

    /// `doing` was refused and ends nothing: a row still running no longer expects it to.
    pub fn withdraw_end(&mut self, doing: &str) {
        for row in self.rows.iter_mut().filter(|r| {
            !r.shown.state.is_finished() && r.expected.as_ref().is_some_and(|e| e.doing == doing)
        }) {
            row.expected = None;
        }
    }

    /// The running forwards by cluster, each with its id and line ([`Row::line`]): what a
    /// question names, and what its answer covers.
    pub fn running_groups(&self) -> Vec<(TabCluster, Vec<(u64, String)>)> {
        let mut groups: Vec<(TabCluster, Vec<(u64, String)>)> = Vec::new();
        for row in self.rows.iter().filter(|row| row.is_kept()) {
            let line = (row.id, row.line());
            match groups.last_mut() {
                Some((cluster, lines)) if *cluster == row.cluster => lines.push(line),
                _ => groups.push((row.cluster.clone(), vec![line])),
            }
        }
        groups
    }

    /// The forwards that failed by themselves and that nobody has looked at since, latest first.
    pub fn failures(&self) -> Vec<ForwardFailed> {
        let mut rows: Vec<&Row> = self
            .rows
            .iter()
            .filter(|row| row.announced.is_some())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.announced));
        rows.into_iter()
            .map(|row| ForwardFailed {
                id: row.id,
                cluster: row.cluster.clone(),
                line: row.line(),
                why: match &row.shown.state {
                    ForwardState::Failed(failure) => failure.to_string(),
                    _ => row.state_text(),
                },
            })
            .collect()
    }

    /// Takes the notices of failed forwards away; their rows stay.
    pub fn dismiss_failures(&mut self, cx: &mut Context<Self>) {
        for row in &mut self.rows {
            row.announced = None;
        }
        cx.notify();
    }

    /// Selects and focuses forward `id`'s row, which takes its notice away.
    pub fn show_row(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.rows.iter().position(|row| row.id == id) {
            self.focus_row(ix, window, cx);
        }
    }

    /// How many forwards on `cluster`, its context at its server, have not ended, and how many
    /// failed.
    pub fn counts_on(&self, cluster: &TabCluster) -> (usize, usize) {
        let tally = Tally::of(
            self.rows
                .iter()
                .filter(|row| row.cluster == *cluster)
                .map(|row| &row.shown),
        );
        let running = tally.starting + tally.listening + tally.stopping;
        (running, tally.failed)
    }

    /// The connection forward `id` started on, if known.
    pub fn row_binding(&self, id: u64) -> Option<&FormBinding> {
        self.rows
            .iter()
            .find(|r| r.id == id)
            .and_then(|r| r.binding.as_ref())
    }

    /// Whether forward `id` has ended and can start again.
    pub fn can_restart_row(&self, id: u64) -> bool {
        self.rows.iter().any(|r| r.id == id && r.can_restart())
    }

    /// Starts the ended forward `id` again, on the local port it had if that is known, in place
    /// of its row. `member` is the set member the cluster is now admitted as: the forward must
    /// have started on the same connection. Why not, if so.
    pub fn restart(
        &mut self,
        id: u64,
        member: Option<&AdmittedMember>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let ix = self
            .rows
            .iter()
            .position(|r| r.id == id && r.can_restart())
            .ok_or("it is still running")?;
        let row = &self.rows[ix];
        let binding = row.binding.clone().ok_or("its connection is unknown")?;
        if binding.member.as_ref() != member {
            return Err("its cluster's connection changed; forward the port again".to_owned());
        }
        let mut request = row.forward.request().clone();
        request.local_port = row.shown.local_port.or(request.local_port);
        let declared = row.declared.clone();
        let forward = binding.core.port_forward(request);
        let was_selected = self.selected == Some(self.rows[ix].id);
        self.remove_row(ix, window, cx);
        // In the old row's place, selected if it was.
        let started = self.add_row(forward, declared, Some(binding), Some(ix), window, cx);
        self.rows[ix].restarted = true;
        if was_selected {
            self.selected = Some(started);
        }
        Ok(())
    }

    /// How many forwards have not ended, nor been told to.
    pub fn running(&self) -> usize {
        self.rows.iter().filter(|r| r.is_kept()).count()
    }

    /// How many connections are open through the forwards [`Self::running`] counts.
    pub fn connections(&self) -> usize {
        let running = self.rows.iter().filter(|r| r.is_kept());
        running.map(|r| r.shown.connections).sum()
    }

    /// The local address of forward `id`, while it listens.
    pub fn address(&self, id: u64) -> Option<String> {
        self.rows.iter().find(|r| r.id == id)?.address()
    }

    /// The URL of forward `id`, while it listens on a port that says it speaks HTTP.
    pub fn http_url(&self, id: u64) -> Option<String> {
        let row = self.rows.iter().find(|r| r.id == id)?;
        row.url().filter(|_| row.declares_http())
    }

    /// The address a browser opens for forward `id`, while it listens.
    pub fn url(&self, id: u64) -> Option<String> {
        self.rows.iter().find(|r| r.id == id)?.url()
    }

    /// Whether forward `id` shows the Open in Browser button in its row.
    #[cfg(test)]
    pub fn shows_open_button(&self, id: u64) -> bool {
        self.rows
            .iter()
            .find(|r| r.id == id)
            .is_some_and(|r| r.url().is_some() && r.is_http())
    }

    /// Takes `forward` as a row started on `binding`, as Start would; its id.
    #[cfg(test)]
    pub fn adopt_bound_for_tests(
        &mut self,
        forward: PortForward,
        binding: FormBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.add_row(forward, None, Some(binding), None, window, cx)
    }

    /// Takes `forward` as a row for `declared`, as Start would; its id.
    #[cfg(test)]
    pub fn adopt_declared_for_tests(
        &mut self,
        forward: PortForward,
        declared: DeclaredPort,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.add_row(forward, Some(declared), None, None, window, cx)
    }

    /// The forwards' ids, as listed.
    #[cfg(test)]
    pub fn row_ids(&self) -> Vec<u64> {
        self.rows.iter().map(|row| row.id).collect()
    }

    /// Says what forward `id`'s target declares of its port.
    #[cfg(test)]
    pub fn declare_for_tests(&mut self, id: u64, declared: DeclaredPort) {
        let row = self.rows.iter_mut().find(|row| row.id == id);
        row.expect("listed").declared = Some(declared);
    }

    /// Whether forward `id` offers Copy URL while it listens.
    #[cfg(test)]
    pub fn may_copy_url(&self, id: u64) -> bool {
        self.rows
            .iter()
            .any(|row| row.id == id && row.declares_http())
    }

    /// The local port forward `id` was asked to take.
    #[cfg(test)]
    pub fn asked_local_port(&self, id: u64) -> Option<u16> {
        let row = self.rows.iter().find(|row| row.id == id)?;
        row.forward.request().local_port
    }

    /// Where forward `id`'s row is drawn, and the part of the list that shows.
    #[cfg(test)]
    pub fn row_and_list_bounds(&self, id: u64) -> (Bounds<Pixels>, Bounds<Pixels>) {
        let ix = self
            .rows
            .iter()
            .position(|row| row.id == id)
            .expect("listed");
        let mut row = self.scroll.bounds_for_item(ix).expect("laid out");
        row.origin.y += self.scroll.offset().y;
        (row, self.scroll.bounds())
    }

    #[cfg(test)]
    pub fn form_has_focus(&self, window: &Window, cx: &App) -> bool {
        window
            .focused(cx)
            .is_some_and(|focus| self.is_form_input(&focus, window, cx))
    }

    /// Each row's line, as the window's state reports it.
    #[cfg(any(test, feature = "automation"))]
    pub fn row_labels(&self) -> Vec<String> {
        self.rows.iter().map(Row::label).collect()
    }

    fn render_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let form = self.form.as_ref();
        h_flex()
            .px_3()
            .py_1()
            .gap_2()
            .flex_wrap()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            // The list holds several clusters, so the form names its own.
            .when_some(self.form_cluster(), |el, cluster| {
                let chip = self.chip(&cluster);
                el.child(cluster_chip("forward-cluster", &chip, true, &theme))
            })
            .child(
                div()
                    .id("forward-target")
                    .child(form.map_or("No target selected".to_owned(), |f| {
                        format!("{}/{}", f.namespace, f.target)
                    }))
                    .test_support(),
            )
            .child("Port")
            .child(
                div()
                    .id("forward-remote-field")
                    .w(px(90.))
                    .aria_label("Port on the target")
                    .child(Input::new(&self.remote).id("forward-remote").small()),
            )
            .child("Local port")
            .child(
                div()
                    .id("forward-local-field")
                    .w(px(120.))
                    .aria_label("Local port, empty for any free port")
                    .child(Input::new(&self.local).id("forward-local").small()),
            )
            .child(
                Button::new("forward-start")
                    .primary()
                    .xsmall()
                    .label("Forward")
                    .disabled(form.is_none())
                    .on_click(registry::on_click_in(self.focus.clone(), StartPortForward)),
            )
            .when_some(form, |el, f| {
                el.child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(ports_hint(&f.ports)),
                )
            })
            .when(self.has_ended(), |el| {
                el.child(
                    Button::new("forwards-clear-ended")
                        .ghost()
                        .xsmall()
                        .label("Clear Ended")
                        .on_click(registry::on_click_in(
                            self.focus.clone(),
                            ClearEndedForwards,
                        )),
                )
            })
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .id("forward-error")
                        .aria_label(error.clone())
                        .text_color(theme.danger)
                        .child(error)
                        .test_support(),
                )
            })
    }

    /// The heading over the forwards of `row`'s cluster: its chip, and how they are doing.
    fn render_group(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let chip = self.chip(&row.cluster);
        let of_cluster = self.rows.iter().filter(|r| r.cluster == row.cluster);
        let counts = Tally::of(of_cluster.map(|r| &r.shown)).text();
        let mut label = format!("{}: {counts}", row.cluster.context);
        if let Some(tag) = chip.mark.tag() {
            label.push_str(&format!(", colour tag {}", tag.label()));
        }
        h_flex()
            .id(("forward-group", row.id))
            .role(Role::Heading)
            .aria_label(label)
            .flex_none()
            .px_3()
            .pt_1p5()
            .pb_0p5()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(cluster_chip(
                ("forward-group-cluster", row.id),
                &chip,
                true,
                &theme,
            ))
            .child(counts)
            .test_support()
    }

    fn render_row(&self, row: &Row, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let id = row.id;
        let selected = self.selected == Some(id);
        let request = row.forward.request();
        let failed = matches!(row.shown.state, ForwardState::Failed(_));
        let warned = row.shown.warning.is_some();
        let finished = row.shown.state.is_finished();
        let local = row
            .shown
            .local_port
            .map_or("…".to_owned(), |p| format!("127.0.0.1:{p}"));
        h_flex()
            .id(("forward-row", id))
            .role(Role::Row)
            .aria_label(row.label())
            .aria_selected(selected)
            .test_support()
            .track_focus(&row.focus)
            .relative()
            .flex_none()
            .when(selected, |el| {
                el.bg(theme.table_active)
                    .child(super::theme::selection_edge(
                        theme.table_active_border,
                        px(0.),
                    ))
            })
            .when(!selected, |el| el.hover(|el| el.bg(theme.table_hover)))
            // not-an-action: selects the row, as the keys do; its buttons and menu perform actions.
            .on_click(cx.listener(move |view, _, window, cx| {
                if let Some(ix) = view.rows.iter().position(|row| row.id == id) {
                    view.focus_row(ix, window, cx);
                }
            }))
            // not-an-action: opens the row's menu, as the list's rows do; the menu's items perform actions.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    if let Some(ix) = view.rows.iter().position(|row| row.id == id) {
                        view.show_row_menu(ix, event.position, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .px_3()
            .py_1()
            .gap_3()
            .text_xs()
            .child(format!("{}/{}", request.namespace, request.target))
            .child(format!("{local} → {}", request.remote_port))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(failed, |el| el.text_color(theme.danger))
                    .when(warned && !failed, |el| el.text_color(theme.warning))
                    .when(finished && !failed, |el| {
                        el.text_color(theme.muted_foreground)
                    })
                    .child(row.state_text()),
            )
            .when(row.url().is_some() && row.is_http(), |el| {
                el.child(
                    Button::new(("forward-open", id))
                        .ghost()
                        .xsmall()
                        .label("Open in Browser")
                        .on_click(registry::on_click_in(
                            self.focus.clone(),
                            OpenForwardedPort { id },
                        )),
                )
            })
            .when(row.address().is_some(), |el| {
                el.child(
                    Button::new(("forward-copy", id))
                        .ghost()
                        .xsmall()
                        .label("Copy Address")
                        .on_click(registry::on_click_in(
                            self.focus.clone(),
                            CopyForwardAddress { id },
                        )),
                )
            })
            .when(row.can_restart(), |el| {
                el.child(
                    Button::new(("forward-restart", id))
                        .ghost()
                        .xsmall()
                        .label("Restart")
                        .on_click(registry::on_click_in(
                            self.focus.clone(),
                            RestartPortForward { id },
                        )),
                )
            })
            .child(
                Button::new(("forward-stop", id))
                    .ghost()
                    .xsmall()
                    .label(row.stop_label())
                    .on_click(registry::on_click_in(
                        self.focus.clone(),
                        StopPortForward { id },
                    )),
            )
    }
}

impl DockItem for PortForwardsView {
    fn tab_key(&self) -> TabKey {
        TabKey::Forwards
    }

    fn tab_title(&self) -> SharedString {
        "Port Forwards".into()
    }

    fn tab_tooltip(&self) -> SharedString {
        "Every port forward of this window. They listen on 127.0.0.1 only. Closing this tab stops \
         them."
            .into()
    }

    fn tab_status(&self) -> TabStatus {
        Tally::of(self.rows.iter().map(|row| &row.shown)).status()
    }

    fn tab_status_text(&self) -> String {
        Tally::of(self.rows.iter().map(|row| &row.shown)).text()
    }

    fn tab_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn can_restart(&self) -> bool {
        false
    }
}

impl RowMenuHost for PortForwardsView {
    type Row = u64;

    fn row_menus(&self) -> &RowMenus<u64> {
        &self.row_menus
    }

    fn row_menus_mut(&mut self) -> &mut RowMenus<u64> {
        &mut self.row_menus
    }

    fn is_selected_row(&self, id: &u64) -> bool {
        self.selected == Some(*id)
    }

    fn is_listed_row(&self, id: &u64) -> bool {
        self.has_row(*id)
    }

    fn rows_focus(&self) -> &FocusHandle {
        &self.focus
    }

    fn row_menu_name(id: &u64) -> String {
        format!("forward-row-menu-{id}")
    }
}

impl Render for PortForwardsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Focus went to another pane: the menu must not stay drawn over it. The frame a menu
        // opens in has not drawn it yet, so focus in it shows only from the next frame: the
        // menu goes after two frames in a row with focus outside the panel.
        if self.row_menus.is_open() && !self.focus.contains_focused(window, cx) {
            if self.menu_unfocused {
                row_menu::dismiss_open_menu(self, cx);
            } else {
                self.menu_unfocused = true;
                cx.notify();
            }
        } else {
            self.menu_unfocused = false;
        }
        let muted = cx.theme().muted_foreground;
        let form = self.render_form(cx).into_any_element();
        let rows: Vec<AnyElement> = self
            .rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let drawn = self.render_row(row, cx).into_any_element();
                if ix > 0 && self.rows[ix - 1].cluster == row.cluster {
                    return drawn;
                }
                // One child with its heading, so a row's place in the list is its index.
                v_flex()
                    .flex_none()
                    .child(self.render_group(row, cx))
                    .child(drawn)
                    .into_any_element()
            })
            .collect();
        v_flex()
            .id("port-forwards")
            .track_focus(&self.focus)
            .key_context(registry::PORT_FORWARDS)
            .on_action(cx.listener(|view, _: &SelectPrev, window, cx| {
                let ix = view.selected_index().map_or(0, |ix| ix.saturating_sub(1));
                view.navigate_to_row(ix, window, cx);
            }))
            .on_action(cx.listener(|view, _: &SelectNext, window, cx| {
                let last = view.rows.len().saturating_sub(1);
                let ix = view.selected_index().map_or(0, |ix| (ix + 1).min(last));
                view.navigate_to_row(ix, window, cx);
            }))
            .on_action(cx.listener(|view, _: &SelectFirst, window, cx| {
                view.navigate_to_row(0, window, cx);
            }))
            .on_action(cx.listener(|view, _: &SelectLast, window, cx| {
                view.navigate_to_row(view.rows.len().saturating_sub(1), window, cx);
            }))
            .on_action(cx.listener(Self::show_selected_row_menu))
            .size_full()
            .child(form)
            .when(rows.is_empty(), |el| {
                el.child(
                    div()
                        .id("forwards-empty")
                        .p_3()
                        .text_xs()
                        .text_color(muted)
                        .aria_label(EMPTY)
                        .child(EMPTY)
                        .test_support(),
                )
            })
            .child(
                v_flex()
                    .id("forwards-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows),
            )
            .children(row_menu::drawn_row_menu(self, window, cx))
    }
}

#[cfg(test)]
mod tests {
    use flint_core::port_forward::DeclaredPort;

    use super::{count_forwards, ending_dialog, parse_port, ports_hint, refused};

    // covers UP-73.
    #[test]
    fn a_typed_port_is_a_number_from_1_to_65535_or_empty() {
        assert_eq!(parse_port("  "), Ok(None));
        assert_eq!(parse_port(" 8080 "), Ok(Some(8080)));
        assert_eq!(parse_port("65535"), Ok(Some(65535)));
        for wrong in ["0", "65536", "-1", "http", "80 81"] {
            assert!(parse_port(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_hint_names_declared_ports() {
        let ports = [
            DeclaredPort {
                port: 80,
                name: Some("http".into()),
                app_protocol: None,
            },
            DeclaredPort {
                port: 9000,
                name: None,
                app_protocol: None,
            },
        ];
        assert_eq!(ports_hint(&ports), "Declared: 80 (http), 9000");
        assert!(ports_hint(&[]).contains("no ports"));
    }

    #[test]
    fn the_question_names_cluster_and_ports_and_cancels_on_enter() {
        let groups = vec![
            (
                "prod".to_owned(),
                vec!["web/svc (127.0.0.1:8080 → 80)".to_owned()],
            ),
            (
                "dev".to_owned(),
                vec![
                    "a/b (127.0.0.1:9 → 1)".to_owned(),
                    "c/d (127.0.0.1:8 → 2)".to_owned(),
                ],
            ),
        ];
        let dialog = ending_dialog("Stop?", "Closing this tab", "Stop", "id", &groups);
        assert_eq!(
            dialog.text,
            "Closing this tab stops 3 running port forwards, on \"prod\": web/svc (127.0.0.1:8080 → 80); \
             on \"dev\": a/b (127.0.0.1:9 → 1), c/d (127.0.0.1:8 → 2). They do not come back by themselves."
        );
        assert!(dialog.default_cancel);
        assert_eq!(count_forwards(&groups), 3);
    }

    // A context is quoted and escaped, so its name cannot read as another cluster's forwards.
    #[test]
    fn the_question_escapes_context_names() {
        let groups = vec![(
            "a\": x/y; on \"b\nc".to_owned(),
            vec!["web/svc (127.0.0.1:8080 → 80)".to_owned()],
        )];
        assert_eq!(
            super::describe_forwards(&groups),
            "on \"a\\\": x/y; on \\\"b\\nc\": web/svc (127.0.0.1:8080 → 80)"
        );
    }

    #[test]
    fn a_refusal_reads_as_one_sentence() {
        assert_eq!(
            refused("alpha is protected."),
            "Can't forward a port: alpha is protected."
        );
    }
}
