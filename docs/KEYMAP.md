# Terminal-style keymap

Flint's own keys always work. An optional keymap adds the keys terminal Kubernetes navigators use, for people who
reach for `j`, `k` and `l` before the mouse. It is off by default.

**Turn it on:** Settings (Cmd-, on macOS, Ctrl-, on Linux) > Keyboard > "Flint and terminal-style", then Save. It
applies at once. The setting is `keymap = "terminal"` in `settings.toml`; `keymap = "default"` or no key turns it off.

The keys are layered over the registered actions: each one runs an action the command palette lists, through the same
handler and the same checks as the menu or a click. With the keymap on, the command palette shows the extra key beside
the action's own shortcut.

## Cluster and resource pickers

Cmd-K (Ctrl-K on Linux) opens Go to Cluster. Type part of a display name or full context name and press Enter to
switch. With an empty search, recent picks come first, followed by the remaining clusters in sidebar order. Each row
shows the cluster's health marker (status dot and problem count or state), a Keep Watching marker when watched in the
background, and a lock marker when the cluster is protected.

Cmd-P (Ctrl-P on Linux) and the command palette's Open Kind… action accept Kubernetes plural, singular and short
names, including short names from CRD discovery. For example, `deploy`, `svc`, `po` and `cm` select Deployments,
Services, Pods and Config Maps. Both pickers work with the default keymap. Inside a shell tab on Linux, Ctrl-K and Ctrl-P go to the shell, not to
the pickers.

## Problems

Cmd-Shift-M (Ctrl-Shift-M on Linux) opens Go to Problem, listing problems across watched clusters in severity order
(critical before warnings). Type a cluster, object, severity or reason to filter, and press Enter to open the object.

Cmd-Option-] and Cmd-Option-[ (Ctrl-Alt-] and Ctrl-Alt-[ on Linux) run Next Problem and Previous Problem, stepping
through problems across watched clusters in severity order (wrapping at either end) and opening each problem's object.
These shortcuts work with either keymap.

## Alerts

Cmd-Shift-A (Ctrl-Shift-A on Linux) opens the Alerts inbox with the first row selected. This is the same as
View > Show Alerts and works with either keymap. Press Escape to return to the Alerts button.

## Where the keys work

The letters work in the window, but never in a text field (the list's filter, the log search, a settings field, the
palette) and never in a shell tab: there they are typed or sent to the shell. Press Escape to leave a text field, or
click the list, and the letters work again.

## Keys

| Key | Does | Action |
|---|---|---|
| `j`, `k` | Move down, up: rows in a list, kinds in the navigation, clusters in the sidebar, links on the overview, lines in a log tab | Select Next / Previous Row, Kind, Cluster, Link, Line |
| `g`, `Shift-G` | First, last row (oldest, newest line in a log tab) | Select First / Last Row, Jump to Oldest / Newest Line |
| `/` | Filter the list; search a log tab; with the sidebar focused, filter the clusters | Focus Filter, Search Logs, Focus Cluster Filter |
| `:` | Open the resource switcher | Toggle Resource Switcher |
| `?` | Open the command palette | Toggle Command Palette |
| `0` | Show every namespace | Show All Namespaces |
| `d` | Show the selected object's overview | Show Overview |
| `y` | Show its YAML | Show YAML |
| `e` | Edit its YAML (the edit is reviewed and confirmed before it is applied, as always) | Edit YAML |
| `l` | Open the selected pod's logs, or a workload's merged logs | Open Logs |
| `p` | Open the previous instance's logs | Open Previous Logs |
| `s` | Open a shell in the selected pod | Open Shell |
| `m` | Open the selected row's menu | Show Row Menu |
| `Ctrl-D` | Delete the selected object: opens the delete confirmation | Delete Object |
| `Left`, `Right` | With the list's rows focused, scroll the table sideways to reach columns past the pane's edge | |
| `Enter`, `Esc`, the arrows | As in Flint's own keys | |

The keys are for a US keyboard layout.

### Reading a history chart

On a focused CPU or memory history chart, press `Left` or `Right` to read the newest sample.
Press again to move one chart bucket earlier or later. `Home` jumps to the oldest bucket, `End` jumps
to the newest, and `Esc` clears the keyboard readout; with no readout open, `Esc` goes on to its usual
use. Moving the pointer over the chart gives the readout back to the pointer. These are Flint's own keys and work with or
without the terminal-style keymap.

## Writes still ask

`Ctrl-D` is the only key in this keymap that leads to a change on a cluster, and it only opens the same review and
confirmation the row menu's Delete opens: nothing is deleted until you confirm, a protected cluster still needs its
unlock, and a delete your access does not allow is refused with its reason. Scale, restart, cordon, drain, apply and
the other writes have no key here; use the row menu or the command palette.

`l` and `p` only read logs, so they never ask and work on a protected cluster. `s` is different: a shell runs code in
the pod, and Flint treats it as a write ([ADR-0015](./adr/0015-clusters-are-protected-by-default.md)). On a protected
cluster `s` is refused until you unlock the cluster or mark it trusted. It is also refused when your access does not
allow it. When allowed, `s` opens the shell without a confirmation.
