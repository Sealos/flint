# Terminal-style keymap

Flint's own keys always work. An optional keymap adds the keys terminal Kubernetes navigators use, for people who
reach for `j`, `k` and `l` before the mouse. It is off by default.

**Turn it on:** Settings (Cmd-, on macOS, Ctrl-, on Linux) > Keyboard > "Flint and terminal-style", then Save. It
applies at once. The setting is `keymap = "terminal"` in `settings.toml`; `keymap = "default"` or no key turns it off.

The keys are layered over the registered actions: each one runs an action the command palette lists, through the same
handler and the same checks as the menu or a click. With the keymap on, the command palette shows the extra key beside
the action's own shortcut.

## Cluster, problem and resource pickers

Cmd-K (Ctrl-K on Linux) opens Go to Cluster. Type part of a display name or full context name and press Enter to
switch. Rows show health or connection status, plus Keep Watching and Protected when active.
With an empty search, recent picks come first, followed by the remaining clusters in sidebar order.

Cmd-Shift-M (Ctrl-Shift-M on Linux) opens Go to Problem across watched clusters. Critical problems come before
warnings, newest first within each severity. Type to filter and press Enter to open the selected object or Helm release.
Below the rows it says how many watched clusters were checked and how many problems are suppressed, and names the
clusters that could not be checked in full. Each of those has a row too, which opens the cluster.

Cmd-Alt-] and Cmd-Alt-[ (Ctrl-Alt-] and Ctrl-Alt-[ on Linux) open the next and previous problem in that order.
Both wrap around and return focus to the workspace. Separate container problems in one Pod are separate stops.

Cmd-P (Ctrl-P on Linux) and the command palette's Open Kind… action accept Kubernetes plural, singular and short
names, including short names from CRD discovery. For example, `deploy`, `svc`, `po` and `cm` select Deployments,
Services, Pods and Config Maps. Both pickers work with the default keymap. Inside a shell tab on Linux, Ctrl-K and Ctrl-P go to the shell, not to
the pickers.

In a cluster set dashboard's Helm releases, Shift-Left and Shift-Right scroll the member columns while the release
column stays in place. Up and Down reach each cell that holds a release, and Enter or Space opens that member's
Helm releases on it.

## Alerts

Cmd-Shift-A (Ctrl-Shift-A on Linux) opens the sidebar Alerts view, as do View > Show Alerts,
the command palette and the tray. Both keymaps support it. Tab and Shift-Tab move between filters and row
actions. Open Actions to acknowledge or snooze an alert. Escape dismisses the menu.

## Text size

View > Bigger Text (Cmd-= or Cmd-+), Smaller Text (Cmd--) and Actual Size (Cmd-0) change the size of the text in
every window, one pixel at a time from 11 to 22 px; Actual Size returns to the default 15 px. On Linux the keys use
Ctrl. They work with either keymap and everywhere in the window, text fields, shell tabs and log tabs included: a
shell tab's shell never gets these keys. The size is remembered across restarts as `text_size` in `settings.toml`.

## Where the keys work

The letters work in the window, but never in a text field (the list's filter, the log search, a settings field, the
palette) and never in a shell tab: there they are typed or sent to the shell. Press Escape to leave a text field, or
click the list, and the letters work again.

The keys that move over the list or act on the selected object work only while that list and object are on screen. On
Home, in Alerts, on Recordings or the Action Log, behind Settings, on an overview and with the dock maximized they do
nothing, nor while a failed or paused connection is shown in their place, nor on an object whose row a filter hides in
a narrow window that shows only the list. Flint never acts on an object that is not on screen. The menus, the command palette and Flint's own shortcuts
follow the same rule. In the Helm releases and Port Forwards tabs `j`, `k`, `g` and `Shift-G` move over that tab's own
rows, and `d`, `y`, `e`, `l`, `p`, `s` and `Ctrl-D` do nothing. `m` opens a forward's menu, or that of a problem on Home.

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

### In the Helm releases tab

`/` moves to the filter over the releases. In it, `Enter` goes back to the rows with the filter kept, `Down` does the
same and selects the first release shown if none of them is selected, and `Esc` clears it, or leaves it when it is
empty. `Shift-Left` and `Shift-Right` scroll long lines of Values, Manifest and History sideways. These are Flint's own
keys and work with or without the terminal-style keymap.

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
