//! App e2e: the real Flint app, built with `--features automation`, driven over its automation
//! socket through one test per user path (docs/USER-PATHS.md), against the fake API server by
//! default.
//!
//! macOS only, and ignored by default: they open a window, so they need a GUI session. Run them
//! with (see docs/TESTING.md, "Running app e2e"):
//!
//! ```sh
//! FLINT_AUTOMATION_SCREENSHOTS="$PWD/target/e2e-screenshots" \
//!   cargo test -p flint-e2e --test app -- --ignored
//! ```
#![cfg(target_os = "macos")]

mod access;
mod action_log;
mod activity_feed;
mod ai_tools;
mod background;
mod cluster_sets;
mod compare;
mod dashboard_thresholds;
mod dashboard_usage;
mod detail_current;
mod exec_plugins;
mod external_secrets;
mod glance;
mod harness;
mod helm;
mod home_fleet;
mod home_watching;
mod keyboard_palette;
mod keymap;
mod kind;
mod load;
mod m0;
mod m1;
mod m2;
mod m2_shell;
mod m3;
mod m3_edit_actions;
mod m3_write_requests;
mod m3_writes;
mod m4;
mod namespaces;
mod notifications;
mod pointer;
mod port_forwards;
mod quit;
mod recordings;
mod release_memory;
mod settings;
mod sidebar;
mod site_shots;
mod soak;
mod support;
mod window_close;
mod workload_ready;
