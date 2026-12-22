//! The Open Shell with Command dialog (#1168): what a shell runs, and in which container when the
//! pod has several. It only asks. Its Open button performs [`RunShellCommand`], which passes
//! every check a plain Shell does, at that moment and through the same path.
//!
//! The dialog opens only once its pod is known, and names it. It is bound to the connection, the
//! object it was opened on and that pod, by uid ([`BoundPod`]): when any of them changes it closes
//! and opens nothing. What Open performs carries the pod and the connection. The pod's uid is
//! checked again when the shell opens, for a workload against pods listed then, and by the core
//! before the exec. The connection is checked then too, so the command never runs as another user.
//! A choice is not kept after the dialog closes, except by its tab.

// module-tests: shell_dialog_tests.rs

use gpui_kit::base::RadioGroup;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::confirm::{self, DialogText, ObjectGuard};
use super::detail::{DetailView, Opening, Subject, reason, refused, shell_label};
use super::registry::{self, OpenShellWithCommand, RunShellCommand};
use super::shell_command::ShellCommand;
use super::terminal_model::{BoundPod, ShellRequest};
use super::workspace::Workspace;
use super::write_binding::connection_changed_text;

/// The tallest the list of containers grows before it scrolls.
const CONTAINERS_HEIGHT: f32 = 140.;

/// What to run, as picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    Default,
    Bash,
    Sh,
    Custom,
}

impl Pick {
    /// Every choice in order, today's shell first.
    const ALL: [Pick; 4] = [Pick::Default, Pick::Bash, Pick::Sh, Pick::Custom];

    fn id(self) -> &'static str {
        match self {
            Pick::Default => "shell-command-default",
            Pick::Bash => "shell-command-bash",
            Pick::Sh => "shell-command-sh",
            Pick::Custom => "shell-command-custom",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Pick::Default => "Default (bash, else sh)",
            Pick::Bash => "bash",
            Pick::Sh => "sh",
            Pick::Custom => "Custom command",
        }
    }
}

/// A container the dialog offers.
struct Offered {
    name: String,
    default: bool,
    running: bool,
}

/// The dialog's controls.
struct ShellForm {
    /// The containers to pick from; empty when there is nothing to pick.
    containers: Vec<Offered>,
    /// The container picked.
    container: String,
    pick: Pick,
    input: Entity<InputState>,
    /// Why Open did nothing.
    error: Option<String>,
    _typed: Subscription,
}

impl ShellForm {
    fn new(
        containers: Vec<Offered>,
        container: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("python3 -i"));
        // Typing a command picks it.
        let typed = cx.subscribe(&input, |form, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                if !input.read(cx).value().is_empty() {
                    form.pick = Pick::Custom;
                }
                form.error = None;
                cx.notify();
            }
        });
        Self {
            containers,
            container,
            pick: Pick::Default,
            input,
            error: None,
            _typed: typed,
        }
    }

    fn command(&self, cx: &App) -> Result<ShellCommand, String> {
        match self.pick {
            Pick::Default => Ok(ShellCommand::default()),
            Pick::Bash => Ok(ShellCommand::program("bash")),
            Pick::Sh => Ok(ShellCommand::program("sh")),
            Pick::Custom => {
                ShellCommand::parse(&self.input.read(cx).value()).map_err(str::to_owned)
            }
        }
    }

    fn refuse(&mut self, why: String, cx: &mut Context<Self>) {
        self.error = Some(why);
        cx.notify();
    }

    fn render_containers(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.containers.len() < 2 {
            return None;
        }
        let total = self.containers.len();
        let radios = self.containers.iter().enumerate().map(|(ix, c)| {
            let name = c.name.clone();
            Radio::new(SharedString::from(format!("shell-container-{name}")))
                .small()
                .label(shell_label(&c.name, c.default, c.running))
                .checked(self.container == c.name)
                .disabled(!c.running)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(total)
                .on_change(cx.listener(move |form, _, _, cx| {
                    form.container = name.clone();
                    form.error = None;
                    cx.notify();
                }))
        });
        let group = RadioGroup::new("shell-containers")
            .aria_label("Container")
            .child(v_flex().gap_2().children(radios));
        Some(
            v_flex()
                .gap_1p5()
                .child(div().text_sm().font_semibold().child("Container"))
                .child(
                    div()
                        .id("shell-containers-list")
                        .max_h(px(CONTAINERS_HEIGHT))
                        .overflow_y_scroll()
                        .child(group),
                )
                .into_any_element(),
        )
    }

    fn render_commands(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let radios = Pick::ALL.into_iter().enumerate().map(|(ix, pick)| {
            Radio::new(pick.id())
                .small()
                .label(pick.label())
                .checked(self.pick == pick)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(Pick::ALL.len())
                .on_change(cx.listener(move |form, _, _, cx| {
                    form.pick = pick;
                    form.error = None;
                    cx.notify();
                }))
        });
        RadioGroup::new("shell-commands")
            .aria_label("Command")
            .child(v_flex().gap_2().children(radios))
    }
}

impl Render for ShellForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let danger = cx.theme().danger;
        v_flex()
            .mt_2()
            .gap_3()
            .children(self.render_containers(cx))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(div().text_sm().font_semibold().child("Command"))
                    .child(self.render_commands(cx))
                    .child(
                        Input::new(&self.input)
                            .id("shell-command-input")
                            .aria_label("Custom command")
                            .small(),
                    )
                    .when_some(self.error.clone(), |el, error| {
                        el.child(
                            div()
                                .id("shell-command-error")
                                .aria_label(error.clone())
                                .text_xs()
                                .text_color(danger)
                                .child(error)
                                .test_support(),
                        )
                    }),
            )
    }
}

/// Where the shell opens: what the dialog says, offers and then asks for.
struct Target {
    pod: BoundPod,
    /// The containers to pick from; empty when one was picked already (a row's menu).
    containers: Vec<Offered>,
    container: String,
    /// The sentence that names it.
    says: String,
}

impl Target {
    /// `Err` says why there is no pod to name.
    fn of(detail: &DetailView, action: &OpenShellWithCommand) -> Result<Self, String> {
        let (shell, pod) = detail.shell_target(action.pod.as_deref())?;
        // A menu listed the pod it picked: it must be this one still, which an unknown uid can't
        // tell.
        if action.pod.is_some() {
            pod.check(action.uid.as_deref())?;
        }
        let containers: Vec<Offered> = match &action.container {
            Some(_) => Vec::new(),
            None => shell
                .containers
                .iter()
                .map(|name| Offered {
                    name: name.clone(),
                    default: *name == shell.default,
                    running: !shell.not_running.contains(name),
                })
                .collect(),
        };
        let container = action.container.clone().unwrap_or_else(|| {
            let running = || containers.iter().filter(|c| c.running);
            running()
                .find(|c| c.default)
                .or_else(|| running().next())
                // None runs: the check on Open says so.
                .map_or(shell.default, |c| c.name.clone())
        });
        let object = detail.object();
        let mut says = ShellRequest {
            cluster: object.cluster.clone(),
            namespace: object.namespace.clone().unwrap_or_default(),
            pod: shell.pod,
            container: (containers.len() < 2).then(|| container.clone()),
            command: ShellCommand::default(),
            uid: None,
            on: None,
        }
        .target();
        if let (Subject::Workload(kind), None) = (detail.subject(), &action.pod) {
            says.push_str(&format!(
                ", the first ready pod of {} {}",
                kind.name(),
                object.name
            ));
        }
        Ok(Self {
            pod,
            containers,
            container,
            says,
        })
    }
}

fn dialog(target: &Target) -> DialogText {
    DialogText {
        title: "Open a shell with a command".into(),
        text: format!(
            "Runs in a terminal in {}. Flint checks that it is still the same pod, no more than \
             2 seconds before it asks for the shell, and opens nothing if it was replaced or is \
             gone; a pod replaced after that check is not caught.\n\nThe command runs as typed, without a \
             shell around it: quotes keep words together, and pipes or variables need sh -c '…'. Flint does not \
             save it, but the cluster's audit log may, so leave secrets out.",
            target.says
        ),
        ok: "Open".into(),
        cancel: "Cancel".into(),
        id: "shell-command-description",
        default_cancel: false,
    }
}

/// Says why the object the dialog was opened on is no longer the one shown, or `pod` no longer the
/// pod of that name, if so.
fn object_guard(ws: &Workspace, pod: BoundPod, cx: &Context<Workspace>) -> Option<ObjectGuard> {
    let detail = ws.detail_view()?;
    let shown = detail.entity_id();
    let (name, uid) = {
        let object = detail.read(cx).object();
        (object.name.clone(), object.uid.clone())
    };
    let this = cx.weak_entity();
    Some(ObjectGuard::new(move |cx| {
        let ws = this.upgrade();
        let now = ws
            .as_ref()
            .and_then(|ws| ws.read(cx).detail_view())
            .filter(|detail| detail.entity_id() == shown)
            .map(|detail| detail.read(cx))
            .filter(|now| now.object().uid == uid && !now.is_gone());
        let why = match now {
            Some(now) => now.bound_pod(&pod)?.err()?,
            None => format!("{name} was deleted, replaced or is no longer selected"),
        };
        Some(refused(Opening::Shell, &why))
    }))
}

/// Opens the dialog for the object the detail pane shows.
pub(in crate::ui) fn open(
    ws: &mut Workspace,
    action: &OpenShellWithCommand,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let detail = match ws.shown_detail(cx) {
        Ok(detail) => detail.clone(),
        Err(why) => return ws.refuse(refused(Opening::Shell, why), cx),
    };
    let cluster = detail.read(cx).object().cluster.clone();
    let target = match Target::of(detail.read(cx), action) {
        Ok(target) => target,
        Err(why) => return ws.refuse(refused(Opening::Shell, &why), cx),
    };
    // `on` is read with the guard, so what is confirmed is what the command is bound to.
    let (Some(guard), Some(on), Some(object)) = (
        ws.connection_guard(&cluster, cx),
        ws.slot_on(&cluster, cx),
        object_guard(ws, target.pod.clone(), cx),
    ) else {
        ws.refuse(refused(Opening::Shell, &connection_changed_text()), cx);
        return;
    };
    let text = dialog(&target);
    let Target {
        pod,
        containers,
        container,
        ..
    } = target;
    let form = cx.new(|cx| ShellForm::new(containers, container, window, cx));
    let input = form.read(cx).input.clone();
    let content = form.clone().into();
    let this = cx.weak_entity();
    let still = object.clone();
    let on_ok = move |window: &mut Window, cx: &mut App| {
        if let Some(why) = still.changed(cx) {
            let _ = this.update(cx, |ws, cx| ws.refuse(why, cx));
            return true;
        }
        let command = match form.read(cx).command(cx) {
            Ok(command) => command,
            Err(why) => {
                form.update(cx, |form, cx| form.refuse(why, cx));
                return false;
            }
        };
        let run = RunShellCommand {
            container: Some(form.read(cx).container.clone()),
            pod: Some(pod.clone()),
            on: Some(on),
            command,
        };
        match registry::perform(&run, window, cx) {
            Ok(()) => true,
            Err(e) => {
                let why = match e {
                    registry::ActionError::Rejected { .. } => refused(Opening::Shell, &reason(&e)),
                    _ => refused(Opening::Shell, "it is not available here any more"),
                };
                form.update(cx, |form, cx| form.refuse(why, cx));
                false
            }
        }
    };
    confirm::open_watched(window, cx, text, Some(content), guard, object, on_ok);
    input.update(cx, |input, cx| input.focus(window, cx));
}
