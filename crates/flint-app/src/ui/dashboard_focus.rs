//! The focus of the Overview's rows. Each row's handle belongs to what the row is about, not to
//! its place, and a focused row that goes hands the focus to its neighbour, or to the page.

// module-tests: dashboard_tests.rs

use gpui_kit::{App, FocusHandle, Window};

use super::overview::{CapacityPanel, ProblemsPanel};
use super::{DashboardModel, WarningsPanel};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Problems,
    Warnings,
    Nodes,
}

type Rows = Vec<(Section, String, FocusHandle)>;

#[derive(Default)]
pub struct RowFocus {
    rows: Rows,
    /// The rows of the last frame drawn, until the next one has looked at them.
    before: Option<Rows>,
}

impl RowFocus {
    /// Takes on the rows of `model`, keeping the handle of each that was there.
    pub fn follow(&mut self, model: &DashboardModel, cx: &mut App) {
        let mut keys = Vec::new();
        if let ProblemsPanel::Rows { rows, .. } = &model.problems {
            keys.extend(rows.iter().map(|row| (Section::Problems, row.id.clone())));
        }
        if let WarningsPanel::Rows { rows, .. } = &model.warnings {
            let linked = rows.iter().filter(|row| row.open.is_some());
            keys.extend(linked.map(|row| (Section::Warnings, row.key.clone())));
        }
        if let CapacityPanel::Known { rows, .. } = &model.capacity {
            keys.extend(rows.iter().map(|row| (Section::Nodes, row.node.clone())));
        }
        let rows = keys
            .into_iter()
            .map(|(section, key)| {
                // A problem row shares the handle its menu gives back to.
                let handle = (section == Section::Problems)
                    .then(|| model.actions.focus_of(&key))
                    .flatten()
                    .or_else(|| self.of(section, &key))
                    .unwrap_or_else(|| cx.focus_handle());
                (section, key, handle)
            })
            .collect();
        let old = std::mem::replace(&mut self.rows, rows);
        self.before.get_or_insert(old);
    }

    pub fn of(&self, section: Section, key: &str) -> Option<FocusHandle> {
        self.rows
            .iter()
            .find(|(s, k, _)| *s == section && k == key)
            .map(|(_, _, handle)| handle.clone())
    }

    /// Moves the focus off a row that is gone: to the row now in its place, or to `page`.
    pub fn hand_over(&mut self, page: &FocusHandle, window: &mut Window, cx: &mut App) {
        let Some(before) = self.before.take() else {
            return;
        };
        let Some((section, key, _)) = before.iter().find(|(_, _, h)| h.is_focused(window)) else {
            return;
        };
        if self.of(*section, key).is_some() {
            return;
        }
        let index = before
            .iter()
            .filter(|(s, ..)| s == section)
            .position(|(_, k, _)| k == key)
            .unwrap_or_default();
        let rest: Vec<&FocusHandle> = self
            .rows
            .iter()
            .filter(|(s, ..)| s == section)
            .map(|(_, _, handle)| handle)
            .collect();
        let next = rest.get(index).or(rest.last()).copied().unwrap_or(page);
        window.focus(next, cx);
    }
}
