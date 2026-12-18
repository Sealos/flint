//! AppKit status items live on the main thread. Dropping the handle removes the item.
use std::sync::Arc;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{NativeIcon, TrayIcon, TrayIconBuilder};

use super::{ACTIONS, Choice, Icon, State};

fn command(id: &str) -> Option<Choice> {
    ACTIONS
        .iter()
        .find(|(_, label)| *label == id)
        .map(|(choice, _)| *choice)
}

pub(super) fn start(send: async_channel::Sender<Choice>) -> impl FnMut(Option<State>) {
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

fn show(item: &mut Option<TrayIcon>, state: State) -> gpui_kit::Result<()> {
    let icon = match state.icon {
        Icon::Watching => NativeIcon::StatusAvailable,
        Icon::Warning => NativeIcon::StatusPartiallyAvailable,
        Icon::Critical => NativeIcon::StatusUnavailable,
    };
    let menu = Menu::new();
    menu.append(&MenuItem::new(&state.summary, false, None))?;
    for name in state.sign_in {
        menu.append(&MenuItem::new(
            format!("Sign in needed: {name}"),
            false,
            None,
        ))?;
    }
    menu.append(&PredefinedMenuItem::separator())?;
    for (choice, label) in ACTIONS {
        if choice == Choice::Quit {
            menu.append(&PredefinedMenuItem::separator())?;
        }
        menu.append(&MenuItem::with_id(label, label, true, None))?;
    }
    if let Some(item) = item {
        item.set_native_icon(Some(icon))?;
        item.set_title(Some(state.count));
        item.set_tooltip(Some(state.summary))?;
        item.set_menu(Some(Box::new(menu)));
    } else {
        *item = Some(
            TrayIconBuilder::new()
                .with_native_icon(icon)
                .with_title(state.count)
                .with_tooltip(state.summary)
                .with_menu(Box::new(menu))
                .build()?,
        );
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
}
