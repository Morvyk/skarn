# skarn-e2e: the headless end-to-end suite

Each test starts the real `skarn --headless` as a separate process, in private directories with a
private D-Bus, drives it the way a user would (keys, the pointer and readbacks of the screen
through the test control socket; requests and events through the IPC), runs real clients on it
(test clients of this crate, `wayland-info`, `wl-copy`, Xwayland, the Quickshell port) and checks
what they and the screen show. It proves what crosses processes, which unit tests and the
in-process protocol harnesses cannot. What needs KMS, the real monitor or real devices is the
user's, in [docs/S1-TTY-CHECKLIST.md](../docs/S1-TTY-CHECKLIST.md).

The design is `docs/design/shell/04-quickshell-port-and-testing.md` §4.5–4.7, with the contract's
amendments A25, A30 and A32 (`docs/design/shell/00-contract.md`).

## Running it

```sh
make e2e                                  # build, export the port, run every scenario
SKARN_E2E_VALIDATION=1 make e2e           # the same under the Vulkan validation layer (S1's exit criterion)
make e2e E2E_ARGS=hl5                     # only the scenarios whose names contain "hl5"
make e2e E2E_ARGS=--nocapture             # show what the scenarios print (skips included)
```

`make e2e` does three things:

1. builds `skarn` and `xdg-desktop-portal-skarn` (a debug build, in the target directory the
   tests run from, `$CARGO_TARGET_DIR` or `target/`);
2. exports the Quickshell port as committed: `git archive` of the branch `main` of
   `~/.config/quickshell/skarn` into `<target dir>/e2e-qs`, replaced on every run. The live
   directory the user's session runs is never tested (contract A30);
3. runs `SKARN_E2E=1 SKARN_E2E_QS_CONFIG=<target dir>/e2e-qs cargo test -p skarn-e2e --
   --test-threads=4`.

Its variables:

| Variable | Default | Meaning |
|----------|---------|---------|
| `QS_PORT` | `~/.config/quickshell/skarn` | the port's git repository |
| `QS_BRANCH` | `main` | the branch (or any commit) exported from it |
| `SKARN_E2E_QS_CONFIG` | unset | when set (in the environment or on the command line), that directory is tested as it is and nothing is exported: a port package's worktree, a fixture |
| `E2E_THREADS` | `4` | tests run in parallel, each with its own Skarn |
| `E2E_ARGS` | empty | passed to the test binaries after `--`: a name filter, `--nocapture`, `--exact` |
| `CARGO_TARGET_DIR`, `CARGO` | `target`, `cargo` | as for cargo |

A port package testing its own branch runs
`SKARN_E2E_QS_CONFIG=/mnt/HDD/Projects/Skarn/target/lanes/<lane>/port make e2e`.

Without make, build first and open the gate yourself; one file of scenarios at a time goes this
way:

```sh
cargo build -p skarn -p xdg-desktop-portal-skarn
SKARN_E2E=1 cargo test -p skarn-e2e --test headless -- --test-threads=4
```

The port's scenarios then copy `~/.config/quickshell/skarn` as it is, uncommitted changes
included; point `SKARN_E2E_QS_CONFIG` at an export or a worktree (an absolute path: the tests run
from `e2e/`) to test something else.

**The gate (contract A32).** Every scenario begins with `gate()?`, which returns at once, passing,
unless `SKARN_E2E=1`. So `cargo test --workspace` compiles the harness and runs its unit tests but
never starts a session, and only `make e2e` (or the variable) runs the suite.

**The stale-binary guard (04 TD15).** Before a session starts, the harness refuses a `skarn` older
than the newest file under `src/`, `protocols/`, `ipc/src/`, `shaders/` or `build.rs` (the portal
likewise against `portal/src/`, `protocols/` and `file-chooser/src/`) with "build it first":
`make e2e` builds before it tests, so this only fires when a source changes during the run.

### What the machine needs

A DRM render node (`/dev/dri/renderD*`, readable without a seat) and `dbus-daemon`. Scenarios that
need more say so: the port's need `qs`, X11 ones `Xwayland`, others `wayland-info`, `wl-copy`,
`wl-paste`, `cliphist`, `wl-clip-persist`, `notify-send`, `tesseract`, `kitty`, `bwrap`,
`qmllint`. `grim`, `slurp`, `wtype`, `playerctl` and `lswt` are not installed here; the in-tree
probes stand in for what the tests need of them.

## Environment variables of the harness

| Variable | Meaning |
|----------|---------|
| `SKARN_E2E` | `1` opens the gate; anything else skips every scenario |
| `SKARN_E2E_SKARN`, `SKARN_E2E_PORTAL` | the binaries to test, instead of the ones next to the test executable |
| `SKARN_E2E_QS_CONFIG` | the Quickshell config to copy into sessions (default `~/.config/quickshell/skarn`; `make e2e` sets it) |
| `SKARN_E2E_RENDER_NODE` | the render node Skarn uses (`--render-node`) |
| `SKARN_E2E_STRICT` | `1` turns every skip into a failure |
| `SKARN_E2E_KEEP` | `1` keeps every session's directory, not only failed ones |
| `SKARN_E2E_QT_SOFTWARE` | `1` runs `qs` with Qt's software renderer |
| `SKARN_E2E_VALIDATION` | `1` runs Skarn under `VK_LAYER_KHRONOS_validation` with synchronisation validation; a session fails when Skarn does not enable the layer, and on any `VUID-` or hazard line in its log |
| `SKARN_E2E_VALIDATION_LIB`, `VK_ADD_LAYER_PATH` | where the validation layer's library and manifest are (default: the copy under `/mnt/HDD/Projects/Bounce/.cache/validation`) |

## Isolation

Nothing a session starts can reach the session the tests run from (04 TD9):

* every process gets a cleared environment: only locale, `USER`, `LOGNAME`, `PATH`, the XDG
  system directories and the Vulkan and EGL driver lists come from the harness's own;
* `HOME`, `XDG_RUNTIME_DIR` (0700), `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`,
  `XDG_DATA_HOME` and the pictures directory are private, under `$TMPDIR` (or `/tmp` when that
  path is too long for the sockets below it);
* the session bus is a private `dbus-daemon` without service directories, and the system bus
  address leads nowhere, so polkit, UPower and logind are unreachable;
* `DISPLAY`, `WAYLAND_DISPLAY`, `WAYLAND_SOCKET`, the other compositors' sockets, PipeWire and
  Pulse addresses, activation tokens and `XDG_SESSION_ID` are never passed on (HL-8 checks it);
* the Skarn config the harness writes has `export_environment = false`, so Skarn touches neither
  the systemd user environment nor the user's bus, and `portal = false` and `xwayland = false`
  unless a test asks for them;
* the port is copied into the session, with its `pam/password.conf` replaced by one that accepts
  only `skarn-e2e` (`quickshell::TEST_PASSWORD`), so the user's password is never asked for;
* `qs` runs offline, with the port's test seams (`quickshell::seams`): `QS_SKARN_OFFLINE=1` (no
  lookup of the weather's place, no exchange-rate download), the forecast from
  `fixtures/open-meteo.json`, a fixed GPU line instead of `nvidia-smi`, the wallpaper picker on
  `pictures/wallpapers` of the session, and web searches and the power menu's verbs written to
  files of the session instead of being carried out (a scenario in `port.rs` checks them);
* when a session ends, Skarn gets SIGTERM, then SIGKILL after 3 s, and every process it started is
  killed.

## Panel sessions (S2)

`panel.rs` runs the native panel (`docs/design/panel/04-testing-config-delivery.md` §2, the
contract's A13 and A14). `SessionBuilder::panel()` turns `[general] panel = true` on and gives the
session everything the panel needs, all private: a second `dbus-daemon` as the **system bus** with
a fake `logind` and `PolicyKit1`, a fake polkit agent-helper socket, `TZ=UTC` and `LC_ALL=C.UTF-8`,
the helpers' test seams, a `pam_exec` lock stack that accepts only `skarn-e2e`, a wallpaper folder
and desktop entries of the session, and a fake `xdg-open` that logs what it was asked to open.
`start` returns when both helpers run; `without_helper_wait()` skips that wait for the scenarios
in which one never does.

* **The seams.** The panel helper reads `SKARN_PANEL_OFFLINE`, `SKARN_PANEL_WEATHER_URL` (a
  `file://` fixture, `fixtures/open-meteo.json`), `SKARN_PANEL_GPU_STATS` and `SKARN_PANEL_PROC`,
  which only replace data sources. `SKARN_PANEL_HELPER` and `SKARN_AUTH_HELPER` name the helper
  binaries; `skarn_env(name, value)` overrides them (PN-34 points the first at a script that exits
  2, PN-34b at one that fails). `skarn-auth`'s seams exist only when it is built with
  `--features test-seams`, which `make e2e-build` does and an install never does: run
  `cargo build -p skarn-auth --features test-seams` (as `make e2e-build` does) before the panel
  scenarios, since a plain `cargo test -p skarn-auth` rebuilds it without them.
* **The fakes.** `SessionBuilder::pipewire()` runs a private PipeWire daemon (two null sinks, a
  virtual source) and skips without `pipewire`; `bus_service(name, exec)` puts an activatable
  service file in the session bus's directory (PN-39's canary); the notification and tray fakes
  (`skarn_testkit::NotifyClient`, `FakeSniItem`) are clients of the session bus.
* **Reading the panel.** `s.panel_layout(output)` (the bar, every anchor with its key, rect, label
  and state, popups, toasts, the lock) and `s.panel_stats()` (frames, timer wake-ups, damage, the
  link's packets, both helpers' state and pids) are the test socket's `panel-layout` and
  `panel-stats`. `s.anchor(output, key)` waits for one, `s.click_anchor` clicks its centre, and
  `s.set_wall_clock(..)` sets and freezes the panel's clock so that no scenario depends on the time
  of day. Anchors are how a scenario finds anything: never a fixed position.
* **What counts as a packet.** The helper's every batch is two packets on the link (its `Upsert`s
  and a `Done`), so a stats sample at 1 Hz is two packets a second (PN-46).
* **Needs.** PipeWire scenarios need the `pipewire` binary (the daemon runs without a session
  manager); lock scenarios need `pam_exec.so`; each skips with `SKIP: <tool>` and passes,
  and `SKARN_E2E_STRICT=1` fails it instead. Scenarios of the port's coexistence (PN-38…PN-42) need
  `qs`.
* **The preview.** `--ui-preview <dir>` draws the panel's scenes from the fixture model and checks
  them against `tests/golden/panel/`. It skips a golden whose machine (GPU, driver) differs from
  the blessed one unless `SKARN_PREVIEW_STRICT=1`, which turns that skip into a failure; the
  damage and model checks decide either way.
* **Tests never touch the user's session.** The helpers' environment has no `WAYLAND_DISPLAY`,
  `DISPLAY` or `SKARN_SOCKET` (PN-55), and their bus is the private one (PN-50).

Run them with `SKARN_E2E=1 cargo test -p skarn-e2e --test panel` after `make e2e-build`, also with
`SKARN_E2E_VALIDATION=1`.

## Damage scenarios (DMG.1)

`damage.rs` measures what Skarn draws and wakes for, on the real Vulkan renderer of the headless backend
at the user's 3840x2160 and scale 1.5 (`damage-stats`, `docs/ARCHITECTURE.md`, "Damage and frame
accounting"): `dmg1` an idle session, `dmg2` the pointer, `dmg3` a client's small change (SDR and HDR),
`dmg4` a window drag, `dmg5` a fullscreen window, `dmg6` the pointer along the bar, `dmg7` popups and toasts,
`dmg8` a tooltip and titlebar hover with windows behind, `dmg9` focus between windows apart. The
`matrix_*` scenarios print the whole table and `diag_*` what an idle session wakes for and what the control
centre logs (both only with `DMG_MATRIX=1`, `E2E_ARGS="matrix --nocapture"`). `DMG_NO_PAD=1` runs any of them with
`SKARN_DISABLE_PADDING=1`, to see what the element list's padding saves. The headless backend has no planes:
the pointer is the software cursor, so what a real KMS device does with the cursor plane is read from the
`skarn::damage` log instead.

## Skips and failures

A scenario that needs a tool this machine lacks prints `SKIP: <tool> not installed` and passes;
with `SKARN_E2E_STRICT=1` it fails instead. A scenario that needs the IPC's event stream skips with
`SKIP: ipc` on a Skarn without one. Closed-gate skips print `gated: SKARN_E2E=1 runs it`. Run with
`E2E_ARGS=--nocapture` to see them.

When a test fails, its session's directory is kept and its path printed
(`skarn-e2e: the session's directory is kept: …`). It holds `logs/` (Skarn's log at
`RUST_LOG=skarn=debug`, `qs.log`, one log per client), `readbacks/` (every PNG the test read back),
`config/skarn/config.toml` (the config the session ran with) and `pictures/stills/`.

## Writing a test

Scenarios live in `e2e/tests/<area>.rs`, one file per area, each appended to by the packages that
own its scenarios (the file's module docs name them): `headless.rs` (HL), `ipc.rs` (IPC),
`workspaces.rs` (WS), `protocols.rs` (PR), `screenshot.rs` (SH), `port.rs` (QS), `portal.rs` (PO),
`panel.rs` (PN) and `kit.rs` (K).
The catalogue with every scenario's assertions is 04 §4.7.

```rust
use skarn_e2e::*;

scenario! {
    /// HL-2: a solid shm client reads back bit-exact.
    fn a_window_shows_its_colour() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;          // HEADLESS-1, 3840x2160 at scale 1.5
        let _red = s.solid_window("red", [255, 0, 0]);
        let window = s.wait_window(|w| w.app_id == "red");
        s.park_pointer();
        s.wait_idle();
        let (x, y) = (window.geometry.x + 10, window.geometry.y + 10);
        let image = s.readback("HEADLESS-1", Some(LogicalRect::new(x, y, 20, 20)));
        assert!(image.all_near(Rgb(255, 0, 0), 1), "{}", image.describe());
        Ok(())
    }
}
```

* **Use `scenario!`**, not `#[test] fn … -> Result<(), Skip>`: a test returning `Err` fails, so a
  skip would fail. The macro turns `Err(Skip)` into a pass and keeps `?` for skips.
* **Begin with `gate()?`.** `SessionBuilder::start` checks the gate too, but a scenario that does
  anything before its session must not do it with the gate closed.
* **One Skarn per test.** `SessionBuilder` sets it up: `.output(name, w, h, hz)` and
  `.hdr_output(…)` add outputs, `.scale(output, s)` changes one, `.config(toml)` merges a snippet
  into the generated config, `.bind(chord, action)` adds a bind (a snippet never brings its own
  `[binds]`), `.xwayland()`, `.portal()`, `.quickshell()` (the port under test) or
  `.quickshell_config(dir)` (a fixture), `.quickshell_env(name, value)` (for `qs`, over the test
  seams).
* **Wait on state, never on sleeps**: IPC events (`s.ipc().wait_for`, `wait_event` after a
  `mark()`), `s.wait_window`, `s.ipc().wait_for_layer`, `s.qs_state()`, `s.wait_idle()`, a client's
  `wait_json`; `wait_until` for what can only be polled. `PATIENCE` (10 s) is the timeout.
* **Input goes through the test socket** (`s.ctl()`: `tap("Super+Q")`, `chord`, `type_text`,
  `pointer_move`, `click`, `pointer_button`, `axis`): it is physical input to Skarn. The IPC's
  `key` and `type` are synthetic and are gated differently (contract A8, A9).
* **Pixels**: `s.readback(output, rect)` is what the output shows (the pointer and overlays
  included), `s.still(output)` a native screenshot through a generated bind. Probe away from
  text, icons and the pointer (`s.park_pointer()` moves it to (0, 0)); give tolerances (±1 for an
  opaque shm client, which passes through bit-exact; ±4 for 8-bit SDR after blending); never
  compare with golden images of Qt text.
* **Tools**: `tools::require_tool("wl-copy")?` before using one.
* **Clients**: `s.solid_window(app_id, rgb)` and `s.solid_window_with(…, &["--icon-colour",
  "00ff00"])` (`e2e-solid-window`), `s.spawn(&["e2e-x11-window", …])`, `e2e-pq-window` for PQ
  content, and `probes` for `e2e-probe` (ext-foreign-toplevel-list, wlr-foreign-toplevel,
  ext-workspace, session lock, idle, toplevel export, output capture). A binary of this crate is
  found by its name; each documents its options at the top of `src/bin/<name>.rs`.
* **The port**: `s.qs_call(target, function, args)` runs `qs -c skarn ipc call`, `s.qs_state()` is
  the port's `debug.state`, `quickshell::log_problems(&s.qs_log())` finds QML errors,
  `quickshell::bar_button(&s, output, "mixer")` is where a bar button is (never a fixed
  position: the bar lays its buttons out as their contents need). To run `qs` with other
  variables, `s.stop_qs()`, `s.set_qs_env(name, value)`, `s.start_qs()`: the seams stay.
* **Cleaning up is the harness's**: a `Client` is killed when dropped, and a session ends Skarn
  and everything Skarn started.

A new test client or probe is a `[[bin]]` of `e2e/Cargo.toml` in `src/bin/`. The crate is edition
2024; format a new file with `rustfmt --edition 2024 --config max_width=120 <file>`, never
`cargo fmt` over the tree.
