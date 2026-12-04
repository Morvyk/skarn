# Window, layer and panel effects: opacity and blur

Rules in `config.toml` give windows, layer-shell surfaces (rofi, a Quickshell bar) and Skarn's own
panel an **opacity** and a **blurred background**. Applications can ask for blur themselves
(`ext-background-effect-v1`, KDE's blur protocol) and the rules decide whether they get it. This is
the guide; the design and its log are `docs/design/effects/00-contract.md` (§14 is what the code
really does where the text differs), the IPC side is in `docs/IPC.md` ("Effects"), and what to
check on the real machine is `docs/EFX-TTY-CHECKLIST.md`.

**Contents.** [What you get](#what-you-get) · [A first rule](#a-first-rule) ·
[Configuration reference](#configuration-reference) · [Matching](#matching) ·
[Opacity](#opacity) · [Blur](#blur) · [The panel](#the-panel) · [Recipes](#recipes) ·
[IPC](#ipc) · [Captures and screenshots](#captures-and-screenshots) ·
[Performance and observability](#performance-and-observability) ·
[Troubleshooting](#troubleshooting) · [Known limits](#known-limits)

## What you get

* **Opacity rules.** `opacity` (with `opacity_inactive` while a window has no focus and
  `opacity_fullscreen` while it is fullscreen) multiplies the alpha of a window or a layer-shell
  surface. A popup menu of a translucent window stays opaque and readable.
* **Blur rules.** `blur = true` puts a blurred copy of what is behind a surface behind it. The
  look is global (`[blur]`: `size`, `passes`, `noise`, `brightness`, `contrast`, `vibrancy`,
  `vibrancy_darkness`, `xray`) and each rule can override the strength and look for its own
  surfaces (`blur_size`, `blur_brightness`, ...).
* **Client-requested blur.** An application that asks for blur behind (part of) its window gets it,
  unless a rule says otherwise: `blur = false` denies, `blur = true` overrides, `blur = "client"`
  allows even when `[blur] client_requests = false`.
* **The panel included.** `[panel.effects.bar] blur = true` blurs Skarn's own bar; every popup, menu,
  toast and tooltip has a table of its own, and `[[panel_rule]]` adds rules on top.
* **Cheap and idle-safe.** The blur is a dual-Kawase chain in linear light on a half-resolution
  FP16 copy of what is behind the surface. It runs again only when something *behind* the surface
  changes. Typing in a blurred terminal repaints the letters, not the blur; moving the pointer over
  it does nothing; an idle desktop with blurred windows draws no frame and runs no job.
* **Runtime control.** `skarn msg set-window-opacity 0.8` and `skarn msg set-window-blur toggle`
  (bindable), and the window list says which rules matched.
* **Left out on purpose.** Skarn's own titlebars and borders (they stay opaque), the modal dialogs
  (polkit, pickers, the screenshot editor), and the lock screen (opacity only: nothing is ever
  blurred behind a locked session).

## A first rule

```toml
# A translucent, frosted terminal: kitty itself draws a 85 % background (background_opacity in
# kitty.conf), Skarn blurs what is behind it.
[[window_rule]]
app_id = "kitty"
blur = true
blur_size = 8.0
```

Save the file (it reloads at once) and look at `skarn msg windows`: the kitty window now says
`Effects: opacity 1, blur rule, window rules 1`. `skarn --check-config` prints what each rule will do
(`window_rule 1 (line 3): app_id=^(?:kitty)$ -> blur=on blur_size=8`) and notes the mistakes it can
find without running (a rule that sets no effect, a `blur_size` the passes cannot reach, a panel
colour that hides the blur).

A blur is only *seen* where the surface is translucent: a fully opaque surface hides its own
backdrop, and Skarn then builds none (it costs nothing and the debug log says so). Make the
surface translucent in the application (kitty's `background_opacity`, a themed rofi background, a
Qt app's translucent style) or give it an `opacity` below 1.

## Configuration reference

Every table is `deny_unknown_fields`: a typo is an error with its line and column, and the old
configuration stays in effect. A number outside its range is an error, never a silent clamp
(`opacity 2 is outside 0.1 ..= 1`). There are at most **256 rules** in all (`[[window_rule]]`,
`[[layer_rule]]` and `[[panel_rule]]` together). `config.example.toml` has every key; the key lists
of this file and of the example are checked against the code by a unit test.

### `[blur]`

The global look and the master switches. These are the defaults, which are Hyprland's numbers: a
slightly darkened, frosted glass. For a plain blur use `brightness = 1.0`, `contrast = 1.0`,
`vibrancy = 0.0`, `noise = 0.0`.

| Key | Type, range | Default | Meaning |
|-----|-------------|---------|---------|
| `enabled` | bool | `true` | The master switch. `false` builds no blur anywhere and withdraws the client protocols' capability; opacity is not affected |
| `size` | number, 1 to 128 | `12.0` | The blur radius in **logical** pixels: the same on every scale (at your 1.5 a size of 12 is a radius of 18 physical pixels) |
| `passes` | integer, 1 to 6 | `3` | The most down/up levels the chain may use. A ceiling on the cost, not a quality knob: a small `size` uses fewer levels by itself |
| `noise` | number, 0 to 0.2 | `0.0117` | Grain amplitude, static (a function of the pixel position, so it never shimmers); hides banding in the blurred gradients |
| `brightness` | number, 0 to 2 | `0.8172` | A multiplier on the blurred colour (in linear light; HDR highlights are scaled by it too) |
| `contrast` | number, 0 to 2 | `0.8916` | Contrast about mid-grey, applied to the SDR range of the blurred colour |
| `vibrancy` | number, 0 to 1 | `0.1696` | A saturation boost |
| `vibrancy_darkness` | number, 0 to 1 | `0.0` | How much of the boost dark colours get. Global only: no rule overrides it |
| `xray` | bool | `false` | Blur only what is below the windows (the wallpaper and the bottom layers), see [xray](#xray) |
| `client_requests` | bool | `true` | Honour applications that ask for blur (`ext-background-effect-v1` and KDE's `org_kde_kwin_blur`); a rule's `blur` still wins |

```toml
[blur]
size = 14.0
brightness = 1.0      # a plain blur, not Hyprland's darker glass
contrast = 1.0
vibrancy = 0.0
noise = 0.0
```

### `[[window_rule]]`

A rule for toplevel windows (Wayland and X11). All match fields are optional; **all present fields
must match**; a rule without any matches every window. See [Matching](#matching) for the pattern
language. Windows in Skarn are always floating.

#### Match fields

| Key | Type | Matches |
|-----|------|---------|
| `app_id` | pattern or list | The application id (the X11 class for an X window): `skarn msg windows` prints it as `App:` |
| `title` | pattern or list | The current title. A rule that reads the title is re-evaluated whenever the title changes; one that does not costs nothing on a retitle |
| `x11_class` | pattern or list | `WM_CLASS` class. Never matches a Wayland window |
| `x11_instance` | pattern or list | `WM_CLASS` instance. Never matches a Wayland window |
| `x11_type` | pattern or list | The window type word of an X11 window (`normal`, `dialog`, `dropdown_menu`, `tooltip`, ...; one word). Never matches a Wayland window |
| `program` | pattern or list | `/proc/<pid>/comm` of the client (15 characters at most) |
| `sandbox_app_id` | pattern or list | The Flatpak application id of a client that connected through a security context |
| `xwayland` | bool | Whether it is an X11 window |
| `focused` | bool | Whether it has the keyboard focus |
| `fullscreen` | bool | Whether it is fullscreen |
| `maximized` | bool | Whether it is maximised |
| `minimized` | bool | Whether it is minimised |
| `urgent` | bool | Whether it has asked for attention |
| `floating` | bool | Always true in Skarn; accepted so that rules can be shared with other compositors |
| `modal` | bool | Whether it is a modal dialog |
| `dialog` | bool | Whether it has a transient parent |
| `server_decorated` | bool | Whether Skarn draws its titlebar and border |
| `workspace` | pattern or list | The workspace it is on, as the IPC names it (`"3"`, `"special:magic"`) |
| `output` | pattern or list | The output of its workspace (`"DP-1"`) |
| `tag` | pattern or list | Any of its `tag-window` tags |
| `exclude` | table | The same match fields: the rule applies only where the window does **not** match all of them. An empty `exclude` excludes nothing |

#### Effect fields

| Key | Type, range | Meaning |
|-----|-------------|---------|
| `opacity` | number, 0.1 to 1.0 | Multiplies the alpha of the window's surface tree. The bound at 0.1 keeps a typo from making a window invisible |
| `opacity_inactive` | number, 0.1 to 1.0 | Used instead of `opacity` while the window has no focus. Alone, it leaves the focused window opaque |
| `opacity_fullscreen` | number, 0.1 to 1.0 | Used instead of both while the window is fullscreen |
| `blur` | `true`, `false`, `"on"`, `"off"` or `"client"` | `true`/`"on"`: blur the whole window whatever the client asks. `false`/`"off"`: never, and the client's request is refused. `"client"`: only where and if the client asks, even when `[blur] client_requests = false`. Absent: the client's request applies when `client_requests` is on |
| `blur_size` | number, 1 to 128 | This window's blur radius in logical pixels (default: `[blur] size`) |
| `blur_passes` | integer, 1 to 6 | The most levels for this window (default: `[blur] passes`) |
| `blur_noise` | number, 0 to 0.2 | Grain amplitude |
| `blur_brightness` | number, 0 to 2 | Multiplier on the blurred colour |
| `blur_contrast` | number, 0 to 2 | Contrast about mid-grey |
| `blur_vibrancy` | number, 0 to 1 | Saturation boost |
| `blur_xray` | bool | Blur only what is below the windows |
| `blur_radius` | number, 0 to 64 | Corner radius of the blurred shape in logical pixels. Without it, a server-decorated window's blur follows its decoration's rounded corners and anything else is a rectangle |
| `unset` | list of [names](#the-names-unset-takes) | Give earlier rules' values back |

#### Opening fields

How a window opens. These are read once, when the window appears, and the window is matched as
it is at that moment: it has said its application id and its title, it is not focused, maximized
or fullscreen yet, and its workspace is the one it would open on without the rule. A change of
title afterwards moves nothing. A later rule's field replaces an earlier one's. A dialog opens with the window it belongs to, whatever
`open_workspace` and `open_output` say.

| Key | Type | Meaning |
|-----|------|---------|
| `open_workspace` | a workspace: `3`, `"mail"`, `"special"`, `"special:music"`, `"empty"` | The workspace it opens on. It is not switched to |
| `open_output` | string | The output it opens on (`"DP-2"`), on the workspace that output shows. `open_workspace` wins over it |
| `open_size` | `"WIDTHxHEIGHT"` | The size of its frame, titlebar and border included: each in pixels or a percentage of the output's work area (`"1200x800"`, `"60%x70%"`) |
| `open_position` | `"center"` or `"X,Y"` | Where its frame goes in the work area: from the top left corner, each in pixels or a percentage of the room the frame leaves (`"100%,0"` is the top right corner) |
| `open_maximized` | bool | It opens maximized |
| `open_fullscreen` | bool | It opens fullscreen |
| `open_focus` | bool | `false`: it does not take the keyboard when it opens |
| `open_on_top` | bool | It stays above the windows that are not kept on top (`set-window-always-on-top`, the window menu) |
| `open_pinned` | bool | It is on every workspace of its output (`set-window-pinned`, the window menu) |

### `[[layer_rule]]`

A rule for `zwlr_layer_shell_v1` surfaces: rofi, a Quickshell bar, a notification daemon, a
wallpaper client. A layer surface has one opacity value (no focus variants).

#### Match fields

| Key | Type | Matches |
|-----|------|---------|
| `namespace` | pattern or list | What the client called the surface: `skarn msg layers` prints it in quotes (`Layer 3 "rofi" (overlay)`) |
| `layer` | `"background"`, `"bottom"`, `"top"`, `"overlay"` or a list | The layer it is on now (a client may move it, and the rule follows at its next commit) |
| `output` | pattern or list | The output it is on |
| `program` | pattern or list | `comm` of the client's process |
| `exclude` | table | The same match fields, negated as for windows |

#### Effect fields

| Key | Type, range | Meaning |
|-----|-------------|---------|
| `opacity` | number, 0.1 to 1.0 | Multiplies the alpha of the surface tree |
| `blur` | `true`, `false`, `"on"`, `"off"` or `"client"` | As for windows: the whole surface, never, or only where the client asks |
| `blur_size` | number, 1 to 128 | Blur radius in logical pixels |
| `blur_passes` | integer, 1 to 6 | The most levels |
| `blur_noise` | number, 0 to 0.2 | Grain amplitude |
| `blur_brightness` | number, 0 to 2 | Multiplier on the blurred colour |
| `blur_contrast` | number, 0 to 2 | Contrast about mid-grey |
| `blur_vibrancy` | number, 0 to 1 | Saturation boost |
| `blur_xray` | bool | Blur only what is below the windows |
| `blur_radius` | number, 0 to 64 | Corner radius of the blurred shape in logical pixels |
| `unset` | list of [names](#the-names-unset-takes) | Give earlier rules' values back |

`opacity_inactive` and `opacity_fullscreen` are not keys of a layer rule: a layer surface has no
focus or fullscreen state of the kind a window has, and the key is reported as an unknown field.

### `[[panel_rule]]`

A rule for the native panel's own surfaces, on top of the `[panel.effects.*]` tables (see
[The panel](#the-panel)). The panel is not a client that asks for anything, so `blur = "client"` is
an error here, and so is `blur = true` on a rule that names `lock`.

#### Match fields

| Key | Type | Matches |
|-----|------|---------|
| `kind` | kind, group or a list of them | The surface kind: `bar`, `launcher`, `calendar`, `notifications`, `mixer`, `network`, `bluetooth`, `control_centre`, `task_preview`, `task_overflow`, `clipboard`, `wallpaper_picker`, `power_grid`, `task_menu`, `tray_menu`, `tooltip`, `toast`, `lock`, or the groups `popups`, `menus`, `covers`, `all`. Absent: every kind |
| `output` | pattern or list | The output the surface is on |
| `exclude` | table | The same match fields, negated |

#### Effect fields

| Key | Type, range | Meaning |
|-----|-------------|---------|
| `opacity` | number, 0.1 to 1.0 | Multiplies the whole surface: its card, shadow and text fade together |
| `blur` | `true`, `false`, `"on"` or `"off"` | Blur behind the surface. No `"client"`; no `true` for `lock` |
| `blur_size` | number, 1 to 128 | Blur radius in logical pixels |
| `blur_passes` | integer, 1 to 6 | The most levels |
| `blur_noise` | number, 0 to 0.2 | Grain amplitude |
| `blur_brightness` | number, 0 to 2 | Multiplier on the blurred colour |
| `blur_contrast` | number, 0 to 2 | Contrast about mid-grey |
| `blur_vibrancy` | number, 0 to 1 | Saturation boost |
| `blur_xray` | bool | Blur only what is below the windows (the bar's default is `true`) |
| `unset` | list of [names](#the-names-unset-takes) | Give earlier values back |

There is no `blur_radius` for the panel: a panel surface takes its card's corner radius (8 px for
popups and toasts, none for the bar and the covers).

### `[panel.effects.<kind>]`

One table per kind or group, written as `[panel.effects.bar]`, `[panel.effects.popups]`, and so on:
the simple, per-kind layer under `[[panel_rule]]`. Each takes the effect fields of a panel rule and
nothing else: no match fields, no `exclude`, no `"client"`.

| Key | Type, range | Meaning |
|-----|-------------|---------|
| `opacity` | number, 0.1 to 1.0 | Multiplies the whole surface |
| `blur` | `true`, `false`, `"on"` or `"off"` | Blur behind the surface; not `true` in `[panel.effects.lock]` |
| `blur_size` | number, 1 to 128 | Blur radius in logical pixels |
| `blur_passes` | integer, 1 to 6 | The most levels |
| `blur_noise` | number, 0 to 0.2 | Grain amplitude |
| `blur_brightness` | number, 0 to 2 | Multiplier on the blurred colour |
| `blur_contrast` | number, 0 to 2 | Contrast about mid-grey |
| `blur_vibrancy` | number, 0 to 1 | Saturation boost |
| `blur_xray` | bool | Blur only what is below the windows |
| `unset` | list of [names](#the-names-unset-takes) | Give earlier values back |

### `[panel.effects]`

The tables that exist (a table name that is not in this list is an unknown field):

| Table | Surfaces |
|-------|----------|
| `all` | every kind below, the lock screen included (which takes opacity only) |
| `popups` | the group: `launcher`, `calendar`, `notifications`, `mixer`, `network`, `bluetooth`, `control_centre`, `task_preview`, `task_overflow`, `clipboard` (and any popup nothing names) |
| `menus` | the group: `task_menu`, `tray_menu` |
| `covers` | the group: `wallpaper_picker`, `power_grid`, the surfaces that cover a whole output |
| `bar` | the bar along the bottom of each output (the floating card, whose corners the blur follows) |
| `launcher` | the launcher popup |
| `calendar` | the clock's calendar popup |
| `notifications` | the notification history popup |
| `mixer` | the volume mixer popup |
| `network` | the Wi-Fi and Ethernet popup |
| `bluetooth` | the Bluetooth popup |
| `control_centre` | the control centre popup |
| `task_preview` | the live preview popup over a task button |
| `task_overflow` | the popup of the tasks that did not fit in the bar |
| `clipboard` | the clipboard manager |
| `wallpaper_picker` | the wallpaper picker (covers the output) |
| `power_grid` | the power grid (covers the output) |
| `task_menu` | the right-click menu of a task, and its submenus |
| `tray_menu` | the menu of a tray icon, and its submenus |
| `tooltip` | tooltips |
| `toast` | notification toasts |
| `lock` | the lock screen: opacity only |

### The names `unset` takes

`unset = [...]` gives back what earlier rules set. The same names are valid in every table that has
an `unset` key.

| Name | Clears |
|------|--------|
| `opacity` | all three opacity fields: `opacity`, `opacity_inactive`, `opacity_fullscreen` |
| `blur` | `blur` and every `blur_*` field |
| `opacity_inactive` | that field |
| `opacity_fullscreen` | that field |
| `blur_size` | that field |
| `blur_passes` | that field |
| `blur_noise` | that field |
| `blur_brightness` | that field |
| `blur_contrast` | that field |
| `blur_vibrancy` | that field |
| `blur_xray` | that field |
| `blur_radius` | that field |

## Matching

* **Patterns are regular expressions matched against the whole value**, case-sensitively.
  `app_id = "kitty"` is `^(?:kitty)$` (`--check-config` prints it that way), so it does not match
  `kitty-dev`. `app_id = "org\\.mozilla\\..*"` is a prefix; `"(?i)kitty"` ignores case. In a TOML
  basic string a backslash is written twice; a literal string (`'org\.mozilla\..*'`) needs no
  escapes. The anchors cannot be loosened from inside the pattern. A pattern is at most 512 bytes,
  compiles to at most 64 KiB, and a field lists at most 16 of them. The matching is linear in the
  length of the value, so no pattern can stall the compositor.
* **A list is any-of**: `app_id = ["firefox", "org\\.mozilla\\..*"]` matches either. Every field
  that takes a list also takes one value (`layer = "overlay"`). An empty list is an error.
* **Several fields must all match** (AND). **`exclude`** takes the same fields and removes the rule
  where *they all* match: `exclude = { title = "Picture-in-Picture" }`.
* **Booleans compare exactly** (`focused = true`); a Wayland window has no X11 fields, so
  `x11_class` simply does not match it.
* **A rule with no match field matches everything**: a catch-all at the top of the file replaces a
  global default (`opacity_inactive = 0.92` for every window).
* **Order: file order, later wins, per field.** Every rule that matches contributes the fields it
  sets; where two rules set the same field, the later one wins. It is cumulative, not first-match,
  so a general rule at the top and specific exceptions below it is the normal layout.
  `unset = [...]` first gives back what the earlier rules accumulated, then the rule's own fields
  apply, so one rule can reset the blur and set a new size in one go. There is no "stop".
* **Layers of precedence.** Windows: the rules, then `skarn msg set-window-opacity` and
  `set-window-blur`, which win over every rule. Layer surfaces: the rules. Panel surfaces: see
  [The panel](#the-panel). For every blur *parameter* the value is the rule's field, else
  `[blur]`'s.
* **State fields** (`focused`, `fullscreen`, `maximized`, `minimized`, `urgent`, `workspace`,
  `output`, `tag`, `dialog`, `modal`, `title`) make the rule follow the window: it is evaluated
  again when that fact changes, and only then. The opacity variants (`opacity_inactive`,
  `opacity_fullscreen`) are not such a reason; the renderer picks the variant.

**Finding an app id or a title.**

```sh
skarn msg windows                  # every window: Title, App (the app_id), PID and program, and the effects
skarn msg window                   # the focused one
skarn msg --json windows | jq -r '.windows[] | [.id, .app_id, .title] | @tsv'
skarn msg --json windows | jq '.windows[] | {app_id, title, program, x11, effects}'
```

An X11 window prints `XWayland, class "...", instance "..."`; its `app_id` is the class, so
`app_id` and `x11_class` both match it. A Flatpak or Snap application is `sandbox_app_id` and also
has an `app_id` of its own.

**Finding a layer-shell namespace.** Open the program, then:

```sh
skarn msg layers                   # Layer 3 "rofi" (overlay) on DP-1, at 0,0 size 3840x2160, rofi
skarn msg --json layers | jq '.layers[] | {namespace, layer, output, program, effects}'
```

The namespace is whatever the client chose. rofi's is `rofi` as far as we know and a Quickshell
bar's is whatever its `WlrLayershell.namespace` says (the example in `docs/IPC.md` is
`quickshell:bar`, hence the recipe's `quickshell.*`); Skarn fixes neither, so read it from
`skarn msg layers` while the surface is open. `effects.rules` of a layer says which `[[layer_rule]]`s matched it.

**Why does it look like this?** `skarn msg windows` shows `Effects: opacity 0.92, blur rule,
window rules 1, 3` for a window with rules (nothing for a window without), and the `effects` object
in `--json`. `skarn --check-config` numbers the rules the same way (1-based, per table, file
order). A `window-changed` event with `"effects"` in `changed` says when it changed.

## Opacity

* **A multiplier on the client's own alpha.** A terminal that draws its background at 0.8 under
  `opacity = 0.9` shows 0.72. The rule never replaces the client's alpha, and
  `wp_alpha_modifier_v1` (if a client ever uses it) multiplies in on top.
* **Active, inactive, fullscreen.** For a window: `opacity_fullscreen` while it is fullscreen, else
  `opacity_inactive` while it has no focus, else `opacity`, else 1. Fullscreen beats inactive. A
  focus change needs no rule re-evaluation, only the repaint it already causes. "Focus" is the
  activated state Skarn asked the window for, so a window's opacity can follow the focus a frame
  before its titlebar does.
* **What it applies to.** The window's surface tree (its subsurfaces too, one by one: overlapping
  subsurfaces blend one by one). **Popups do not inherit it**: a right-click menu of a 0.85 kitty is
  opaque. **Decorations are unchanged**: the titlebar, border, buttons keep their colours (make
  those translucent through `[decorations]`). Rounded corners keep applying. A layer surface has one
  value for its whole tree.
* **A fullscreen window has nothing behind it**, so a translucent fullscreen window blends with
  black. Players want `opacity_fullscreen = 1.0`.
* **No direct scanout while translucent.** A surface with an opacity below 1 is composited, never
  put on a hardware plane. A fullscreen window whose `opacity_fullscreen` is unset keeps its
  zero-copy path.
* **PQ blending.** Opacity blends in the framebuffer's encoding like every other translucent
  element: on your HDR output that is PQ, so a dark window at 0.85 over a bright desktop looks a
  little darker than it would in SDR mode (`docs/HDR.md`, "Blending"). The numbers are in that
  document: tens of codes for a 50 % dark fill over white, a few for 90 %. Blur is different: it is
  done in linear light (below), and the translucent window then blends over the already correct,
  opaque blurred backdrop. Linear-light blending of everything is the roadmap item.
* **XWayland** takes the same path; match its class with `x11_class` or `app_id`.

## Blur

### What is blurred

A blurred surface gets a **backdrop** directly behind it: a private copy of *everything drawn behind
it* (windows lower in the stack, the bottom and background layers, the wallpaper), blurred. Nothing
in front of it is in the copy: not its own contents, not the pointer, not a window above it, and for
a window not the bar and the layers above the windows. The copy is private, so what is on the
screen is never read back.

* **Stacking.** Backdrops are made back to front. A blurred window over another blurred window
  sees the lower one *blurred*, and a change under the lower one re-blurs both.
* **Xray.** With `blur_xray = true` (or `[blur] xray = true`) the copy holds only what is below all
  windows: the bottom and background layers and the wallpaper. Windows moving, videos and popups do
  not touch it and cost nothing; the surface shows a blurred wallpaper and does not see through to
  the window under it. All xray backdrops of one plan on an output share one job. The panel's bar
  defaults to it, and that is why a blurred bar is free.
* **Shape.** `blur = true` blurs the surface's whole geometry (the client area without its own
  shadow). A client's request (`blur = "client"`, or no `blur` key) blurs exactly the rectangles
  the client gave, clipped to the surface; at most 64 rectangles from a client, at most 16 after
  merging (more are blurred as their bounding box).
* **Corners.** A single rectangle that is the whole geometry can be rounded. `blur_radius` rounds
  it; otherwise a server-decorated window's blur takes its decoration's corner radii. A
  client-side-decorated window with rounded corners and no client region blurs a rectangle: set
  `blur_radius` to its radius.
* **When nothing is built.** A surface that is opaque over its whole shape (no `opacity` below 1,
  no translucent client pixels), a shape that is empty or off the output, a fullscreen window (the
  output draws nothing behind it) and everything on a locked session. `[blur] enabled = false`
  builds none anywhere.

### The look

`size` is the blur radius in logical pixels and does not change with the scale; `passes` is a ceiling
on the number of down/up levels (a blur of radius 18 physical pixels needs two). At your 3840x2160
at 1.5, a `size` of 12 reaches about 20 physical pixels, 24 about 39 and 48 (with `passes = 4`)
about 73; a `size` that the passes cannot reach saturates, and `--check-config` says at how many
pixels in logical units ("size 100 is more than 3 passes reach: it will saturate at 86 px (raise
the passes for more)"; at your scale of 1.5 three passes saturate at 57 px, six at 561). Beyond what the passes reach
the blur does not get wider, so raise `passes` with `size`.

The rest is applied when the blurred copy is drawn, so changing it re-blurs nothing:

* `brightness` multiplies the linear colour (HDR highlights too); `contrast` pivots on mid-grey of
  the SDR range and leaves the part above SDR white alone; `vibrancy` boosts saturation, and
  `vibrancy_darkness` (global only) says how much of that dark colours get; `noise` adds a static
  grain.
* Every field except `vibrancy_darkness` can be overridden per rule (`blur_size`, `blur_passes`,
  `blur_noise`, `blur_brightness`, `blur_contrast`, `blur_vibrancy`, `blur_xray`): a terminal can
  blur at 6 while the panel blurs at 30. A rule's field replaces `[blur]`'s for that surface only.

### HDR and SDR

The blur is computed in **linear light** on an FP16 copy for SDR and PQ outputs alike (1.0 is SDR
white, 203 cd/m² by default; values above 1.0 are HDR highlights and nothing clamps them). The
blur of a 0 / 1000 cd/m² edge is therefore the true mean (500 cd/m²), not the mean of the PQ codes.
Brightness at the default 0.8172 lowers the backdrop by about 18 % in linear light on both. On an
**SDR** display, an HDR highlight behind a blurred surface is not clipped at white before it is
blurred, so it can bleed; with `hdr = "auto"` an HDR window puts the output in HDR mode, so this is
brief. See `docs/HDR.md`.

### Client-requested blur

Two protocols, both advertised to ordinary and sandboxed clients (not to the portal's helpers):

* **`ext-background-effect-v1`** (the standard, used by recent toolkits): the client sets a blur
  region in its surface coordinates; it applies at the next commit, like any surface state; `null`
  removes it. The global's `blur` capability is on while `[blur] enabled` and `client_requests` are
  both true, and is withdrawn (to every bound client) when either goes false at a reload.
* **`org_kde_kwin_blur`** (KDE's, used by Plasma and Qt/KDE applications through KDE Frameworks): a
  `null` region means the whole surface. If one surface uses both, the ext request wins (an empty
  ext region counts as no request). The global is always advertised and ignored while blur is off.

Only the root surface of a toplevel window or a layer surface can ask; a request on a subsurface is
stored and ignored, an X11 window cannot ask, and a client has no way to tell it was denied.

How the rules combine with a request:

| rule `blur` | no request | a request |
|-------------|------------|-----------|
| absent | none | its region, if `[blur] client_requests` |
| `true` | the whole surface | the whole surface: the rule wins over the region |
| `"client"` | none | its region, even if `client_requests = false` |
| `false` | none | none: denied |

`[blur] enabled = false` overrides every row: no blur, whatever a rule says. The rule's strength
fields (`blur_size`, ...) apply to a client's blur as well, so a rule with `blur = "client"` and
`blur_size = 20` is "blur where the app asks, my way".

### Limits that protect the machine

* **6 jobs per frame.** A job is one backdrop's copy plus its chain. Beyond six in one frame the
  rest wait one frame: their picture stays valid but a frame stale.
* **16 backdrops** per output and a blurred area of at most **4 times the output's area**. A
  surface over the limit is drawn without blur.
* **768 MiB of video memory** for the blur images of one output (a full-screen backdrop with three
  levels is 88 MB; a bar is about 3 MB). Images are pooled by size (rounded up to 128 px, so a
  resize does not allocate per pixel) and freed after 5 s unused. A surface refused for memory is
  drawn without blur.

Each refusal is logged once per surface: `a surface is drawn without blur: <why>`.

## The panel

The native panel (`docs/PANEL.md`) draws its own surfaces, and each one has a **kind**: the `bar`,
twelve popups that have a name of their own (`launcher`, `calendar`, `notifications`, `mixer`,
`network`, `bluetooth`, `control_centre`, `task_preview`, `task_overflow`, `clipboard`, `wallpaper_picker`, `power_grid`),
the two menus `task_menu` and `tray_menu`, `tooltip`, `toast` and `lock`. The groups `popups`,
`menus`, `covers` (the two surfaces that cover an output) and `all` stand for several. The wallpaper
and the S1 modal dialogs (polkit, the pickers, the screenshot editor) have no kind and take no
effects.

**Precedence, weakest first:** the built-in defaults (only the bar's `blur_xray = true`), then
`[panel.effects.all]`, then the table of the surface's group, then the table of its kind, then
every matching `[[panel_rule]]` in file order. A later layer's field replaces an earlier one's, and
`unset` works as everywhere. For `lock`, whatever the layers say, blur is forced off and only
`opacity` applies.

```toml
[decorations]             # translucent colours, or the blur is hidden under them
panel_background = "#202326b8"
panel_popup_background = "#202326c0"

[panel.effects.bar]       # the bar: the wallpaper, blurred, free while windows move
blur = true
blur_size = 30.0
[panel.effects.popups]    # launcher, calendar, ... : the windows under them, blurred
blur = true
[panel.effects.menus]
blur = true
[panel.effects.toast]
blur = true
opacity = 0.95
[panel.effects.tooltip]
blur = false              # one kind switched off again

[[panel_rule]]            # a rule: the toasts on DP-1 only
kind = "toast"
output = "DP-1"
blur_size = 18.0
```

* **You must make the panel translucent to see it.** The panel draws its colours *over* the blur.
  The default `panel_background` is `#202326f0` (94 % opaque), which barely shows a blur: use
  `#202326b8` for the bar and a translucent `panel_popup_background` for popups, menus and toasts
  in `[decorations]`. `--check-config` notes a blurred table or rule that an at-least-94 %-opaque
  colour hides. The cards (`panel_card`, 5 % white by default) are already translucent.
* **The popup colour clamp lifts.** `panel_popup_background` is held at at least 90 % opaque for the
  HDR reason in `docs/HDR.md` ("Translucent panels"). While any `[panel.effects]` table other than
  `bar` and `lock` has `blur = true`, the floor drops to **40 %**, since the backdrop, not the
  desktop, then shows through. A `[[panel_rule]]` does not lift it (it lives outside `[panel]`);
  `--check-config` says so when it matters.
* **Opacity** multiplies the whole surface (card, shadow and text fade together) with the open
  transition's own fade; the blur fades with the transition only, not with a rule's `opacity`.
* **Shadow.** The backdrop sits behind the card's shadow, so the shadow is drawn over the blur and
  is not part of what is blurred.
* **The lock screen** takes `opacity` and no blur: nothing is drawn behind a locked session, and
  `blur = true` for `lock` (in a table or a rule naming it) is an error. `[panel.effects.all]` or a
  rule for the group `all` that turns blur on simply skips it; `--check-config` notes it.
* **Covers.** `wallpaper_picker` and `power_grid` cover the whole output; a blur there is a
  full-screen backdrop (88 MB at 4K, but only re-run when something behind changes).
* **The bar and your own Quickshell bar.** The native panel and a Quickshell bar are separate
  surfaces: the native panel's rules are `[panel.effects]`, a client bar's are `[[layer_rule]]`.

## Recipes

Every block below is parsed by a test, so it is valid TOML for this version. Put the rule blocks
after any catch-all they should override.

**Blur the panel's bar and its popups.**

```toml
[decorations]
panel_background = "#202326b8"          # the bar must be translucent to show the blur
panel_popup_background = "#202326c0"    # popups, menus, toasts (the 90 % floor lifts to 40 % under a blur)

[panel.effects.bar]
blur = true
blur_size = 30.0                        # xray by default: the wallpaper, blurred, free of cost
[panel.effects.popups]
blur = true
[panel.effects.menus]
blur = true
[panel.effects.toast]
blur = true
```

**A translucent, blurred kitty.** Best: let kitty draw its own translucent background, so the text
stays crisp, and let Skarn blur behind it. In `kitty.conf` (kitty's own file), `background_opacity
0.85`; in Skarn:

```toml
[[window_rule]]
app_id = "kitty"
blur = true
blur_size = 8.0
```

Or do it all in Skarn (the text becomes translucent too: opacity multiplies the whole surface):

```toml
[[window_rule]]
app_id = "kitty"
opacity = 0.85
opacity_inactive = 0.75
blur = true
blur_size = 8.0
```

**Blur rofi** (a layer-shell surface; its own theme must be translucent for the blur to show:
`background-color: rgba(30, 30, 40, 0.8)` in the theme). Check the namespace with `skarn msg layers`
while rofi is open; it is `rofi` unless your build says otherwise.

```toml
[[layer_rule]]
namespace = "rofi"
blur = true
blur_size = 20.0
blur_radius = 12.0                      # rofi's own corner radius, so the blur is not square
```

**Blur your Quickshell bar.** The bar must draw a translucent background itself. Xray keeps it
free while windows move; the namespace is the one your shell uses (`skarn msg layers`):

```toml
[[layer_rule]]
namespace = "quickshell.*"
layer = "top"
blur = true
blur_size = 24.0
blur_xray = true
```

To blur only where the shell asks (if your build speaks `ext-background-effect-v1`), use
`blur = "client"` and no `blur_xray`.

**Firefox stays opaque and unblurred**, whatever a catch-all above says (and even if it asks for
blur through a protocol):

```toml
[[window_rule]]
app_id = ["firefox", "org\\.mozilla\\..*"]
opacity = 1.0
blur = false
```

**Inactive windows slightly transparent, a few exceptions.**

```toml
[[window_rule]]                          # every window
opacity_inactive = 0.92

[[window_rule]]                          # but not these
app_id = ["firefox", "mpv", "org\\.mozilla\\..*"]
unset = ["opacity_inactive"]

[[window_rule]]                          # and a video player is never translucent
fullscreen = true
opacity_fullscreen = 1.0
```

**Let KDE and Qt applications request blur** (the default; this makes it explicit and then denies
one program):

```toml
[blur]
client_requests = true

[[window_rule]]
app_id = "org\\.kde\\.konsole"
blur_size = 16.0                         # a request is honoured, with my strength

[[window_rule]]
app_id = "org\\.kde\\.kate"
blur = false                             # no blur for this one, whatever it asks
```

**A plain blur everywhere instead of Hyprland's darker glass.**

```toml
[blur]
brightness = 1.0
contrast = 1.0
vibrancy = 0.0
noise = 0.0
```

**Toggle from a key** (`skarn msg` forms of the actions work too):

```toml
[binds]
"Super+Shift+O" = { set-window-opacity = 0.7 }
"Super+Shift+B" = { set-window-blur = "toggle" }
```

## IPC

* **The window and layer objects** carry `effects: { opacity, blur, rules }`: `opacity` is the value
  drawn now (focus and fullscreen applied, 1 when nothing sets one), `blur` is `"off"`, `"rule"`
  (a rule with `blur = true`), `"ipc"` (`set-window-blur`) or `"client"` (the client's own request
  stands), and `rules` the 1-based indexes of the matching `[[window_rule]]`s (`[[layer_rule]]`s for
  a layer). `blur` says `"off"` when `[blur] enabled = false`; it does not say that an opaque
  surface hides its backdrop. `skarn msg windows` prints it as `Effects: ...` when anything is set;
  `skarn msg --json layers` has the layers'.
* **Events.** `window-changed` and `layer-changed` carry `"effects"` in `changed` when any of the
  three changed (a rule, a reload, the focus moving under an `opacity_inactive` rule, an override).
* **Actions** (class `window`, bindable, optional `id`, default the focused window):
  `set-window-opacity` takes `0.1` to `1.0` or `"reset"`; it sets all three variants for that window
  over the rules until `"reset"` or the window closes, and survives a reload.
  `set-window-blur` takes `on`, `off`, `client`, `toggle` or `reset`; the rule's strength and look
  stay, only whether the window is blurred is overridden.

```sh
skarn msg set-window-opacity 0.6
skarn msg set-window-blur toggle
skarn msg set-window-opacity reset
skarn msg config blur                    # the effective [blur] table
```

`docs/IPC.md` has the schema. The compositor's `effects-state` counters (jobs, memory, the list of
backdrops) belong to the headless test socket and are not an interface for users: use the logs
below.

## Captures and screenshots

What a capture shows follows what the display shows:

* **An output** (a screenshot of a screen or a region, a screencast, an output thumbnail, the
  frozen picture of the screenshot editor) contains opacity and blur, exactly as on screen. A capture
  renders in SDR, so a translucent surface blends in the sRGB encoding there and in PQ on your
  screen: the capture can differ from the display by the amount `docs/HDR.md` describes.
* **A window** (a screenshot of one window, its thumbnail, the portal's window source) is the
  client's own pixels: no rule opacity and no blur behind it.
* **A locked session** shows only the lock colour, in captures too, and the windows the screenshot
  tool hides (the tool's own) are in no backdrop either.

## Performance and observability

**What costs what** (RTX 5090, 3840x2160 at 1.5; GPU times measured under the validation layer on
the headless output, so a real run is no slower):

| What | Cost |
|------|------|
| A window or layer surface with no rule | nothing |
| An opacity rule | a little compositing; it is never put on a plane |
| A blur chain over the whole screen | 0.04 ms (1 level), 0.09 ms (3 levels) up to 0.18 ms (6 levels) of GPU time, only when something behind it changed; the default at your scale is 2 levels |
| The composite of a full-screen backdrop | about 0.05 ms per frame it is drawn |
| A bar-sized blur | a few microseconds |
| Typing in a blurred terminal, hovering, moving the pointer | no job, no backdrop damage |
| A video behind a blurred window | one job per video frame; damage is the video's rectangle plus the blur's reach, clipped to the window |
| An xray surface while windows move | nothing |
| The first blur after Skarn started | one slow frame while the pipelines are built (about a tenth of a second measured) |
| Idle | no frame, no job, no timer |

**Logs.**

```sh
RUST_LOG=skarn::effects=debug,skarn::damage=debug skarn
```

* `skarn::effects`: one line per batch of jobs, at most one every 100 ms (`trace` writes every
  one): `output=DP-1 backdrops=3 jobs=1 px=2073600 deferred=0 reason=beneath cpu_us=... gpu_ms=...
  skipped_lines=0 blur jobs`. `reason` is why the last job ran: `new` (a new backdrop), `key` (it moved,
  was resized, its plan or the output's colour state changed) or `beneath` (something behind it
  changed). The same target logs `blur requested for a surface that is opaque over its whole
  shape: no backdrop` and, as warnings, `a surface is drawn without blur: <why>` and `a backdrop
  could not be blurred: <why>`.
* `skarn::damage`: the frame line gains `backdrop_px` and `blur_px`, the area the blur's backdrops
  were drawn over; compare it with `damage_px` while typing, hovering and playing a video.
* `SKARN_EFFECTS_TIMING=1` (environment of Skarn) brackets each blur chain with GPU timestamps and
  puts `gpu_ms` in the `skarn::effects` line (`-` without it). It is off by default and then does no
  work. It times the chain, not the composite, which is part of the frame.
* `skarn --check-config FILE` prints the effects it understood and the notes below.

**Budgets** (RTX 5090 design point, checked by the test suites and the TTY checklist): an idle
desktop with blurred windows draws 0 frames and runs 0 jobs; a blurred terminal being typed in
damages only the text; a full-screen blur job under 0.25 ms; memory under 110 MB per full-screen
backdrop and 768 MiB in all.

**`--check-config` notes** (never errors): a rule that sets no effect; a rule that sets `blur`
while `[blur] enabled = false`; a `blur_size` beyond what the passes reach; `blur_passes` above
what the size needs; a blurred panel table or rule whose `panel_background` or
`panel_popup_background` is at least 94 % opaque; a `[[panel_rule]]` that blurs popups under the
90 % clamp; a group or `all` that turns blur on and so skips `lock`; and a catch-all rule that
replaces a field an earlier rule of the same table set.

## Troubleshooting

**The blur is not visible.** In this order:

1. `skarn msg windows` (or `--json layers`): does the surface say `blur rule` or `client`? If
   `off`, no rule matched or the request was denied: compare `app_id` with the rule
   (`--check-config` prints the anchored pattern), check `effects.rules`.
2. **`[blur] enabled = true`?** Master switch.
3. **Is the surface translucent?** An opaque surface hides its backdrop and gets none (the debug
   log says `blur requested for a surface that is opaque over its whole shape`). Add an `opacity`
   below 1 or make the application translucent.
4. **Panel:** the panel draws its colours over the blur. Lower the alpha of `panel_background` or
   `panel_popup_background`; a popup background below 40 % opaque is raised to 40 % under a
   `[panel.effects]` blur and anything below 90 % is raised to 90 % without one; a `[[panel_rule]]`
   alone does not lift that floor.
5. **`client_requests`.** An application's request needs `[blur] client_requests = true` (or a
   rule with `blur = "client"`/`true`), and an application that asks only when its own window is
   translucent needs that.
6. **Fullscreen.** Nothing is blurred under a fullscreen window and it blends with black.
7. **Xray** blurs only the wallpaper and the bottom layers: a blurred window with `blur_xray =
   true` over another window shows the wallpaper, not the other window.
8. **A limit.** `a surface is drawn without blur` in the log.
9. **HDR:** the blur is correct in PQ but the default look darkens it by 18 %; if it looks too
   dark, `brightness = 1.0`.

**A rule does not match.** `app_id = "kitty"` is whole-value: it does not match `kitty-dev`. Case
matters (`(?i)` ignores it). A backslash is doubled in a basic string. A later rule overrides an
earlier one's field; `skarn msg windows` shows which rules matched.

**`opacity_inactive` does nothing for the window I am in.** It applies to windows without focus;
set `opacity` for the focused one.

**The file is refused.** The error has line and column; `skarn --check-config` shows it without
reloading. The old configuration stays in effect.

**The panel's menu of a translucent window is opaque.** That is the design: popups stay opaque.

**A blurred window's corners are square.** A client-side-decorated window with rounded corners
has no region to follow: set `blur_radius`.

## Known limits

* **Popups of a window or a layer surface are not blurred** (a kitty's menu, a Quickshell menu):
  they stay opaque and unblurred even if they ask. Panel popups are blurred through
  `[panel.effects]`.
* **Titlebars, borders and the modal dialogs** take no opacity or blur. A window's shadow
  (`[shadows] windows`) fades with the window's opacity and is never drawn under the window.
* **Opacity blends in PQ on an HDR output** (a dark translucent window looks darker over a bright
  desktop than in SDR); linear-light compositing of the whole scene is not built.
* **HDR content on an SDR display** is not clipped before it is blurred and can bleed (brief with
  `hdr = "auto"`).
* **A job over the budget is a frame stale**: more than six backdrops needing a job in one frame
  (several windows moving together over a video) show one frame old blurs for one frame.
* **Xray surfaces do not see windows**: by design, a moving window under an xray surface does not
  change it.
* **The panel's blur has no slide offset.** While a popup rises (about 110 ms) its blur is up to
  6 px off from the card; the blur fades with the transition, not with a rule's `opacity`.
* **The first blur is slow once** (pipelines are built on first use).
* **Focus-driven opacity** follows the activated state Skarn asked for, so it may change a frame
  before the titlebar's colour.
* **Overlapping subsurfaces** blend one by one (no group opacity).
* **Subsurface requests, and requests from X11 windows,** are ignored.
* **No numbers for the composite.** `SKARN_EFFECTS_TIMING` times the blur chain; the composite is part of
  the display frame and not timed separately, and the compositor's test counters label a backdrop
  by its internal id rather than by `window:<id>` or `layer:<namespace>`.
* **Rule opacity is bounded below by 0.1**; hide a window by minimising it.
* **No animations**: a change of opacity or blur is immediate.
