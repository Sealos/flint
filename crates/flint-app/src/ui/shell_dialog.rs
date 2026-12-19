//! The Open Shell with Command dialog (#1168): what a shell runs, and in which container when the
//! pod has several. It only asks. Its Open button performs [`RunShellCommand`], which passes
//! every check a plain Shell does, at that moment and through the same path.
//!
//! The dialog is bound to the connection and the object it was opened on: when either changes it
//! closes and opens nothing. A choice is not kept after the dialog closes, except by its tab.

// module-tests: shell_dialog_tests.rs

use gpui_kit::base::RadioGroup;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::confirm::{self, DialogText, ObjectGuard};
use super::detail::{DetailView, Opening, ShellPod, Subject, reason, refused, shell_label};
use super::registry::{self, OpenShellWithCommand, RunShellCommand};
use super::shell_command::ShellCommand;
use super::terminal_model::ShellRequest;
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
    /// The container picked; `None` until the pod is known, which opens the default one.
    container: Option<String>,
    pick: Pick,
    input: Entity<InputState>,
    /// Why Open did nothing.
    error: Option<String>,
    _typed: Subscription,
}

impl ShellForm {
    fn new(
        containers: Vec<Offered>,
        container: Option<String>,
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
                .checked(self.container.as_deref() == Some(&c.name))
                .disabled(!c.running)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(total)
                .on_change(cx.listener(move |form, _, _, cx| {
                    form.container = Some(name.clone());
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

/// Where the shell would open: what the dialog says, offers and then asks for.
struct Target {
    /// The pod asked for; `None` for a workload's first ready one, or a pod still loading.
    pod: Option<String>,
    containers: Vec<Offered>,
    container: Option<String>,
    /// The sentence that names it.
    says: String,
}

impl Target {
    fn of(detail: &DetailView, action: &OpenShellWithCommand) -> Self {
        let known: Option<ShellPod> = match &action.pod {
            Some(pod) => detail
                .shell_pods()
                .into_iter()
                .chain(detail.shell_pod())
                .find(|shell| shell.pod == *pod),
            None => detail.shell_pod(),
        };
        let pod = action
            .pod
            .clone()
            .or_else(|| known.as_ref().map(|shell| shell.pod.clone()));
        // Picked already (a row's menu), or asked for here.
        let containers: Vec<Offered> = match (&action.container, &known) {
            (None, Some(shell)) => shell
                .containers
                .iter()
                .map(|name| Offered {
                    name: name.clone(),
                    default: *name == shell.default,
                    running: !shell.not_running.contains(name),
                })
                .collect(),
            _ => Vec::new(),
        };
        let container = action.container.clone().or_else(|| {
            let running = || containers.iter().filter(|c| c.running);
            running()
                .find(|c| c.default)
                .or_else(|| running().next())
                // None runs: the check on Open says so.
                .or_else(|| containers.iter().find(|c| c.default))
                .map(|c| c.name.clone())
        });
        let object = detail.object();
        let namespace = object.namespace.clone().unwrap_or_default();
        let named = match detail.subject() {
            Subject::Pod => Some(object.name.clone()),
            _ => pod.clone(),
        };
        let says = match named {
            Some(named) => ShellRequest {
                cluster: object.cluster.clone(),
                namespace,
                pod: named,
                container: container.clone().filter(|_| containers.len() < 2),
                command: ShellCommand::default(),
            }
            .target(),
            None => format!(
                "the first ready pod of {} in namespace {namespace} on {}",
                object.name,
                flint_core::display::single_line(&object.cluster)
            ),
        };
        Self {
            pod,
            containers,
            container,
            says,
        }
    }
}

fn dialog(target: &Target) -> DialogText {
    DialogText {
        title: "Open a shell with a command".into(),
        text: format!(
            "Runs in a terminal in {}.\n\nThe command runs as typed, without a shell around it: \
             quotes keep words together, and pipes or variables need sh -c '…'. Flint does not \
             save it, but the cluster's audit log may, so leave secrets out.",
            target.says
        ),
        ok: "Open".into(),
        cancel: "Cancel".into(),
        id: "shell-command-description",
        default_cancel: false,
    }
}

/// Says why the object the dialog was opened on is no longer the one shown, if so.
fn object_guard(ws: &Workspace, cx: &Context<Workspace>) -> Option<ObjectGuard> {
    let detail = ws.detail_view()?;
    let shown = detail.entity_id();
    let (name, uid) = {
        let object = detail.read(cx).object();
        (object.name.clone(), object.uid.clone())
    };
    let this = cx.weak_entity();
    Some(ObjectGuard::new(move |cx| {
        let held = this.upgrade().is_some_and(|ws| {
            ws.read(cx).detail_view().is_some_and(|detail| {
                let now = detail.read(cx);
                detail.entity_id() == shown && now.object().uid == uid && !now.is_gone()
            })
        });
        (!held).then(|| {
            refused(
                Opening::Shell,
                &format!("{name} was deleted, replaced or is no longer selected"),
            )
        })
    }))
}

/// Opens the dialog for the object the detail pane shows.
pub(in crate::ui) fn open(
    ws: &mut Workspace,
    action: &OpenShellWithCommand,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(detail) = ws.detail_view() else {
        return;
    };
    let cluster = detail.read(cx).object().cluster.clone();
    let (Some(guard), Some(object)) = (ws.connection_guard(&cluster, cx), object_guard(ws, cx))
    else {
        ws.refuse(refused(Opening::Shell, &connection_changed_text()), cx);
        return;
    };
    let target = Target::of(detail.read(cx), action);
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
            container: form.read(cx).container.clone(),
            pod: pod.clone(),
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
