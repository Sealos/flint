//! The cluster dashboard's part of the visible view tree ([`crate::ui::view_state`]): the activity
//! feed's rows.

// module-tests: dashboard_tests.rs

use gpui_kit::Window;
use gpui_kit::test::TestWindowExt as _;

use super::super::view_state::{DashboardState, WarningRowState, level_name};
use super::{DashboardModel, DashboardView, MetricsPanel, WarningsPanel};

impl DashboardView {
    pub(in crate::ui) fn view_state(&self, window: &Window) -> DashboardState {
        let mut state = self.model.view_state();
        state.history_notes = window
            .find_all("history-note")
            .iter()
            .filter_map(|note| note.label().map(str::to_owned))
            .collect();
        state
    }
}

impl DashboardModel {
    pub(in crate::ui) fn view_state(&self) -> DashboardState {
        let (available, total, rows, notice) = match &self.warnings {
            WarningsPanel::Unavailable(missing) => (
                false,
                0,
                &[][..],
                Some(missing.activity_note("Warning events")),
            ),
            WarningsPanel::Rows {
                rows,
                total,
                notice,
                ..
            } => (true, *total, rows.as_slice(), notice.clone()),
        };
        let (cpu_level, memory_level, cpu_reading, memory_reading) = match &self.metrics {
            MetricsPanel::Tiles { cpu, memory, .. } => (
                Some(level_name(cpu.level)),
                Some(level_name(memory.level)),
                Some(cpu.shown_value().to_owned()),
                Some(memory.shown_value().to_owned()),
            ),
            MetricsPanel::Waiting | MetricsPanel::NotInstalled { .. } => (None, None, None, None),
        };
        DashboardState {
            history_notes: Vec::new(),
            cpu_level,
            memory_level,
            cpu_reading,
            memory_reading,
            warnings_notice: notice,
            warnings_available: available,
            warnings_total: total,
            warnings: rows
                .iter()
                .map(|row| WarningRowState {
                    id: format!("dashboard-warning-{}", row.key),
                    age: row.age.clone(),
                    reason: row.reason.clone(),
                    object: row.object.clone(),
                    kind: row.open.as_ref().map(|open| open.kind.clone()),
                    namespace: row.open.as_ref().and_then(|open| open.namespace.clone()),
                    name: row.open.as_ref().map(|open| open.name.clone()),
                    message: row.message.clone(),
                    occurrences: row.occurrences,
                    opens: row.open.is_some(),
                    rollout: row.rollout.map(|state| state.label()),
                })
                .collect(),
        }
    }
}
