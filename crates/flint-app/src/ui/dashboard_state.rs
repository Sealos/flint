//! The cluster dashboard's usage tiles and activity feed in the visible view tree.

// module-tests: dashboard_tests.rs

use gpui_kit::Window;
use gpui_kit::test::TestWindowExt as _;

use super::super::view_state::{DashboardState, WarningRowState, level_name};
use super::overview::CapacityPanel;
use super::{DashboardModel, DashboardView, HistoryRange, MetricTile, MetricsPanel, WarningsPanel};

impl DashboardView {
    pub(in crate::ui) fn view_state(&self, window: &Window) -> DashboardState {
        let mut state = self.model.view_state(self.range);
        state.history_notes = window
            .find_all("history-note")
            .iter()
            .filter_map(|note| note.label().map(str::to_owned))
            .collect();
        state
    }
}

impl DashboardModel {
    pub(in crate::ui) fn view_state(&self, range: HistoryRange) -> DashboardState {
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
        let (cpu, memory) = match &self.metrics {
            MetricsPanel::Tiles { cpu, memory, .. } => (Some(cpu), Some(memory)),
            MetricsPanel::Waiting | MetricsPanel::NotInstalled { .. } => (None, None),
        };
        let samples = |tile: &MetricTile| tile.history(range).values().to_vec();
        let reading = |tile: &MetricTile| tile.shown_value().to_owned();
        let capacity_cpu_used = match &self.capacity {
            CapacityPanel::Known { cards, .. } => cards[0].used.clone(),
            CapacityPanel::Unknown => None,
        };
        DashboardState {
            capacity_cpu_used,
            history_notes: Vec::new(),
            cpu_samples: cpu.map(samples).unwrap_or_default(),
            memory_samples: memory.map(samples).unwrap_or_default(),
            cpu_level: cpu.map(|tile| level_name(tile.level)),
            memory_level: memory.map(|tile| level_name(tile.level)),
            cpu_reading: cpu.map(reading),
            memory_reading: memory.map(reading),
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
