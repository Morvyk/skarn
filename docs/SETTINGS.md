# Skarn Settings

`skarn-settings` is a separate Wayland application for Skarn's configuration. Open **Skarn Settings**
from your application launcher or run `skarn-settings`. It uses iced with the CPU tiny-skia renderer
and follows the selected file's decoration colours, font and icon theme.

![General settings](images/settings/general.png)

## Editing and saving

Each page shows the settings most people change, grouped in sections of rows: the name and a
one-line description on the left, the control on the right. Hover a description for the whole
explanation, and a name for its config key. The rest of a page's settings are behind its
**Advanced settings** disclosure; search always finds all of them, advanced ones included. Which
settings are everyday and which are advanced, their sections and labels, are the `advanced` and
`section` keys of [the field inventory](../settings/src/fields.toml).

Choose a page or press **Ctrl+F** to search by setting name, key or help text. Type numbers directly
or use sliders; colours accept hex and RGBA controls. Longer explanations have a **More detail**
button. **Reset** removes a local value, revealing its default. **Undo**, **Redo** and **Discard
changes** operate on drafts. Changes are saved only with **Apply**.

Apply checks the candidate with `skarn --check-config` before replacing the file. Validation errors
select the relevant field where possible; the report includes the compositor's warnings and notes.
Writes preserve comments, key spelling, ordering, blank lines and unrelated content. The first
successful write of each application session keeps the original as `config.toml.bak`.

External edits are detected without polling. Non-conflicting changes are merged into your draft;
conflicting values require a choice. Concurrent changes to an ordered rules list are resolved as a
whole list so that an edit cannot accidentally move to another rule. Another editor's save is never
silently overwritten. A failed validator, inaccessible destination or busy save lock leaves the
original file in place.

## Monitors

![Monitor arrangement](images/settings/monitors.png)

Click a monitor on the canvas to change it; drag it to another monitor's edge to move it. Snapping
guides show the candidate position and invalid overlaps or disconnected groups are rejected. Arrow
keys nudge the selection by one logical pixel, or ten with Shift. Scroll zooms, middle-drag pans, and
**Fit** centres the layout. **Fix arrangement** repairs a disconnected arrangement. **Identify**
shows names briefly on the actual outputs without taking keyboard focus.

Below the canvas, the selected monitor's name and current mode, then its everyday settings:
enabled, resolution, refresh rate, scale (a preset or a custom value, with the size it gives),
orientation, HDR, variable refresh rate, brightness, and a backlight slider when the monitor or
laptop has one. A setting the monitor does not support says so. The monitor's **Advanced** holds its
position as numbers, SDR white level and transfer, the automatic HDR timeout and the luminance
overrides (with what the display reports), defaults for all monitors, a connector that is not
attached yet, and the search for hardware brightness controls. The last active display cannot be
disabled.

**Defaults for all monitors** (under Advanced) edits `[outputs."*"]`. Each connector now inherits **each missing
setting** independently. A Reset on a connector removes its override; an explicit built-in value can
still override a different wildcard value. This is a migration from the old whole-table fallback:
if both wildcard and connector tables exist, check whether formerly ignored wildcard settings now
apply. See [the output configuration reference](../config.example.toml).

![Display preview confirmation](images/settings/monitor-confirmation.png)

Apply tests live output changes before saving. Select **Keep these settings** within 15 seconds to
validate and save the candidate, or **Revert** / **Esc** to restore the previous output overrides.
Skarn owns the timer: closing/crashing Settings, losing its connection or timing out also reverts.
An external successful config reload supersedes the trial. The saved candidate must reload and
reach its approved state before the preview is considered kept. Position and brightness changes
also use this conservative confirmation flow when they affect connected outputs.

**Software brightness** is a persistent linear-light multiplier from 5% to 100%, for SDR and HDR.
Below 100% Skarn composites the output instead of direct scanout; recordings and screenshots remain
undimmed. This does not adjust the monitor's backlight.

**Hardware brightness** is separate device state. Refresh discovers laptop backlights and DDC/CI
monitors through a bounded helper process. DDC requires `ddcutil` and appropriate device access;
laptop controls require write access to the relevant sysfs brightness file. No privilege escalation
is attempted. Unavailable devices show an explanation. Writes are coalesced and read back, and do
not enter `config.toml` or undo history. Discovery happens only when requested.

## Hotkeys

The Hotkeys page brings together built-in shortcuts, your overrides, switcher keys and application /
portal shortcuts with their owners. Filter by chord, action or description. Application entries are
read-only; overrides can restore their default.

Hotkeys are one list: what each does and where it comes from on the left, its shortcut on the
right. Click a shortcut's chord button to record its replacement. **+ Add hotkey** opens a new draft;
choose **Record chord** to capture. While recording, Skarn temporarily intercepts keys before its
normal shortcuts, including Super combinations, Alt+Tab, media keys and modified mouse buttons.
Esc cancels, Backspace/Delete clears, and capture ends automatically after ten seconds. A modifier
pressed and released on its own records that key alone (`Super_L`): Skarn runs such a shortcut as a
tap, when the key comes up with nothing else pressed while it was held, so Super+1 and the other
Super shortcuts keep working.

![Shortcut conflict](images/settings/hotkey-conflict.png)

Choose an action, fill its typed arguments, edit the description and set repeat, press/release,
when-locked or when-inhibited flags. Spawn accepts a shell command or argument array, with an
installed-application picker. The preview shows the TOML for the draft. **Save shortcut** stages it;
**Apply** saves the file. Conflicts offer Replace assignment or Cancel, and runtime conflicts are
checked again immediately before Apply. Description labels are comments, so the compositor's bind
syntax stays unchanged. Undo edit / Redo edit operate on the open shortcut draft.

## Appearance, effects and other pages

![Appearance preview and colour controls](images/settings/appearance.png)

Appearance has light and dark decoration presets and a frame preview. Effects has a live CPU
sample of the blur parameters and ordered window, layer and panel rule editors. Later matching
rules win. Add, remove and reorder rules, edit Match / Exclude / Effects sections, or select defaults
for any panel kind. **Test matches** takes a fresh snapshot of open windows/layers; matching uses
the compositor's pattern implementation. Window titles in IPC may be clipped and X11 exposes its
primary type, so the tester states those limits. Panel testing lists potential kind/output matches,
not a claim that each panel is currently open. The blur sample illustrates appearance; xray and
client-request policy depend on the real scene.

Workspaces, Input, Switcher, Idle & lock, Capture & screenshots, IPC & security and Panel expose the
remaining fields. Paths have portal Browse buttons. Font, icon and cursor pickers discover installed
choices when requested. Lists and environment maps have explicit add/remove controls. Clock and
screenshot-format previews update on edits without a recurring timer. Weather place search uses
Open-Meteo and writes both latitude and longitude; manual coordinates must also be paired.

Advanced shows raw TOML and the real validator's effective configuration, opens the file in its
associated editor, imports/exports validated configurations, and offers reset-all with confirmation.
An import or reset is a draft until Apply. Export has a separate destination and does not overwrite
the active file behind the normal Apply flow. Portal cancellation closes its private connection;
a manual path is also available for import/export.

## Alternate files and disconnected use

```sh
skarn-settings --config /path/to/config.toml --offline
skarn-settings --config /path/to/config.toml --socket /path/to/private/skarn.sock
skarn-settings --config /path/to/config.toml --check
```

`--offline` skips IPC; forms remain usable, while capability queries, chord capture and live display
confirmation require a connected compositor. The GUI itself still requires a Wayland display.
`--check` is a non-graphical validation command. `--validator /path/to/skarn` chooses the validator
binary. With no config argument, the file is `$XDG_CONFIG_HOME/skarn/config.toml`, falling back to
`$HOME/.config/skarn/config.toml`. The normal connection uses `SKARN_SOCKET` and Skarn's socket
convention. `SKARN_SETTINGS_LOG` sets the stderr tracing filter.

The authoritative field inventory is [settings/src/fields.toml](../settings/src/fields.toml); drift
tests compare it with the actual compositor structs, defaults, action catalogue and example config.
See [the architecture](ARCHITECTURE.md#settings-application), [design and decisions](design/settings/01-design.md),
and [hardware acceptance checklist](SETTINGS-TTY-CHECKLIST.md).

## Testing and measurements

All automated UI screenshots and scenarios use private headless sessions, private D-Bus and
temporary HOME/XDG directories. They never connect to the user's running desktop. Build the test
binaries first, then use the isolated runner:

```sh
export CARGO_TARGET_DIR=/home/morvyk/.cache/skarn/target/lanes/settings
settings/run-isolated.py cargo build -p skarn -p skarn-e2e -p skarn-settings --bins
SKARN_E2E=1 SKARN_E2E_VALIDATION=1 settings/run-isolated.py cargo test -p skarn-e2e --test settings --test settings_gui
SKARN_TEST_VALIDATOR="$CARGO_TARGET_DIR/debug/skarn" settings/run-isolated.py cargo test -p skarn-settings --test cli_fields -- --nocapture
settings/bench-startup.sh 5
```

The benchmark launches the actual GUI on a private 3840×2160 output at scale 1.5, records its first
frame and resident memory, and samples idle process CPU for two seconds. Use `--release` for a
release build; set `SKARN_SETTINGS_BENCH_REPORT` to save JSON. `SKARN_SETTINGS_TRACE_STARTUP=1`
enables the one-shot startup trace. Results depend on the machine and warm caches; this is not a
measurement of real display presentation latency.
