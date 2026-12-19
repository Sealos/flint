//! Changing a saved set's members (#1067), by choosing them in the sidebar: "Edit Members" starts
//! the choice at the saved members, and "Update Set" writes it and, if the set is open, opens it
//! again.
//!
//! A member that stays keeps the pin it was saved with, so one whose context moved stays marked
//! changed until it is taken out and chosen again. Opening again admits every member through the
//! core and asks what leaving the open view asks; nothing here changes a running set in place,
//! turns Keep Watching on or off, or reaches a cluster.

// module-tests: workspace_sets_tests.rs

use flint_core::cluster_sets::{
    MAX_CLUSTER_SET_MEMBERS, MAX_OPEN_TOGETHER_MEMBERS, MIN_CLUSTER_SET_MEMBERS,
    set_cluster_set_members,
};
use flint_core::settings::ClusterPin;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _, Theme, h_flex, v_flex};
use gpui_kit::*;

use super::super::super::confirm;
use super::super::super::registry::{
    self, ActionError, Bind, EditClusterSet, Guards, OpenClusterSet, ToggleClusterPicking,
    TogglePickedCluster, UpdateClusterSet,
};
use super::{RunningSet, Workspace, member_refusal};

/// The saved set whose members are being chosen.
#[derive(Debug, Clone)]
pub(super) struct Editing {
    pub(super) id: String,
    /// Its members when editing began: the write is refused if they changed since.
    pub(super) original: Vec<ClusterPin>,
    /// Its write is under way: the choice is fixed until it is answered.
    pub(super) saving: bool,
}

/// Whether `chosen` and `saved` name the same members on the same servers, in any order.
fn same_members(chosen: &[ClusterPin], saved: &[ClusterPin]) -> bool {
    chosen.len() == saved.len() && saved.iter().all(|pin| chosen.contains(pin))
}

/// `chosen` as the set is written: members that stay keep their place and saved pin, and new
/// ones follow in the order given.
fn ordered(original: &[ClusterPin], chosen: &[ClusterPin]) -> Vec<ClusterPin> {
    let kept = original.iter().filter(|pin| chosen.contains(pin));
    let added = chosen.iter().filter(|pin| !original.contains(pin));
    kept.chain(added).cloned().collect()
}

/// Whether the open view was opened on other members than the saved ones: the set was edited
/// and not opened again. Unknown (a view with no record of its pins) is not out of date.
fn out_of_date(run: &RunningSet, saved: &[ClusterPin]) -> bool {
    !run.opened.is_empty() && !same_members(&run.opened, saved)
}

impl Workspace {
    pub(super) fn set_edit_guards(guards: Guards<Self>) -> Guards<Self> {
        guards
            .add::<EditClusterSet>(
                // Not while clusters are being chosen: that choice would be lost.
                |ws, _| !ws.sets.saved.is_empty() && !ws.sets.picking,
                |ws, a, _| ws.check_saved::<EditClusterSet>(&a.name),
            )
            .add::<UpdateClusterSet>(
                |ws, _| ws.can_update_set(),
                |_, _, _| Ok::<(), ActionError>(()),
            )
    }

    pub(super) fn bind_set_edit_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<EditClusterSet>(Self::edit_set)
            .bind::<UpdateClusterSet>(Self::update_set)
    }

    /// Whether the choice differs from the set being edited and can be a set.
    fn can_update_set(&self) -> bool {
        self.sets.editing.as_ref().is_some_and(|editing| {
            !editing.saving
                && (MIN_CLUSTER_SET_MEMBERS..=MAX_CLUSTER_SET_MEMBERS)
                    .contains(&self.sets.picked.len())
                && !same_members(&self.sets.picked, &editing.original)
        })
    }

    fn edit_set(&mut self, action: &EditClusterSet, _: &mut Window, cx: &mut Context<Self>) {
        let Some(set) = self.sets.saved.iter().find(|s| s.name == action.name) else {
            return;
        };
        let (id, members) = (set.id.clone(), set.members.clone());
        self.sets.picking = true;
        self.sets.picked = members.clone();
        self.sets.editing = Some(Editing {
            id,
            original: members,
            saving: false,
        });
        self.sets.error = None;
        // The choice is made in the sidebar.
        if self.panes.clusters_collapsed {
            self.panes.clusters_collapsed = false;
            self.save_panes_later(cx);
        }
        cx.notify();
    }

    fn update_set(&mut self, _: &UpdateClusterSet, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_update_set() {
            return;
        }
        let Some(editing) = self.sets.editing.clone() else {
            return;
        };
        let chosen = self.picked_pins(cx);
        // A member added now must be the cluster that was chosen, on the server it was. One
        // that stays is written as saved, whatever its context shows now.
        let names = self.cluster_names(cx);
        let refused = chosen
            .iter()
            .filter(|pin| !editing.original.contains(pin))
            .find_map(|pin| {
                let summary = self.cluster_summary(&pin.context, cx);
                member_refusal(pin, summary, None, &names.exact(&pin.context))
            });
        if let Some(why) = refused {
            self.sets.error = Some(why);
            cx.notify();
            return;
        }
        let members = ordered(&editing.original, &chosen);
        let id = editing.id.clone();
        if let Some(editing) = &mut self.sets.editing {
            editing.saving = true;
        }
        let failed_id = id.clone();
        self.write_sets_or(
            move |dir| set_cluster_set_members(dir, &editing.id, &editing.original, &members),
            move |ws, window, cx| ws.set_updated(&id, window, cx),
            // Refused: the saved set was read again, and the choice, made against what was
            // there before, ends. The next Edit Members starts from what is on disk.
            move |ws, _| {
                if ws.sets.editing.as_ref().is_some_and(|e| e.id == failed_id) {
                    ws.sets.stop_picking();
                }
            },
            window,
            cx,
        );
        cx.notify();
    }

    /// The set `id` was written with the chosen members: the choice is over, and an open view of
    /// it opens again. A set large enough to be open on Home stays there, where its filter and
    /// dashboard follow the new members, unless it now opens combined.
    fn set_updated(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.sets.editing.as_ref().filter(|e| e.id == id) else {
            return;
        };
        let was_large = editing.original.len() > MAX_OPEN_TOGETHER_MEMBERS;
        self.sets.stop_picking();
        let open = self
            .sets
            .running
            .as_ref()
            .is_some_and(|run| run.set_id.as_deref() == Some(id));
        let Some(set) = self.sets.saved.iter().find(|s| s.id == id) else {
            return;
        };
        let (name, large) = (
            set.name.clone(),
            set.members.len() > MAX_OPEN_TOGETHER_MEMBERS,
        );
        let on_home = was_large
            && self.home_shown(cx)
            && self.home.alerts.is_none()
            && self.home.filter.set.as_ref() == Some(&name);
        if on_home && large {
            // The button just used goes with the choice.
            let pane = self.home_pane_focus(cx);
            if !pane.contains_focused(window, cx) && !confirm::any_open(window, cx) {
                window.focus(&pane, cx);
            }
        } else if open || on_home {
            if on_home && self.take_home_dashboard(window, cx) {
                // The questions about leaving give focus back to Home.
                window.focus(&self.home_focus, cx);
            }
            self.open_saved(&OpenClusterSet { name }, window, cx);
        }
    }

    /// The set bar's part for a saved set: "Edit Members", and, while the view shows other
    /// members than the saved ones, that it does, with the way to open it again.
    pub(super) fn render_set_edit(
        &self,
        run: &RunningSet,
        theme: &Theme,
    ) -> Option<impl IntoElement> {
        let id = run.set_id.as_deref()?;
        let set = self.sets.saved.iter().find(|s| s.id == id)?;
        let name = set.name.clone();
        let stale = out_of_date(run, &set.members);
        let mut part = h_flex().gap_2();
        if stale {
            let note = "Saved members changed";
            part = part
                .child(
                    div()
                        .id("set-members-stale")
                        .aria_label(note)
                        .text_color(theme.warning)
                        .child(note)
                        .test_support(),
                )
                .child(
                    Button::new("reopen-cluster-set")
                        .xsmall()
                        .outline()
                        .label("Open Again")
                        .on_click(registry::on_click(OpenClusterSet { name: name.clone() })),
                );
        }
        if !self.sets.picking {
            part = part.child(
                Button::new("edit-cluster-set")
                    .xsmall()
                    .ghost()
                    .label("Edit Members")
                    .on_click(registry::on_click(EditClusterSet { name })),
            );
        }
        Some(part)
    }

    /// The sidebar's foot while a set's members are edited: each chosen member with its way out
    /// (also for one no longer in kubeconfig, which has no row to uncheck), and Update Set.
    pub(super) fn render_set_editor(&self, theme: &Theme, cx: &App) -> Option<impl IntoElement> {
        let editing = self.sets.editing.as_ref()?;
        let name = self
            .sets
            .saved
            .iter()
            .find(|s| s.id == editing.id)
            .map_or("a deleted set", |s| s.name.as_str());
        let title = format!("Editing {name}");
        let names = self.cluster_names(cx);
        let members = self.sets.picked.iter().map(|pin| {
            let context = pin.context.clone();
            let summary = self.cluster_summary(&context, cx);
            let shown = names.exact(&context);
            let refused = member_refusal(pin, summary, None, &shown);
            let label = match refused {
                Some(_) => format!("{shown} (unavailable)"),
                None => shown.clone(),
            };
            h_flex()
                .id(SharedString::from(format!("edit-member-{context}")))
                .aria_label(label.clone())
                .gap_1()
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(
                    Button::new(SharedString::from(format!("remove-member-{context}")))
                        .xsmall()
                        .ghost()
                        .label("Remove")
                        .accessibility_label(format!("Remove {shown} from the set"))
                        .on_click(registry::on_click(TogglePickedCluster { cluster: context })),
                )
                .test_support()
        });
        Some(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .id("editing-set")
                        .aria_label(title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title)
                        .test_support(),
                )
                .child(
                    v_flex()
                        .id("edit-set-members")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .gap_1()
                        .children(members),
                )
                .child(
                    div()
                        .id("picked-count")
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "{} of {MIN_CLUSTER_SET_MEMBERS} to {MAX_CLUSTER_SET_MEMBERS} chosen",
                            self.sets.picked.len()
                        ))
                        .test_support(),
                )
                .child(
                    Button::new("update-cluster-set")
                        .xsmall()
                        .primary()
                        .w_full()
                        .disabled(!self.can_update_set())
                        .label("Update Set")
                        .on_click(registry::on_click(UpdateClusterSet)),
                )
                .child(
                    Button::new("cancel-edit-cluster-set")
                        .xsmall()
                        .ghost()
                        .w_full()
                        .label("Cancel")
                        .disabled(editing.saving)
                        .on_click(registry::on_click(ToggleClusterPicking)),
                ),
        )
    }
}
