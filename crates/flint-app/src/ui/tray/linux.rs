//! StatusNotifierItem and its flat D-Bus menu. A private session-bus connection
//! owns the item, so closing it unregisters both objects even with no window.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_channel::Sender;
use futures::{
    StreamExt,
    future::{Either, select},
};
use gpui_kit::App;
use zbus::{
    Connection, Proxy, interface,
    object_server::SignalEmitter,
    zvariant::{ObjectPath, Value},
};

use super::{ACTIONS, Choice, Icon, SignInRow, State};

const ITEM: &str = "/StatusNotifierItem";
const MENU: &str = "/Menu";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// The menu id of the first sign-in row.
const FIRST_SIGN_IN: i32 = 5;

/// The menu id of each cluster that ever had a sign-in row. A click can be on a menu drawn before
/// the rows changed, so an id never names another cluster.
#[derive(Default)]
struct SignInIds(Vec<String>);

impl SignInIds {
    fn id(&mut self, row: &SignInRow) -> i32 {
        let known = self.0.iter().position(|cluster| *cluster == row.cluster);
        let at = known.unwrap_or_else(|| {
            self.0.push(row.cluster.clone());
            self.0.len() - 1
        });
        FIRST_SIGN_IN + at as i32
    }

    fn cluster(&self, id: i32) -> Option<&String> {
        self.0.get(usize::try_from(id - FIRST_SIGN_IN).ok()?)
    }
}

#[derive(Clone)]
struct Item {
    current: Arc<Mutex<(u32, State)>>,
    sign_in_ids: Arc<Mutex<SignInIds>>,
    send: Sender<Choice>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "flint"
    }
    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }
    #[zbus(property)]
    fn title(&self) -> String {
        self.current.lock().unwrap().1.summary.clone()
    }
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        match self.current.lock().unwrap().1.icon {
            Icon::Watching => "network-transmit-receive",
            Icon::NotChecked => "network-offline",
            Icon::Blocked => "network-error",
            Icon::Warning => "dialog-warning",
            Icon::Critical => "dialog-error",
        }
    }
    #[zbus(property, name = "XAyatanaLabel")]
    fn label(&self) -> String {
        self.current.lock().unwrap().1.count.clone()
    }
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal, name = "XAyatanaNewLabel")]
    async fn new_label(emitter: &SignalEmitter<'_>, label: &str, guide: &str) -> zbus::Result<()>;

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked(MENU)
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }
    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.send.try_send(Choice::Open);
    }
}

struct Menu(Item);
type Properties = HashMap<String, Value<'static>>;
type Layout = (i32, Properties, Vec<Value<'static>>);
type Event<'a> = (i32, String, Value<'a>, u32);

fn row(id: i32, label: String, enabled: bool) -> Layout {
    let properties = HashMap::from([
        ("label".into(), Value::from(label.replace('_', "__"))),
        ("enabled".into(), Value::from(enabled)),
    ]);
    (id, properties, Vec::new())
}

impl Menu {
    fn rows(&self) -> (u32, Vec<Layout>) {
        let current = self.0.current.lock().unwrap();
        let (revision, state) = &*current;
        // IDs 1..=3 are stable commands and 4 is the summary, which never dispatches.
        let mut rows = vec![row(4, state.summary.clone(), false)];
        let mut ids = self.0.sign_in_ids.lock().unwrap();
        for sign_in in &state.sign_in {
            rows.push(row(ids.id(sign_in), sign_in.text(), true));
        }
        for (i, (_, label)) in ACTIONS.iter().enumerate() {
            rows.push(row(1 + i as i32, label.to_string(), true));
        }
        (*revision, rows)
    }
}

#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        4
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    fn get_layout(&self, parent: i32, depth: i32, _names: Vec<String>) -> (u32, Layout) {
        let (revision, rows) = self.rows();
        if parent != 0 {
            return (
                revision,
                rows.into_iter().find(|r| r.0 == parent).unwrap_or_default(),
            );
        }
        let root = HashMap::from([("children-display".into(), Value::from("submenu"))]);
        let children = if depth == 0 {
            Vec::new()
        } else {
            rows.into_iter().map(Value::from).collect()
        };
        (revision, (0, root, children))
    }

    fn get_group_properties(&self, ids: Vec<i32>, _names: Vec<String>) -> Vec<(i32, Properties)> {
        self.rows()
            .1
            .into_iter()
            .filter(|r| ids.is_empty() || ids.contains(&r.0))
            .map(|(id, props, _)| (id, props))
            .collect()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    fn event(&self, id: i32, event: &str, _data: Value<'_>, _timestamp: u32) {
        if event != "clicked" || id <= 0 {
            return;
        }
        let choice = match ACTIONS.get(id as usize - 1) {
            Some((choice, _)) => Some(choice.clone()),
            None => (self.0.sign_in_ids.lock().unwrap())
                .cluster(id)
                .map(|cluster| Choice::SignIn(cluster.clone())),
        };
        if let Some(choice) = choice {
            let _ = self.0.send.try_send(choice);
        }
    }

    fn event_group(&self, events: Vec<Event<'_>>) -> Vec<i32> {
        for (id, event, data, time) in events {
            self.event(id, &event, data, time);
        }
        Vec::new()
    }
}

async fn serve(item: Item, changed: async_channel::Receiver<()>) -> zbus::Result<()> {
    let bus = Connection::session().await?;
    bus.object_server().at(ITEM, item.clone()).await?;
    bus.object_server().at(MENU, Menu(item.clone())).await?;
    let status = SignalEmitter::new(&bus, ITEM)?;
    let menu = SignalEmitter::new(&bus, MENU)?;
    let watcher = Proxy::new(&bus, WATCHER, "/StatusNotifierWatcher", WATCHER).await?;
    let mut owners = watcher.receive_owner_changed().await?;
    // A desktop may have no watcher, or start one later (e.g. a shell extension).
    loop {
        watcher
            .call_noreply("RegisterStatusNotifierItem", &(ITEM,))
            .await?;
        loop {
            match select(Box::pin(changed.recv()), owners.next()).await {
                Either::Left((Ok(()), _)) => {
                    let (revision, count) = {
                        let current = item.current.lock().unwrap();
                        (current.0, current.1.count.clone())
                    };
                    Item::new_icon(&status).await?;
                    Item::new_title(&status).await?;
                    Item::new_label(&status, &count, "").await?;
                    Menu::layout_updated(&menu, revision, 0).await?;
                }
                Either::Right((Some(Some(_)), _)) => break,
                Either::Right((Some(None), _)) => {}
                _ => return bus.clone().close().await,
            }
        }
    }
}

pub(super) fn start(send: Sender<Choice>, cx: &App) -> impl FnMut(Option<State>) + use<> {
    let executor = cx.background_executor().clone();
    let mut live: Option<(Item, Sender<()>)> = None;
    move |state| {
        let Some(state) = state else {
            live = None;
            return;
        };
        if let Some((item, changed)) = &live
            && !changed.is_closed()
        {
            let mut current = item.current.lock().unwrap();
            current.0 = current.0.wrapping_add(1);
            current.1 = state;
            let _ = changed.try_send(());
            return;
        }
        let item = Item {
            current: Arc::new(Mutex::new((1, state))),
            sign_in_ids: Arc::default(),
            send: send.clone(),
        };
        let (changed, rx) = async_channel::bounded(1);
        live = Some((item.clone(), changed));
        executor
            .spawn(async move {
                if let Err(error) = serve(item, rx).await {
                    tracing::warn!("could not show the tray item: {error}");
                }
            })
            .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_click_on_a_command_dispatches() {
        let (send, choices) = async_channel::unbounded();
        let row = |cluster: &str| SignInRow {
            cluster: cluster.to_owned(),
            label: cluster.to_owned(),
        };
        let rows = vec![row("Quit"), row("beta")];
        let state = super::super::state(1, std::iter::empty(), rows, Default::default()).unwrap();
        let menu = Menu(Item {
            current: Arc::new(Mutex::new((1, state))),
            sign_in_ids: Arc::default(),
            send,
        });
        let (revision, (_, _, children)) = menu.get_layout(0, -1, vec![]);
        assert_eq!(revision, 1);
        assert_eq!(children.len(), 6);
        for id in [0, 4, 7, -1] {
            menu.event(id, "clicked", Value::from(0), 0);
        }
        menu.event(3, "hovered", Value::from(0), 0);
        assert!(choices.is_empty());
        for (id, command) in [(1, Choice::Open), (2, Choice::Alerts), (3, Choice::Quit)] {
            menu.event(id, "clicked", Value::from(0), 0);
            assert_eq!(choices.try_recv(), Ok(command));
        }
        // Once the first row is gone, the second keeps its id.
        menu.0.current.lock().unwrap().1.sign_in.remove(0);
        menu.get_layout(0, -1, vec![]);
        menu.event(6, "clicked", Value::from(0), 0);
        assert_eq!(choices.try_recv(), Ok(Choice::SignIn("beta".to_owned())));
    }
}
