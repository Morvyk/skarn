# Brief: Skarn Settings — a GUI for everything about the compositor

This is a self-contained brief for an AI coding assistant (or a human) to design and build
`skarn-settings`, a graphical settings application for the Skarn compositor. Read all of it before
writing code. The repository is `/mnt/HDD/Projects/Skarn` (branch `main`, clean). The user is
`morvyk`; everything in "What the user asked for" is theirs, verbatim in intent.

---

## 1. What the user asked for

> A settings GUI that lets me change **everything** about the compositor.

Specific parts they want **polished**:

1. **Monitors.** An interface to **drag and drop monitors, with their names on them**, to arrange
   them however they like. **Below it, all the options for the selected monitor**: HDR, VRR,
   brightness, and the rest (mode and refresh rate, scale, rotation, enable/disable, SDR white
   level, and so on).
2. **Hotkeys, all in one place, easy to configure by clicking.** Click the button of a hotkey, press
   the keys you want, and that is the new hotkey. A **`+` button adds a new hotkey.**
3. **Same tooling as our file picker**: `skarn-file-chooser` (`file-chooser/`), which is built with
   **iced** (0.14, tiny-skia CPU renderer, Wayland) and a handful of small crates. Reuse its stack,
   its conventions, its theme handling and its testing approach. Do not introduce a second GUI
   toolkit.

"Everything about the compositor" means every table in `config.example.toml`: general, input,
outputs, binds, decorations, capture, workspaces, ipc, screenshot, switcher, idle, lock, panel (and
all `[panel.*]`), blur, and the window/layer/panel **effect rules** (`[[window_rule]]`,
`[[layer_rule]]`, `[[panel_rule]]`, `[panel.effects.*]`). Section 5 lists the pages.

---

## 2. What exists today (verify each fact; the code is the source of truth)

* **Skarn** is a KMS/DRM Wayland compositor in Rust (Smithay 0.7, custom Vulkan renderer). Read
  `README.md`, `docs/ARCHITECTURE.md`, `docs/HDR.md`, `docs/EFFECTS.md`, `docs/PANEL.md`,
  `docs/WORKSPACES.md`, `docs/IPC.md`, `docs/SWITCHER.md`, `docs/UI-KIT.md`.
* **The config** is TOML at `~/.config/skarn/config.toml` (a path that is the *user's*, see the hard
  rules in §8). Every table is `deny_unknown_fields`: a typo is an error with line and column and the
  old config stays in effect. It **hot-reloads on save** (inotify). `skarn --check-config [path]`
  validates a file and prints what it resolves to, with notes and warnings. The structs are in
  `src/config/mod.rs`, the lints in `src/config/lint.rs`, effects in `src/effects/config.rs`, the
  panel's in `src/panel/config.rs`. `config.example.toml` documents every key and has unit tests
  that pin it to the code.
* **The IPC** is a JSON-Lines Unix socket (`$SKARN_SOCKET`; `docs/IPC.md`), with a Rust client crate
  in `ipc/`. Relevant: the `outputs` / `output` queries (an `Output` has `name`, `make`, `model`,
  `physical_size_mm`, `logical` rect, `scale`, `transform`, `mode`, **`modes`** (every mode the
  monitor offers), `vrr {supported, mode, active}`, `hdr {capable, mode, active, sdr_white,
  sdr_transfer}`, `power`, `overridden`), the **`configure-output`** action (a runtime override
  over `[outputs]`: mode, scale, transform, position, enabled, vrr, hdr, sdr_white, `reset`; "the
  next successful reload clears every override"), the `binds` query (a `Bind` has `chord`,
  `action`, `source`: config / client / portal), the full **action catalogue** (the actions a bind
  can run: `docs/IPC.md` "The catalogue"; **one syntax for bindings, the IPC and `skarn msg`**),
  `config` info (`path`, `ok`, `error`, `reloads`), and the event stream.
* **The file picker** (`file-chooser/`, design in `docs/design/portal/04-iced-file-chooser.md`) is
  the template. Its `Cargo.toml` shows the exact iced setup: `iced = { version = "0.14", default-features
  = false, features = ["tiny-skia", "wayland", "svg", "image-without-codecs", "advanced",
  "thread-pool", "crisp"] }` — **no wgpu, no x11** (it starts about five times faster and a settings
  window has no GPU workload). It reads Skarn's `[decorations]` to theme itself
  (`file-chooser/src/theme.rs`), looks icons up in the user's icon theme (`freedesktop-icons`),
  keeps remembered state with `flock` (`state_store.rs`), is tested with `iced_test`'s headless
  simulator on the same tiny-skia renderer, and has a startup benchmark
  (`file-chooser/bench-startup.sh`). Mirror its layering (a serde-only library target plus an
  `ui`-feature binary; `model/` and `view/` split), its logging (`SKARN_..._LOG` env, stderr), and its
  exit-code discipline where it applies.
* **The panel** (`src/panel/`) is Skarn's own native bar and widgets, drawn by Skarn itself; it is
  not iced. The settings app is a **separate normal Wayland client** (a regular toplevel window), like
  the file chooser's dialog is, but launched by the user (panel launcher entry, a `.desktop` file, an
  optional bind, `skarn-settings` on the command line), not by the portal.
* **Dependencies rule:** every dependency is added with `default-features = false` plus the explicit
  features needed. The workspace `Cargo.lock` already contains `toml_edit` (transitively): use it
  (again with `default-features = false`) for comment-preserving edits.

---

## 3. Architecture requirements

1. **New crate `settings/`** → package `skarn-settings`, binary `skarn-settings`, workspace member,
   same two-target layout as `file-chooser/` (a library with the schema, model and file-editing logic
   on serde/toml_edit alone; the iced UI behind a default `ui` feature). Install rules in the
   `Makefile` (binary next to the other helpers, a `skarn-settings.desktop` in
   `data/`, an icon) exactly as the file chooser's are.
2. **The config file is the source of truth.** The GUI reads the file, shows its values (or the
   defaults where a key is absent), and on "Apply"/auto-save writes **only the keys the user changed**
   with `toml_edit`, preserving every comment, blank line, ordering and unrelated key the user wrote by
   hand. Never rewrite the whole file from a struct. Rules:
   * Write atomically (temp file in the same directory, fsync, rename) and keep **one** backup
     (`config.toml.bak`) per session of the first write.
   * **Validate before replacing**: run `skarn --check-config <temp file>` (the compositor's own
     parser is the validator; do not re-implement its rules) and refuse to write when it errors,
     showing the message with line/column mapped back to a field. Show its notes and warnings
     (for example "a `[binds]` entry replaces the panel's default") in the UI.
   * Detect external edits (inotify, or compare mtime+hash before writing): if the file changed under
     the app, reload and show a non-blocking notice; never clobber the user's concurrent edit.
   * A key the user sets back to the default is **removed** from the file (not written as a literal),
     with a "reset" affordance on every field.
   * Unknown/unsupported content in the file is preserved and surfaced in an "Advanced → raw TOML"
     view (read-only is acceptable; an editor is a bonus).
3. **No schema drift.** Build the GUI from a **single field table** (key path, type, range, default,
   label, help text, page) that is checked against `config.example.toml` and the config structs by a
   unit test, in the style of the existing key-list tests: adding a config key to Skarn without a GUI
   entry (or an explicit "not exposed" marker with a reason) must fail a test. Ranges and enums come
   from the code's validation (for example `blur size 1..128`, `passes 1..6`), not guessed.
4. **Live feedback.** Show the real compositor state through the IPC where it exists (connected
   outputs, their modes, whether HDR/VRR are active, the effective binds), and apply changes by
   saving the file (hot reload). Anything risky is applied through `configure-output` first as a
   **test with a "keep these settings? reverting in 15 s" confirmation** (see §4.1), and only
   written to the file when confirmed.
5. **Works without a running compositor** (against a config file only, for example when run from a
   TTY editor session or in tests): IPC-dependent widgets degrade to "not connected" and the pages
   still edit the file.
6. **Theme and look.** Follow `[decorations]` (fonts, colours, icon theme) like the file chooser, with
   a sensible built-in fallback; a sidebar of pages, a search box that finds any setting by label or
   key, consistent spacing, keyboard navigation (Tab order, Ctrl+F, Esc), HiDPI/fractional scale
   (the user's main monitor is 3840×2160 at scale 1.5), HDR-safe colours (it can run on an HDR
   output; SDR content is shown at the user's SDR white).
7. **Startup and footprint:** first frame fast (use the file chooser's startup trace/bench idea);
   no polling loops: IPC events and inotify only; an idle window costs nothing.

---

## 4. The two polished pages

### 4.1 Monitors

**Layout:** a page with the **arrangement canvas on top** and the **options of the selected monitor
below it** (a scrollable form; tabs or sections: Display, Colour, Advanced).

**The canvas** (an iced `canvas` widget on tiny-skia; enable the needed `canvas` feature; write the
interaction by hand):
* Draws every output the compositor knows (IPC `outputs`) and every output **mentioned in the config
  but not connected** (dimmed, "disconnected"), as rectangles in **logical coordinates** at a
  uniform zoom, each showing its **name** (`DP-1`), the make/model, the resolution @ refresh and the
  scale; a rotated/flipped output is drawn rotated (a transform swaps width and height); a disabled
  output is hatched.
* **Drag and drop** to position: smooth, with a ghost, **snapping** to the other monitors' edges and
  to aligned corners/centres with visible guide lines, **no overlap and no gap** allowed (a drop
  that would overlap is nudged to the nearest valid snap; a gap is closed to the nearest edge; Skarn
  needs a connected layout), integer logical coordinates (positions are logical `[x, y]`). Arrow keys
  nudge the selected monitor (Shift = larger step). Zoom/fit-to-view (scroll wheel, a Fit button),
  pan.
* Clicking a monitor selects it (the options below follow); an **Identify** button briefly shows each
  monitor's name large on that monitor (design this: either a short-lived overlay surface the app
  creates on each output via layer-shell / an existing Skarn facility, or a small compositor
  addition; propose the least invasive one in your design note).
* Shows the **focused** output and which one holds the pointer.
* Re-flows live when monitors are hotplugged (IPC events).

**Per-monitor options below** (everything `OutputConfig` in `src/config/mod.rs` supports, plus what
the IPC reports):
* Enabled (the last lit monitor cannot be disabled: explain why when blocked).
* **Mode**: a resolution dropdown from the monitor's real `modes` and a refresh-rate dropdown for it,
  with "max" and "preferred" entries.
* **Scale**: presets (100 %, 125 %, 150 %, 175 %, 200 %…) and a free fractional field, with the
  resulting logical size shown; warn when the logical size is not an integer for the chosen scale.
* **Rotation / flip** (`transform`).
* **HDR**: off / on / auto, with the panel-reported `capable`; when on: **SDR white level**
  (cd/m², slider + number), **SDR transfer** (gamma 2.2 / sRGB), auto-HDR timeout, the optional
  max/min luminance and max-FALL overrides (collapsed under "Advanced HDR", with the display's EDID
  values shown as the placeholder). Explain each in one sentence (`docs/HDR.md`).
* **VRR**: off / on / auto (auto = while a window is fullscreen), shown disabled with the reason when
  the monitor is not VRR-capable.
* **Brightness**: see §6 — **the compositor has no brightness option today**; the user wants one, so
  this task includes adding it properly.
* Position (x, y) numeric fields that mirror the canvas.
* A "defaults for all monitors" section that edits `[outputs."*"]`, and per-connector tables
  `[outputs."DP-1"]` that override it; make it visible which values are inherited.
* **Apply flow:** changing mode, scale, transform, HDR or enabled state first applies through the
  IPC `configure-output` override and shows a **confirmation bar with a 15 s countdown ("Keep
  these settings?" / "Revert")**; if the user does not confirm (or the window loses the compositor,
  or the monitor goes black and nobody can click), it reverts automatically with `reset`. Only on
  "Keep" is the file written. Position changes from the canvas can apply immediately without the
  countdown. The compositor rejects bad values with `invalid-params`: show that message.

### 4.2 Hotkeys

One page for **every** hotkey: `[binds]`, the panel's default binds (`Super+Space`, `Super+C`,
`Super+L`, `Super+W`, media keys), the switcher chords (`Alt+Tab`, …), and the read-only listing of
runtime/client binds and portal global shortcuts (with their owner), each row tagged with its
**source** (default / yours / application).

* A row: a **description** (generated from the action, editable), a **chord button**, an **action**,
  flags, and a trash button. Default binds you can override show an "override" state and a "restore
  default" button.
* **Click the chord button → "Press the keys…"**: the next chord pressed becomes the bind, displayed
  live as the user holds modifiers (`Super + Shift + …`); Esc cancels, Backspace/Delete clears, and
  mouse chords (`Super+MouseLeft`) and media/`XF86…` keys work. This must work for chords the
  compositor itself would normally **intercept** (Super+anything, Alt+Tab, XF86 keys): a normal
  client never sees them. Design the capture so it is robust, and prefer a small, tested **compositor
  addition** — an IPC method such as `capture-chord` (class `binds`): while pending, Skarn reports
  the next chord (modifiers + key or button, in canonical spelling) to that connection and suppresses
  it, with a timeout, like Skarn's own modal dialogs (`src/ui/`, `docs/UI-KIT.md`). If you prefer
  the Wayland keyboard-shortcuts-inhibit protocol instead (Skarn implements it in
  `src/shortcuts_inhibit/`), justify it in the design note; note winit/iced do not expose it, so it
  would need a small direct `wayland-client` binding.
* **Conflict detection** while capturing and when saving: the same chord already bound (config,
  panel default, switcher, runtime bind, portal shortcut), with a clear message and the choice to
  replace or cancel. Surface the compositor's own `--check-config` notes ("replaces the panel's
  default").
* **The `+` button** adds a new row at the top in an editing state: capture a chord, pick an action,
  fill its arguments, save.
* **Action editor:** a searchable picker over the action catalogue (`docs/IPC.md`: `spawn`,
  `close-window`, `toggle-fullscreen`, `workspace`, `volume`, `media`, `screenshot`, `lock`,
  `switch-window`, `panel-toggle`, … — **generate the list and the argument forms from one table that
  a test checks against the catalogue**), with typed argument fields (a command line for `spawn`
  with a "browse for program" using the app list; enums as dropdowns; numbers with ranges), flags
  (`repeat`, `when-locked`, release/press) and a preview of the exact TOML that will be written.
* Undo/redo within the page, and filter/search by chord, action or description.
* Writes under `[binds]` in the config's own spelling (`"Super+Shift+E" = "exit"`,
  `"Super+Return" = { spawn = "kitty" }`), with comments preserved.

---

## 5. All the other pages (everything about the compositor)

Each page is generated from the field table (§3.3), with real widgets per type (toggle, slider with a
number box, dropdown, colour picker with hex entry, font picker, list editor, path field with a
**Browse** button that opens the portal file chooser if available), a "reset to default" per field,
inline help text, validation errors from the compositor's parser, and a "what this affects" note
where a setting needs a restart (the config docs say which). At minimum:

1. **General:** key repeat, XWayland, portal, `export_environment`, `startup` commands (a list
   editor), `env` variables (a key/value table editor), cursor theme and size (a cursor theme
   picker from the installed themes), panel on/off.
2. **Input:** pointer acceleration, `focus_follows_mouse`, virtual devices, shortcuts inhibit; a
   keyboard layout section if the config exposes one.
3. **Monitors** (4.1) and **Hotkeys** (4.2).
4. **Appearance / decorations:** titlebar height, border, corner radius, resize handle, fonts, icon
   theme, **all colours** with a live **preview** of a window frame (draw it with the same maths
   `src/decor/` uses or a faithful mock), light/dark presets.
5. **Effects:** the global `[blur]` look (size, passes, noise, brightness, contrast, vibrancy, xray,
   client requests) with a live sample; and **rule editors** for `[[window_rule]]`, `[[layer_rule]]`,
   `[[panel_rule]]` and `[panel.effects.*]`: an ordered list (file order matters: later wins) with
   add/remove/reorder, match fields (app_id, title, program, …, with pattern syntax help from
   `docs/EFFECTS.md`) and effect fields (opacity, blur, blur size/passes, radius, …), a pattern tester
   that lists which currently open windows/layers match (IPC `windows`, `layers`), and per-panel-kind
   tables.
6. **Workspaces, Switcher (Alt+Tab), Idle & lock** (idle timeouts, lock colour, PAM service/config dir
   with the "missing service file" diagnosis that `--check-config` gives), **Capture & screenshots**
   (clients allowed, indicator, screenshot path with strftime preview), **IPC & security** (allowed
   classes), **Panel** (every `[panel.*]` table: position, height, font, clock format with a live
   preview, weather place/coordinates with a **place search** — the panel helper already geocodes
   with Open-Meteo, reuse that service's request shape, not a new provider —, launcher, notifications,
   clipboard, wallpaper, mixer, tray, system monitor, panel colours).
7. **Advanced:** raw TOML view, the effective config (`--check-config` output), a link to open the
   file in `$EDITOR`/`xdg-open`, import/export of the config, and "reset everything" behind a
   confirmation.

---

## 6. Compositor-side additions this needs (separate packages, with tests)

Do these as their own reviewed commits with unit tests, config docs (`config.example.toml`,
`docs/`), `--check-config` output, and, where it crosses a process boundary, an e2e scenario in
`e2e/tests/` (see `e2e/README.md`):

1. **Per-monitor `brightness`** (does not exist today). Add `brightness` to `OutputConfig` (a
   multiplier 0.05 … 1.0, default 1.0, `[outputs."DP-1"] brightness = 0.8`), applied by the renderer in
   the final composition pass, in **linear light**, for SDR and HDR outputs alike (in HDR it scales
   luminance, preserving the SDR-white relationship), without breaking direct scanout rules
   (`docs/HDR.md`: a non-1.0 brightness makes an output composite instead of scanning out; say so in
   the docs), exposed in the IPC `Output` object and `configure-output`, and hot-reloaded. Investigate
   and report in the design note whether a **hardware** path is also wanted: DDC/CI on external
   monitors (`/dev/i2c-*`, the `ddcutil` ecosystem) and `/sys/class/backlight` for laptop panels —
   if so as a clearly separate "Hardware brightness" control that talks to a small helper, never
   from the compositor's main thread; propose, justify, and ask the user before building it. The
   software brightness is mandatory; hardware is optional.
2. **`capture-chord`** IPC method (§4.2), or the shortcuts-inhibit alternative with the justification.
3. **Identify monitors** (§4.1) if it needs a compositor facility.
4. A way to read **the effective bind list including defaults** and each bind's origin if the existing
   `binds` query does not already give it (check `docs/IPC.md` "Bind"; extend minimally).
5. Anything else the schema test (§3.3) shows is not reachable.

---

## 7. Process

1. **Design first.** Write `docs/design/settings/01-design.md`: the field-table schema and where it
   lives, the file-editing algorithm, the page list, the monitor-canvas interaction model (hit-testing,
   snapping, coordinate maths), the chord-capture design, the IPC additions, the apply/revert state
   machine, the test plan, and the packages below. Record decisions and any deviation from this brief
   in a log at the end of the file. Ask the user (through the human in the loop) before building
   anything in §6 that you are unsure about, especially hardware brightness.
2. **Packages** (each on its own branch `pkg/SET.n`, merged only after `cargo check --workspace
   --all-targets`, clippy at 0 warnings and its tests pass): (SET.1) crate skeleton, theme, shell,
   field table + drift test, config read/edit/validate/atomic-write engine with heavy tests
   (comment preservation, reset-to-default removes keys, external-edit detection, validation
   rejection); (SET.2) brightness in the compositor; (SET.3) monitor canvas and its pure geometry
   (snapping, overlap/gap resolution, rotation, zoom) with property-style tests; (SET.4) monitor
   options, IPC integration, the apply/revert flow; (SET.5) `capture-chord` in the compositor;
   (SET.6) hotkeys page; (SET.7) the remaining pages from the field table; (SET.8) effects rule
   editors; (SET.9) polish, docs, desktop entry, manual checklist (`docs/SETTINGS-TTY-CHECKLIST.md`),
   e2e scenarios, startup benchmark.
3. **Tests that must exist:** pure-logic unit tests for everything with geometry or file editing;
   `iced_test` headless simulator tests per page (find widgets, type, click, drag on the canvas, press
   a chord via the capture path, assert the TOML that would be written); golden-image tests only if
   the file chooser's convention does (keep PNGs small); an e2e scenario that starts the real
   headless Skarn with private directories, runs `skarn-settings` against it (a Wayland client of
   that session), drives a change, and reads the config file and the IPC state back. A test that
   feeds `skarn --check-config` every file the GUI can produce for each field's extreme values.
4. **Docs:** `docs/SETTINGS.md` (user guide, with screenshots made headlessly), an `ARCHITECTURE.md`
   section, the field table is its own reference, `README.md` mention, `config.example.toml` for new
   keys, IPC docs for new methods.
5. Code style: write code that reads like the surrounding code (comment density, naming, idiom). The
   repository's code is heavily documented with module-level rationale; match that. Commit often with
   messages in the existing style (`git log` shows it), one idea per commit, and end every commit
   message with the attribution trailer your tooling prescribes.

---

## 8. Hard rules (the user's standing constraints; violating any is a failure)

* **Never start Skarn as a live session** and never connect to the user's displays (their
  `DISPLAY` / `WAYLAND_DISPLAY`). Tests and screenshots use `skarn --headless` as a private process
  with private `XDG_*` directories, a short private `XDG_RUNTIME_DIR` (Unix socket paths are limited
  to ~108 bytes), and a private D-Bus (`dbus-run-session`); `unset DISPLAY WAYLAND_DISPLAY
  SKARN_SOCKET` first. **Never run `skarn msg` or any IPC client without an explicit `SKARN_SOCKET`
  of your own private instance** — without it the client falls back to the user's live session.
* **Never touch** the user's session bus or system-bus services, systemd environment, PipeWire graph,
  `~/.config/skarn`, `~/.config/quickshell`, or `~/.local/share/xdg-desktop-portal`. Develop against
  copies and fixtures; the settings app's tests must run with a **temporary** config path (give the
  app a `--config <path>` option and honour `XDG_CONFIG_HOME` the way Skarn does (there is no `SKARN_CONFIG`);
  read how Skarn resolves its path in `src/config/`).
* No network requests from tests. (Weather place search is mocked with a fixture URL like the panel
  helper's `SKARN_PANEL_GEOCODE_URL`.)
* Never run anything that suspends, reboots, logs out or powers off. Never use real passwords.
  Never `sudo`/`make install`. Never `cargo fmt` the whole tree (format only files you touch with
  `rustfmt --edition 2021`, and check that the surrounding code is not formatted differently first).
* Do not touch `main` except through the merge gate; do not push anywhere.
* `make e2e` runs the whole end-to-end suite: only the lead runs it; run single scenarios with
  `SKARN_E2E=1 cargo test -p skarn-e2e --test <file> <name>` after `cargo build -p skarn
  -p skarn-e2e --bins` (if the harness refuses with "older than protocols/Cargo.toml", `touch -c` the
  debug binaries).
* Dependencies: `default-features = false` + explicit features, always. Prefer none new.
* Build lanes: `target` is a symlink to an SSD cache; use your own `CARGO_TARGET_DIR` lane under
  `/home/morvyk/.cache/skarn/target/lanes/<name>` (reflink-copy `lanes/main` first for a warm cache).
  `mold` is installed. For renderer-touching work (brightness) run the renderer self-test under the
  Vulkan validation layer: `VK_ADD_LAYER_PATH=/mnt/HDD/Projects/Bounce/.cache/validation/usr/share/vulkan/explicit_layer.d`,
  `LD_LIBRARY_PATH=/mnt/HDD/Projects/Bounce/.cache/validation/usr/lib`, `SKARN_VK_VALIDATION=1`,
  `VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true`, `VK_KHRONOS_VALIDATION_ENABLE_MESSAGE_LIMIT=false`
  with `skarn --test-renderer`; no validation hazards or VUIDs.
* Kill every process you start and delete every temp directory you create.

---

## 9. Definition of done

* `cargo test --workspace` passes, `cargo clippy --workspace --all-targets` has 0 warnings,
  `skarn --test-renderer` passes under validation, `--check-config` accepts every file the GUI
  writes, the field-table drift test passes, and the single e2e scenarios you wrote pass.
* Everything is committed; the working tree is clean; docs and the manual checklist are written.
* The monitors page and the hotkeys page behave as in §4 in the headless tests, including: a drag
  that snaps and never overlaps, a rotated monitor swapping its drawn size, a countdown that
  reverts, a chord captured for `Super+L`, a conflict reported, `+` adding a bind, a comment in the
  user's config surviving a round trip.
* A final report lists: commits, decisions where this brief left a choice, what could not be verified
  without a real display (real DRM modesets, real HDR/VRR, real hotplug, real keyboards), and
  follow-ups.

## 10. Questions to put to the user before building (do not guess)

1. Hardware brightness (DDC/CI, backlight) in addition to the software brightness: wanted now or
   later?
2. Should the settings window also be reachable from the panel (a gear in the control centre) and
   from a default bind?
3. Light/dark presets and whether to ship theme presets for `[decorations]`.
