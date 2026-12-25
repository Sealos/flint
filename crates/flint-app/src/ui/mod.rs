//! The GPUI front end. Views read from [`clusters::ClustersModel`], which is fed by the core's
//! event stream; the UI never waits on core work (ADR-0002).
//!
//! Views take every color from theme tokens (`cx.theme()`), never a hard-coded color
//! (ARCHITECTURE.md, "Theme tokens only"). The tokens come from Flint Light and Flint Dark
//! ([`theme`]).

mod accent;
mod action_log;
mod action_log_model;
#[cfg(test)]
mod action_log_tests;
mod alert_center;
mod alert_reach;
mod alert_webhook;
#[cfg(test)]
mod alert_webhook_tests;
mod app_menus;
#[cfg(test)]
mod app_menus_tests;
#[cfg(test)]
mod appearance_tests;
#[cfg(feature = "automation")]
mod automation;
mod background;
#[cfg(test)]
mod background_tests;
mod blast_text;
mod closing;
#[cfg(test)]
mod closing_tests;
mod cluster_chip;
mod cluster_name;
mod cluster_tag;
mod clusters;
mod compare;
mod confirm;
mod confirm_keys;
mod connection_failure;
mod connection_progress;
mod connection_route;
mod dashboard;
#[cfg(test)]
#[path = "dashboard_wiring_tests.rs"]
mod dashboard_wiring_tests;
mod detail;
mod dock;
mod dock_model;
#[cfg(test)]
mod dock_tests;
mod error_copy;
mod external_secrets;
mod external_secrets_batches;
mod external_secrets_draw;
mod external_secrets_follow;
mod external_secrets_rows;
mod external_secrets_set;
mod external_secrets_tiles;
mod fleet_plan;
mod fleet_view;
mod focus;
mod held;
mod helm_view;
mod home;
mod home_sets;
mod home_sign_in;
mod home_summary;
mod home_table;
mod icons;
mod keep_watching;
mod keymap;
mod kubeconfig_skipped;
mod kubeconfig_unreadable;
mod list;
mod list_combined_usage;
mod list_coverage;
mod list_model;
mod list_namespaces;
#[cfg(test)]
mod list_sort_tests;
mod list_usage;
mod list_usage_bar;
mod list_usage_workloads;
#[cfg(test)]
mod list_widths_tests;
mod local_socket;
mod log_model;
mod log_view;
mod menu_fit;
mod menu_record;
mod narrow_text;
mod nav;
mod notice;
mod object;
mod object_links;
mod palette;
mod palette_model;
mod pending_threshold;
mod port_forward_row;
mod port_forward_view;
mod problem_coverage;
mod quit_flush;
mod quit_prompt;
mod recordings;
mod recordings_list;
mod recordings_model;
#[cfg(test)]
mod recordings_tests;
mod recordings_uncaptured;
mod registry;
mod resource_actions;
mod row_menu;
mod row_menu_cursor;
mod set_kinds;
mod set_log_view;
mod set_members;
mod set_watch;
mod settings_auto_record;
mod settings_draft;
mod settings_field;
mod settings_keep_watching;
#[cfg(test)]
mod settings_keep_watching_tests;
mod settings_logs_paths;
#[cfg(test)]
mod settings_logs_paths_tests;
mod settings_network;
#[cfg(test)]
mod settings_network_tests;
mod settings_thresholds;
#[cfg(test)]
mod settings_thresholds_tests;
mod settings_view;
#[cfg(test)]
mod settings_view_tests;
mod settings_webhook;
#[cfg(test)]
mod settings_webhook_tests;
mod shell_command;
mod shell_dialog;
mod shown_server;
mod since_last_looked;
mod single_instance;
mod startup;
#[cfg(test)]
mod support_tests;
mod switcher_model;
mod terminal_keys;
mod terminal_model;
mod terminal_palette;
mod terminal_view;
mod text_size;
#[cfg(test)]
mod text_size_tests;
mod theme;
mod tooltip_text;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tray;
mod ui_state;
mod validated_field;
mod version_skew;
#[cfg(any(test, feature = "automation"))]
mod view_state;
mod watch_gaps;
mod workspace;
mod write_binding;
mod write_confirm;
mod write_follow;
mod write_notices;
mod yaml_diff;

use std::cell::Cell;
use std::rc::Rc;

use flint_core::bootstrap::Bootstrap;
use flint_core::{Appearance, CoreHandle};
use gpui_kit::component::ThemeMode;
use gpui_kit::*;

use clusters::ClustersModel;
use gpui_kit::component::input;
use registry::{
    About, ActualSize, AppearanceDark, AppearanceLight, AppearanceSystem, BiggerText, GoBack,
    GoForward, Hide, HideOthers, MinimizeWindow, OpenHelp, OpenSettings, Quit, ShowAll,
    SmallerText, ToggleClusterSwitcher, ToggleCommandPalette, ToggleResourceSwitcher, ZoomWindow,
};
use ui_state::UiState;
use workspace::Workspace;

/// Names a context to activate at startup, exactly as clicking it would. A development and testing
/// aid (for example for agents taking screenshots); it never selects anything else.
const FLINT_CLUSTER: &str = "FLINT_CLUSTER";

pub fn run(boot: Bootstrap) {
    // Before the core starts: a test build refuses unsafe places, and exits instead.
    #[cfg(feature = "automation")]
    let automation = automation::prepare();
    // A Flint already running on this config directory shows a window instead (it may run with
    // none while clusters are kept watching), and this launch ends.
    let kubeconfig = std::env::var_os("KUBECONFIG").unwrap_or_default();
    let instance = match single_instance::claim(&boot.config_dir, &kubeconfig.to_string_lossy()) {
        single_instance::Claim::First(instance) => Some(instance),
        single_instance::Claim::Handed => {
            tracing::info!("Flint is already running: asked it to show a window");
            return;
        }
        single_instance::Claim::Unavailable(e) => {
            tracing::warn!("could not check for a running Flint: {e}");
            None
        }
    };
    // Only in the instance that goes on, and before the core, which waits for its answer.
    boot.start_path_lookup();
    let core = match CoreHandle::start(boot.core_config()) {
        Ok(core) => core,
        Err(e) => {
            tracing::error!("could not start the core runtime: {e}");
            // The login shell leads a session of its own: nothing else ends it.
            flint_core::bootstrap::stop_path_lookup();
            flint_core::bootstrap::flush_logs();
            std::process::exit(1);
        }
    };
    let startup_cluster = match std::env::var_os(FLINT_CLUSTER) {
        None => None,
        Some(value) => match value.into_string() {
            Ok(name) if !name.is_empty() => Some(name),
            Ok(_) => {
                tracing::warn!("FLINT_CLUSTER is empty; starting with nothing selected");
                None
            }
            Err(_) => {
                tracing::warn!("FLINT_CLUSTER is not UTF-8; starting with nothing selected");
                None
            }
        },
    };

    let startup_view = match std::env::var(startup::FLINT_VIEW) {
        Ok(value) if !value.is_empty() => match startup::parse(&value) {
            Some(view) if startup_cluster.is_some() => Some(view),
            Some(_) => {
                tracing::warn!("FLINT_VIEW is ignored without FLINT_CLUSTER");
                None
            }
            None => {
                tracing::warn!(
                    value,
                    "FLINT_VIEW is not kind, kind/name or namespace/kind/name"
                );
                None
            }
        },
        _ => None,
    };
    let settings_dir = boot.config_dir.clone();
    // A development and testing aid, for screenshots of both themes: `light` or `dark`, over the
    // `appearance` setting and macOS.
    let forced_appearance = match std::env::var("FLINT_APPEARANCE").as_deref() {
        Ok("light") => Some(ThemeMode::Light),
        Ok("dark") => Some(ThemeMode::Dark),
        _ => None,
    };

    let settings = boot.settings.clone();
    // Closing the last window quits only while nothing is kept watching ([`background`]), on
    // every platform: GPUI would quit by itself on Linux.
    let app = gpui_kit::application()
        .with_assets(icons::FlintAssets)
        .with_quit_mode(QuitMode::Explicit);
    // macOS: a click on the Dock icon, or opening the app again, with no window open.
    app.on_reopen(background::show_window);
    app.run(move |cx| {
        gpui_kit::init(cx);
        cx.set_global(workspace::SettingsDir(settings_dir.clone()));
        // The window is not open yet: start from the app's appearance; the workspace
        // follows the window's from then on.
        theme::init(
            theme::resolve(
                settings.appearance,
                forced_appearance,
                cx.window_appearance(),
            ),
            cx,
        );
        registry::init(cx);
        install_menus(settings.appearance, cx);
        // Writes under way go on until the process ends, and nothing hears their answers: the
        // action log says so now. A hook of its own, so a slow disk holds back no other.
        let logging = core.clone();
        cx.on_app_quit(move |_| logging.quit_action_log()).detach();
        // On macOS a quit ends the process without returning from `run`.
        let quitting = core.clone();
        let instance_file = instance.map(|instance| serve_reopen(instance, cx));
        let relaunch_reaches = instance_file.is_some();
        cx.on_app_quit(move |cx| {
            let flush = quit_flush::QuitFlush::join(cx);
            flint_core::bootstrap::stop_path_lookup();
            // Background sign-ins end first: nothing else would stop them on the way out.
            let plugins = quitting.stop_keep_watching();
            if let Some(file) = &instance_file {
                file.remove();
            }
            async move {
                plugins.await;
                flush.finish().await;
            }
        })
        .detach();

        let model = cx.new(|cx| ClustersModel::new(core, settings, startup_cluster, cx));
        handle_appearance_menu(&model, cx);
        text_size::install(&model, cx);
        alert_center::install(&model, cx);
        alert_webhook::install(cx);
        // A window opened later (after the last one closed while clusters are kept watching)
        // starts from the saved layout, with no startup view.
        let reopen_model = model.clone();
        let reopen_dir = settings_dir.clone();
        background::install(
            model.clone(),
            crate::notifications::platform_sender(),
            move |cx| {
                let ui_state = UiState::load(reopen_dir.clone());
                let opened =
                    open_main_window(reopen_model.clone(), ui_state, None, forced_appearance, cx);
                if let Err(e) = opened {
                    tracing::error!("could not open a window: {e:#}");
                }
            },
            relaunch_reaches,
            cx,
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        tray::install(&model, cx);
        let ui_state = UiState::load(settings_dir.clone());
        match open_main_window(model, ui_state, startup_view, forced_appearance, cx) {
            #[cfg(feature = "automation")]
            Ok((window, workspace)) => automation::start(automation.clone(), window, workspace, cx),
            #[cfg(not(feature = "automation"))]
            Ok(_) => {}
            Err(e) => {
                tracing::error!("could not open the window: {e:#}");
                cx.quit();
            }
        }
        cx.activate(true);
    });
}

/// Opens a main window on `model`.
fn open_main_window(
    model: Entity<ClustersModel>,
    ui_state: UiState,
    startup_view: Option<startup::StartupView>,
    forced_appearance: Option<ThemeMode>,
    cx: &mut App,
) -> Result<(AnyWindowHandle, Entity<Workspace>)> {
    let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
    let (window, workspace) = gpui_kit::open_window(window_options(bounds), cx, |window, cx| {
        cx.new(|cx| {
            Workspace::new(
                model.clone(),
                ui_state,
                startup_view,
                forced_appearance,
                window,
                cx,
            )
        })
    })?;
    // A window opened again follows what the model already holds (the selected cluster), not
    // only the changes after it.
    model.update(cx, |_, cx| cx.notify());
    #[cfg(feature = "automation")]
    automation::track(window, &workspace, cx);
    Ok((window, workspace))
}

/// Serves the running app's socket: launching Flint again shows a window here
/// ([`single_instance`]). Returns the socket file, removed on quit.
fn serve_reopen(instance: single_instance::Instance, cx: &mut App) -> local_socket::SocketFile {
    // Each request carries where to say whether a window is open once it was handled.
    let (reopens, reopened) = async_channel::unbounded::<std::sync::mpsc::SyncSender<bool>>();
    let file = instance.serve(move || {
        let (shown, answer) = std::sync::mpsc::sync_channel(1);
        reopens.send_blocking(shown).is_ok()
            && answer
                .recv_timeout(single_instance::SHOW_WAIT)
                .unwrap_or(false)
    });
    cx.spawn(async move |cx| {
        while let Ok(shown) = reopened.recv().await {
            let _ = shown.send(cx.update(background::shows_window));
        }
    })
    .detach();
    file
}

/// The main window's options, opening at `bounds`. It cannot be made smaller than
/// [`workspace::MIN_WINDOW_SIZE`], the smallest size the layout works at.
fn window_options(bounds: Bounds<Pixels>) -> WindowOptions {
    let (width, height) = workspace::MIN_WINDOW_SIZE;
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(width), px(height))),
        titlebar: Some(TitlebarOptions {
            // Still the window's name in Mission Control and the Window menu. On macOS the
            // panes reach the window's top edge, the traffic lights centered on their title row
            // ([`theme::traffic_light_inset`]).
            title: Some("Flint".into()),
            appears_transparent: cfg!(target_os = "macos"),
            traffic_light_position: cfg!(target_os = "macos")
                .then(|| gpui_kit::point(px(12.), px(9.))),
        }),
        // The header's controls sit where the title bar was, so AppKit must not take their
        // clicks: the empty parts of those rows move the window ([`theme::moves_window`]).
        app_owns_titlebar_drag: cfg!(target_os = "macos"),
        // Linux desktops match the window to `flint.desktop` (packaging/linux) by this id
        // (Wayland app_id, X11 WM_CLASS), for its icon and taskbar grouping.
        app_id: Some("flint".into()),
        ..Default::default()
    }
}

/// The menus (see [`all_menus`]), every item a registered action (their keys come from the registry)
/// except Services, which the OS fills: the app menu (About Flint, Settings…, Services, Hide Flint, Hide
/// Others, Show All, Quit), Edit (Undo, Redo, Cut, Copy, Paste and Select All, for the text
/// fields), View (the command palette, Appearance), File, Cluster and Resource ([`app_menus`]),
/// Window (Minimize, Zoom) and Help. Quit and Close Window ask first while a session would end ([`closing`]).
/// GPUI shows no menu bar on Linux: there, every item is in the command palette (Ctrl-Shift-P),
/// and Quit and Close Window have their keys too.
fn install_menus(appearance: Appearance, cx: &mut App) {
    closing::install(cx);
    // Hiding is the app's, not a window's.
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &OpenHelp, cx| cx.open_url(env!("CARGO_PKG_REPOSITORY")));
    base::Root::register_plugin(cx, WindowActions::new);
    set_menus(appearance, cx);
}

/// The actions that need a window. They are handled around each window's whole content, dialogs
/// included, and not globally, so the native menu disables them while no window is active.
/// The quit shortcut's message ([`quit_prompt`]) is drawn here too, over dialogs as well.
struct WindowActions;

impl WindowActions {
    fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        quit_prompt::observe(cx);
        Self
    }
}

impl Render for WindowActions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().children(quit_prompt::message(window, cx))
    }
}

impl base::RootPlugin for WindowActions {
    fn decorate(
        &self,
        surface: AnyElement,
        _: &base::Root,
        _: &mut Window,
        _: &mut App,
    ) -> impl IntoElement {
        quit_prompt::listen(div())
            .size_full()
            .on_action(|_: &MinimizeWindow, window, _| window.minimize_window())
            .on_action(|_: &ZoomWindow, window, _| window.zoom_window())
            .child(surface)
    }
}

fn set_menus(appearance: Appearance, cx: &mut App) {
    app_menus::update(cx, |inputs| inputs.appearance = appearance);
}

/// The whole menu bar: the standard menus around File, Cluster and Resource ([`app_menus`]).
fn all_menus(inputs: &app_menus::MenuInputs, enabled: app_menus::Enabled) -> Vec<Menu> {
    vec![
        Menu::new("Flint").items([
            MenuItem::action(registry::label::<About>(), About),
            MenuItem::separator(),
            // "…": it opens a view of its own, as macOS apps write it.
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(registry::label::<Hide>(), Hide),
            MenuItem::action(registry::label::<HideOthers>(), HideOthers),
            MenuItem::action(registry::label::<ShowAll>(), ShowAll),
            MenuItem::separator(),
            MenuItem::action(registry::label::<Quit>(), Quit),
        ]),
        app_menus::file_menu(enabled),
        edit_menu(),
        view_menu(inputs.appearance, inputs.panes, enabled),
        app_menus::cluster_menu(inputs, enabled),
        app_menus::resource_menu(enabled),
        Menu::new("Window").items([
            MenuItem::action(registry::label::<MinimizeWindow>(), MinimizeWindow),
            MenuItem::action(registry::label::<ZoomWindow>(), ZoomWindow),
        ]),
        Menu::new("Help").items([MenuItem::action(registry::label::<OpenHelp>(), OpenHelp)]),
    ]
}

/// Edit: Undo, Redo, Cut, Copy, Paste and Select All, which the focused text field handles. A
/// shell tab keeps its own copy and paste: its keys reach it first, and these do nothing there.
fn edit_menu() -> Menu {
    Menu::new("Edit").items([
        MenuItem::os_action(
            registry::label::<input::Undo>(),
            input::Undo,
            OsAction::Undo,
        ),
        MenuItem::os_action(
            registry::label::<input::Redo>(),
            input::Redo,
            OsAction::Redo,
        ),
        MenuItem::separator(),
        MenuItem::os_action(registry::label::<input::Cut>(), input::Cut, OsAction::Cut),
        MenuItem::os_action(
            registry::label::<input::Copy>(),
            input::Copy,
            OsAction::Copy,
        ),
        MenuItem::os_action(
            registry::label::<input::Paste>(),
            input::Paste,
            OsAction::Paste,
        ),
        MenuItem::os_action(
            registry::label::<input::SelectAll>(),
            input::SelectAll,
            OsAction::SelectAll,
        ),
    ])
}

/// View: the palette, navigation history, alerts, appearance and pane controls.
fn view_menu(
    appearance: Appearance,
    panes: app_menus::PaneMenu,
    enabled: app_menus::Enabled,
) -> Menu {
    let mut items = vec![
        MenuItem::action(
            registry::label::<ToggleCommandPalette>(),
            ToggleCommandPalette,
        ),
        MenuItem::action(
            registry::label::<ToggleResourceSwitcher>(),
            ToggleResourceSwitcher,
        ),
        MenuItem::action(
            registry::label::<ToggleClusterSwitcher>(),
            ToggleClusterSwitcher,
        ),
        MenuItem::action(registry::label::<GoBack>(), GoBack),
        MenuItem::action(registry::label::<GoForward>(), GoForward),
        app_menus::item(alert_center::ShowAlerts, enabled),
        MenuItem::separator(),
        MenuItem::submenu(appearance_menu(appearance)),
        MenuItem::action(registry::label::<BiggerText>(), BiggerText),
        MenuItem::action(registry::label::<SmallerText>(), SmallerText),
        MenuItem::action(registry::label::<ActualSize>(), ActualSize),
        MenuItem::separator(),
    ];
    items.extend(app_menus::pane_items(panes, enabled));
    Menu::new("View").items(items)
}

/// View > Appearance: System, Light and Dark, with a check mark on the current setting.
fn appearance_menu(appearance: Appearance) -> Menu {
    let item = |name: &'static str, action: Box<dyn Action>, this: Appearance| MenuItem::Action {
        name: name.into(),
        action,
        os_action: None,
        checked: appearance == this,
        disabled: false,
    };
    Menu::new("Appearance").items([
        item(
            registry::label::<AppearanceSystem>(),
            Box::new(AppearanceSystem),
            Appearance::System,
        ),
        item(
            registry::label::<AppearanceLight>(),
            Box::new(AppearanceLight),
            Appearance::Light,
        ),
        item(
            registry::label::<AppearanceDark>(),
            Box::new(AppearanceDark),
            Appearance::Dark,
        ),
    ])
}

/// Handles the View > Appearance actions by writing the `appearance` setting, and moves the
/// menu's check mark when the setting changes (from the menu or from `settings.toml`).
fn handle_appearance_menu(model: &Entity<ClustersModel>, cx: &mut App) {
    fn set(model: &Entity<ClustersModel>, appearance: Appearance, cx: &mut App) {
        model.update(cx, |m, _| m.set_appearance(appearance));
    }
    let m = model.clone();
    cx.on_action(move |_: &AppearanceSystem, cx| set(&m, Appearance::System, cx));
    let m = model.clone();
    cx.on_action(move |_: &AppearanceLight, cx| set(&m, Appearance::Light, cx));
    let m = model.clone();
    cx.on_action(move |_: &AppearanceDark, cx| set(&m, Appearance::Dark, cx));
    let shown = Rc::new(Cell::new(model.read(cx).settings.appearance));
    cx.observe(model, move |model, cx| {
        let appearance = model.read(cx).settings.appearance;
        if shown.replace(appearance) != appearance {
            set_menus(appearance, cx);
        }
    })
    .detach();
}
