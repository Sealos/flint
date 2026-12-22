//! AppKit status items live on the main thread. Dropping the handle removes the item.
use std::sync::Arc;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{NativeIcon, TrayIcon, TrayIconBuilder, TrayIconEvent};

use super::{ACTIONS, Choice, Icon, SignInRow, State, rebuild_sign_in_rows};

/// Before the context name in a sign-in row's id, so no context can be read as a command.
const SIGN_IN_ID: &str = "sign-in/";

fn command(id: &str) -> Option<Choice> {
    if let Some(cluster) = id.strip_prefix(SIGN_IN_ID) {
        return Some(Choice::SignIn(cluster.to_owned()));
    }
    ACTIONS
        .iter()
        .find(|(_, label)| *label == id)
        .map(|(choice, _)| choice.clone())
}

pub(super) fn start(send: async_channel::Sender<Choice>) -> impl FnMut(Option<State>) {
    // With no handler, tray-icon keeps every pointer move over the item in an unbounded channel
    // that nothing reads. The menu is all the item does.
    TrayIconEvent::set_event_handler(Some(|_: TrayIconEvent| {}));
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        if let Some(choice) = command(&event.id().0) {
            let _ = send.try_send(choice);
        }
    })));
    let mut item = None;
    move |state| match state {
        None => item = None,
        Some(state) => {
            if let Err(error) = show(&mut item, state) {
                tracing::warn!("could not update the menu bar item: {error}");
            }
        }
    }
}

// Replacing the menu cancels tracking while the dropdown is open.
struct Item {
    tray: TrayIcon,
    menu: Menu,
    summary: MenuItem,
    sign_in: Vec<SignInRow>,
}

fn show(item: &mut Option<Item>, state: State) -> gpui_kit::Result<()> {
    let icon = match state.icon {
        Icon::Watching => NativeIcon::StatusAvailable,
        Icon::NotChecked => NativeIcon::StatusNone,
        Icon::Blocked => NativeIcon::Caution,
        Icon::Warning => NativeIcon::StatusPartiallyAvailable,
        Icon::Critical => NativeIcon::StatusUnavailable,
    };
    if let Some(item) = item {
        item.tray.set_native_icon(Some(icon))?;
        item.tray.set_title(Some(&state.count));
        item.tray.set_tooltip(Some(&state.summary))?;
        item.summary.set_text(&state.summary);
        if rebuild_sign_in_rows(&item.sign_in, &state) {
            while item.sign_in.pop().is_some() {
                item.menu.remove_at(1);
            }
            insert_sign_in_rows(&item.menu, &mut item.sign_in, state.sign_in)?;
        }
        return Ok(());
    }
    let menu = Menu::new();
    let summary = MenuItem::new(&state.summary, false, None);
    menu.append(&summary)?;
    let mut sign_in = Vec::new();
    insert_sign_in_rows(&menu, &mut sign_in, state.sign_in)?;
    menu.append(&PredefinedMenuItem::separator())?;
    for (choice, label) in ACTIONS {
        if choice == Choice::Quit {
            menu.append(&PredefinedMenuItem::separator())?;
        }
        menu.append(&MenuItem::with_id(label, label, true, None))?;
    }
    let tray = TrayIconBuilder::new()
        .with_native_icon(icon)
        .with_title(state.count)
        .with_tooltip(state.summary)
        .with_menu(Box::new(menu.clone()))
        .build()?;
    *item = Some(Item {
        tray,
        menu,
        summary,
        sign_in,
    });
    Ok(())
}

fn insert_sign_in_rows(
    menu: &Menu,
    rows: &mut Vec<SignInRow>,
    new: Vec<SignInRow>,
) -> gpui_kit::Result<()> {
    for row in new {
        let id = format!("{SIGN_IN_ID}{}", row.cluster);
        let item = MenuItem::with_id(id, row.text(), true, None);
        menu.insert(&item, 1 + rows.len())?;
        rows.push(row);
    }
    Ok(())
}

#[test]
fn only_command_ids_dispatch() {
    assert_eq!(command("Open Flint"), Some(Choice::Open));
    assert_eq!(command("Alerts"), Some(Choice::Alerts));
    assert_eq!(command("Quit"), Some(Choice::Quit));
    assert_eq!(command("Sign in needed: Quit"), None);
    assert_eq!(command("4"), None);
    assert_eq!(
        command("sign-in/Quit"),
        Some(Choice::SignIn("Quit".to_owned()))
    );
}
