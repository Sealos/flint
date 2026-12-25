//! Reading a column again after its cluster's connection changed: what the column says about
//! where its context points now, and the click that reads it there.
//!
//! A column is only ever read on the definition it is pinned to. Reopening pins one column anew,
//! to the definition it showed when it was clicked, and keeps the comparison's clusters as they
//! are: none is added and none is dropped.

// module-tests: compare_tests.rs

use flint_core::ConnectionState;
use flint_core::compare::SideState;
use flint_core::display::single_line;
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, v_flex};
use gpui_kit::*;
use serde::Deserialize;

use super::super::dock_model::normalize_server;
use super::super::registry;
use super::super::workspace::server_text;
use super::{CompareView, LEFT_SET, detail, held_back};

/// Read a column whose cluster's connection changed, as that cluster is now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = compare, no_json)]
#[serde(deny_unknown_fields)]
pub struct ReopenCompareColumn {
    pub cluster: String,
    /// The definition the column showed: a cluster that changed again since is not read.
    pub definition: u64,
}

/// What a column says of its cluster's connection beside its status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnNote {
    /// Where the context points, once that is not where the comparison opened: drawn, and in
    /// full with the servers.
    pub server: Option<(String, String)>,
    /// For a changed connection: the definition Reopen reads, or why it can't now.
    pub reopen: Option<Result<u64, String>>,
}

/// A server as the UI shows it, on one line.
fn shown_server(server: Option<&str>) -> String {
    single_line(&server_text(server))
}

/// Whether the two are other servers, as the dock tells them apart.
fn differ(a: Option<&str>, b: Option<&str>) -> bool {
    a.map(normalize_server) != b.map(normalize_server)
}

impl CompareView {
    /// What each column says of its cluster's connection now.
    pub(super) fn column_notes(&self, cx: &App) -> Vec<ColumnNote> {
        let known = &self.source.read(cx).clusters;
        (0..self.clusters.len())
            .map(|side| {
                let cluster = &self.clusters[side];
                let changed = self.is_changed(side);
                let pinned = self.pins[side].as_ref().and_then(|p| p.server.as_deref());
                let now = known.iter().find(|c| c.info.name == *cluster);
                let server = if changed {
                    // While a cluster is paused, the server shown may be a fallback.
                    now.filter(|now| !now.paused)
                        .map(|now| now.info.server.as_deref())
                        .filter(|now| differ(*now, pinned))
                        .map(|now| {
                            let start = "Now points at a different API server";
                            let (was, now) = (shown_server(pinned), shown_server(now));
                            let full = if was == now {
                                format!(
                                    "{start}. Both show as {now}: what changed is in a part of \
                                     the URL Flint hides."
                                )
                            } else {
                                format!("{start}. Was {was}, now {now}.")
                            };
                            (start.to_owned(), full)
                        })
                } else {
                    (self.opened_on.get(cluster))
                        .map(|opened| opened.as_deref())
                        .filter(|opened| differ(*opened, pinned))
                        .map(|opened| {
                            let on = format!("On {}", shown_server(pinned));
                            let full = format!(
                                "{on}. This comparison opened on {}.",
                                shown_server(opened)
                            );
                            (on, full)
                        })
                };
                ColumnNote {
                    server,
                    reopen: changed.then(|| self.reopen_check(side, cx)),
                }
            })
            .collect()
    }

    /// Whether column `side` was dropped because its cluster's connection changed.
    fn is_changed(&self, side: usize) -> bool {
        matches!(
            self.comparison.sides.get(side),
            Some(SideState::Unavailable(why)) if why == super::CHANGED
        )
    }

    /// The definition column `side` can be read on now, or why it can't be, as a sentence.
    fn reopen_check(&self, side: usize, cx: &App) -> Result<u64, String> {
        let known = &self.source.read(cx).clusters;
        let cluster = &self.clusters[side];
        if let Some(why) = held_back(cluster, known) {
            return Err(format!("This cluster is {why}."));
        }
        if self.problem_pair {
            // Only the problem can say which cluster is the healthy one now.
            return Err("Compare again from the problem.".to_owned());
        }
        // A member that moved has left its set, and the comparison was kept to the set.
        let left = |members: &Vec<String>| !members.contains(cluster);
        if self.scope.is_some() && self.members.as_ref().is_some_and(left) {
            return Err(sentence(LEFT_SET));
        }
        let now = (known.iter().find(|c| c.info.name == *cluster))
            .ok_or_else(|| "This cluster is not connected.".to_owned())?;
        match now.state {
            ConnectionState::Connected(_) => Ok(now.definition),
            ConnectionState::Connecting => {
                Err("Connecting… Reopen once it is connected.".to_owned())
            }
            ConnectionState::Failed(ref why)
                if why.waits_for_connect()
                    && self.source.read(cx).active.as_deref() == Some(cluster) =>
            {
                Err("Not connected. Choose Connect for this cluster, then Reopen.".to_owned())
            }
            _ => Err("Not connected. Select this cluster to connect it, then Reopen.".to_owned()),
        }
    }

    /// Whether `action` would read its column now: `Err` says why not.
    pub(in crate::ui) fn check_reopen(
        &self,
        action: &ReopenCompareColumn,
        cx: &App,
    ) -> Result<(), String> {
        let side = (self.clusters.iter())
            .position(|cluster| *cluster == action.cluster)
            .filter(|side| self.is_changed(*side))
            .ok_or_else(|| "This cluster's connection has not changed.".to_owned())?;
        if self.reopen_check(side, cx)? == action.definition {
            Ok(())
        } else {
            Err("This cluster's connection changed again. Look at its column first.".to_owned())
        }
    }

    /// Pins the column to its cluster as it is now and reads every column again.
    pub(super) fn reopen_column(&mut self, action: &ReopenCompareColumn, cx: &mut Context<Self>) {
        if self.check_reopen(action, cx).is_err() {
            return;
        }
        let known = &self.source.read(cx).clusters;
        let side = self.clusters.iter().position(|c| *c == action.cluster);
        let now = known.iter().find(|c| c.info.name == action.cluster);
        let (Some(side), Some(now)) = (side, now) else {
            return;
        };
        self.pins[side] = Some(now.read_pin());
        self.refresh(cx);
        // Its last answer was dropped with the old connection: it is read for the first time.
        self.await_first_answer(side, cx);
    }

    /// The server line and Reopen of column `ix`, under its status. `id` tells the places apart.
    pub(super) fn render_note(&self, id: &'static str, ix: usize, cx: &App) -> Option<AnyElement> {
        let note = &self.model.headers.get(ix)?.note;
        if *note == ColumnNote::default() {
            return None;
        }
        let theme = cx.theme();
        let server = note.server.clone().map(|(text, full)| {
            div()
                .id("compare-side-server")
                .w_full()
                .whitespace_normal()
                .text_color(theme.warning)
                .tooltip(move |window, cx| detail::tooltip(full.clone(), window, cx))
                .child(text)
        });
        let reopen = note.reopen.clone().map(|reopen| {
            let button = Button::new(SharedString::from(format!("{id}-{ix}")))
                .xsmall()
                .label("Reopen")
                .disabled(reopen.is_err());
            let to = (note.server.as_ref()).map_or_else(
                || "Read this cluster as it is now.".to_owned(),
                |(_, full)| format!("Read this cluster as it is now. {full}"),
            );
            let (button, why) = match reopen {
                Ok(definition) => (
                    button
                        .tooltip(to)
                        .on_click(registry::on_click(ReopenCompareColumn {
                            cluster: self.clusters[ix].clone(),
                            definition,
                        })),
                    None,
                ),
                Err(why) => (button, Some(why)),
            };
            v_flex()
                .w_full()
                .items_start()
                .child(button)
                .children(why.map(|why| {
                    div()
                        .w_full()
                        .whitespace_normal()
                        .text_color(theme.muted_foreground)
                        .child(why)
                }))
        });
        Some(
            v_flex()
                .w_full()
                .items_start()
                .gap_1()
                .children(server)
                .children(reopen)
                .into_any_element(),
        )
    }
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}
