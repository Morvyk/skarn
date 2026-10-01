# Skarn Settings: design and implementation contract

Status: implemented through SET.9; acceptance results are recorded below. The original design
baseline was `cfa20cb` on 2026-10-01. Sections describing the pre-settings checkout are historical;
the implementation record, current source and user guide describe the delivered behavior.
The governing brief is [00-brief.md](00-brief.md).

`skarn-settings` is a normal Wayland toplevel, built with the file chooser's iced/tiny-skia stack.
It edits Skarn's TOML and shows separately what the compositor is actually doing. Every supported
config field gets a typed control; Monitors and Hotkeys get dedicated interaction models. It is
useful with a config file even when IPC is absent. Without a graphical display, its file/model
library and validation mode remain usable; the GUI itself still needs Wayland.

The user has chosen hardware brightness in this release, launcher/command access only, light and
dark decoration presets, per-setting wildcard output inheritance, and release-triggered config
hotkeys. The user subsequently approved the entire application, including the disconnect-safe
monitor preview transaction and its headless backend support (§6).

## 1. What the original checkout established

The implementation and existing tests take precedence over examples in the brief.

| Area | Verified behavior and consequence |
|------|-----------------------------------|
| Output defaults | `OutputOverrides::effective` in `src/backend/apply.rs` selects the connector's **whole table**, else `"*"`, else built-ins. Individual keys do not inherit today. The user approved changing this; §3 defines the migration. |
| Runtime output changes | `ConfigureOutput` currently covers mode, scale, transform, position, enabled, VRR, HDR and SDR white. `reset` discards the override, rather than restoring an earlier override. There is no connection-owned timer. |
| Headless changes | `configure_output` explicitly rejects headless outputs. They retain their creation modes. A real preview/revert e2e test needs backend work, not a fake success response. |
| Output queries | `Output` already includes offered modes, focus, HDR/VRR state and override status. It lacks software brightness, a distinct enabled flag, and the EDID luminance values needed by Advanced HDR. DPMS power is not the same as enabled. |
| Bind queries | `ipc_binds` includes compiled keyboard defaults and the switcher, but labels them all `source = config`. It omits config flags and the separate pointer-bind list. Internal `BindOrigin` already distinguishes default/config. |
| Bind syntax | `BindValue` has `repeat`, `when-locked`, `when-inhibited`, and `"none"`. `on = press/release/both` belongs to runtime IPC registrations, not config binds. Release-triggered config binds are now explicitly in scope. |
| Keyboard settings | The five xkb settings exist under `[general]`: layout, variant, model, options and rules. They appear on Input without changing their TOML paths. |
| Output validation | Runtime patches reject invalid scales; file application currently warns and falls back for some values. The GUI must distinguish accepted syntax from usable runtime values, rather than claim `--check-config` rejects everything. |
| Colour | Windows scRGB support is already present. The shader's shared push constants are 240 bytes with no general-purpose spare fields. Brightness must preserve scRGB, HDR conversion and blur behavior. |
| UI precedent | The chooser uses a pure model, workers and `iced_test`. Its image preview tests are ignored tests writing requested PNGs; they are not a mandatory checked-in golden suite. |
| Installation | Helpers live in `$(SKARN_LIBEXECDIR)` and the chooser has a desktop entry. Settings additionally needs a public command and an installed icon. |

Source and behavior references: [configuration](../../../src/config/mod.rs),
[output application](../../../src/backend/apply.rs), [IPC vocabulary](../../../ipc/src/action.rs),
[bind queries](../../../src/ipc/host.rs), [pointer binds](../../../src/pointer_binds.rs),
[chooser](../../../file-chooser/), [chooser design](../portal/04-iced-file-chooser.md),
[README](../../../README.md), [architecture](../../ARCHITECTURE.md), [HDR](../../HDR.md),
[effects](../../EFFECTS.md), [panel](../../PANEL.md), [workspaces](../../WORKSPACES.md),
[IPC](../../IPC.md), [switcher](../../SWITCHER.md), [UI kit](../../UI-KIT.md),
and [e2e harness](../../../e2e/README.md).

## 2. Crate boundaries, processes and shell

Add workspace package `settings/`, edition 2021, with the chooser's Rust requirement (1.88).
Every dependency disables default features and enables only what its target needs.

```text
settings/src/
  lib.rs                 schema, model, document edits; no iced or compositor dependency
  schema/{mod,fields,actions}.rs
  document/{mod,edit,save}.rs
  model/{mod,monitors,geometry,hotkeys,rules}.rs
  main.rs                CLI, logging, iced entry point
  app.rs                 messages/effects -> worker jobs and iced tasks
  view/                  shell, typed fields, individual pages, canvas
  theme.rs               decorations -> iced palette, fonts, icons
  workers/               file watch, validator, IPC, icons, portal, geocoding
  hardware/              helper protocol and device adapters behind a helper feature
  bin/brightness.rs      separate skarn-brightness-helper process
```

The library requires only std, serde and toml_edit. It contains no live socket discovery, system
probes or implicit file paths. Saving takes an explicit path and injected validator/file operations;
model transitions return effects. IPC types are adapted in the binary, so importing the model in
Skarn's tests cannot pull in the GUI or create a dependency cycle. If adapters need serde_json or
skarn-ipc, those belong to optional binary features, not the baseline library.

The default `ui` feature enables iced 0.14 with exactly `tiny-skia`, `wayland`, `svg`,
`image-without-codecs`, `advanced`, `thread-pool`, `crisp`, plus `canvas`. Use the chooser's existing
icon, logging, image, rustix/inotify and test dependencies where needed. No wgpu or X11 feature.
The hardware helper is a second target with no iced dependency; its protocol is small and typed.

CLI: `skarn-settings [--config PATH] [--socket PATH | --offline]`, `--check`, `--version` and
`--help`. `--check` loads/validates the chosen config and exits without opening Wayland, IPC or
hardware. Config resolution follows `config::config_dir`: absolute `XDG_CONFIG_HOME`, else
`HOME/.config`, else `.config`; there is no `SKARN_CONFIG`. An explicitly invalid socket never
falls back to another session. Tests always supply their own socket or `--offline`.

An explicit `--config` different from the live compositor's `config.path` defaults to file-only
editing: a test of a live output must not later save to a file that that compositor never reloads.
Display the path and connection status in the shell. Do not infer that a file save was applied
just because a socket is connected.

Use `SKARN_SETTINGS_LOG`, stderr, and startup trace `SKARN_SETTINGS_TRACE_STARTUP=1`. Normal
window closure is exit 0; bad CLI/config validation is 1; inability to start the window is 2.
Recoverable save, IPC and device errors remain in the window. No portal-style stdout result is
needed. A debug/e2e driver may be compiled for tests, but must exercise the same model and view.

Start from the file and fallback theme; connect/read resources asynchronously. Workers block on
inotify, IPC reads or work queues, not periodic refresh loops. Reconnect on an explicit Retry or a
socket-directory event, with bounded backoff only during an actual connection attempt. Timers
exist only for active interactions (preview countdown, capture timeout, visible clock preview,
debounce). Closing the page cancels its work. No idle animation.

Sidebar pages, searchable labels/TOML keys and a stable Apply/Revert footer form the shell. Drafts
survive page navigation. Ctrl+F focuses search; Escape closes transient UI before discarding any
draft; Tab/Shift+Tab follow visible control order. Use logical dimensions and test 1, 1.5 and 2
scale. Decor colours are SDR sRGB, not hand-encoded PQ; Skarn maps the client to SDR white.

## 3. Field table, defaults and inheritance

`settings/src/schema/fields.rs` is the single **UI** field table. It does not replace Skarn's
parser. Each `FieldSpec` supplies:

* stable id and a structured path template (literal table/key, map-key slot, or rule-list slot);
* value shape: bool, finite number, enum, string, colour, font, path, chord, list, map, union;
* accepted enum spellings, numeric bounds/inclusivity, optionality, units and step hints;
* built-in/default resolver, reset behavior and inheritance source;
* label, help, page, group, search aliases, change scope and restart/apply note;
* widget/presentation hint and a source reference to the parser/validator;
* validators for related fields expressed as hints, with the compositor still authoritative;
* exposure: editable, custom editor, or explicit unsupported-with-reason. No table-wide waiver.

Examples of templates are `outputs.<connector>.scale`, `binds.<chord>`,
`window_rule[<row>].exclude.title`, `panel.effects.<kind>.blur`, and
`general.env.<name>`. These are path segments, not strings split on dots: connectors, chords,
environment names and workspace selectors may need literal TOML quoting. Custom pages consume
the same specs; they do not keep a second default/range table.

Three independently sourced coverage tests are required:

1. A settings test extracts active and documented commented-out keys in `config.example.toml`,
   normalises dynamic paths, and compares the inventory with the field table.
2. A compositor-side dev test links `skarn-settings` with default features disabled. It walks
   serialised defaults and asks the real serde visitors for their accepted keys, following the
   effects `keys_of` tests. It explicitly traverses optional/nested structs, empty maps, every
   rule/exclude form and every panel kind. Serialised defaults alone miss absent optional fields.
   New top-level tables and enum variants must fail coverage too.
3. Defaults, ranges and representative values are compared to actual parsing/application helpers.
   Every field has valid boundary cases and invalid adjacent cases where a bound exists. Aliases
   parse, but widgets write canonical spellings. The valid generated files also go through the
   real `skarn --check-config` process in isolated fixtures.

Do not clamp a hand-written value silently. Display its raw value and the parser/runtime warning.
For example the output scale control offers 0.5..=8 from `parse_scale`; this is a backend limit,
not a claim about TOML deserialisation. Blur uses its actual 1..=128 size and 1..=6 passes;
panel height uses its validated 32..=96. Unbounded positive numbers use a number box and a useful
slider window without inventing a parser maximum. A changed validator/default must fail a test
even if its key name stays the same.

### Per-setting output inheritance (approved)

Separate the file's partial output entries from resolved `OutputConfig`. Preserve presence,
including explicitly written `false`, `1.0`, `"off"` and built-in defaults. Resolve in this order:
built-ins -> `[outputs."*"]` present fields -> connector present fields -> runtime patch.
Use that resolver everywhere: startup, hotplug, reload, lint, IPC, preview and GUI fixtures.
Avoid changing the meaning of absent fields by deserialising to a fully defaulted struct first.

Each control shows **This monitor**, **All monitors**, **Built-in**, or **Runtime override** as its
source. Reset removes the local key and reveals the inherited value. A value equal to its
inherited default is removed; a value equal to the built-in but different from the wildcard must
stay explicit. Example: wildcard brightness 0.8 plus connector brightness 1.0 must retain `1.0`.
This qualifies the brief's blanket “set back to default removes the key” rule.

Migration documentation shows the old and new resolution side by side. Existing files with both
tables can change behavior: a formerly defaulted connector field now inherits the wildcard. Offer
a reviewable export that writes the old effective values as explicit connector overrides; never
silently rewrite the user's file. Optional fields reset to inherited/automatic behavior. Do not
invent a `null` TOML spelling or a fake `mode = "preferred"`; preferred currently means absent
mode, so under a wildcard mode the UI must explain the inherited choice.

## 4. File editing and persistence

Maintain `base bytes + metadata`, parsed `DocumentMut`, semantic values, a patch of intentional
edits, field diagnostics, and undo history. An untouched open/save is a byte-for-byte no-op.
Store input text separately from parsed values so `-`, partial colours and unfinished chords can
be edited without saving malformed TOML.

1. Read the explicit path, including file identity, modification time and content fingerprint.
   A missing file is an empty config, not an error. Invalid TOML remains visible as raw text with
   diagnostics; structured editing must not discard the unparsed text.
2. Apply only changed keys to a clone of `DocumentMut`. Preserve key/value decoration, quoting,
   inline comments and surrounding tables. Reset removes a key; keep unrelated comments and
   intentionally empty tables. If a removed key owns a comment, retain the comment as standalone
   text rather than silently delete it. Rule moves relocate the existing TOML node and comments.
3. Watch the **parent directory** with inotify because editors replace files by rename. On an
   external edit, refresh clean fields. Rebase disjoint dirty edits onto the new document; show a
   non-blocking notice. Conflicting edits retain both values and require a per-field choice.
   Rule identity is session-local with source fingerprints: if ambiguous, treat the list as a
   conflict instead of applying an old numeric index to a different rule.
4. Write a unique same-directory temporary file, using create-new semantics and restrictive
   permissions. Preserve the destination's mode for the replacement; newly created config is
   private. Resolve a user-chosen config symlink deliberately and watch its target as well; refuse
   if its target changes mid-save. Never replace a symlink with an ordinary file by accident.
5. Run the intended `skarn` executable directly as `--check-config TEMP`, with bounded output and
   a deadline. Do not use a shell. Exit failure keeps the original file. Display stdout notes and
   stderr errors; map reported line/column through the generated TOML spans back to controls,
   with a raw-file location when no control owns the span. Never infer success from empty output.
6. Immediately before replacement, check identity, mtime and content again. If changed, discard
   the prepared save and rebase/revalidate. A sidecar lock serialises settings writers across
   atomic renames; the lock does not pretend arbitrary external editors cooperate.
7. On the first successful write attempt of this app session, preserve the then-current bytes in
   `config.toml.bak` using an atomic backup replacement. A failed backup blocks saving. Retain
   that one backup for later writes; do not replace it on every Apply. If no config existed, the
   backup is the empty valid config and the UI records that the original was absent. Fsync the
   candidate, atomically rename it, then fsync the directory. Clean up temporary files on every
   error path and app exit. A failed directory fsync is “saved; durability uncertain”, not a
   false assertion that the original file was untouched.
8. Refresh the base from committed bytes. For a matching live config, wait for the config event
   and verify the affected live objects. File validation, file persistence and runtime application
   are three different outcomes. A successful reload may still fall back on a driver refusal.

A final fingerprint check handles edits during validation, including identical-mtime changes.
POSIX rename is not a compare-and-swap against an arbitrary external writer: an uncooperative
editor can still race the final check. Document that limitation; tests must cover the detectable
races and must not describe an advisory lock as an absolute filesystem transaction.

Unknown keys remain in the document and Advanced view. Because Skarn denies unknown fields, they
may prevent validation and therefore saving; preserving them must not imply the compositor accepts
them. Import, export and reset-all use the same validated edit/save pipeline. Import previews the
diff; reset-all confirms the affected file and removes supported settings while preserving comments
and unsupported content. Export does not apply anything to the live session.

## 5. Monitors: geometry and controls

The canvas sits above the selected monitor's Display, Colour and Advanced sections. Store a live
snapshot, configured disconnected outputs and draft geometry separately. Disabled/disconnected
outputs remain selectable, with hatching/dimming and status labels; `"*"` is a defaults form, never
a fictitious rectangle. A disconnected output with no known mode gets a labelled placeholder,
not an invented resolution. It does not constrain the active layout.

Each live rectangle includes connector, make/model, mode/refresh, scale, focused marker and pointer
marker. Pointer output comes from the cursor topic. Use stable connector identity so hotplug does
not change selection to an unrelated monitor; cancel a drag when its source disappears.

### Coordinates and hit testing

The model uses integer logical output positions and double-precision intermediate calculations.
For physical mode `(w,h)`, swap dimensions only for 90/270 and flipped-90/flipped-270; divide by
scale to obtain the ideal logical size. Use the compositor's actual logical rectangle for live
state and its same rounding helper for proposed state. A horizontal/vertical flip alone does not
swap dimensions; an orientation glyph makes the flip visible. Show fractional rounding warnings.

One transform covers every rectangle: `canvas = viewport_origin + pan + zoom * world`; its inverse
handles pointer positions and drag offsets. Keep fractional pointer motion through a drag and round
once to integer logical coordinates for a proposed placement. Hit-test in reverse paint order,
with the selected rectangle on top. Zoom about the cursor, Fit includes labels/padding, and pan
does not alter monitor positions. Resize/reflow does not change stored coordinates.

### Snapping and legality

The active layout has non-overlapping rectangle interiors and a connected adjacency graph.
Adjacency means a shared edge of positive length; a corner-only contact is not a usable pointer
crossing. Corner/centre guides align outputs **along an attached edge**; they do not authorise
corner-only islands. Gaps mean disconnected groups, not every concavity of a valid arrangement.

On drag, keep the original position visible and draw the desired location as a ghost. Generate
candidate edge attachments to stationary active outputs; align starts, centres and ends in the
orthogonal direction, and include the nearest orthogonal position that still shares an edge.
Use an 8 logical UI-pixel attraction distance converted by zoom for visual snap guides, with
hysteresis to prevent flicker. This threshold affects intent, not whether an invalid drop is allowed.

Filter candidates for integer coordinates, no overlaps, and **whole-layout connectivity**, then
choose minimum squared distance to the desired top-left, breaking ties by existing alignment and
connector name. Include the original valid placement as a fallback. Removing a monitor that is
the bridge between two groups may leave no legal distant drop: retain its last legal location and
explain the constraint rather than move other monitors secretly. For an already invalid imported
layout, offer a previewable Arrange action that attaches components; opening the page changes
nothing. A single active monitor can be placed anywhere.

Arrows propose one logical pixel, Shift+arrows ten; route them and numeric x/y through the same
solver. Show the accepted position/guides. Test rotated and fractional sizes, negative coordinates,
three-or-more monitors, bridge removals, and fixed-point/idempotent snapping. A result is either
legal or explicitly refused; never return an overlapping fallback.

### Options and identify

Mode choices use the offered `modes`, preserving refresh in mHz rather than rounding 59.94 to 60.
`max` writes the parser's spelling; preferred removes the local mode. Scale offers useful presets
and a free number. Every `OutputConfig` key is present, including transfer, timeout and optional
luminance/max-FALL overrides; unset metadata shows EDID values or “not reported”, never zero as a
substitute. HDR capability, policy and active state are separate. VRR explains missing capability;
offline editing can still set its future policy. Enabled is distinct from DPMS power. The backend
as well as the GUI refuses disabling the last usable output.

Identify should be a small compositor facility using the existing UI-kit text/overlay rendering:
`identify-outputs`, a bounded-duration nonmodal label per enabled output, no keyboard focus,
exclusive zone or click interception. Cancel on lock, disconnect, timeout or replacement request;
move/destroy labels on output changes. It works with the panel off. This is smaller than adding
layer-shell/winit integration and a second Wayland event loop to the iced client. Advertise it as
an IPC feature; old compositors show an unavailable reason.

## 6. Output preview transaction (approved)

An app-owned timer followed by `configure-output {reset:true}` cannot satisfy the brief's failure
cases: after the app dies or loses IPC it cannot send reset, and reset loses another pre-existing
override. Add a connection-owned preview lease in the compositor, using the existing output patch
validation/application path. This is an extension beyond the brief's literal reset sequence.

Proposed IPC names are `preview-outputs`, `keep-output-preview`, `revert-output-preview` and
`output-preview-status`. These are methods, not bindable actions. They use the existing output
configuration capability class, owner checks and bounded-request rules. A feature bit lets the
GUI disable unsafe previews on an older compositor while retaining file-only editing.

`preview-outputs` receives a bounded list of complete target patches, expected output/config
revision and the candidate file fingerprint. A single active lease owns the arrangement; another
writer receives busy instead of racing it. Prevalidate all outputs and the last-lit/layout rules,
snapshot the previous runtime overrides and effective state, and apply using the shared backend.
Across independent DRM devices this is coordinated rollback, not a promise of one atomic KMS
commit. If any application fails, restore those already changed and report each failure.

The server starts the 15-second monotonic deadline only after the preview is applied. The window
displays remaining time from that deadline. A server timer, owner disconnect, explicit Revert,
session lock or disappearance of a required output cancels the trial. Restore the previous
override snapshot, not simply all defaults; report rollback failures. A compositor cannot detect
every black panel or recover a crashed GPU, but a user unable to click needs no client-side action
for the timer to fire. Whole-compositor crashes recover from the unchanged file on restart.

| State | Input | Result |
|-------|-------|--------|
| Draft | Test/Apply on risky fields | Prepare and validate candidate file; request preview against current revisions. |
| Preparing | Validator/runtime rejection or stale base | Preserve draft and original file; show field/device error. |
| Previewing | Revert, timeout, disconnect, lock, topology loss | Server restores prior state; discard prepared candidate; retain editable draft. |
| Previewing | Keep before server deadline | Server acknowledges Keep and enters bounded persistence phase for the expected file fingerprint. |
| Persisting | Successful atomic file write and matching successful reload | Reload supersedes preview overrides; server records completion; UI verifies resulting outputs. |
| Persisting | Write failure or disconnect before matching reload | Server restores preview baseline; retain draft/error. |
| Any active preview | Unrelated external config reload | Cancel the preview and honour the newer config; never reinstate stale overrides over it. |
| Saved, awaiting status | IPC loss after Keep/write | File is marked saved, live application unknown; query status on reconnect rather than writing it again. |

The persistence phase is a short, separately bounded handoff (initial proposal: 5 seconds), not
an extension obtainable by repeatedly pressing Keep. The compositor already knows the candidate
fingerprint; a matching reload after an acknowledged Keep is intentional even if the client then
dies. A candidate arriving after an unconfirmed expired preview is not treated as confirmed by
the preview protocol. The client must not start a rename after losing its lease. Tests inject
disconnects around every handoff. Ordinary external file writes retain their existing authority;
this protocol cannot prevent a separate editor from writing the same values.

Revert during persistence is disabled once the atomic replacement begins; failure is then reported
as a save/reload outcome. Rollback never rewrites the config behind an external editor. When a
matching reload fails to achieve the approved state, offer an explicit corrective edit from the
saved backup/diff and show what the backend retained. Do not report a runtime fallback as success.

Mode, scale, transform, HDR and enabled changes require the trial when editing the live file.
Use it also for HDR metadata/transfer changes, and multi-output changes induced by wildcard edits.
Position-only edits may save immediately once validated against the complete layout. Disconnected
outputs and offline files can be saved without a physical trial and say so. Before applying a
wildcard change, expand it to every affected connected output using the same inheritance resolver.

The approved scope includes headless support for the shared output reconfiguration path:
position, scale, transform, enabled, mode from a fixture mode list, colour state and brightness.
The headless backend allocates real offscreen targets and emits real IPC deltas; injected backend
failures exercise rollback. Hardware-only capabilities remain accurately unsupported. This proves
the application transaction without asserting that a headless result proves real DRM modesetting.

### KDE comparison requested by the user

Checked KDE's Plasma 6.7.5 sources and the corresponding development code on 2026-10-01. KScreen
uses the same visible interaction proposed here: apply the change, show Keep/Revert for 15 seconds,
and revert automatically if the countdown finishes. Revert initially has keyboard focus; Escape
rejects, and incidental clicks cannot accept the dialog. The countdown is a QML timer **in the
settings client**. [KScreen confirmation UI](https://github.com/KDE/kscreen/blob/v6.7.5/kcm/ui/main.qml)

The client keeps a previous configuration snapshot. Its revert function selects that snapshot and
calls the normal save/apply operation again. Keep closes the dialog and stops the countdown; it
does not confirm a compositor-owned lease. [KScreen apply/revert](https://github.com/KDE/kscreen/blob/v6.7.5/kcm/kcm.cpp),
[snapshot](https://github.com/KDE/kscreen/blob/v6.7.5/kcm/config_handler.h).

KWin applies the request and returns success/failure; destruction of the Wayland configuration
resource deletes the request object without restoring the old configuration. Its normal apply
path updates the output configuration store before the settings client's Keep decision.
[KWin output management](https://github.com/KDE/kwin/blob/v6.7.5/src/wayland/outputmanagement_v2.cpp),
[configuration application](https://github.com/KDE/kwin/blob/v6.7.5/src/workspace.cpp).
Consequently, this inspected confirmation path does not itself guarantee rollback if the settings
process crashes: that is an inference from ownership/lifetime, not a crash test run against KDE.
Backend rejection/recovery is a separate mechanism from the human confirmation countdown.

KWin also has integration tests using its virtual output backend, including disabling, moving,
scaling and restoring outputs. This supports the proposed testing direction, without establishing
that KDE tests this exact client-death scenario.
[Output-change integration tests](https://github.com/KDE/kwin/blob/v6.7.5/autotests/integration/outputchanges_test.cpp).

Recommendation: follow KDE's visible confirmation behavior and prior-state restoration. Keep
Skarn's proposed compositor-owned timer to meet this brief's disconnected-client requirement,
and save the file only after Keep as the brief specifies. KDE is useful implementation evidence,
but its current client-owned countdown is not evidence that Q1's recovery guarantee already
exists elsewhere. After this comparison the user approved the entire application, including Q1.

## 7. Brightness

### Software brightness (mandatory)

Add finite per-output `brightness`, 0.05..=1.0, default 1.0, to partial/resolved config, lint,
example, IPC `Output`, runtime patches and the shared headless path. It changes output light,
not the independent `[blur] brightness` look. Changing it invalidates the full output and the
relevant cached final frame. Hotplug and reload use the resolved value.

At 1.0 retain the current rendering/scanout path exactly. Below 1.0 force composition for every
plane, including the hardware cursor, so a fullscreen client or cursor cannot bypass dimming.
Render the normal scene to a per-output intermediate, then draw one final fullscreen resolve:
decode the composed output encoding, multiply linear RGB by brightness, re-encode. Scale RGB,
not alpha; preserve primaries and SDR/HDR reference-white relationships. Decode/re-encode cannot
take the identity shortcut when brightness differs from 1.0. The final pass is not a black alpha
overlay and does not apply brightness separately to overlapping surfaces or blur samples.

Reuse the existing conversion's scale parameters for this dedicated resolve rather than append
fields beyond the 240-byte shader block. Use a format with sufficient precision for HDR; the
intermediate has a documented colour state, and image layout transitions/fences are explicit.
Keep scene damage separate from resolve damage so the intermediate is never sampled from the
same attachment being written or dimmed twice after a partial repaint. Reallocate on mode/format
changes and correctly retire in-flight resources.

Output dimming is local display presentation: screenshot exports, window thumbnails and portal
captures use the undimmed scene, consistently with hardware dimming. Test every capture path to
avoid bypassing or accidentally duplicating the final resolve. The user guide explains that a
non-1 value prevents direct scanout and can cost an extra output pass.

Renderer acceptance includes SDR ramps, PQ highlights, scRGB negative/wide-gamut inputs, alpha
overlap, blur, shadows, transformed outputs and cursor pixels. Compare readback against the CPU
linear-light reference at 0.05, intermediate values and 1.0. The 1.0 path must retain its existing
identity and scanout tests. Run all of it with synchronization validation, not just shader builds.

### Hardware brightness (approved for this release)

Show a separate **Hardware brightness** row beside **Software brightness**. Hardware brightness
is device state, not a software multiplier or a new hidden compositor config field. Read it when
the selected device is opened/refreshed and on supported change events. Do not rewrite TOML to
pretend a monitor's physical setting is a compositor preference; do not invent a factory-default
reset when the device does not report one. Explain unavailable/permission-denied/not-supported
states in the row. Hardware settings may persist in the monitor independently of Skarn.

Implement `skarn-settings-hardware` as a small unprivileged process with request ids, bounded
messages, discovery/read/set replies and a per-device queue. The settings process owns and reaps
it. Discovery maps connector sysfs links and EDID identity to an I2C bus or laptop backlight;
ambiguous/duplicate identities remain unassigned until explicitly selected. Never use a transient
ddcutil display index as durable identity, scan unrelated I2C buses, or silently control a different
monitor after hotplug.

For external monitors, use the installed `ddcutil` CLI with explicit bus selection, fixed VCP code
`10`, argument arrays and `LC_ALL=C`. Read current **and maximum** values; map the slider to that
range instead of assuming every device uses 100. Keep normal command verification. Debounce drag
updates and keep only the newest pending value; bound subprocess duration, cancel stale discovery,
and reap children. Capability/read/write failures leave a usable software control. No automatic
`scs` command, factory reset, permission changes or firmware setting changes.

For laptop panels, enumerate `/sys/class/backlight`, associate devices where possible, read
`brightness`, `actual_brightness` and `max_brightness`, and write only a discovered device's
brightness attribute when permitted. The helper accepts device tokens, never arbitrary caller
paths. Both adapter types report the real applied value. Use existing device access permissions;
do not ship a setuid helper, invoke sudo, install broad I2C rules or change system services as part
of this work. If access needs administrator setup, report it and document the prerequisite.

All hardware I/O is in the helper, outside the compositor and UI threads. There is no background
poll of every display. Runtime refresh is explicit where hardware does not publish changes.
Tests inject a sysfs root and fake ddcutil executable/protocol; they never query or dim the user's
actual monitors. Permission and timeout behavior is fully testable without hardware. Real DDC/CI
and backlight verification belongs in the manual checklist.

References checked for this design: ddcutil's [commands](https://www.ddcutil.com/commands/) and
[setvcp verification](https://www.ddcutil.com/command_setvcp/); Linux's
[backlight interface](https://docs.kernel.org/gpu/backlight.html) and
[sysfs brightness attributes](https://www.kernel.org/doc/html/latest/admin-guide/abi-stable.html).
These support the adapters; they do not establish this machine's devices or permissions, which
were not probed.

## 8. Hotkeys and capture

`settings/src/schema/actions.rs` is the UI action/argument table. Compare its canonical names to
`Action::NAMES`, classify **every** action using `Action::bindable`, and round-trip representative
arguments through the real `Action`/`BindValue` parser in compositor/IPC tests. IPC-only actions
are listed as excluded with a reason, not accidentally offered as binds. Include enum variants,
target selectors, pointer-only applicability and required fields. Widgets and exact TOML previews
come from this table. Do not try to build argument forms by parsing prose in `docs/IPC.md`.

Rows distinguish built-in, panel default, switcher, user, runtime and portal sources. Add optional
origin/config-path/flags information to `Bind`; retain existing source spellings for compatibility.
Include effective pointer binds. Surface owner/application identity where known, but never invent
an owner for a compositor default. Offline compiled defaults require an authoritative compositor
adapter or validator result held to the default-bind tests, not a second handwritten bind list.

Switcher rows write `switcher.forward/backward`, not duplicate `[binds]` entries. Removing an
override restores its default; disabling an inherited bind writes `"none"`. Distinguish these
actions in the UI. Show the exit safety bind the compiler reinstates when no exit action remains.
Custom descriptions live in a clearly marked TOML comment attached to the bind, preserving other
comments; never add an unsupported `description` key to `BindValue`. Reordering/filtering does not
change the compositor's binding precedence.

`+` inserts an unsaved editing row at the top. Capture, choose an action, fill typed arguments,
inspect the TOML and save. Undo/redo operates on row edits, including deletion, capture and action
arguments. Application/runtime/portal rows are read-only; a config override may supersede an app
shortcut, but the confirmation must say that rather than promise to unregister another client.
Refresh conflicts at capture completion and save, including canonical aliases and switcher rows.

### Compositor-owned capture

Add `capture-chord` and cancellation in IPC class `binds`, with a feature bit. One capture per seat,
owned by its requesting connection, bounded to 15 seconds. Return an opaque id and deliver live
modifier/progress and one terminal result only to that connection, never a public topic. Canonical
key/pointer spelling comes from Skarn's existing chord code. A notification reports captured,
cleared, cancelled, timed-out or interrupted.

Require an unlocked session and the requester's focused settings toplevel/peer. Do not provide an
arbitrary background key listener. Capture precedes ordinary compositor/config, switcher, runtime
and portal shortcuts, including `Super+L`; VT switching and secure lock handling retain priority.
Refuse/cancel under a competing modal operation, focus loss, session lock, IPC permission revocation
or owner disconnect. Add a visible “Press the keys…” indicator and Cancel. Physical input and the
private headless test seat feed capture; unrelated synthetic clients cannot complete another
connection's capture.

The click that starts capture has already happened: drain its release and already-held keys before
arming. Consume the captured press and matching release, update modifier state correctly, and
track suppressed releases even if the capture owner disappears. Do not pass a release without its
press to a newly focused window. Modifier presses update the display without completing capture;
autorepeat cannot produce a second result. Plain Escape cancels and plain Backspace/Delete clears;
modified versions remain available as chords. Provide a typed chord entry for reserved plain
cancel/clear keys. Media and supported pointer buttons use the same lifecycle.

### Release-triggered config binds (approved addition)

Add optional `on = "press" | "release"` alongside existing config flags, default press. Keep
runtime IPC's existing `both` support unchanged; do not add an unrequested config `both` mode.
On a release bind's press, record the action and physical key/button identity without executing it,
consume its pair, and execute once on that key/button's release even if modifiers were released
first. Do not re-match using release-time modifiers. A config reload, capture takeover, focus/modal
transition, inhibition transition or lock transition cancels pending actions as appropriate while
still draining swallowed releases. Lock-time press arms only an allowed `when-locked` action;
entering lock cannot promote an earlier unprivileged press.

Reject `repeat = true` with `on = "release"` and reject release-triggered interactive pointer
move/resize actions that need the button held. Share these rules between config parsing and UI
constraints, update lint/catalogue/docs, and add keyboard and pointer pairing tests. Default binds
retain their current press behavior. Capture collects the chord; the separate flag controls when
the eventual bind executes.

## 9. Remaining pages and previews

| Page | Coverage and behavior |
|------|-----------------------|
| General | `[general]` process/environment/startup settings, repeat and cursor fields; command list and env map, cursor-theme picker. Keyboard fields are linked to Input. State restart/next-launch effects per key. Editing startup never executes it. |
| Input | Pointer profile/speed, focus-follows-mouse, virtual devices, shortcuts inhibition and the five `[general]` xkb fields. Show configured versus live keyboard layout. |
| Appearance | Every `[decorations]` value, including panel colours, fonts, icon theme and metrics. Window-frame preview follows Skarn's rounded corner/border math. Light/dark presets are ordinary reviewable patches to colour keys, retaining user fonts/metrics. Theme follows the selected config, not another implicit path. |
| Effects | `[blur]`, ordered window/layer/panel rules, exclude tables, unset lists, and every `[panel.effects.<kind/group>]`. A sample illustrates the look and is labelled a preview; only compositor rendering establishes exact HDR appearance. |
| Workspaces | Every behavior field and workspace rule's name/output/persistence. Map/list editors preserve selector spelling and comments. |
| Switcher | Enable, forward/backward chords, delay, scope, minimized, columns and titles. Chord controls link to the same Hotkeys rows. |
| Idle & lock | Wake policies, panel timeouts, lock colours/recovery, PAM service/config path and lock policies. Show validator diagnosis without trying a password, locking, suspending or authenticating. |
| Capture & screenshots | Capture policy/indicators and every screenshot key, including OCR, style lists, tone mapping and naming. Preview strftime paths with explicit sample time; path Browse uses the portal when available. |
| IPC & security | Enabled, allowed classes, sandboxed read and audit. Explain if Apply will disconnect this settings window or disable required controls. Preserve the file-only editor afterwards. |
| Panel | All base/subtable fields: position/height/fonts/outputs/clock, launcher, weather, notifications, clipboard, wallpaper, mixer, tray, system monitor. Expose currently ineffective fields with their actual caveat (e.g. first_weekday), not false previews. |
| Advanced | Read-only raw TOML, validator/effective report, explicit Open in editor, import/export, reset-all confirmation and save diagnostics. |

Every field has a reset affordance, inline source-aware help and appropriate typed editing.
Paths use portal Browse when available and manual entry when not; browsing is user-initiated.
Commands and application choices use the existing desktop app index; previews never execute them.
System font/icon/cursor enumeration happens on workers with built-in fallbacks.

Weather place search reuses the panel helper's Open-Meteo request/response shape and URL seam,
with shared small parsing code if practical. Search starts only on user request, is cancellable,
and writes a chosen place/coordinate pair coherently. No automatic IP lookup in settings itself.
Clock/strftime previews use a supplied clock in tests; refresh only when the preview is visible.

Rules have stable editor ids independent of list indices and preserve whole TOML nodes on reorder.
Pattern testing must use `src/effects/pattern.rs` semantics: bare compile first, whole-value
`\A(?:...)\z` wrapping, case sensitivity/inline flags, size/count limits, any-of lists and
all-of match fields with exclusions. Put the reusable matcher behind a small non-GUI boundary or
use a compositor preview query where IPC lacks necessary fields. Do not approximate with globs or
claim a definitive match when program/title/state data is missing. Offline samples are labelled.
Later rules win; show the winning fields, including `unset`, rather than only whether a rule matches.

## 10. IPC changes and compatibility

Keep wire changes additive within the current major; update protocol minor/features and docs.
Every new request uses deny-unknown-fields, normal admission/classes, bounded output and disconnect
cleanup. Add client fixtures for unknown optional fields and unavailable features.

| Change | Purpose / package |
|--------|-------------------|
| `Output.brightness`, `Output.enabled`, HDR EDID metadata | Required monitor fields; SET.2 / SET.4. |
| Runtime patch coverage for all colour parameters and clearing optional overrides | A preview must match the eventual file; SET.4. Absent means unchanged, an explicit clear list removes an override. |
| Preview lease methods/status | Server-owned countdown, original-override restoration and persistence handoff; SET.4, approved and implemented. |
| Headless output reconfiguration | Real process-boundary preview tests; SET.4, approved and implemented. |
| `identify-outputs` | Brief per-output label via native overlay; SET.4. |
| Capture lifecycle | One connection's bounded chord capture and modifier feedback; SET.5. |
| Bind origin/flags/pointer rows | All effective hotkeys with editable source attribution; SET.5. |
| Config `on` flag | User-approved press/release behavior; SET.5, reflected in bind model/lint. |

The GUI subscribes to outputs, cursor/focus, binds, config and the window/layer topics needed by
visible pages, maintaining the IPC replica's snapshot/delta boundaries. Hotplug and config reload
reconcile drafts explicitly. Do not poll these queries every frame. Hardware helper messages are
separate from compositor IPC: the compositor does not gain DDC privileges or blocking device work.

## 11. Packages, merge gates and delivery

Each package is a branch `pkg/SET.n`, split into reviewable commits. The design commit is on
`pkg/SET.1`. No changes on `main` until that package's gate passes; no pushes. Record any later
scope adjustment at the end of this note before implementing it.

| Package | Deliverable and package-specific evidence |
|---------|------------------------------------------|
| SET.1 | Library/binary boundaries, shell/theme, complete field/action inventory and coverage, file engine. Heavy edit/backup/race/validation tests; offline shell simulator. No placeholder exemption for unimplemented fields in drift tests. |
| SET.2 | Software brightness config/render/IPC, separate hardware helper commits and fixtures. Linear-light reference/readback, scanout and capture checks; validated renderer self-test. |
| SET.3 | Canvas and pure geometry, disconnected outputs, keyboard/zoom/pan/hotplug. Deterministic randomized invariants plus actual canvas input simulation. |
| SET.4 | Approved inheritance migration, output options/identify, complete patches; approved server lease and headless support. Real client preview/keep/revert/disconnect scenarios. |
| SET.5 | Capture IPC, effective bind metadata/pointer inventory and approved release-trigger semantics, in separate commits. Input priority, lifetime, pairing, class and lock tests. |
| SET.6 | Hotkeys page, action forms, conflicts, descriptions, undo/redo. Simulator sessions and real captured Super+L without executing lock. |
| SET.7 | All remaining generated pages and light/dark presets, previews and worker adapters. Per-page simulator tests and field-boundary validator coverage. |
| SET.8 | Ordered effect-rule editors and faithful matcher/preview. Comment-preserving reorder, precedence/unset/exclude tests, live object updates. |
| SET.9 | Desktop entry/icon/public command, user guide/headless screenshots, architecture/README/config/IPC docs, TTY checklist, full acceptance and startup benchmark. |

SET.1 can declare proposed inheritance and brightness fields in the model, but coverage cannot
claim them supported before their compositor changes land; upcoming fields need an explicit
version/capability state. A package does not merge with a drift test deliberately left failing.

Before **each** merge: `cargo check --workspace --all-targets`,
`cargo clippy --workspace --all-targets -- -D warnings`, and that package's relevant tests.
Before final completion: `cargo test --workspace`, full workspace check/clippy, validated renderer
self-test, generated-file validator suite, authored e2e scenarios and documented startup measurement.
Checks that skip because prerequisites are missing must be reported as skips, not passes.

Install the settings binary and helper next to existing helpers in `$(SKARN_LIBEXECDIR)`, with a
public `$(BINDIR)/skarn-settings` symlink, a `data/skarn-settings.desktop` entry using the public
command, and an hicolor SVG icon. Verify staged paths without invoking `make install`. The user's
choice means no control-centre gear and no new default binding. Users can still add a normal
`spawn = "skarn-settings"` binding themselves.

## 12. Test and isolation contract

* File tests: byte identity, CRLF/Unicode/multiline/quoted/dotted keys, inline tables, inherited
  defaults, optional resets, comments on removed keys, rule moves, unknown content, invalid source,
  missing file/parent, symlink retargeting, backup once, failed validation/rename/fsync, concurrent
  settings writers, external edit during validation and same-mtime content changes.
* Schema/action tests: independent real-struct key inventory, optional/nested/dynamic coverage,
  defaults, aliases, enum variants, ranges, all action exclusions/forms and generated TOML extremes.
* Geometry tests: positive sizes, quarter-turn dimensions, fractional-scale rounding, transform
  inverses, zoom invariance, no overlaps, graph connectivity, negative coordinates, deterministic
  tie-breaks, bridge monitors, unknown modes and hotplug mid-drag.
* Model/UI tests: find/type/click every page's representative controls; changing widgets produces
  expected TOML, not just matching internal messages. Exercise Ctrl+F/Esc/Tab, scale 1.5, long labels,
  canvas drag, timed revert, presets, conflicts, rule reorder and offline failures. Follow the
  chooser's ignored PNG-preview convention; generate small headless screenshots for documentation.
* IPC/input tests: preview deadline and original overrides, partial backend failure, keep/reload
  race, client death, unrelated external reload, last-output guard, Identify cleanup; Super+L,
  Alt+Tab, XF86 and pointer capture, modifiers, reserved cancel/clear keys, disconnect, lock,
  synthetic-source restrictions, press/release draining, flags and application conflicts.
* Hardware tests: fake sysfs/device identities and executable responses, duplicate EDIDs, missing
  tool/permissions, malformed replies, non-100 maximum, stale hotplug, timeout/kill, queued slider
  coalescing and latest applied value. No real `/dev/i2c-*` or backlight access.
* E2E: start the real private headless Skarn and real settings Wayland client, drive the actual
  widgets/capture path, then read the file and explicit private IPC. Prove a comment survives,
  geometry snaps, a rotated rectangle swaps dimensions, timeout/client death restores state, Keep
  persists, and a new conflicting bind is diagnosed. No IPC calls against implicit discovery.

Use a dedicated `/home/morvyk/.cache/skarn/target/lanes/settings` build lane, reflinked from `main`
if useful. Format only touched Rust files with the surrounding style. Build test binaries before
single-scenario runs; use the harness's real freshness checks.

Before process tests clear inherited `DISPLAY`, `WAYLAND_DISPLAY`, `WAYLAND_SOCKET`, `SKARN_SOCKET`
and bus/session addresses. Give every child private HOME/XDG config/data/state/cache paths, a short
0700 runtime directory, explicit private socket and private D-Bus; use harness guards to stop/reap
every process and remove every created temporary directory, including on panic. Point
`SKARN_E2E_QS_CONFIG` at a fixture for any suite invocation; never fall back to the user's Quickshell
checkout. No tests reach the network, real services, PipeWire, passwords or power actions.

Renderer validation uses the brief's validation-layer paths and `SKARN_VK_VALIDATION=1`,
`VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true`, `VK_KHRONOS_VALIDATION_ENABLE_MESSAGE_LIMIT=false`.
`--test-renderer` uses a render node only, never a live display/session. No `sudo`, `make install`,
session startup, system environment changes or user config writes during development.

`docs/SETTINGS-TTY-CHECKLIST.md` reserves real DRM modesets, physical HDR/VRR, real hotplug/input,
and DDC/backlight permissions/behavior for explicit manual testing. Headless evidence must not be
reported as proof of those. Final delivery lists commits, checks, choices, unverified hardware
behavior and any remaining work; it cannot declare all nine packages complete after design alone.

## 13. Decision and deviation log

| Date / id | Decision or question | Status |
|-----------|----------------------|--------|
| 2026-10-01 D1 | iced 0.14/tiny-skia/Wayland, pure library plus UI binary, toml_edit surgical saves; use existing chooser conventions. | Required by brief. |
| 2026-10-01 D2 | Hardware brightness ships now as a separate helper/control alongside software dimming. No privileged installation or live hardware probing during development. | User selected “Now; include hardware brightness too”. |
| 2026-10-01 D3 | Launcher entry and command only; no panel gear or new default hotkey. | User selected this option in response to brief §10.2. |
| 2026-10-01 D4 | Light/dark decoration presets; app follows decorations. Presets remain ordinary TOML changes. | User selected this option in response to brief §10.3. |
| 2026-10-01 D5 | Change output fallback to per-field inheritance; include migration notes and preserve explicit built-in overrides. | User approved after the current whole-table behavior was explained. |
| 2026-10-01 D6 | Add release-triggered config hotkeys, rather than limiting the GUI to existing press binds. | User explicitly requested the compositor addition. |
| 2026-10-01 D7 | Native transient Identify overlay; connection-owned chord capture instead of direct shortcuts-inhibit bindings in iced. | Design choice within brief §6; reuses compositor facilities and input ordering. |
| 2026-10-01 D8 | Reset means remove the local override. Retain a literal built-in value when needed to override a different inherited value. | Necessary qualification of brief §3.2 for approved inheritance. |
| 2026-10-01 D9 | Press/release is a new config `on` flag; runtime IPC's existing `both` remains distinct. Custom descriptions use comments. | Avoids writing currently unsupported bind keys; implementation tests/documentation required. |
| 2026-10-01 D10 | Physical brightness remains device state; software brightness is the persistent compositor setting. Captures remain undimmed. | Proposed implementation semantics, documented in §7. |
| 2026-10-01 Q1 | Add compositor-owned preview leases with bounded persistence handoff, restore previous overrides, and extend headless reconfiguration. | **Approved.** After the KDE comparison the user said “yeah go ahead and make the entire application.” |
| 2026-10-01 D11 | Install the public settings binary in BINDIR, private hardware helper in SKARN_LIBEXECDIR and icon; use preview PNG tests as the chooser currently does. | Reconciles command/install requirements with actual repository conventions. |
| 2026-10-01 D12 | Consulted KScreen/KWin 6.7.5 and development sources at the user's request. Adopt the 15-second confirmation UX and prior-state restoration; KDE's timer is client-owned, whereas this brief also requires rollback after disconnection. | Evidence and recommendation added to §6; Q1 subsequently approved. |

All questions are settled. Proceed through the package gates without asking for these approvals again.

## Implementation record

2026-10-01, SET.1: added the settings crate, offline shell, selected-file palette/font/icons,
273 field descriptors and the action-name inventory. Independent compositor tests compare
accepted serde fields and defaults, exercise samples/choices/range boundaries, and compare the
action catalogue. The file engine preserves comments and original line endings, validates a
same-directory temporary file, checks concurrent changes, retains the first backup and watches
external edits with inotify. Simulator tests cover navigation and editing without a display.
Dedicated monitor/hotkey/rule editors remain assigned to their later packages.

2026-10-01, SET.2: added validated per-output software brightness (default 1.0),
IPC reporting/patches, a damage-tracked FP16 scene and a final SDR/PQ linear-light
resolve. At 1.0 no extra composition is allocated; dimmed outputs clear every scanout
flag. Vulkan validation ran 329 renderer checks with no failures or validation hazards,
including final brightness and undimmed source readbacks. A real isolated headless
scenario confirmed dimmed display pixels and an undimmed native screenshot.
The unprivileged hardware helper has fixture-tested DDC/CI/backlight discovery,
real device ranges, device identity checks, bounded subprocesses and explicit errors.
Hardware controls will be connected to the Monitors page in SET.4. No host hardware
was queried or modified. Also fixed post-save reconciliation when an editor changes
the file while the save worker is busy; the validated candidate is checked for changes.

2026-10-01, SET.3: added the pure logical geometry solver, selected-connector model
and iced monitor canvas. Shared-edge connectivity excludes corner-only contact;
placements preserve stationary monitors, reject impossible bridges and support
negative coordinates and fractional/rotated sizes. Canvas input covers drag ghosts,
alignment guides, arrows/Shift, cursor-anchored zoom, middle-button pan and Fit.
Configured disconnected outputs remain visible without invented modes. Geometry
checks include 2,000 deterministic randomized placements and idempotence; an actual
iced canvas simulator exercises drag and keyboard input, with separate hotplug and
viewport tests. Live IPC snapshots and output controls are connected in SET.4.

### SET.4 implementation progress

The server now owns monitor trials and compares an output/config revision before accepting one.
`output-settings` includes physically connected disabled monitors without changing the enabled-only
semantics of `outputs`; a separate notification covers connector inventory changes. Complete
patches include colour metadata and explicit nullable clears. The first two commits are 233d6b5
(server/inheritance) and dee5588 (prepared, validated file replacement).

Headless fixture modes are explicitly advertised with `,modes=...;...`; target allocations and
HDR transitions are real. Explicit `mode = "preferred"` makes it possible to override an inherited
`mode = "max"`, whereas Reset still means inheritance. Identify is a three-second native overlay
with no input ownership. The GUI now has live monitor controls, inheritance markers, complete
patch generation and a server-backed confirmation bar. Hardware controls start their private helper
only after Refresh, coalesce slider changes by device and cancel active commands on owner closure.

Verified so far in isolated sessions: timeout restores the file state, connection death restores a
prior override, competing writers and stale revisions are rejected, Keep requires the exact
candidate reload, fractional refresh survives a resized HDR target, disabled outputs can be
re-enabled, and Identify neither changes focus nor enters captures. Further gates and the remaining
application packages follow before this work is considered complete.

### SET.5 implementation

Chord capture is one pending IPC request with owner-only modifier events and a fixed ten-second
server timer. The Rust client exposes event callbacks during a pending call. Existing key release
suppression drains captured keys even after the capture has completed; pointer captures keep a
separate drain set. Lock, dialog, device removal and VT boundaries cancel captures and latched
release actions. The config `on` flag accepts press/release; release+repeat and pointer flags are
rejected. Effective bind metadata now includes pointer defaults, explicit unbinds, origins and
the built-in value needed for Restore default. User descriptions remain comments (SET.6).

### SET.6 implementation record

The hotkey page shares the core and panel default TOML tables with the compositor. Its single
59-action form table is checked against both action names and serde's accepted argument fields;
seed bindings are also fed through Skarn's actual config parser. The unified list includes the
required exit fallback, switcher ownership, configured unbinds, and read-only application owners.
Chord capture uses a cancellable dedicated connection; dropping it closes and joins the worker.
External edits to a row, including a deleted row or a clear operation, require an explicit choice.
Apply refreshes application shortcuts before validating and saving.

Custom descriptions are namespaced comments keyed by canonical chord, outside the bind values.
This refines §8's attached-comment proposal: a label survives removing a redundant override or
restoring a built-in value, without adding unknown TOML keys. Other comments and key spelling stay
intact, including when a binding is renamed. Completed row edits and draft typing have separate
undo histories. Config release actions are also cancelled when inhibition changes.

### SET.7 implementation record

Common field cards now provide bounded sliders and number inputs, optional and ordinary toggles,
enum pickers, RGBA controls with hex input, editable/reorderable lists, and environment-variable
rows that retain key comments when renamed. Installed fonts and cursor/icon themes are discovered
on request. Appearance has reversible light/dark presets, a frame preview, and draft colours/fonts;
the global effects page has a local approximate blur sample. Workspace tables are keyed by their
actual number or special name. Search includes dynamic field templates and existing workspace rows.

Path controls use the portal chooser on a dedicated cancellable bus connection. Advanced supports
validation/effective output, opening the file, import/export (also via typed paths without a portal),
and a confirmed reset of the draft. Imports keep the original disk base and remain undoable. Line
and column diagnostics map through retained TOML spans. Open-Meteo search is explicit and uses the
panel's complete-URL fixture seam; choosing a place stages its name and coordinates together.
Clock/strftime examples refresh while editing, with no idle clock timer. The blur sample is an
approximation, not a reproduction of HDR output rendering.

The new control simulator tests cover each generated page, workspace/preset/reset interactions,
partial numeric list entries, variable renames, import undo, and diagnostic paths. They found and
fixed the first-insertion case for comment-only files: their header now remains above new tables.

### SET.8 implementation record

The Effects page now edits every ordered window/layer/panel rule and every panel-kind defaults
table, with separate Match, Exclude and Effects sections. Pattern controls switch explicitly
between one expression and an any-of list; blur/layer/kind unions have named choices. Structural
edits commit indexed drafts first and refuse invalid partial input. Rule arrays written inline
remain inline. Reordering adjusts TOML table positions so an exclusion stays with its owner;
deleting a rule retains its comments as standalone text.

External edits treat an ordered list as one conflict unit. This avoids reapplying a local field
draft to a different rule after an external insertion or reorder. The user can keep either list;
choosing the file also removes indexed drafts belonging to the old list.

The explicit match tester takes an IPC snapshot on a worker and compiles patterns using Skarn's
own `src/effects/pattern.rs`, including the same anchors and resource limits. It implements AND,
any-of, exclusions, flags and panel groups. Results are invalidated after editing or selecting a
different rule. IPC clips long titles and exposes only the primary X11 type, so the UI labels the
snapshot's limits. Native panel results are possible kind/output pairs, not a claim those surfaces
are currently open. Simulator tests cover all rule types and every per-kind defaults table.

2026-10-01, SET.9: installed-file rules, desktop entry and native SVG icon, expandable long help,
selected sidebar styling, search-result heading and stale icon-result protection. Added isolated
real-window coverage for a field save/live readback, preserved comments/backup, Super+L capture,
conflict replacement/new bind and display Preview/Keep persistence. The CLI matrix validates 840
Model-produced files across all 274 fields. Screenshots are generated by that private scenario.
The startup runner clears inherited sockets and creates temporary HOME/XDG/bus environments;
five warm launches on the optimised development build measured first frames 39.4/39.9/40.0/40.2/
52.8 ms, median RSS 41,388 KiB, and zero process CPU ticks over a two-second idle sample, at
3840×2160 scale 1.5. These are local measurements, not release or physical presentation guarantees.

Delivered qualifications: all connected-output changes, including position/brightness, use the
same confirmation transaction (more conservative than optional immediate placement). Clock/date
previews refresh on edits, keeping idle windows timer-free. The blur sample is an illustrative CPU
preview. The rule tester documents clipped titles/primary X11 types and lists potential panel
kinds. Hardware brightness is device state and uses existing permissions, not persistent TOML or
privilege escalation. The GUI requires Wayland even when its compositor IPC connection is offline.
No real DRM modeset/HDR/VRR/hotplug/input/DDC/backlight claims are made; see the unchecked
[TTY checklist](../../SETTINGS-TTY-CHECKLIST.md), including unallocated CRTC inventory and physical
rollback failure cases. Final acceptance evidence follows the package gate.

### Delivered package commits

All packages used their `pkg/SET.n` branches and merged only after their check/clippy/test gates.
The implementation commits (chronological within each row) are:

| Package | Commits | Scope |
| --- | --- | --- |
| Design | `32f6a4b`, `814e7d9` | Brief decisions and KDE comparison |
| SET.1 | `0f2bbc1`, `2bf6e35` | Shell/schema and safe file editing/reconciliation |
| SET.2 | `6ac6f68`, `8c537af` | Linear-light brightness and hardware helper |
| SET.3 | `1972b3a`, `0a79521` | Layout geometry and interactive canvas |
| SET.4 | `233d6b5`, `dee5588`, `d42d3d0` | Server preview lease, prepared saves, monitor controls |
| SET.5 | `243b4a0`, `fb4d558`, `eed69b4`, `9ed604f` | Capture/release binds, origins and protocol fixtures |
| SET.6 | `4ede63e` | Unified shortcuts and typed action forms |
| SET.7 | `724ba10` | Typed pages, appearance, portal, import/export |
| SET.8 | `f58261d` | Ordered effect rules and match testing |
| SET.9 | `c7d9073` | Delivery, polish, GUI/CLI scenarios and startup benchmark; accompanying documentation commit completes the package |

### Final acceptance, 2026-10-01

- `cargo check --workspace --all-targets`: passed.
- `cargo clippy --workspace --all-targets -- -D warnings`: passed, zero warnings.
- `RUST_TEST_THREADS=4 settings/run-isolated.py cargo test --workspace`: passed, process exit 0.
  The compositor ran 2,065 tests with 36 intentionally ignored; opt-in e2e scenarios were then
  run separately. The settings binary's 40 tests passed, along with the library/file/model/
  geometry/hardware/schema tests. Delivery fixtures verify the new binaries, desktop entry and
  icon under a temporary staging directory and remove them again; no system installation occurred.
- Explicit real CLI: 840 Model-generated files across 274 fields accepted, including resets,
  choices and numeric boundaries. Drift tests and action-form parser checks passed.
- `settings.rs`: all eight real headless compositor scenarios passed under Vulkan/sync validation.
  `settings_gui.rs`: the real application save/live readback, Super+L capture/conflict replacement,
  Preview/Keep and Esc/Revert scenario passed under the same validation. Screenshots were refreshed.
- `skarn --test-renderer`: 329 checks passed, zero failures, with Khronos validation and sync
  validation enabled; no VUID errors or synchronization hazards.
- Five-run fractional-scale startup benchmark passed; values are recorded above. Desktop entry
  validation and interrupted-runner cleanup checks passed. All test processes and private
  directories were removed. The user's running compositor/configuration was not accessed.

The first workspace attempt was interrupted during compilation. Two later attempts completed all
2,065 root tests but then reported SIGSEGV at process shutdown. This was **not counted as a pass**.
The same binary subsequently exited normally in a direct run, under GDB directly and through Cargo,
and in the final normal full-workspace run. No cause was established and no speculative compositor
change was made. Preserve this as a test-infrastructure follow-up if it recurs; successful assertion
counts alone must never mask a nonzero process exit. Logs for the gate, investigation, generated-file
matrix, benchmark and validated scenarios are in the dedicated settings build lane as `SET.9-*.log`.

Physical acceptance remains the explicit follow-up in `docs/SETTINGS-TTY-CHECKLIST.md`: real DRM
modesets/rollback, HDR/VRR, hotplug, physical keyboards, DDC/CI and laptop backlights, plus portal and
installed-theme integration. The application and its automated acceptance are complete; those
checks require an authorised disposable hardware session.
