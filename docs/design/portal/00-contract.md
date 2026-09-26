# 00 — Skarn portal: the authoritative contract

This is the one document every implementer follows. It reconciles the four subsystem designs:

| Doc | Subsystem | Referred to as |
|-----|-----------|----------------|
| `01-compositor-capture.md` | ext-foreign-toplevel-list, ext-image-capture-source, ext-image-copy-capture (+ cursor sessions), capture rendering, thumbnails, capture policy | **01** |
| `02-compositor-ui-and-private-protocol.md` | `skarn_portal_v1` (owner), client roles, portal supervisor, env export, widget kit, modal manager, picker, shortcuts grabs + dialog, xdg-foreign, dialog clients | **02** |
| `03-portal-daemon.md` | `xdg-desktop-portal-skarn`: zbus, media thread, capture client, PipeWire, ScreenCast v5 + restore data, GlobalShortcuts, FileChooser backend, packaging | **03** |
| `04-iced-file-chooser.md` | `skarn-file-chooser` (iced 0.14), JSON IPC, dialog parenting needs | **04** |

**Precedence.** Where this contract and a design doc disagree, this contract wins. Everything this
contract does not mention follows the design doc that owns the subsystem (01, 02, 03, 04 as above).
`file:line` references are to the Skarn tree at `e871593`. Section references like "02 §4.4" point
into the design docs.

## 0. Lead amendments (final — these override everything below)

Written after the user answered the open questions (2026-09-21). Where anything later in this contract, or in
01–04, disagrees with this section, this section wins.

**Location.** The design lives in the repository at `docs/design/portal/` (this file, 01–04, and `xml/`). Paths
under `scratchpad/design/…` in the text refer to a scratch area that no longer exists; the two verified XML files
are `xml/skarn-portal-v1.xml` (§3.2, SHA-256 `cf43ee6b…7f36`) and `xml/skarn-portal-v1-m63-draft.xml` (Appendix A,
SHA-256 `a0b302f4…e294`). Work happens on the git branch `portal`; every package is one or more commits there.

**User answers (§8):**

| Q | Answer | Consequence |
|---|--------|-------------|
| Q1 | Unsandboxed clients may capture directly. | `[capture] clients = "unsandboxed"` default stays (D4). |
| Q2 | "Remember this selection" starts **on**. | `REMEMBER_DEFAULT = true` (D27). |
| Q3 | Show the sharing indicator. | `[capture] indicator = true` default, M6.4 is required (D59). |
| Q4 | **Build Screenshot + PickColor.** | M6.3 is required, no longer optional (D58). See A1. |
| Q5 | (lead) Accept, keep `SKARN_PORTAL_NO_XDP_RESTART=1`. | D38 unchanged. |

**A1 — The screenshot interfaces are part of the protocol file from M1.1.** The final
`protocols/protocols/skarn-portal-v1.xml` created by M1.1 is the Appendix A file (`xml/skarn-portal-v1-m63-draft.xml`:
`skarn_screenshot_manager_v1` and `skarn_color_picker_v1`, both version 1) **plus A2 and A3 below**. Skarn only
*advertises* `skarn_screenshot_manager_v1` once M6.3 implements it; nothing else about Appendix A changes. M6.3 then
no longer edits the XML or `protocols/tests/roundtrip.rs`. The M1.1 acceptance "XML SHA-256 as §3.2" is replaced by:
the roundtrip test covers every interface of the file, including the screenshot global and A2.

**A2 — Toplevel size query (resolves the critic's window-size issue).** Add to `skarn_portal_manager_v1`
(version 1, appended after the existing requests/events so no existing opcode changes):
request `query_toplevel(string identifier)` and event `toplevel_info(string identifier, int width, int height)`,
sent once per query; `width`/`height` are the toplevel's current logical size (window geometry, no decorations),
`0 0` when no toplevel has that identifier. The portal uses it for a window stream's `size` property when a session
is restored without the picker (03 §7.5), instead of the buffer size in physical pixels. Skarn implements it in M2.2
(identifiers come from M1.7's toplevel list); the portal uses it in M3.10.

**A3 — `export_environment`: an empty value means "unset".** Documented in the XML description of the env batch.
The portal calls systemd `UnsetEnvironment` for such keys and passes `""` to `UpdateActivationEnvironment` (D-Bus
cannot unset). Skarn sends `DISPLAY=""` when XWayland is disabled or has failed for good. (M2.1 Skarn side, M2.5
portal side.)

**A4 — Runtime sessions file moves to M2.4.** The portal's runtime session record (03 / M6.5 "stale-session
reaping") is written from M2.4 on (Session objects) and reaped at startup, so a crashed portal's sessions are
`Closed` from M2 onward. M6.5 keeps PipeWire reconnect, graceful shutdown and `permissions list/revoke`.

**A5 — Bare Print, Pause and Scroll_Lock are safe triggers.** `Chord::is_safe` also accepts these keys without a
modifier (next to F1–F24 and `XF86*`): screenshot tools want bare Print, and none of them can leak typing.

**A6 — Strings are at most 4000 bytes, and a request must fit in one 4096-byte message.**
(Added 2026-09-23 after the M2 review.) wayland-backend buffers 4096 bytes per message and
disconnects a peer whose message does not fit, so `MAX_STRING` is 4000 in Skarn and the portal (not
4096 as the XML text in §3.2 once said), the portal measures each request's encoded size before
sending it, and a portal `parent_window` longer than 1024 bytes is dropped. Events Skarn sends are
bounded the same way (toplevel titles and app ids are clipped to 1024 bytes, exported variables to
4000).

*A7–A15 were added on 2026-09-25 by M6.7 (documentation) and record, as built, what the packages
since M6.1 changed against the text below and what their notes left for the lead. `docs/PORTAL.md`
describes the result for users.*

**A7 — D38 gains a third staleness criterion: routing files newer than the frontend.** (M6.routing.)
xdg-desktop-portal 1.22 started without the portal's routing files serves no public ScreenCast
interface at all (`screen-cast.c`, `init_screen_cast` returns when no backend is configured), not
version 0, so D38's version-0 criterion never sees it. The frontend (not xdg-desktop-portal-gtk)
is therefore also stale when a routing file it reads (the first `skarn.portal` on its search path,
every `skarn-portals.conf`) changed after it started: the file's **ctime** (package managers keep a
package's mtimes; the ctime is when the file was written here) is later than the process's start
in `/proc/<pid>/stat`, both on `CLOCK_BOOTTIME`, with one clock tick of slack. This replaces D38's
"Start time is not a criterion" and "restarted only on the environment criterion" for this one
case: the routing files change only when they are installed or updated, never when the portal
restarts, so a healthy frontend is restarted at most once for them. A frontend that still offers
no ScreenCast after the check, while the portal serves it, gets a warning naming the routing files
and every directory the portal looked in. The order of the checks: environment, version 0,
routing (`portal/src/session_env.rs`).

**A8 — The portal installs its routing files; `make install-user` is optional (§5.2, §5.6).**
(M6.routing.) At every start, before it exports the first batch, the portal looks for
`skarn.portal` and `skarn-portals.conf` where xdg-desktop-portal 1.22 looks (`xdp-portal-config.c`)
and:
* writes nothing when copies outside `$XDG_DATA_HOME` provide both files (a system-wide
  installation; a `skarn-portals.conf` in `$XDG_CONFIG_HOME` counts). A differing copy of its own in
  `$XDG_DATA_HOME` is then left alone with a warning, so that an installed and a development build
  cannot keep rewriting each other's copies and restarting the frontend;
* otherwise keeps its own copies, the text of `data/` built into it (`include_str!`) under two
  comment lines starting with `# Installed by xdg-desktop-portal-skarn`, in
  `$XDG_DATA_HOME/xdg-desktop-portal/` (mode 0644, written to a hidden temporary file and renamed).
  A copy whose non-comment lines equal `data/` is current and left as it is; a copy with the marker
  line, or byte-for-byte an earlier text of `data/` (a `make install-user` copy), is the portal's
  and replaced; any other copy is the user's and kept, with a warning saying how it differs;
* never writes with `--dev` or `SKARN_PORTAL_NO_ROUTING_INSTALL=1` (A9), and only reports errors.

Every text `data/skarn.portal` and `data/skarn-portals.conf` have had is listed in
`PORTAL_VERSIONS`/`CONFIG_VERSIONS` of `portal/src/routing.rs`, and a test fails until a changed
file's new text is appended there. The Makefile keeps `install-user` (now optional) and gains
`uninstall-user`; both use `USER_DATADIR ?= $(or $(XDG_DATA_HOME),$(HOME)/.local/share)`, and the
build honours `CARGO_TARGET_DIR`. The acceptance "`make install-user`" in the milestone tests of §6
is no longer needed: a `cargo run` from a TTY routes by itself.

**A9 — §5.7 additions.**
* Read by the portal: `SKARN_PORTAL_NO_ROUTING_INSTALL=1`: never write the routing files (A8).
  Every portal switch is on when set to anything but an empty string, `0`, `false` or `no`.
* Read by Skarn: `SKARN_PORTAL_NO_XDP_RESTART` (with the portal's reading): at a graceful exit, do
  not restart a frontend still running with Skarn's environment (A11); `CHROME_EXTRA_FLAGS`
  (inherited, A12).
* The chooser row `ICED_BACKEND` is void: the chooser has no `gpu` feature and always renders with
  tiny-skia.

**A10 — ScreenCast is served at version 6, not 5.** (Since the first ScreenCast package, recorded now.) `version = 6`: 4 brought
restore data, 5 `mapping_id`, 6 `pipewire-serial` (each stream reports its node's
`object.serial`). The frontend copies `MIN(impl, 6)`. The document table's "ScreenCast v5" is
superseded.

**A11 — `[general] export_environment` and the restore at exit (D36).** (Recorded now.)
`export_environment = true` (default) is D36 as written. `false` exports nothing: the fallback
never runs and the portal's batches are empty, so it also has no display to compare frontends
with and restarts none; switching it on later exports the whole map at once. Because the D-Bus
activation environment and the systemd user manager are shared by every graphical session of the
user and outlive Skarn, Skarn records, before it first exports a variable (through the portal or
the fallback), what the user manager holds for it (`src/portal/shared_env.rs`), and at a graceful
exit (the `exit` binding, SIGTERM, SIGINT, SIGHUP (A19); at most 500 ms) puts back what still
holds its own values (ownership by value; a variable another session changed since is left
alone), sets the D-Bus activation environment to match (`NAME=` for an unset one) and runs
`systemctl --user try-restart` for `xdg-desktop-portal.service` / `xdg-desktop-portal-gtk.service`
when their process's `/proc/<pid>/environ` holds Skarn's `WAYLAND_DISPLAY` or an
`XDG_CURRENT_DESKTOP` listing `skarn` (off with `SKARN_PORTAL_NO_XDP_RESTART`). Nothing is put back
without an export, after exit code 3, or after a crash. Switching the export off in a running
session only stops later exports; what went out stays until the exit puts it back.

Config reloads (M6.7, fixing a bug found in the M6 notes): `Supervisor::set_env` sends at once and
has one caller left, XWayland (`DISPLAY`). The supervisor's `apply_env_config` records what a
config changes (Chromium's flags, A12; the configured cursor, which `apply_cursor_config` no longer
exports) and ends with `send_env_changes`: the changed variables go out as one batch to every bound
manager, and through the fallback while Skarn exports the environment itself; switching the export
on sends the whole map once instead. Before, a reload with the export on recorded a new
`XCURSOR_*` and sent it only with the next other change. A cursor variable the config no longer
sets goes back to the value Skarn inherited, or is unset; one never set in this run is left alone.
This supersedes the callers listed at `set_env` in §2.8 (and the `config/mod.rs` use of `Supervisor::set_env` in §2.9).

**A12 — `[general] chromium_prefer_qt6` (D36, D37).** (pkg/M6.qt6.) A new key, default `true`:
`child_env()` (D37) gains `CHROME_EXTRA_FLAGS`, the inherited value with `--qt-version=6` added,
unless it already holds a `--qt-version` Chromium acts on (the last one before a `--`, whose value
parses as an unsigned 5 or 6); the switch goes before a `--` or after closing an unclosed quote,
so that Chromium sees it. The variable is part of D36's exported map and is restored at exit like
the others (A11). Switched off by a reload, children get the inherited value and the exported
value becomes the inherited one, or unset when Skarn inherited none; a value never exported in
this run is left alone. Services already running keep the value they started with. The
supervisor's `apply_env_config` applies the Chromium flags before switching the export on, so one
reload doing both never exports a stale `--qt-version=6`.

**A13 — Repeated requests: dismissal cooldowns and one dialog per application (D28).**
(Screencast: M3.fix3; GlobalShortcuts: M6.5; Screenshot and PickColor: M45.fix3.) Every consent dialog
is system-modal and Skarn shows the next one as soon as one ends, so an application answering each
dismissal with a new request would leave the user only VT switching and `exit`. Two rules:
* Skarn: an application (by `app_id`, when not empty) has at most one screencast-or-screenshot
  picker (they share `ModalOwner::Picker`) and one shortcuts dialog up or waiting; another one is
  answered `unavailable` (so Start, Screenshot and BindShortcuts answer 2). Host applications with
  an empty `app_id` meet only `MAX_MODALS`. The colour picker has no such limit (its request
  carries no app id).
* The portal (`portal/src/dismissals.rs`): after the user dismissed a dialog of an application,
  that application's calls that would show that kind of dialog again are answered 1 without
  asking, for `DISMISSAL_COOLDOWN` = 3 s, doubled for each dismissal within 60 s after the last
  cooldown ended, at most 60 s. Four independent kinds: the screencast picker (Start), the
  shortcuts dialog (BindShortcuts answers 1, ConfigureShortcuts shows nothing; both modes share
  one state per application), the screenshot picker and the colour picker. An answer through the
  dialog forgets the dismissals; closing the request is no dismissal; a restore without the
  picker and a screenshot taken without asking are never held back. Host applications, which
  have no app id, are told apart by the bus connection named in their request or session path.

**A14 — Global shortcuts refinements (D18, D33, D34, A5).** (M45.fix2, M45.fix3.)
* A modifier or lock key is never a safe key, whatever the modifiers: `Chord::is_safe` first
  refuses `keysym.is_modifier_key()` (Shift_L…Hyper_R, Caps/Shift/Num Lock, the ISO level and group
  keys, Mode_switch), so `Ctrl+Control_L` or `Alt+Shift+Shift_L` is `rejected(unsafe)`; the
  portal's `Trigger::is_safe` recognises the same keys by name (and `0x` keysym numbers). A5's bare
  Print, Pause and Scroll_Lock stay allowed.
* The shortcuts dialog replaces only the grabs of its own rows: the application's other grabs
  (another session's shortcuts) clash like another application's ("Used by <app>: <id>")
  (`ShortcutGrabs::conflict(app_id, rows)`; the XML description of `skarn_shortcuts_dialog_v1`
  says so).
* Skarn sends no `deactivated` for a grab the portal destroys while its trigger is held (§3.2), so
  the portal emits `Deactivated` itself, with CLOCK_MONOTONIC now, to every session that heard
  `Activated`: when a grab is released or replaced while down, or a session binds a list without
  the held shortcut. A session that closes hears nothing more.
* D34: a store that cannot be read (not UTF-8, over 1 MiB, an I/O error) is treated like one that
  does not parse: kept aside as `global-shortcuts.toml.bad` before the next write.
* D28 in the shortcuts dialog: a row waiting for a key takes Esc, which stops the waiting and keeps
  the row's trigger; Esc cancels once no row waits. Allow (Save) keeps the 500 ms guard.
* `xdg-desktop-portal-skarn permissions list [APP_ID]` / `permissions revoke APP_ID` (M6.5): the
  frontend's permission-store table `screencast` (persist_mode 2 only; persist_mode 1 lives in the
  frontend's memory) and the shortcut store. `revoke` deletes only entries whose restore data has
  vendor `skarn`, other desktops' entries being listed and left alone, uses `DeletePermission`
  where other applications share an entry, and `""` stands for host applications; a running
  portal lets go of revoked grabs at its next GlobalShortcuts call. Titles, EDID identities,
  identifiers and tokens are never printed. Exit 1 when any part failed, after doing the rest; the
  tools log to stderr only.

**A15 — Screenshot, PickColor, dialog parents and live folders as built (Appendix A, D49,
04 FC-11).** (M6.3, M45.fix2, M6.6.)
* Files go to `Screenshots/` in the pictures directory (`XDG_PICTURES_DIR` from `user-dirs.dirs`,
  looked up for each screenshot), else `$HOME/Screenshots/` (Appendix A's "fallback `$HOME`"), as
  8-bit sRGB PNG (RGB for monitors, RGBA with un-premultiplied alpha for a window). A name taken in
  the same second gets ` - 2`, ` - 3`, … up to ` - 100`; no file is overwritten, so with all 100
  names of one second taken the request answers 2.
* `AvailableTargets` is computed from the capture capabilities (MONITOR → screen, WINDOW →
  window): 3 with Skarn, smaller only under `--dev` against another compositor. A `target` that is
  not offered, or of the wrong type, counts as none, with a warning. A request for a window
  (`target` 2) always shows the picker. A non-interactive checked request with two or more outputs
  and no workspace sources answers 2.
* The colour picker also picks with Enter and Space, ignores clicks and keys for its first 500 ms
  (the picker's `GUARD`, again after it reappears) and clicks on its card, and its card names the
  parent window's application.
* D49 is refined: while a modal dialog of a window is on screen, that window's popup grabs are
  refused (`popup_done`), and a keyboard focus that lands on it anyway (a menu closing hands it
  back) moves on to the dialog (`window::modal_dialog`). Clicks on the parent still reach it.
* 04 FC-11: the folder watch uses inotify through `rustix` (no `inotify` crate), a 150 ms debounce
  (not 300 ms), in-place merges that keep entry ids for bursts of up to 256 names, and a quiet full
  relist for more, for a queue overflow, a `.hidden` change or the folder going away; F5 restarts
  the watch.

**A16 — The colour picker holds the seat until the portal captured the pixel (Appendix A).**
(Added 2026-09-26 by M6.fix1.) After `picked` the `skarn_color_picker_v1` is no longer inert:
Skarn keeps the keyboard and the pointer (the card and the crosshair gone, clicks and keys
ignored) until the portal destroys the object, or for 2 s at the latest, and the portal destroys
it only once its still of the output came or failed. Before, the seat went back with the answer,
and the window under the pointer could change the pixel (hover, a click the user went on with)
before the portal's frame was drawn. A cancelled picker holds nothing.

**A17 — The pointer's image in the Metadata cursor mode is bounded.** (Added 2026-09-26 by
M6.fix1.) The capture session of a cursor session shows the pointer's image no larger than 256
logical pixels a side at the source's scale (`capture::cursor::MAX_POINTER_SIZE`): a larger named
image or client cursor surface is scaled down, its hotspot with it. The portal captures no pointer
image larger than 1024 pixels a side (it makes no buffers for such constraints and keeps the last
image), and scales what it sends down to the cursor metadata's 256 × 256 pixels as before.

**A18 — `stop-sharing` holds (D59).** (Added 2026-09-26 by M6.fix1.) `CaptureState::stop_all`
also stops what comes after it on the same source objects: a capture session or cursor session
opened on a source object whose sessions it stopped opens stopped (ended), for as long as that
object exists. The portal restarts a capture with a new session on the same source object, and a
restart in flight when the user stopped sharing would otherwise take the share up again. A new
share makes a new source object and captures as usual.

**A19 — Fixes of the M6 review (A11, D41).** (M6.fix2.)
* SIGHUP is a graceful exit like SIGTERM, for Skarn (A11's restore runs) and for the portal (exit
  0 after closing its sessions, D41). logind sends a session's processes SIGHUP right after
  SIGTERM when it stops the session (session scopes have `SendSIGHUP=yes`), and its default action
  ended both before they shut down, leaving the shared environment Skarn's. Further signals during
  the shutdown change nothing.
* A11's snapshot is never one of another Skarn session's export. The portal holds its first batch
  back while another process owns its name, so the snapshot Skarn took for that batch read the
  other session's values; exit code 3 now forgets it (for the variables no export of this session
  has applied yet), and the next export takes a new one. Before, a portal of this session that got
  the name later (the other session gone) let the exit put back the dead session's
  `WAYLAND_DISPLAY` and `XDG_CURRENT_DESKTOP=skarn`.

**A20 — The workspace source is the all-outputs source; the wire is unchanged.** (Added
2026-09-26 by S1.WM.1, shell contract A26.) From S1 on, "workspace" means only Skarn's virtual
desktops, so the capture source of every output composed (D19, D21, D22: the picker's "All
monitors") is called the **all-outputs source** in code, in the XML element names and in the docs:
`create_workspace_source` is `create_all_outputs_source`, the capability `workspace_source` is
`all_outputs_source`, the source type `workspace` is `all_outputs`, `preselect_workspace` and
`selected_workspace` are `preselect_all_outputs` and `selected_all_outputs`; in Rust
`CaptureSource::AllOutputs`, `SourceRef::AllOutputs`, `PersistedSource::AllOutputs`,
`PickerTypes::ALL_OUTPUTS`. Every element keeps its place, arguments and value and every
interface stays version 1, so a portal and a Skarn built on either side of the rename work
together (`protocols/tests/roundtrip.rs` compares the XML with the one before it, kept in
`protocols/tests/fixtures/`). Unchanged: the restore data's `"kind": "workspace"`, which the
portal keeps writing and now reads as `"all-outputs"` too; the PipeWire `mapping_id`
`"skarn-workspace"`; the picker label "All monitors". The debug CLI's source flag is
`--all-outputs`, with `--workspace` kept as an alias (in `capture-probe` too). The rest of this
contract keeps the old names as a record of what was built.

---

**Verification done for this contract** (details in §3.3):

* The final `skarn_portal_v1` XML (§3.2) was generated with wayland-scanner 0.31.11 and
  `cargo check`ed as **server bindings used through Smithay 0.7's re-exports** (wayland-server
  0.31.14, wayland-protocols 0.32.13: `New<ExtImageCaptureSourceV1>` from the generated
  `create_workspace_source` request is passed unchanged into an `init_source` typed with
  `smithay::reexports::wayland_protocols::…::ExtImageCaptureSourceV1`) and as **client bindings
  with wayland-client 0.31.15**; each side alone, both unified, all targets.
* An in-process roundtrip (Smithay-typed server, wayland-client portal, socketpairs) exercised
  every request and event: regular client cannot see the manager, the portal can; bind order;
  `create_workspace_source` through `init_source`; fd passing (bytes written on the chooser end
  arrive on the socket Skarn received); bitfield and cross-interface enums; nullable strings; all
  destructors. `cargo test -p skarn-protocols --all-features` passes the M1.1 acceptance test.
* The root-level Cargo change (workspace + `skarn-protocols` dependency) was applied to a scratch
  **copy** of the Skarn tree; `cargo check --offline --workspace` passes. The repository itself
  was not modified.
* The optional Screenshot/PickColor addition (M6.3) was compile- and runtime-checked separately (Appendix A; it
  replaces an earlier version-2 draft, see §3.4).
* **Critic pass (§9):** the XML changed in one enum summary (`reject_reason.unsafe`, D33); the server-only,
  client-only and unified checks, the roundtrip, the M1.1 test and the root-level check on the Skarn copy were
  re-run on the edited file and pass. The SHA-256 in §3.2 is the new file's.

**Contents.** §1 decisions · §2 shared Rust types and hooks · §3 final `skarn_portal_v1` XML and the verified Cargo
setup · §4 JSON IPC with the file chooser · §5 packaging, install layout, runtime environment · §6 work-package graph
(M1–M6) · §7 conflict log · §8 open user questions · §9 critic changes · Appendix A optional M6.3 protocol addition.

---

## 1. Decisions

Kind: **L** = lead default (applied as given), **R** = reconciled here (the docs disagreed or left a
gap), **Q** = open user question kept as a parameter with the recommended default (implementers do
not block on it), **N** = new rule introduced by this contract.

### 1.1 Architecture, privilege, hooks

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D1 | **One privileged client.** Skarn creates a `UnixStream::pair()`, inserts one end with `ClientState { role: ClientRole::Portal, .. }` and spawns the portal with the other end as `WAYLAND_SOCKET=<fd>`. Privilege is the role Skarn assigned at insertion; no pid checks, no second listening socket. | 03 §3.1 (`ClientState { privileged: true }`) replaced by the role | R |
| D2 | **`ClientState` and `ClientRole` live in the new module `src/client.rs`** (moved out of `src/state.rs`, which imports them). `ClientRole = Regular \| Portal \| PortalDialog { dialog: DialogId } \| Sandboxed(SecurityContext)`; `ClientState { compositor_state, role, disconnect: Option<calloop::ping::Ping>, program: Option<String> }`. Every client Skarn inserts carries a `ClientState` (XWayland keeps `XWaylandClientData`). Exact code: §2.2. | 01 §5.1 (no `PortalDialog`, lived in state.rs), 02 §2.1 (lived in state.rs), 03 §3.1, 04 §5.3 (dialog clients as `ClientState::default()`) | R |
| D3 | **Client classes** (capture policy): Portal → capture globals + toplevel list; Regular → toplevel list, capture globals iff `[capture] clients = "unsandboxed"`; PortalDialog → toplevel list only; Sandboxed and XWayland → neither. `ClientClass` gains a `Dialog` variant. | 01 §5.3 (`Denied` would also hide the list), 02 §2.1 note | R |
| D4 | **`[capture] clients = "unsandboxed" \| "portal"`, default `"unsandboxed"`.** | 01 §5.3, §20 Q1 | Q (Q1) |
| D5 | **`skarn_portal_manager_v1` visibility:** `ClientRole::Portal` only. Development switch `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` (read once at startup) additionally shows it to `Regular` clients — never to `Sandboxed`, `PortalDialog` or XWayland — and logs `error!` on every such bind. | 02 §2.2 ("every client"), 03 §11.2 | R |
| D6 | **`wp_security_context_v1` is implemented in M1** (Smithay `SecurityContextState`), listener global visible to `Regular` and `Portal`; connections through a listener get `ClientRole::Sandboxed`. | 01 §5.2 | R (confirmed) |
| D7 | **Subsystem ownership rule.** A subsystem module creates its own globals in its constructor (`CaptureState::new(&dh, ..)`, `PortalState::new(&dh, ..)`, `ForeignState::new(&dh)`), and puts its `delegate_*!`, `GlobalDispatch`/`Dispatch` and handler-trait impls for `Skarn` in its own files. `src/state.rs` only gains the field and the constructor call. This keeps `src/state.rs` edits to one hunk per subsystem. | 01 §4 (delegates in state.rs), 02 §2.2 (global in state.rs) | N |
| D8 | **Cross-subsystem notifications go through `src/hooks.rs`** (`Skarn::on_window_closed`, `on_output_added`, `on_output_removed`, `on_capture_thumbnails_updated`). The event sites call the hook once; subsystems append one line each to the hook body. Exact code: §2.7. | 01 §6 (dirty marks at teardown sites), 01 §12, 02 §4.4 (`on_window_closed`) | N |
| D9 | **Overlays** (picker, dialogs, scrim, debug thumbnail strip, sharing indicator) are built by `src/backend/overlay.rs::overlay_elements` and appended to `custom` **after** the pointer and drag icon in `render_frame`; captures and thumbnails never contain them (they build their own element lists). | 01 §9.1, 02 §6.4 | R (confirmed) |
| D10 | **`SkarnRenderElement::Thumbnail = ColorManaged<TextureRenderElement<VulkanTexture>>` is added exactly once, by M3.1.** | 01 CAP-13 and 02 WP-U6 both added it | R |
| D11 | **wlr-screencopy is not implemented.** Direct-capture tools must speak ext-image-copy-capture-v1 (grim ≥ 1.5, wl-screenrec; wf-recorder only in releases with ext-image-copy-capture support). | (gap) | N |

### 1.2 The private protocol

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D12 | **One protocol `skarn_portal_v1`** with the interfaces `skarn_portal_manager_v1`, `skarn_screencast_picker_v1`, `skarn_shortcut_v1`, `skarn_shortcuts_dialog_v1`, `skarn_portal_dialog_v1`, all version 1, and they stay version 1 (§3.4). The final XML is §3.2; its **wire format is identical to 02 §3.2** (only descriptions and two enum summaries changed, listed in §3.3.5). | 03 §11.1 (names, shapes), 04 §5.2 (enum placement, error name) | R |
| D13 | **Picker results are strings, not object references:** `selected_output(name)`, `selected_toplevel(identifier, width, height)`, `selected_workspace`, then `done(cursor_visible, remember)`; or `cancelled(reason)`. Configuration is `set_*`/`preselect_*` requests followed by a mandatory `show`. The portal turns names into sources through the standard managers. | 03 §11.1 (`pick_sources` with flags, `wl_output`/handle objects, `done(flags)`, reasonless `cancelled`) | R |
| D14 | **Output identity is pushed:** `skarn_portal_manager_v1.output_identity(name, make, model, serial)` after `capabilities` for every output and again for every output that appears later; the portal pairs it with its `wl_output` by name (either order; the latest identity for a name wins). **`make` is the raw 3-letter EDID PNP id** (`"DEL"`), `model` the EDID monitor name else the product code as 4 upper-case hex digits, `serial` the 0xFF descriptor string else the non-zero 32-bit serial in decimal else `""`. These strings are matching keys, not labels (stable across Skarn versions even if Skarn's vendor-name table grows). | 03 §11.1/§3.2 step 3 (`get_output_identity` object), 02 §3.2 (make = vendor name) | R |
| D15 | **Capabilities** (sent once, first, never change while bound): `picker`=1 (set by M3.7), `workspace_source`=2 (M3.2), `shortcuts`=4 (M4.3), `dialog_clients`=8 (M5.2), `cursor_sessions`=16 (M6.1). A missing bit is never a protocol error (pickers/dialogs `cancelled(unavailable)`, grabs `rejected(unavailable)`, workspace sources inert, dialog clients accepted without a parent). | 02 §3.2, 03 §11.1 (`dialog_parent` bit renamed `dialog_clients`) | R |
| D16 | **Dialog parenting by socket:** `create_dialog_client(new skarn_portal_dialog_v1, fd socket, string parent_window, uint flags)`; Skarn inserts the fd as a new `ClientRole::PortalDialog` client and answers exactly one `parent(found, app_id)`; every toplevel of that client is a transient child (centred over the parent, stacked above it — also above a fullscreen parent — and with `modal` the keyboard focus is redirected to it). The portal hands the other end to the chooser as **fd 3 with `WAYLAND_SOCKET=3` and `WAYLAND_DISPLAY` removed**, and spawns the chooser only after `parent` arrived (≤ 1 s wait). | 03 D9/§10.1/§11.1 (`dialog_parent(pid, …)`, chooser via `WAYLAND_DISPLAY`) | R |
| D17 | **`skarn_portal_dialog_v1.parent_closed`:** Skarn sends it when the parent window closes or unmaps for good; the portal then answers the FileChooser request with response 2 and SIGTERMs the chooser. | 04 §5.3 ("dialog stays where it is, the frontend will Close") | R |
| D18 | **Global shortcuts: mechanism in Skarn, policy and storage in the portal.** Skarn: `register_shortcut` → `registered(trigger, trigger_description)` / `rejected(reason)`, then `activated`/`deactivated`; `create_shortcuts_dialog(app_id, app_name, parent_window, mode)` + `add_shortcut(id, description, preferred?, current?, flags)` + `show` → `assigned…done` / `cancelled(reason)`. Unregister = destroy the grab. Portal: per-app store, when to show the dialog, fan-out to sessions. | 03 §11.1 (no `registered`, `""` token, reasons `invalid\|conflict\|reserved`, dialog without `app_name`/row flags) | R |
| D19 | **Workspace source only through `create_workspace_source`**, which calls `capture::init_source(data_init, source, CaptureSource::Workspace)`. Until M3.2 sets `workspace_source`, the source is inert (sessions on it are stopped at once). | 01 §7.3/§7.4, 02 §3.4 | R (confirmed) |
| D20 | **`capture::create_source` (server-created source objects for events) is not implemented**; no event of the protocol creates objects. | 01 §7.3 | R |

### 1.3 ScreenCast behaviour

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D21 | **Source-type mapping.** D-Bus `types` MONITOR(1) → picker `monitor \| workspace`; WINDOW(2) → `window`; VIRTUAL is not advertised. `AvailableSourceTypes = 3`. The workspace stream is reported as a MONITOR stream (`source_type = 1`, `position` = min x,y and `size` = logical bounding box of all outputs, `mapping_id = "skarn-workspace"`). The picker gets the `workspace` bit only when the manager reported `workspace_source` (otherwise the tile would lead to an inert source and a failed Start). | 03 D3/§7.5/§7.7, 02 `source_type` bits | R |
| D22 | **"All monitors" is the workspace tile, labelled "All monitors"** (PipeWire node description "All monitors"), as the lead named it: offered only with ≥ 2 outputs; offered in multi-select too but mutually exclusive with individual outputs (windows combine with either). | 02 §6.6 (label "All screens"), 03 §7.7/§8.4 ("Entire workspace") | L |
| D23 | **Window capture = client area only**: window geometry with popups, no Skarn titlebar/border, no rounded clip, CSD shadows excluded. | 01 §0.8, §20 Q2 | L |
| D24 | **Workspace stream at the largest output scale, capped at 8192 px per side**, gaps opaque black, composed from per-output mirrors. | 01 §9.2, §11, §20 Q3 | L |
| D25 | **Minimized shared windows freeze on their last frame** (they stay listed and `Suspended`). | 01 §10.3, §20 Q5 | L |
| D26 | **Cursor modes.** M1–M5: `AvailableCursorModes = 3` (Hidden, Embedded). M6: 7 (+ Metadata) when the manager reports `cursor_sessions` and `SKARN_PORTAL_NO_METADATA` is unset. The picker's "Show cursor" switch overrides the app: off → Hidden; on → Metadata if requested and available, else Embedded (03 §7.6); switch initially on unless the app asked for Hidden. | 01 CAP-14, 03 D4/§7.6/P10 | L |
| D27 | **"Remember" switch initial state is the portal constant `REMEMBER_DEFAULT` (recommended `true`)**, passed through `set_persist(mode, remember)`; the switch appears only when the app asked for persistence (mode ≠ none). With the switch off, Start returns **`persist_mode = u 0` explicitly** and no `restore_data`: the ScreenCast spec reads an absent `persist_mode` as "the mode requested in SelectSources"; only xdg-desktop-portal 1.22's implementation happens to drop to 0 when `restore_data` is missing (`xdp-session-persistence.c`, checked). | 03 §7.4/§7.9.4 (key omitted), 02 `set_persist` | Q (Q2) + R |
| D28 | **The picker is system-modal**: keyboard and pointer grabs, client focus cleared and restored, Esc cancels (`dismissed`), VT switching and the `exit` binding always work, Share/Allow ignore activation for 500 ms after appearing. At most 8 queued modals. | 02 U8/U12, §20 Q1 | L |
| D29 | **Live thumbnails**: from the capture subsystem, ≤ 15 fps, damage-only, only for visible tiles (±1 row), never containing overlays or the cursor. | 01 §12, 02 §6.8, 02 Q4 | L |
| D30 | **HDR sources are captured as 8-bit sRGB SDR by clipping at reference white** (the existing conversion path), not tone-mapped. | 03 §11.2 ("tone-mapped") | R |
| D31 | **M2 temporary auto-pick lives in the portal:** `SKARN_PORTAL_AUTOPICK=<connector>\|first` (dev knob, `warn!` on every use) makes Start skip the picker and select that output. **It is honoured only by builds with `debug_assertions`** (the dev profile); a release build ignores it and logs one `warn!`. Otherwise a variable forgotten in the session environment would let every app, Flatpak apps included, capture a monitor without consent. Until M3.7, Skarn answers every picker `cancelled(unavailable)`, so without the knob Start returns 2. The knob stays as a documented development/test switch. | (gap: "temporary auto-pick") | N |
| D32 | **Outcome → D-Bus response mapping:** picker/shortcuts-dialog `dismissed` → 1; picker `parent_closed` → 2; `unavailable` → 2; dialog `parent_closed` → FileChooser 2, unless the chooser's response line was already read (then that result is returned); frontend `Request.Close` → the pending method returns `(1, {})` (the frontend discards replies to closed requests, `xdp-request.c`). Shortcuts dialogs have no `parent_closed` reason: their `parent_window` only chooses the output, and they stay up when that window closes (if the app itself goes away the frontend closes the request and the portal destroys the dialog). | 03 §6.2, 04 §4.1 ("reply response 2"), 02 §4.4 (shortcut dialogs cancelled with `parent_closed`, which their `cancel_reason` enum does not have) | R |

### 1.4 Global shortcuts

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D33 | **Skarn's own `[binds]` and VT switches win** over app shortcuts; a trigger without a **Super, Ctrl or Alt** modifier is refused (`unsafe`) unless its key is F1–F24 or `XF86*`. Shift alone does not count: Shift+letter is ordinary typing, so an app holding `Shift+a` … `Shift+z` would swallow every capital the user types and learn when it was typed. The rule is `Chord::is_safe` (Skarn authoritative; the portal applies the same rule as defence in depth; the dialog's hint reads "Add Super, Ctrl or Alt"). `[binds]` themselves are not restricted. Conflicts are refused, never resolved silently; a config reload that takes a trigger for `[binds]` sends `rejected(reserved)` and the portal emits `ShortcutsChanged` with an empty `trigger_description`. | 02 U5/§5.4/§6.7 (Shift counted as a modifier), 02 Q2, 03 §9.2/§9.3 | L + R |
| D34 | **Assignments are stored by the portal in `$XDG_CONFIG_HOME/skarn/global-shortcuts.toml`** (default `~/.config/skarn/…`, mode 0600, atomic rename, re-read on mtime change). Each entry stores `description`, `trigger` (Skarn canonical form) **and `trigger_description`** (from Skarn's `registered`/`assigned`), so `ListShortcuts` needs no Skarn round trip. Skarn's config watcher ignores the file. | 03 D8/§9.4 (no `trigger_description`) | L + R |
| D35 | **Times:** `activated`/`deactivated` carry CLOCK_MONOTONIC as `tv_sec_hi/tv_sec_lo/tv_nsec`; the portal converts to milliseconds for the D-Bus `t timestamp`. `activation_token` is nullable; null → the key is omitted from the D-Bus options. | 02 §3.2, 03 §5.2/§11.1 (`""` token) | R |

### 1.5 Environment, spawning, lifecycle

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D36 | **Environment export: decided by Skarn, executed by the portal.** Skarn sends `export_environment` batches (the whole map on every bind, then the changes); the portal applies each batch with `org.freedesktop.DBus.UpdateActivationEnvironment` and `org.freedesktop.systemd1.Manager.SetEnvironment` — the first batch **before** it claims its bus name. **The map is built** from `WAYLAND_DISPLAY`, the D37 variables and `child_env()` (configured `XCURSOR_*`, `DISPLAY` once XWayland is ready) when the portal is spawned and at every bind, not only from `set_env` calls: at startup `apply_cursor_config` returns early (`src/backend/mod.rs` sets `cursor_selection` before `apply_input_config`), so the configured cursor variables would otherwise never be exported. **Fallback:** whenever the supervisor is `Disabled` or `Failed` — at any time, not only before the first `ready` — Skarn runs `dbus-update-activation-environment --systemd K=V…` itself for the whole map, and again for each later change (a new `DISPLAY` after an XWayland restart must not be lost); in `Backoff` changes wait for the next bind. Exception: after exit code 3 (the name belongs to another live instance, i.e. another Skarn session of the same user) Skarn does **not** run the fallback, which would retarget that session's activated services. | 03 §3.4 (portal exported its own environment), 02 §2.4 (fallback only "before the first ready"; map fed by `set_env` only) | R |
| D37 | **Desktop variables for every child** (portal, `[general] startup`, `spawn` binds) via `child_env()`: `XDG_CURRENT_DESKTOP` = the inherited value if one of its `:`-separated entries equals `skarn` case-insensitively, else `skarn`; `XDG_SESSION_DESKTOP=skarn`; `XDG_SESSION_TYPE=wayland`. The same values go into the first export batch. | 02 §2.4 (always `skarn`), 03 §3.1 | R |
| D38 | **Stale frontend restart:** after claiming its name the portal checks the owners of `org.freedesktop.portal.Desktop` and `org.freedesktop.impl.portal.desktop.gtk` (no owner → nothing to do; never activate them). An owner is **stale** if its `/proc/<pid>/environ` has an `XDG_CURRENT_DESKTOP` without a `skarn` entry or a different `WAYLAND_DISPLAY`, or — frontend only — if its public `org.freedesktop.portal.ScreenCast` `version` property, read from its unique name, is 0: xdg-desktop-portal copies the backend's `version` once at startup (`MIN(impl, 6)`, `screen-cast.c`, checked against 1.22.1), so 0 means it started while our name had no owner. **Start time is not a criterion:** a frontend started after an earlier portal instance claimed the name is healthy (its impl proxies follow the name owner; `AvailableSourceTypes`/`AvailableCursorModes` are bound live), so a portal restart (crash, `pkill`, `portal = false → true`) must not restart it or the gtk backend. Stale owners are restarted with systemd `TryRestartUnit(<its unit>, "replace")` (never killed otherwise); the portal waits for the job's `JobRemoved` (≤ 1 s, subscribed before the call) before it sends `ready`, so gated startup apps do not race the restart. A frontend without a ScreenCast interface is logged ("skarn.portal / skarn-portals.conf not installed?") and restarted only on the environment criterion. `SKARN_PORTAL_NO_XDP_RESTART=1` disables it. | 03 §3.4 ("started before the claim", which also matches every frontend on each portal restart) | L + R |
| D39 | **Spawn point and gate.** In `src/backend/mod.rs` after `apply_config`/`apply_input_config`/`start_xwayland()`, before `config::watch::install`; `[general] startup` commands move behind a gate released by the first `ready`, a 2 s timer, or the supervisor reaching `Disabled`/`Failed` — once per compositor lifetime. `[general] portal = true` (default) enables the portal. | 02 §2.3, 03 §3.1 | R (confirmed) |
| D40 | **Restart policy (supervisor):** exit detection by pidfd, Wayland disconnect by a `Ping` in `ClientState` (then SIGTERM, SIGKILL after 2 s). Exit codes **2 and 3 → `Failed`** (no restart); **any other exit, including 0 and death by signal, is restarted** while Skarn runs and `portal = true`, with backoff `1 s · 2ⁿ` capped at 30 s, at most 5 restarts in 60 s (then `Failed` + `error!`). Config `portal = false` → SIGTERM, `Disabled`; compositor exit → SIGTERM, no wait. The supervisor starts in **`Idle`** (nothing spawned yet): `apply_config`, which runs at startup *before* `start_portal()`, only starts or stops the portal once `start_portal()` has run, so the portal is never spawned twice (a second instance would exit 3 and leave the supervisor tracking the wrong child). | 03 §3.1/§3.6 (0 not restarted, fixed 1 s delay) | R |
| D41 | **Portal exit codes:** 0 normal shutdown (Wayland EOF, SIGTERM/SIGINT, `NameLost`); 1 fatal (no `WAYLAND_SOCKET` without `--dev`, Wayland connect/registry failure, media-thread panic); 2 no session bus; 3 bus name owned by a live instance after 5 × 500 ms retries; 101 main-thread panic (Rust default). | 03 §3.6 | R (confirmed) |
| D42 | **The portal consumes `WAYLAND_SOCKET` before any thread exists** — `Connection::connect_to_env()` runs right after CLI parsing, *before* logging is initialised (tracing-appender's non-blocking writer spawns a thread; `connect_to_env` calls `env::remove_var`). | 03 §3.2 (logging first) | R |
| D43 | **Log filters:** the portal reads `SKARN_PORTAL_LOG` (default `info,xdg_desktop_portal_skarn=debug`), the chooser `SKARN_FILE_CHOOSER_LOG` (default `warn,skarn_file_chooser=info`), both in `RUST_LOG` syntax. Neither reads `RUST_LOG`, which they inherit from Skarn (e.g. `RUST_LOG=skarn=debug` would silence them). | 03 §3.7/§13.1, 04 §4.1 | N |

### 1.6 File chooser

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D44 | **One JSON IPC schema = 04 §4.2–4.3** (keys mirror D-Bus, D-Bus structs as JSON arrays in field order, `ay` paths as `FsPath` = UTF-8 string or byte array, numeric `response`, `current_filter` echoed as the filter tuple) **plus 03 §10.2's result validation in the portal** (the portal returns *its own copy* of the matching filter tuple; a tuple that matches nothing it sent is dropped). Types live in the chooser's library target `skarn_file_chooser::ipc` (serde only); the portal depends on it with `default-features = false`. Full schema: §4. | 03 §10.3 (own schema: `kind` open/save, string outcomes, `current_filter` index, `file://` URIs for inputs, types in `skarn-protocols` feature `file-chooser-ipc`) | R |
| D45 | **Chooser process contract** (§4.1): argv without arguments; fd 0 request pipe (closed after writing), fd 1 response pipe, fd 2 inherited, fd 3 dialog socket; cwd `$HOME`; own process group; `PR_SET_PDEATHSIG=SIGTERM`; exit codes 0/1/2/3/101; the first complete stdout line wins; cancel = SIGTERM to the process group, **SIGKILL after 1 s**; ≤ 16 live choosers per portal. | 04 §4.4 (SIGKILL after 2 s), 03 §10.1 | R |
| D46 | **No "Open read-only" checkbox; `open_file` success always returns `writable: true`.** | 04 §8.2/§11.5, Q3 | L |
| D47 | **Sidebar bookmarks from both GTK (`gtk-3.0/bookmarks`, `~/.gtk-bookmarks`) and KDE (`$XDG_DATA_HOME/user-places.xbel`, parsed with `roxmltree` 0.21)**; `file://` entries only, KDE entries with `<IsHidden>true` or an `OnlyInApp` other than `skarn-file-chooser` skipped, duplicates of Places/GTK entries dropped. | 04 §11.6, Q2 | L |
| D48 | **Theme from Skarn's `[decorations]` (read leniently), English only, no Recent/search/thumbnails, Enter on the overwrite prompt = Replace.** | 04 D9/§9.5, Q1/Q4/Q5 | L |
| D49 | **Modal file chooser = keyboard-focus redirect + stacking only;** clicks on the parent are not blocked. | 02 Q3, 04 Q6 | L |
| D50 | **Transient marker:** `Transient { parent, modal, kind }` in a new `RefCell<Option<Transient>>` window user data (02 §4.3–4.4), not `WindowState.dialog_of` (04 §5.3). | 04 §5.3 | R |
| D51 | **xdg-foreign v2 + v1 in tree** (`src/foreign.rs`, `ForeignState::surface_for_handle(&str) -> Option<WlSurface>`), scheduled in M5 per the lead's grouping. Before M5.1, `resolve_parent_window` resolves `x11:` parents and returns `None` for `wayland:` (pickers/dialogs then use the focused window's output). M5.1 has no dependency and may be pulled earlier. | 04 C-1 (`lookup`, v2 only), 03 §11.2 (Smithay's `xdg_foreign`, whose table is private) | L + R |

### 1.7 Packaging

| # | Decision | Overrides / refines | Kind |
|---|----------|---------------------|------|
| D52 | **Cargo workspace:** root package `skarn` + members `protocols` (`skarn-protocols`), `portal` (`xdg-desktop-portal-skarn`, edition 2024), `file-chooser` (`skarn-file-chooser`, edition 2021, rust-version 1.88); `resolver = "2"`; no `default-members` (plain `cargo build` still builds only Skarn; `--workspace` builds everything). Toolchain for the workspace ≥ 1.88 (iced). | 02 §3.1 (`"."` listed), 03 §4, 04 §6 | R |
| D53 | **Private helpers live in `$(LIBEXECDIR)/skarn/`** (`/usr/lib/skarn/` on Arch, `/usr/libexec/skarn/` elsewhere). The directory is baked at compile time from the env var `SKARN_LIBEXECDIR` through `option_env!` (default `/usr/lib/skarn`); no build script is added for it. | 02 §2.3 and 03 §4/§14 (`/usr/lib`, portal `build.rs`), 04 §4.1 (`/usr/lib/skarn`) | R |
| D54 | **Lookup orders** — Skarn → portal: `$SKARN_PORTAL`, `<dir of current_exe>/xdg-desktop-portal-skarn`, `$SKARN_LIBEXECDIR/xdg-desktop-portal-skarn`. Portal → chooser: `$SKARN_FILE_CHOOSER`, `<dir of current_exe>/skarn-file-chooser`, `$SKARN_LIBEXECDIR/skarn-file-chooser`. **`PATH` is never searched.** | 04 §4.1 (`PATH` fallback) | R |
| D55 | **No D-Bus `.service` file and no systemd unit** for the portal: it must be spawned by Skarn to get the privileged socket; an activatable stub would start an unprivileged instance or race the real one. | 03 §14 | R (confirmed) |
| D56 | **All installable data files live in the root `data/`** (`skarn.portal`, `skarn-portals.conf`, `skarn.desktop`, `skarn-file-chooser.desktop`); one root `Makefile` installs everything (§5.6). | 04 §6 (`file-chooser/data/`) | R |
| D57 | **Routing:** `skarn-portals.conf` = `default=gtk` + ScreenCast, GlobalShortcuts, FileChooser → `skarn`. Screenshot/RemoteDesktop are not routed to Skarn. | 03 §14 | L |
| D58 | **Screenshot + PickColor is an optional milestone (M6.3)**, built only if the user approves: impl `org.freedesktop.impl.portal.Screenshot` **version 3** (the version xdg-desktop-portal 1.22 documents; `AvailableTargets = 3`) reusing the capture path, a screenshot picker and a compositor color picker that returns a pixel position the portal samples from an output capture. **Protocol change: a second portal-only global `skarn_screenshot_manager_v1` plus `skarn_color_picker_v1`, both version 1; no existing interface changes version** (§3.4 explains why a version-2 bump is not possible; draft in Appendix A, compile- and runtime-checked). RemoteDesktop is out of scope. | (lead); earlier draft: every interface bumped to version 2 with `set_purpose` | L + R |
| D59 | **"Screen is being shared" indicator: parameter `[capture] indicator = true \| false`, recommended default `true`** (small overlay on every output while an image capture session has existed for > 500 ms; never captured), plus an optional `stop-sharing` bind action calling `CaptureState::stop_all()`. Built in M6.4. | 01 §20 Q4 | Q (Q3) |

---

## 2. Shared Rust types and hooks (compositor)

Everything in this section crosses a module boundary inside the `skarn` crate. Names, signatures
and locations are binding; bodies follow the owning design doc. "Owner" is the work package (§6)
that creates the item; later packages may only add what this section says they add.

### 2.1 New modules and who creates them

| Path | Contents | Created by |
|------|----------|------------|
| `src/client.rs` | `ClientState`, `ClientRole`, `DialogId`, `client_role`, `is_portal_client`, `peer_pid`, `process_name` (moved from `src/state.rs`) | M1.6 |
| `src/capture/{mod,policy}.rs` | `CaptureState` skeleton, capture policy (§2.3) | M1.6 |
| `src/capture/toplevels.rs` | `ToplevelTracker`, `ToplevelId`, `ToplevelInfo`, `ForeignToplevelListHandler for Skarn` | M1.7 |
| `src/hooks.rs` | cross-subsystem hooks (§2.7) | M1.7 |
| `src/capture/source.rs` | `CaptureSource`, `CaptureSourceData`, source managers, `init_source` | M1.8 |
| `src/capture/{protocol,session,geometry,tests}.rs` | ext-image-copy-capture layer, `CaptureHandler`, `delegate_capture!`, harness | M1.9 |
| `src/capture/{pipeline,render,scene}.rs` | probe/painter, output hook, capture pass rendering | M1.10 |
| `src/render/offscreen.rs` | optimal-tiling offscreen images | M1.3 |
| `src/portal/{mod,supervisor}.rs` | `PortalState`, `Supervisor`, startup gate, env export | M2.1 |
| `src/portal/protocol.rs` | `skarn_portal_manager_v1` + child object dispatch | M2.2 |
| `src/backend/overlay.rs` | `overlay_elements` (§2.6) | M3.1 |
| `src/ui/mod.rs` | `Ui` (stub in M3.1, modal manager in M3.5) | M3.1 |
| `src/capture/views.rs` | `SceneView`, mirrors (M3.2), thumbnails (M3.3) | M3.2 |
| `src/ui/kit/*`, `src/ui/{preview,strings}.rs` | widget kit, `--ui-preview` | M3.4 |
| `src/ui/grab.rs` | keyboard/pointer grabs | M3.5 |
| `src/portal/parent.rs` | `resolve_parent_window` | M3.6 |
| `src/ui/picker.rs`, `src/ui/thumbs.rs` | picker, live thumbnails | M3.7, M3.8 |
| `src/portal/shortcuts.rs` | `ShortcutGrabs` | M4.1 |
| `src/ui/shortcuts.rs` | shortcuts dialog | M4.3 |
| `src/foreign.rs` | xdg-foreign v2 + v1 | M5.1 |
| `src/portal/dialog.rs` | dialog clients, `DialogLink` | M5.2 |
| `src/capture/cursor.rs` | cursor sessions | M6.1 |
| `src/ui/{color_picker,indicator}.rs` | optional M6.3 / M6.4 | M6.3, M6.4 |

### 2.2 Client roles (`src/client.rs`, owner M1.6)

```rust
use std::os::unix::net::UnixStream;
use smithay::reexports::calloop::ping::Ping;                    // Clone + Debug + Send + Sync (eventfd)
use smithay::reexports::wayland_server::{backend::{ClientData, ClientId, DisconnectReason}, Client};
use smithay::wayland::compositor::CompositorClientState;
use smithay::wayland::security_context::SecurityContext;       // Clone + Debug

/// Id of a dialog link created by `skarn_portal_manager_v1.create_dialog_client` (M5.2).
pub type DialogId = u64;

/// Who is at the other end of a Wayland connection. Set only by Skarn when it inserts the client.
#[derive(Debug, Clone, Default)]
pub enum ClientRole {
    /// Connected to the listening socket (`WAYLAND_DISPLAY`).
    #[default]
    Regular,
    /// xdg-desktop-portal-skarn, inserted by the supervisor over a socketpair (`WAYLAND_SOCKET`).
    Portal,
    /// A socket handed in by `create_dialog_client` (the file chooser). Unprivileged.
    PortalDialog { dialog: DialogId },
    /// Connected through a `wp_security_context_v1` listener (Flatpak, …).
    Sandboxed(SecurityContext),
}

/// Per-client data of every client Skarn inserts (XWayland keeps `XWaylandClientData`).
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    pub role: ClientRole,
    /// Pinged from `ClientData::disconnected`; only set for the portal's client (M2.1).
    pub disconnect: Option<Ping>,
    /// `/proc/<pid>/comm` of the peer for clients that connected to a listening socket (the
    /// display socket or a security-context listener), `"xdg-desktop-portal-skarn"` for the
    /// portal, `None` for dialog clients (SO_PEERCRED of the portal's socketpair names the portal).
    pub program: Option<String>,
}

impl ClientState {
    pub fn with_role(role: ClientRole) -> Self { Self { role, ..Default::default() } }
}

impl ClientData for ClientState {
    fn initialized(&self, client_id: ClientId) { /* unchanged debug! */ }
    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        /* unchanged logging */
        if let Some(ping) = &self.disconnect { ping.ping(); }
    }
}

/// `None` for XWayland (its data is `XWaylandClientData`).
pub fn client_role(client: &Client) -> Option<&ClientRole> {
    client.get_data::<ClientState>().map(|state| &state.role)
}
pub fn is_portal_client(client: &Client) -> bool {
    matches!(client_role(client), Some(ClientRole::Portal))
}
pub(crate) fn peer_pid(stream: &UnixStream) -> Option<i32>;      // moved verbatim from src/state.rs:104
pub(crate) fn process_name(pid: i32) -> Option<String>;          // moved verbatim from src/state.rs:111
```

Insertion sites (all use `Arc::new(ClientState { .. })`):

| Site | Role | Package |
|------|------|---------|
| listening socket (`src/state.rs:441`) | `Regular`, `program` from `peer_pid`/`process_name` | M1.6 |
| security-context listener (`SecurityContextHandler::context_created`) | `Sandboxed(context)`, `program` from `peer_pid`/`process_name` | M1.6 |
| portal socketpair (`src/portal/supervisor.rs`) | `Portal`, `disconnect: Some(ping)`, `program: Some("xdg-desktop-portal-skarn")` | M2.1 |
| `create_dialog_client` (`src/portal/protocol.rs` in M2.2; `src/portal/dialog.rs` from M5.2) | `PortalDialog { dialog }` | M2.2 inserts the socket as an unparented dialog client and answers `parent(0, "")` (D15: "accepted without a parent", so the fd is never dropped unanswered); M5.2 adds parent resolution, `DialogLink` and `Transient` |

`SecurityContextState::new::<Skarn, _>(&dh, |c| matches!(client_role(c), Some(ClientRole::Regular | ClientRole::Portal)))`.

### 2.3 Capture policy (`src/capture/policy.rs`, owner M1.6)

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapturePolicy { #[default] Unsandboxed, Portal }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientClass { Portal, Regular, Dialog, Sandboxed, Denied /* XWayland or missing data */ }

pub fn client_class(client: &Client) -> ClientClass;             // from client_role()
pub fn may_capture(class: ClientClass, policy: CapturePolicy) -> bool {
    match class {
        ClientClass::Portal => true,
        ClientClass::Regular => policy == CapturePolicy::Unsandboxed,
        ClientClass::Dialog | ClientClass::Sandboxed | ClientClass::Denied => false,
    }
}
pub fn may_list_toplevels(class: ClientClass) -> bool {
    matches!(class, ClientClass::Portal | ClientClass::Regular | ClientClass::Dialog)
}
pub struct PolicyCell(AtomicU8);                                  // get()/set(), shared by the global filters
pub struct CaptureGlobalData { pub policy: Arc<PolicyCell> }      // can_view = may_capture(client_class(c), policy.get())
```

Config (`src/config/mod.rs`, `deny_unknown_fields` like every table):

```rust
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    pub clients: CapturePolicy,   // M1.6, default Unsandboxed (D4)
    pub indicator: bool,          // M6.4, default true (D59) — Default implemented by hand
}
// Config gains `pub capture: CaptureConfig`. Skarn::apply_config (src/backend/apply.rs) calls
// self.capture.set_policy(config.capture.clients).
```

### 2.4 Capture state, sources, toplevels (owners M1.6–M1.12)

```rust
// src/capture/toplevels.rs (M1.7)
pub type ToplevelId = Arc<str>;                 // the ext_foreign_toplevel_handle_v1 identifier (32 random alphanumerics)
#[derive(Clone, Copy)]
pub struct ToplevelInfo<'a> {
    pub identifier: &'a ToplevelId,
    pub window: &'a Window,
    pub title: &'a str,
    pub app_id: &'a str,
}

// src/capture/source.rs (M1.8)
#[derive(Clone, Debug)]
pub enum CaptureSource {
    Output(WeakOutput),        // smithay::output::WeakOutput
    Toplevel(ToplevelId),
    Workspace,                 // only through skarn_portal_manager_v1.create_workspace_source
    Invalid,                   // created from an inert object
}
#[derive(Debug)]
pub struct CaptureSourceData { pub source: CaptureSource }   // user data of every ext_image_capture_source_v1

/// The hook skarn_portal_manager_v1.create_workspace_source calls (M2.2):
///   Request::CreateWorkspaceSource { source } =>
///       { crate::capture::init_source(data_init, source, CaptureSource::Workspace); }
/// `ExtImageCaptureSourceV1` is smithay::reexports::wayland_protocols::ext::image_capture_source::
/// v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1 — the very type the generated
/// skarn-protocols server code uses (verified, §3.3).
pub fn init_source<D>(data_init: &mut DataInit<'_, D>, id: New<ExtImageCaptureSourceV1>, source: CaptureSource)
    -> ExtImageCaptureSourceV1
where D: Dispatch<ExtImageCaptureSourceV1, CaptureSourceData> + 'static;

// src/capture/mod.rs
impl CaptureState {
    pub fn new(dh: &DisplayHandle, policy: CapturePolicy) -> Self;       // M1.6; M1.7–M1.9 add their globals inside
    pub fn set_policy(&mut self, policy: CapturePolicy);                  // M1.6
    pub fn toplevels(&self) -> impl Iterator<Item = ToplevelInfo<'_>> + '_; // M1.7 (creation order; picker sorts itself)
    pub fn toplevel(&self, identifier: &str) -> Option<ToplevelInfo<'_>>; // M1.7
    pub fn toplevels_changed(&mut self);                                  // M1.7 (marks the list dirty; synced in the capture pass)
    pub fn set_render_device(&mut self, node: DrmNode, formats: &FormatSet); // M1.10 (device_added, formats = renderer.render_formats())
    pub fn output_removed(&mut self, output: &Output);                    // M1.10 (called from hooks)
    pub fn client_committed(&mut self, client: &ClientId);                // M1.12 (CompositorHandler::commit)
    pub fn active_sessions(&self) -> usize;                               // M1.9 (image sessions, not cursor sessions/thumbnails)
    pub fn stop_all(&mut self);                                           // M1.9
    // thumbnails: §2.5 (M3.3)
}
impl Skarn {
    pub fn capture_refresh(&mut self);                                    // M1.7: once per main-loop turn, after refresh_focus
    pub fn capture_after_output_render(&mut self, node: DrmNode, crtc: crtc::Handle, frame_target: Duration); // M1.10
}
// Globals and delegates: ForeignToplevelListState::new_with_filter inside CaptureState::new (M1.7),
// `smithay::delegate_foreign_toplevel_list!(Skarn)` in toplevels.rs, the two source managers (M1.8)
// and ext_image_copy_capture_manager_v1 (M1.9) with CaptureGlobalData, `delegate_capture!(Skarn)`
// in protocol.rs (D7).

// src/capture/protocol.rs (M1.9): one addition to 01 §8.6's trait
pub trait CaptureHandler /* : … as 01 §8.6 */ {
    /// An image capture session was created, stopped or destroyed (not cursor sessions, not
    /// thumbnails). Skarn's impl calls `self.on_capture_sessions_changed()` (§2.7).
    fn capture_sessions_changed(&mut self) {}
    // capture_state, capture_constraints, capture_frame_pending: as 01 §8.6
}
```

**Cursor sessions before M6.1.** `ext_image_copy_capture_manager_v1.create_pointer_cursor_session` exists in
version 1 of the protocol, so M1.9 must answer it before cursor sessions are implemented: it creates an inert
cursor session (never `enter`/`position`/`hotspot`) whose `get_capture_session` (the second call is still
`duplicate_session`) yields a session that is `stopped` at once. A client that asks for one simply never gets a
cursor, which the protocol allows ("the compositor may pause the session"); M6.1 replaces the stub and sets
`cursor_sessions`.

Scene helpers used by `src/capture/scene.rs` (M1.5, both in `src/backend/render_elements.rs`, not in
`src/capture/`, so M1.5 does not depend on the capture module existing):

```rust
pub fn output_elements_at(output: &Output, space: &Space<Window>, decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>, renderer: &mut VulkanRenderer, color: &OutputColorState,
    scale: Scale<f64>) -> (Vec<SkarnRenderElement>, Color32F, OutputContent);
// output_elements(..) keeps its signature and calls output_elements_at with the output's scale.
pub fn capture_pointer_elements(renderer: &mut VulkanRenderer, cursor: &Cursor, status: &CursorImageStatus,
    pointer: Point<f64, Logical>, origin: Point<f64, Logical>, scale: Scale<f64>, now: Duration)
    -> Vec<SkarnRenderElement>;   // SDR (unconverted sRGB cursor), 01 §9.3
```

### 2.5 Thumbnails API (`src/capture/views.rs` + `mod.rs`, owner M3.3; consumer M3.8)

01 §12 plus the two additions the picker needs for scroll-view cropping (02 §6.8):

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThumbnailId(u64);

#[derive(Clone, Debug)]
pub struct ThumbnailSpec {
    pub source: CaptureSource,              // Output | Toplevel | Workspace
    pub max_size: Size<i32, Physical>,      // bounding box in physical px of the output showing it
    pub max_fps: u32,                       // 0 = one snapshot; the picker uses 15 (D29)
    pub paint_cursor: bool,                 // the picker uses false
}

impl CaptureState {
    pub fn thumbnail_create(&mut self, spec: ThumbnailSpec) -> ThumbnailId;   // first image at the next repaint/pass
    pub fn thumbnail_destroy(&mut self, id: ThumbnailId);
    pub fn thumbnail_view(&self, id: ThumbnailId) -> Option<ThumbnailView<'_>>; // None until the first image exists
}

pub struct ThumbnailView<'a> {
    pub size: Size<i32, Physical>,          // aspect-fitted inside max_size; == buffer size in px
    pub source_alive: bool,                 // false once the output/window went away
    buffer: &'a TextureRenderBuffer<VulkanTexture>,
}
impl<'a> ThumbnailView<'a> {
    /// The damage-tracked texture (created with `TextureRenderBuffer::from_texture(renderer, tex,
    /// 1, Transform::Normal, None)`, so its logical space == its pixel space).
    pub fn buffer(&self) -> &'a TextureRenderBuffer<VulkanTexture>;
    /// `TextureRenderElement::from_texture_render_buffer(location, buffer, Some(alpha), src, Some(size),
    /// Kind::Unspecified)`. `src` is in thumbnail pixels (None = whole image); `size` is the logical
    /// size drawn; `location` is output-local physical. Untagged: callers wrap it in
    /// `ColorManaged::new(.., ImageDescription::SDR_SRGB, output_color)` (the `Thumbnail` variant).
    pub fn element(&self, location: Point<f64, Physical>, src: Option<Rectangle<f64, Logical>>,
                   size: Size<i32, Logical>, alpha: f32) -> TextureRenderElement<VulkanTexture>;
}
```

`SKARN_DEBUG_THUMBNAILS=1` (M3.3) draws every thumbnail in a strip at the top-left of each output
through `overlay_elements`.

### 2.6 Render plumbing (owner M3.1)

```rust
// src/backend/render_elements.rs — one new variant (and its Debug arm), added only here (D10)
/// A live thumbnail (capture subsystem texture, sRGB SDR).
Thumbnail = ColorManaged<TextureRenderElement<VulkanTexture>>,

// src/backend/surface.rs — RenderContext gains two fields, filled from disjoint Skarn fields
struct RenderContext<'a> { /* existing */ ui: &'a mut crate::ui::Ui, capture: &'a crate::capture::CaptureState }
// render_frame: custom = pointer ++ drag icon ++ overlay_elements(..)   (then output_elements as today)

// src/backend/overlay.rs — the only place overlays are assembled (D9)
pub(crate) struct OverlayContext<'a> {
    pub ui: &'a mut crate::ui::Ui,
    pub capture: &'a crate::capture::CaptureState,
    pub decorations: &'a mut crate::decor::Decorations,
}
/// Front to back. Appended by: M3.3 (debug thumbnail strip), M3.5 (modal card + scrim),
/// M6.3 (color-picker hint), M6.4 (sharing indicator).
pub(crate) fn overlay_elements(ctx: &mut OverlayContext<'_>, output: &Output, renderer: &mut VulkanRenderer,
                               scale: Scale<f64>, output_color: &OutputColorState) -> Vec<SkarnRenderElement>;

// src/state.rs — `ui: Ui` and `ui_cursor: Option<CursorIcon>`; refresh_cursor_status gives
// ui_cursor precedence over the decoration override.
```

### 2.7 Hooks (`src/hooks.rs`, created by M1.7)

```rust
//! Cross-subsystem notifications. Event sites call a hook exactly once; each subsystem adds one
//! line to the hook body. Subsystems never reach into each other's state from event sites.
impl Skarn {
    /// A toplevel (xdg or X11) is gone for good. Called from shell::toplevel_destroyed,
    /// xwayland::remove_x11_window and the XWayland-exit loop (for windows in the space and in
    /// `minimized`).
    pub fn on_window_closed(&mut self, window: &Window) {
        self.capture.toplevels_changed();      // M1.7 (marks the toplevel list dirty)
        self.ui_window_closed(window);         // M3.7 (pickers whose parent it was → cancelled(parent_closed);
                                               //       shortcuts dialogs stay up, D32)
        self.portal_window_closed(window);     // M5.2 (children's Transient cleared, dialog links → parent_closed)
    }
    /// A new output is up: called at the end of a successful connector_connected (after
    /// initialize_output), never for an output whose initialisation failed and whose global was
    /// removed again. Also reached when `enabled = true` re-enables an output (apply.rs goes
    /// through connector_connected).
    pub fn on_output_added(&mut self, output: &Output) {
        self.portal.output_added(output);      // M2.2 (output_identity to every bound manager)
    }
    /// An output is about to be removed (start of remove_output; also for `enabled = false`).
    pub fn on_output_removed(&mut self, output: &Output) {
        self.capture.output_removed(output);   // M1.10
    }
    /// Capture thumbnails changed (capture pass or output hook).
    pub fn on_capture_thumbnails_updated(&mut self) {
        // M3.3: when SKARN_DEBUG_THUMBNAILS is on, schedule_repaint_all()
        // M3.8: self.ui.thumbnails_updated() → schedule_repaint_output(host)
    }
    /// The set of image capture sessions changed (CaptureHandler::capture_sessions_changed,
    /// defined and called by M1.9). Without it the sharing indicator could neither appear after
    /// 500 ms nor disappear on an idle screen, where nothing else repaints.
    pub fn on_capture_sessions_changed(&mut self) {
        // M6.4: self.ui.sharing_changed(self.capture.active_sessions()) → 500 ms timer / schedule_repaint_all()
    }
}
```

Title/app-id changes and first-buffer maps stay direct one-line calls
(`self.capture.toplevels_changed()`) at the sites 01 §6 lists; they concern only capture.

### 2.8 Portal module API used by other modules

```rust
// src/portal/mod.rs (M2.1/M2.2)
pub struct PortalState { pub supervisor: Supervisor, pub grabs: ShortcutGrabs /* M4.1 */, /* private maps */ }
impl PortalState {
    pub fn new(dh: &DisplayHandle, config: &GeneralConfig) -> Self;   // M2.1; M2.2 adds the manager global inside
    /// The one function holding the capability bits; flipped one line each by M3.2 (workspace_source),
    /// M3.7 (picker), M4.3 (shortcuts), M5.2 (dialog_clients), M6.1 (cursor_sessions).
    pub fn capabilities(&self) -> Capability;
    pub fn output_added(&mut self, output: &Output);                  // M2.2
}
pub fn allow_unprivileged_portal() -> bool;                           // M2.2, OnceLock over SKARN_ALLOW_UNPRIVILEGED_PORTAL
impl Supervisor {
    /// Updates the exported map; sends a batch to bound managers or runs the fallback (D36).
    /// The map itself is (re)built from WAYLAND_DISPLAY, the D37 variables and child_env() at
    /// spawn and at every bind, so set_env only carries later changes.
    pub fn set_env(&mut self, name: &str, value: &str);               // M2.1; callers: xwayland_ready (DISPLAY),
}                                                                     //  apply_cursor_config (XCURSOR_THEME/SIZE)
impl Skarn {
    pub fn start_portal(&mut self);                                   // M2.1 (src/backend/mod.rs)
    /// "wayland:HANDLE" | "x11:XID" (hex, optional 0x) | "" → a live (mapped or minimized) window.
    pub fn resolve_parent_window(&self, id: &str) -> Option<Window>;  // M3.6; the wayland: branch works from M5.1
}
// src/window.rs
pub fn x11_window_id(window: &Window) -> Option<u32>;                 // M3.6
pub fn transient_parent(window: &Window) -> Option<(Window, bool /*modal*/)>; // M5.2
// src/backend/scanner.rs (M2.2) — stored in each Output's user data by connector_connected
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputIdentity { pub make: String /* PNP id */, pub model: String, pub serial: String }
impl EdidInfo { pub fn identity(&self) -> OutputIdentity; }           // EdidInfo gains the serial fields
// src/foreign.rs (M5.1)
impl ForeignState { pub fn new(dh: &DisplayHandle) -> Self; pub fn surface_for_handle(&self, handle: &str) -> Option<WlSurface>; }
```

UI ↔ portal (M3.5/M3.7; `src/ui/mod.rs`):

```rust
pub enum ModalOwner { Picker(ObjectId), Shortcuts(ObjectId) }          // M6.3 adds ColorPicker(ObjectId)
pub enum SourceKey { Output(String), Toplevel(String), Workspace }
pub enum PickerOutcome {
    Share { sources: Vec<(SourceKey, Option<Size<i32, Logical>>)>, cursor_visible: bool, remember: bool },
    Cancel(CancelReason),                                            // generated skarn_screencast_picker_v1::CancelReason
}
pub enum ShortcutsOutcome { Done(Vec<(String /*id*/, Option<Chord>)>), Cancel(shortcuts_dialog::CancelReason) } // M4.3
impl Skarn {
    pub fn ui_open(&mut self, modal: Modal, owner: ModalOwner, parent: Option<Window>); // queues or opens
    pub fn ui_apply(&mut self);                                                          // idle callback; answers via portal::protocol
}
impl Ui {
    pub fn is_modal(&self) -> bool;                 // move/resize guards (src/shell.rs), keyboard filter
    pub fn remove_owner(&mut self, owner: ModalOwner); // the portal destroyed the object: close/dequeue silently
}
```

Shortcuts (M4.1): `config::{Chord, parse_chord}` with `matches`, `canonical`, `describe`, `is_safe`,
`is_vt_switch`; `Keybind::chord()`; `portal::shortcuts::ShortcutGrabs` with `validate`, `conflict`,
`match_press`, `press`, `release`, `release_all`, `revalidate` — signatures exactly as 02 §5.1–5.2; only the
meaning of `Chord::is_safe` changes (D33): Super, Ctrl or Alt held, or an F1–F24 / `XF86*` key (Shift alone is not
enough).

### 2.9 Summary: every cross-module item

| Item | Defined in | Owner | Consumers |
|------|-----------|-------|-----------|
| `ClientState`, `ClientRole`, `DialogId`, `client_role`, `is_portal_client` | `src/client.rs` | M1.6 | state.rs, capture/policy.rs, portal/{supervisor,protocol,dialog}.rs, ui/picker.rs (excludes `PortalDialog` windows) |
| `CapturePolicy`, `ClientClass`, `may_capture`, `may_list_toplevels`, `CaptureConfig` | capture/policy.rs, config/mod.rs | M1.6 (+ `indicator` M6.4) | capture globals, apply.rs |
| `ToplevelId`, `ToplevelInfo`, `CaptureState::{toplevels, toplevel}` | capture/toplevels.rs, mod.rs | M1.7 | ui/picker.rs, ui/thumbs.rs |
| `CaptureSource`, `CaptureSourceData`, `init_source` | capture/source.rs | M1.8 | portal/protocol.rs (M2.2), thumbnails |
| `CaptureState::{active_sessions, stop_all}` | capture/mod.rs | M1.9 | ui/indicator.rs, input.rs (M6.4) |
| `Skarn::{capture_refresh, capture_after_output_render}`, `CaptureState::{set_render_device, client_committed}` | capture/ | M1.7, M1.10, M1.12 | backend/mod.rs, backend/surface.rs, backend/device.rs, state.rs |
| `output_elements_at`, `capture_pointer_elements` | backend/render_elements.rs | M1.5 | capture/scene.rs |
| `on_window_closed`, `on_output_added`, `on_output_removed`, `on_capture_thumbnails_updated`, `on_capture_sessions_changed` | src/hooks.rs | M1.7 (+M1.9, M1.10, M2.2, M3.3, M6.4) | shell.rs, xwayland.rs, backend/device.rs, capture/ |
| `CaptureHandler::capture_sessions_changed` | capture/protocol.rs | M1.9 | Skarn's `CaptureHandler` impl → hooks.rs |
| `ThumbnailId/Spec/View`, `thumbnail_{create,destroy,view}` | capture/views.rs | M3.3 | ui/thumbs.rs, ui/kit/paint.rs |
| `SkarnRenderElement::Thumbnail` | backend/render_elements.rs | M3.1 | capture debug strip, ui painter |
| `overlay_elements`, `OverlayContext`, `RenderContext.{ui,capture}` | backend/overlay.rs, surface.rs | M3.1 | M3.3, M3.5, M6.3, M6.4 |
| `PortalState::{capabilities, output_added}`, `allow_unprivileged_portal`, `Supervisor::set_env`, `start_portal` | portal/ | M2.1, M2.2 | hooks.rs, xwayland.rs, config/mod.rs, backend/mod.rs |
| `OutputIdentity`, `EdidInfo::identity` | backend/scanner.rs | M2.2 | backend/device.rs, portal/protocol.rs |
| `resolve_parent_window`, `window::x11_window_id` | portal/parent.rs, window.rs | M3.6 (+M5.1) | ui (host output), portal/dialog.rs |
| `ForeignState::surface_for_handle` | foreign.rs | M5.1 | portal/parent.rs |
| `Ui`, `Modal`, `ModalOwner`, `PickerOutcome`, `ui_open`, `ui_apply`, `remove_owner`, `is_modal` | ui/mod.rs | M3.5 (+M3.7, M4.3) | portal/protocol.rs, input.rs, shell.rs |
| `Chord`, `parse_chord`, `Keybind::chord`, `ShortcutGrabs` | config/mod.rs, portal/shortcuts.rs | M4.1 | input.rs, portal/protocol.rs, ui/shortcuts.rs |
| `window::transient_parent`, `Transient` user data | window.rs, shell.rs | M5.2 | state.rs `focus_window`, render_elements.rs, decor/mod.rs |

### 2.10 Portal daemon: required changes to 03's internal API (03 §5.2)

The portal's internals stay 03's design; these deltas make them match the protocol:

| 03 item | Contract form |
|---------|---------------|
| `Capabilities { source_types, cursor_modes, picker, shortcuts, dialog_parent }` | `{ source_types, cursor_modes, picker, workspace_source, shortcuts, dialog_clients, cursor_sessions }` from the `capabilities` event (all false without a manager) |
| `SourceRef::Output { global: u32 }` | `SourceRef::Output { name: String }` (wl_output name); `Toplevel { identifier }`, `Workspace` unchanged |
| `PickRequest.types: SourceTypes{MONITOR, WINDOW}` | protocol bits: MONITOR → `monitor \| workspace`, WINDOW → `window` (D21); plus `app_name: String` (empty) |
| `PickOutcome::{Selected, Cancelled, Unavailable}` | `Selected { sources: Vec<(SourceRef, Option<(i32, i32)>)> /* window logical size */, cursor_visible, remember }`, `Cancelled { reason: Dismissed \| ParentClosed }`, `Unavailable` |
| `MediaCommand::{DialogParent { id, pid, parent_window, modal }, ReleaseDialogParent}` | `CreateDialogClient { id, socket: OwnedFd /* Skarn's end */, parent_window, modal, reply: oneshot::Sender<DialogParent { found: bool, app_id: String }> }`, `ReleaseDialogClient { id }` (destroys the `skarn_portal_dialog_v1`) |
| (none) | `MediaEvent::DialogParentClosed { id }`, `MediaEvent::Environment(Vec<(String, String)>)` (one per `export_environment_done`) |
| `MediaCommand::RegisterShortcut { key, trigger }` (fire and forget) | `RegisterShortcut { key, trigger, reply: oneshot::Sender<Registration> }` with `Registration = Registered { trigger, trigger_description } \| Rejected(RejectReason)` — the first answer of the grab; a later rejection of a registered grab (config reload, D33) is `MediaEvent::ShortcutRejected { key, reason }` (03 §5.2). `UnregisterShortcut { key }` destroys the grab. |
| `ShortcutsDialogRequest` (unspecified) | `{ app_id, app_name, parent_window, mode: Bind \| Configure, rows: Vec<{ id, description, preferred_trigger: Option<String>, current_trigger: Option<String>, new: bool }> }` → `Done(Vec<(id, trigger, trigger_description)>) \| Cancelled(Dismissed) \| Unavailable` |
| `ShortcutActivated { key, time_ms, activation_token }` | unchanged; `time_ms` from `tv_sec_hi/lo/nsec`, `activation_token: Option<String>` |
| startup step "request `get_output_identity` for each `wl_output`" | identities arrive as `output_identity` events on bind and on hotplug; keyed by name |
| `portal/build.rs` baking `SKARN_LIBEXECDIR` | removed; `option_env!("SKARN_LIBEXECDIR").unwrap_or("/usr/lib/skarn")` in `paths.rs` (D53) |
| `skarn-protocols` feature `file-chooser-ipc` | removed; dependency `skarn-file-chooser = { path = "../file-chooser", default-features = false }` (D44) |

---

## 3. `skarn_portal_v1` — the final protocol

### 3.1 Normative message flows

**Bind (every time the portal binds the manager).**

```
Skarn → capabilities(flags)                         exactly once, first
Skarn → output_identity(name, make, model, serial)  once per existing output
Skarn → export_environment(name, value) …           first batch: WAYLAND_DISPLAY, XDG_CURRENT_DESKTOP,
Skarn → export_environment_done                     XDG_SESSION_DESKTOP, XDG_SESSION_TYPE (+ DISPLAY, XCURSOR_* if known)
portal: apply batch (UpdateActivationEnvironment + systemd SetEnvironment) → serve objects → claim
        org.freedesktop.impl.portal.desktop.skarn → emit Closed for stale sessions → stale-frontend
        TryRestartUnit (D38)
portal → ready                                      once (second: already_ready error)
later:  Skarn → output_identity(..) for each new output; Skarn → new batch when a variable changes
```

**ScreenCast Start with the picker.**

```
portal → create_screencast_picker(p)
         p.set_app(app_id, "")  p.set_parent_window(parent_window)
         p.set_source_types(MONITOR→monitor (|workspace iff capability workspace_source), WINDOW→window)
         p.set_multiple(multiple)
         p.set_cursor_visible(cursor_mode != Hidden)  p.set_persist(persist_mode, REMEMBER_DEFAULT)
         [p.preselect_output(name) | p.preselect_toplevel(identifier) | p.preselect_workspace]   partial restore only
         p.show()
Skarn  → p.selected_output(name) | p.selected_toplevel(identifier, w, h) | p.selected_workspace   (≥ 1, selection order)
         p.done(cursor_visible, remember)      — or —      p.cancelled(dismissed | parent_closed | unavailable)
portal → p.destroy()
         output    → ext_output_image_capture_source_manager_v1.create_source(its wl_output with that name)
         window    → ext_foreign_toplevel_image_capture_source_manager_v1.create_source(its handle with that identifier)
         workspace → skarn_portal_manager_v1.create_workspace_source(source)
         then ext_image_copy_capture_manager_v1.create_session(source, paint_cursors iff Embedded)
```

A named output or window that vanished between `done` and `create_source` gives an `Invalid` source whose session
stops at once; the portal then fails the Start (response 2). `Request.Close` while the picker is up → the portal
destroys `p` (Skarn closes or dequeues it silently). Preselects of a type `set_source_types` does not allow, and
`preselect_workspace` with fewer than two outputs, are ignored; with a single selection only the first honoured
preselect is selected. The Start results follow D21 (stream properties) and D27 (`persist_mode = u 0` when
Remember is off).

**GlobalShortcuts BindShortcuts with new ids.**

```
portal → create_shortcuts_dialog(d, app_id, "", parent_window, bind)
         d.add_shortcut(id, description, preferred_trigger?, current_trigger?, new?) …   (≤ 128 rows)
         d.show()
Skarn  → d.assigned(id, trigger|"", trigger_description|"") … d.done   — or —   d.cancelled(reason)
portal → d.destroy(); store;
         FIRST destroy the grab of every row whose trigger changed or was cleared, THEN
         register_shortcut(g, app_id, id, trigger) for every non-empty trigger without a live grab
Skarn  → g.registered(trigger, description) | g.rejected(reason)        (one answer per new grab)
portal → BindShortcuts replies once every new grab answered (≤ 1 s): a rejected row is returned with
         trigger_description "" and stays, inactive, in the store
Skarn  → g.activated(tv_sec_hi, tv_sec_lo, tv_nsec, token?) … g.deactivated(tv…)
portal → g.destroy() when the last session of (app_id, id) closes
```

The destroy-first order matters when the user swaps two triggers of one app (registering the new owner of a trigger
before its old grab is gone would be `rejected(taken)`); requests on one connection are processed in order, so no
round trip is needed in between. BindShortcuts with only known ids (no dialog) and ConfigureShortcuts use the same
register-and-wait step, so the returned `trigger_description`s are what Skarn actually grabbed.

**FileChooser.**

```
portal: (a, b) = socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC)
portal → create_dialog_client(d, a, parent_window, flags); close(a) after the flush
         flags = modal unless options.modal is false (absent = true, the D-Bus default)
Skarn  → d.parent(found, app_id)                    exactly once; the portal waits ≤ 1 s for it
portal: spawn skarn-file-chooser with b as fd 3, WAYLAND_SOCKET=3, WAYLAND_DISPLAY removed (§4.1)
Skarn  → d.parent_closed                            if the parent goes away → portal SIGTERMs, replies 2
                                                    (unless the response line was already read)
portal → d.destroy()                                after the chooser exited
```

Without the `dialog_clients` capability (older Skarn, `--dev`) the portal skips `create_dialog_client` and the
chooser inherits `WAYLAND_DISPLAY` (unparented, centred on the pointer's output).

**Errors versus events.** Protocol errors only for malformed requests: strings over 4096 bytes
(`invalid_string` of the request's interface), `ready` twice, a non-socket fd, requests after `show`,
duplicate row ids, more than 128 rows, source types without a known bit. Everything that depends on
compositor state is an event. Limits: 8 queued modals (the 9th → `cancelled(unavailable)`), 1024 live grabs per
client (→ `rejected(unavailable)`), 16 honoured preselects. **Unknown enum values** (the generated code hands them
over as `WEnum::Unknown`): unknown bits of a bitfield argument (`flags`, and `types` beyond its known bits) are
ignored; an unknown value of a non-bitfield enum is handled as that enum's value 0 (`mode` → `bind`,
`persist_mode` → `none`) and logged at `warn`. Neither is a protocol error.

### 3.2 Final XML — `protocols/protocols/skarn-portal-v1.xml`

This is the file M1.1 commits, byte for byte (SHA-256 `cf43ee6bb6cd62c36de913531a7cff8be851420399a82c4505ce7ae0a00f7f36`,
also at `scratchpad/design/scratch-contract/protocols/protocols/skarn-portal-v1.xml`; the reconciler's version before
the critic's `reject_reason.unsafe` summary change is kept as `scratchpad/skarn-portal-v1.reconciler.xml`, SHA-256
`83f700d6…5e4e`).

```xml
<?xml version="1.0" encoding="UTF-8"?>
<protocol name="skarn_portal_v1">
  <copyright>
    Copyright © 2026 the Skarn authors

    Permission is hereby granted, free of charge, to any person obtaining a
    copy of this software and associated documentation files (the "Software"),
    to deal in the Software without restriction, including without limitation
    the rights to use, copy, modify, merge, publish, distribute, sublicense,
    and/or sell copies of the Software, and to permit persons to whom the
    Software is furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice (including the next
    paragraph) shall be included in all copies or substantial portions of the
    Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
    THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
    FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
    DEALINGS IN THE SOFTWARE.
  </copyright>

  <description summary="private link between Skarn and xdg-desktop-portal-skarn">
    This protocol is private to Skarn. Its only global, skarn_portal_manager_v1,
    is advertised to and bindable by exactly one kind of client: the process
    Skarn spawned itself as its portal backend (xdg-desktop-portal-skarn), which
    reaches the compositor over a socket Skarn created and handed down in
    WAYLAND_SOCKET. Every other client, XWayland, sandboxed clients and the
    portal's own dialog clients included, never sees the global; binding it
    anyway is the usual wl_registry error.

    The protocol carries what the standard protocols cannot express:

    - the consent UI that Skarn draws itself: the screencast source picker and
      the global shortcuts dialog;
    - the "whole workspace" (all outputs) image capture source, handed out as an
      ordinary ext_image_capture_source_v1;
    - global shortcut grabs, with activation and deactivation events;
    - dialog clients: portal dialog processes (the file chooser) connected
      through a socket the portal hands in, parented to the window of the
      application that asked for them;
    - output identities (EDID manufacturer, model and serial) for restoring
      screencast selections across sessions;
    - the session environment Skarn wants exported to D-Bus activation and to
      the systemd user manager, and the portal's readiness.

    Outputs are named by their wl_output name (the connector name, "DP-1").
    Windows are named by their ext_foreign_toplevel_handle_v1 identifier.
    Neither is an object reference, so no request or event of this protocol
    races with the portal's own wl_output and ext_foreign_toplevel_list_v1
    objects.

    Window identifiers ("parent_window" arguments) use the xdg-desktop-portal
    syntax: "wayland:HANDLE" where HANDLE was produced by zxdg_exporter_v2 or
    zxdg_exporter_v1, "x11:XID" with XID in hexadecimal (an optional "0x"
    prefix is accepted), or the empty string. An identifier Skarn cannot
    resolve is not an error: the request behaves as if no parent was given.

    Shortcut triggers use Skarn's key binding chord syntax, which also accepts
    the XDG shortcuts specification spelling: modifiers joined with "+" to one
    xkb keysym name. Modifier names are case-insensitive: Super, Logo, Mod4 or
    Win; Ctrl or Control; Alt, Mod1 or Meta; Shift. "LOGO+SHIFT+p" and
    "Super+Shift+P" are the same trigger. Triggers naming NUM (Num Lock), with
    no key, or with an unknown keysym are invalid. Skarn always reports
    triggers in its canonical form: the modifiers in the order Super, Ctrl,
    Alt, Shift, then the xkb name of the lower-case keysym ("Super+Shift+p",
    "Ctrl+Alt+Return"), and describes them for people with single letters in
    upper case ("Super+Shift+P").

    Every string argument must be valid UTF-8 of at most 4096 bytes. A longer
    string is the invalid_string protocol error of the interface the request
    belongs to. Errors are only posted for malformed requests; anything that
    depends on the compositor's state (an unknown output name, a dead parent,
    a missing feature, a full queue) is answered with an event.
  </description>

  <interface name="skarn_portal_manager_v1" version="1">
    <description summary="entry point of the Skarn portal">
      Right after the bind Skarn sends, in this order: capabilities, one
      output_identity per existing output, and one batch of
      export_environment events terminated by export_environment_done. The
      portal applies the batch, takes its D-Bus name and then sends ready.

      Later, Skarn sends output_identity for every output that appears and a
      new export batch whenever an exported variable changes.
    </description>

    <enum name="error">
      <entry name="already_ready" value="0" summary="ready was sent twice"/>
      <entry name="invalid_socket" value="1"
             summary="the fd given to create_dialog_client is not a connected unix stream socket"/>
      <entry name="invalid_string" value="2" summary="a string argument is too long or not UTF-8"/>
    </enum>

    <enum name="capability" bitfield="true">
      <entry name="picker" value="1" summary="create_screencast_picker shows a picker"/>
      <entry name="workspace_source" value="2" summary="create_workspace_source gives a working source"/>
      <entry name="shortcuts" value="4" summary="register_shortcut and create_shortcuts_dialog work"/>
      <entry name="dialog_clients" value="8" summary="create_dialog_client parents dialogs"/>
      <entry name="cursor_sessions" value="16"
             summary="ext_image_copy_capture_manager_v1.create_pointer_cursor_session is implemented"/>
    </enum>

    <enum name="dialog_flags" bitfield="true">
      <entry name="modal" value="1"
             summary="the parent cannot take the keyboard focus while a toplevel of the dialog client is mapped"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="destroy the manager">
        Objects created through the manager are not affected.
      </description>
    </request>

    <event name="capabilities">
      <description summary="what this Skarn implements">
        Sent once, first. The value does not change while the manager is
        bound. A request whose capability bit is missing is not a protocol
        error: pickers and shortcut dialogs are cancelled with reason
        unavailable, shortcuts are rejected with reason unavailable, workspace
        sources are inert (their capture sessions stop at once) and dialog
        clients are accepted without a parent.
      </description>
      <arg name="flags" type="uint" enum="capability"/>
    </event>

    <event name="output_identity">
      <description summary="the physical identity of an output">
        Sent for every output after capabilities, then for each output that
        appears later, before or after its wl_output global (the portal pairs
        them by name; a later identity for the same name replaces the earlier
        one). name is the wl_output name ("DP-1").

        make is the three-letter EDID PNP manufacturer id ("DEL"). model is
        the EDID monitor name (display descriptor 0xFC) or, without one, the
        EDID product code as four upper-case hexadecimal digits. serial is the
        EDID serial string (display descriptor 0xFF), else the 32-bit EDID
        serial number in decimal when it is not zero, else empty. An output
        without a usable EDID has empty make, model and serial. The three
        strings are meant for matching the same monitor across sessions and
        reboots, not for display.
      </description>
      <arg name="name" type="string"/>
      <arg name="make" type="string"/>
      <arg name="model" type="string"/>
      <arg name="serial" type="string"/>
    </event>

    <event name="export_environment">
      <description summary="a variable to export to the session">
        One variable the portal must publish to the D-Bus activation
        environment (org.freedesktop.DBus.UpdateActivationEnvironment) and, when
        a systemd user manager is running, to its environment
        (org.freedesktop.systemd1.Manager.SetEnvironment), so that services
        started later (the xdg-desktop-portal frontend first of all) find the
        compositor. Variables arrive in batches terminated by
        export_environment_done; the portal applies a batch as a whole.

        The first batch carries at least WAYLAND_DISPLAY, XDG_CURRENT_DESKTOP
        (skarn, or an inherited colon-separated list that contains skarn),
        XDG_SESSION_DESKTOP=skarn and XDG_SESSION_TYPE=wayland. Later batches
        carry changes: DISPLAY once XWayland is ready (again after it
        restarted), XCURSOR_THEME and XCURSOR_SIZE when the configuration
        changes them.
      </description>
      <arg name="name" type="string"/>
      <arg name="value" type="string"/>
    </event>

    <event name="export_environment_done">
      <description summary="end of an export batch"/>
    </event>

    <request name="ready">
      <description summary="the portal is serving">
        The first export batch was applied and the portal owns
        org.freedesktop.impl.portal.desktop.skarn on the session bus (and has
        asked systemd to restart a stale xdg-desktop-portal frontend, if there
        was one). Skarn runs its startup commands after this request, or after
        a timeout when it never comes. Sending ready twice is the
        already_ready error.
      </description>
    </request>

    <request name="create_screencast_picker">
      <description summary="prepare a screencast source picker">
        Creates a picker description. Nothing is shown until
        skarn_screencast_picker_v1.show.
      </description>
      <arg name="id" type="new_id" interface="skarn_screencast_picker_v1"/>
    </request>

    <request name="create_workspace_source">
      <description summary="a capture source covering every output">
        Creates an ext_image_capture_source_v1 whose images show all outputs
        composed in the compositor's global layout: the bounding box of the
        output rectangles, gaps black, at the largest output scale, at most
        8192 pixels per side. It is used with ext_image_copy_capture_manager_v1
        like any other source. Its buffer constraints change when outputs are
        added, removed, moved, rescaled or change mode. Without the
        workspace_source capability the source is inert.
      </description>
      <arg name="source" type="new_id" interface="ext_image_capture_source_v1"/>
    </request>

    <request name="register_shortcut">
      <description summary="grab a global shortcut for an application">
        Asks Skarn to deliver trigger to the application app_id as the
        shortcut shortcut_id. Skarn answers with registered or rejected. The
        grab lasts until the object is destroyed or rejected. The portal only
        registers triggers the user assigned in a shortcuts dialog (now or in
        an earlier session of the same application). A client holds at most
        1024 live grabs; further ones are rejected with reason unavailable.
      </description>
      <arg name="id" type="new_id" interface="skarn_shortcut_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="shortcut_id" type="string"/>
      <arg name="trigger" type="string"/>
    </request>

    <request name="create_shortcuts_dialog">
      <description summary="prepare the global shortcuts dialog">
        Creates the description of one consent/assignment dialog for the
        application app_id (app_name is the human readable name the portal
        resolved, or empty: Skarn then looks it up from app_id). Nothing is
        shown until skarn_shortcuts_dialog_v1.show. parent_window chooses the
        output the dialog appears on.
      </description>
      <arg name="id" type="new_id" interface="skarn_shortcuts_dialog_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="app_name" type="string"/>
      <arg name="parent_window" type="string"/>
      <arg name="mode" type="uint" enum="skarn_shortcuts_dialog_v1.mode"/>
    </request>

    <request name="create_dialog_client">
      <description summary="connect a portal dialog process">
        The portal creates a connected unix stream socket pair, passes one end
        here and the other to a dialog process it spawns (the file chooser) as
        WAYLAND_SOCKET. Skarn accepts the socket as a new, unprivileged client,
        exactly as if it had connected to the display socket, and treats every
        toplevel of that client as a transient child of parent_window: placed
        centred over it, kept above it (also above it when it is fullscreen)
        and, with the modal flag, taking the keyboard focus whenever the parent
        would get it. Pointer input to the parent is not blocked. The client
        cannot bind skarn_portal_manager_v1.

        Skarn answers with exactly one skarn_portal_dialog_v1.parent event. An
        fd that is not a connected unix stream socket is the invalid_socket
        error.
      </description>
      <arg name="id" type="new_id" interface="skarn_portal_dialog_v1"/>
      <arg name="socket" type="fd"/>
      <arg name="parent_window" type="string"/>
      <arg name="flags" type="uint" enum="dialog_flags"/>
    </request>
  </interface>

  <interface name="skarn_screencast_picker_v1" version="1">
    <description summary="a screencast source picker drawn by Skarn">
      Describes one choice of screencast sources the user has to make. The
      portal configures it with the set_* and preselect_* requests and sends
      show. Skarn then shows its picker as a modal overlay (queued behind any
      other Skarn dialog that is already up) and answers exactly once: with
      one or more selected_* events followed by done, or with cancelled.

      After done or cancelled the object is inert and the portal destroys it.
      Destroying it earlier closes the picker, or drops it from the queue,
      without an answer (the application closed the request, or the portal is
      shutting down).

      Defaults when a request is not sent: no application, no parent, source
      types monitor, a single selection, cursor hidden, persist mode none,
      nothing preselected.
    </description>

    <enum name="error">
      <entry name="already_shown" value="0"
             summary="a set_*, preselect_* or show request after show"/>
      <entry name="invalid_source_types" value="1"
             summary="set_source_types without any known type"/>
      <entry name="invalid_string" value="2" summary="a string argument is too long or not UTF-8"/>
    </enum>

    <enum name="source_type" bitfield="true">
      <entry name="monitor" value="1" summary="one output"/>
      <entry name="window" value="2" summary="one toplevel window"/>
      <entry name="workspace" value="4" summary="all outputs as laid out"/>
    </enum>

    <enum name="persist_mode">
      <entry name="none" value="0" summary="the application did not ask to remember the choice"/>
      <entry name="transient" value="1" summary="remembered while the application runs"/>
      <entry name="persistent" value="2" summary="remembered until the user revokes it"/>
    </enum>

    <enum name="cancel_reason">
      <entry name="dismissed" value="0" summary="the user cancelled the picker"/>
      <entry name="parent_closed" value="1" summary="the parent window went away while the picker was up"/>
      <entry name="unavailable" value="2"
             summary="Skarn cannot show a picker (no output, no picker support, or too many dialogs queued)"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="close the picker without an answer"/>
    </request>

    <request name="set_app">
      <description summary="who is asking">
        Named in the picker's heading ("APP wants to share your screen") with
        the application's icon, both looked up from app_id when app_name is
        empty. When app_id is empty too, the parent window's application is
        used, else the heading names no application.
      </description>
      <arg name="app_id" type="string"/>
      <arg name="app_name" type="string"/>
    </request>

    <request name="set_parent_window">
      <description summary="the requesting window">
        The picker appears on the output showing most of this window. When the
        window is closed while the picker is up or queued, the picker is
        cancelled with parent_closed.
      </description>
      <arg name="parent_window" type="string"/>
    </request>

    <request name="set_source_types">
      <description summary="what may be shared">
        Unknown bits are ignored; a value without any known bit is the
        invalid_source_types error. The workspace entry is only offered when
        at least two outputs exist. The workspace and individual outputs are
        mutually exclusive in one selection; windows combine with either when
        several sources may be selected.
      </description>
      <arg name="types" type="uint" enum="source_type"/>
    </request>

    <request name="set_multiple">
      <description summary="allow several sources">
        Nonzero lets the user select more than one source.
      </description>
      <arg name="multiple" type="uint"/>
    </request>

    <request name="set_cursor_visible">
      <description summary="initial state of the Show cursor switch">
        Nonzero turns the switch on initially (the application asked for a
        cursor mode that shows the cursor). The user can change it; done
        reports the final state.
      </description>
      <arg name="visible" type="uint"/>
    </request>

    <request name="set_persist">
      <description summary="remembering the choice">
        With a mode other than none the picker shows a remember switch,
        initially in the state remember (nonzero: on), labelled "Remember while
        the app runs" for transient and "Remember this selection" for
        persistent; done reports its final state. With mode none no switch is
        shown and done reports remember 0.
      </description>
      <arg name="mode" type="uint" enum="persist_mode"/>
      <arg name="remember" type="uint"/>
    </request>

    <request name="preselect_output">
      <description summary="preselect an output">
        Selects the output with this wl_output name when the picker opens (a
        restore that failed only in part). Unknown names are ignored. At most
        16 preselect requests are honoured; later ones are ignored.
      </description>
      <arg name="name" type="string"/>
    </request>

    <request name="preselect_toplevel">
      <description summary="preselect a window">
        Selects the toplevel with this ext_foreign_toplevel_handle_v1
        identifier when the picker opens. Unknown identifiers are ignored.
      </description>
      <arg name="identifier" type="string"/>
    </request>

    <request name="preselect_workspace">
      <description summary="preselect all outputs"/>
    </request>

    <request name="show">
      <description summary="show the picker">
        Ends the configuration. The picker is shown now or, if another Skarn
        dialog is up, when that one closes.
      </description>
    </request>

    <event name="selected_output">
      <description summary="the user chose an output">
        name is the output's wl_output name (the connector name, "DP-1"). The
        portal turns it into a source with
        ext_output_image_capture_source_manager_v1.create_source.
      </description>
      <arg name="name" type="string"/>
    </event>

    <event name="selected_toplevel">
      <description summary="the user chose a window">
        identifier is the ext_foreign_toplevel_handle_v1 identifier of the
        window; the portal turns it into a source with
        ext_foreign_toplevel_image_capture_source_manager_v1.create_source.
        width and height are the size of the window's client area (without
        Skarn's decorations) in logical pixels when it was chosen.
      </description>
      <arg name="identifier" type="string"/>
      <arg name="width" type="int"/>
      <arg name="height" type="int"/>
    </event>

    <event name="selected_workspace">
      <description summary="the user chose all outputs">
        The portal creates the source with
        skarn_portal_manager_v1.create_workspace_source.
      </description>
    </event>

    <event name="done">
      <description summary="the user confirmed">
        Ends the answer. The selected_* events before it come in the order the
        user selected the sources; there is at least one. cursor_visible and
        remember are the final states of the two switches (0 or 1); remember
        is 0 when the persist mode is none.
      </description>
      <arg name="cursor_visible" type="uint"/>
      <arg name="remember" type="uint"/>
    </event>

    <event name="cancelled">
      <description summary="no sources were chosen"/>
      <arg name="reason" type="uint" enum="cancel_reason"/>
    </event>
  </interface>

  <interface name="skarn_shortcut_v1" version="1">
    <description summary="one global shortcut grab">
      Created by skarn_portal_manager_v1.register_shortcut. Skarn first sends
      registered or rejected. After registered, pressing the trigger anywhere
      sends activated and releasing its key sends deactivated; the key events
      never reach the focused client. Skarn's own key bindings and virtual
      terminal switching always take precedence.

      A registered grab can later be rejected (for example when a
      configuration reload gives its trigger to one of Skarn's own bindings).
      A rejected grab is inert; the portal destroys it.
    </description>

    <enum name="reject_reason">
      <entry name="invalid" value="0" summary="the trigger cannot be parsed, names NUM or has no key"/>
      <entry name="unsafe" value="1"
             summary="the trigger has no Super, Ctrl or Alt modifier and its key is not F1-F24 or an XF86 key"/>
      <entry name="reserved" value="2"
             summary="one of Skarn's key bindings or a virtual terminal switch uses the trigger"/>
      <entry name="taken" value="3" summary="another shortcut uses the trigger"/>
      <entry name="unavailable" value="4" summary="Skarn does not implement shortcut grabs, or the grab limit is reached"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="release the grab">
        A trigger held down at this moment gets no deactivated event; its key
        release is still swallowed.
      </description>
    </request>

    <event name="registered">
      <description summary="the grab is active">
        trigger is the canonical form of the requested trigger;
        trigger_description is how to press it, for people.
      </description>
      <arg name="trigger" type="string"/>
      <arg name="trigger_description" type="string"/>
    </event>

    <event name="rejected">
      <description summary="the grab is not, or no longer, active"/>
      <arg name="reason" type="uint" enum="reject_reason"/>
    </event>

    <event name="activated">
      <description summary="the trigger was pressed">
        The time is CLOCK_MONOTONIC, as in wp_presentation.
        activation_token is an xdg_activation_v1 token the application may use
        to raise its window, or null when Skarn has none to give.
      </description>
      <arg name="tv_sec_hi" type="uint"/>
      <arg name="tv_sec_lo" type="uint"/>
      <arg name="tv_nsec" type="uint"/>
      <arg name="activation_token" type="string" allow-null="true"/>
    </event>

    <event name="deactivated">
      <description summary="the trigger was released">
        Sent when the trigger's key is released, and also when Skarn stops
        delivering keys while it is held (the session switched away from the
        virtual terminal, or a Skarn dialog took the keyboard). The time is
        CLOCK_MONOTONIC.
      </description>
      <arg name="tv_sec_hi" type="uint"/>
      <arg name="tv_sec_lo" type="uint"/>
      <arg name="tv_nsec" type="uint"/>
    </event>
  </interface>

  <interface name="skarn_shortcuts_dialog_v1" version="1">
    <description summary="the global shortcuts dialog drawn by Skarn">
      Describes one consent/assignment dialog. The portal adds the rows with
      add_shortcut and sends show. Skarn shows the dialog as a modal overlay
      (queued behind any other Skarn dialog) and answers exactly once: with an
      assigned event for every row followed by done when the user confirmed,
      or with cancelled.

      The dialog does not register anything: after done the portal stores the
      assignment and registers the grabs. While the dialog is up, a trigger
      used by one of Skarn's bindings, by a virtual terminal switch or by a
      registered grab of another application is shown as a conflict and
      cannot be confirmed; grabs of the application the dialog is for are
      not conflicts, because the result replaces them.

      After done or cancelled the object is inert and the portal destroys it.
      Destroying it earlier closes the dialog without an answer.
    </description>

    <enum name="error">
      <entry name="already_shown" value="0" summary="add_shortcut or show after show"/>
      <entry name="duplicate_id" value="1" summary="two rows with the same shortcut id"/>
      <entry name="too_many" value="2" summary="more than 128 rows"/>
      <entry name="invalid_string" value="3" summary="a string argument is too long or not UTF-8"/>
    </enum>

    <enum name="mode">
      <entry name="bind" value="0"
             summary="an application asks for shortcuts: consent (Allow) and assignment"/>
      <entry name="configure" value="1" summary="the user edits the shortcuts of an application (Save)"/>
    </enum>

    <enum name="row_flags" bitfield="true">
      <entry name="new" value="1" summary="the application asks for this shortcut for the first time"/>
    </enum>

    <enum name="cancel_reason">
      <entry name="dismissed" value="0" summary="the user cancelled the dialog"/>
      <entry name="unavailable" value="1"
             summary="Skarn cannot show the dialog (no output, no dialog support, or too many dialogs queued)"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="close the dialog without an answer"/>
    </request>

    <request name="add_shortcut">
      <description summary="add one row">
        description says what the shortcut does. preferred_trigger is what the
        application suggests and current_trigger what the user assigned before
        (null or empty: none). The row starts with current_trigger when there
        is one, else with preferred_trigger when it is valid and free, else
        unassigned. Rows appear in the order they are added.
      </description>
      <arg name="shortcut_id" type="string"/>
      <arg name="description" type="string"/>
      <arg name="preferred_trigger" type="string" allow-null="true"/>
      <arg name="current_trigger" type="string" allow-null="true"/>
      <arg name="flags" type="uint" enum="row_flags"/>
    </request>

    <request name="show">
      <description summary="show the dialog"/>
    </request>

    <event name="assigned">
      <description summary="the confirmed trigger of one row">
        trigger is canonical, or empty when the user left the row unassigned;
        trigger_description is empty when trigger is.
      </description>
      <arg name="shortcut_id" type="string"/>
      <arg name="trigger" type="string"/>
      <arg name="trigger_description" type="string"/>
    </event>

    <event name="done">
      <description summary="the user confirmed; ends the assigned events"/>
    </event>

    <event name="cancelled">
      <description summary="the user closed the dialog without confirming"/>
      <arg name="reason" type="uint" enum="cancel_reason"/>
    </event>
  </interface>

  <interface name="skarn_portal_dialog_v1" version="1">
    <description summary="a portal dialog client">
      Created by skarn_portal_manager_v1.create_dialog_client. Every toplevel
      the client maps is a transient child of the resolved parent window. The
      client is otherwise an ordinary unprivileged client.

      Destroying this object ends the parent relationship (the client's
      windows become ordinary windows) but does not disconnect the client,
      which goes away when its process exits.
    </description>

    <request name="destroy" type="destructor">
      <description summary="forget the parent relationship"/>
    </request>

    <event name="parent">
      <description summary="the parent Skarn resolved">
        Sent exactly once, right after creation. found is 1 when
        parent_window named a live window, else 0. app_id is that window's
        application id (for an X11 window its WM_CLASS class, else its
        instance), empty when unknown.
      </description>
      <arg name="found" type="uint"/>
      <arg name="app_id" type="string"/>
    </event>

    <event name="parent_closed">
      <description summary="the parent window went away">
        The parent window was closed or unmapped for good. The dialog client's
        windows are now ordinary windows; the portal ends the request (response
        2) and terminates the dialog process.
      </description>
    </event>
  </interface>
</protocol>
```

### 3.3 Compile check and the exact Cargo setup that worked

#### 3.3.1 What was run

Scratch workspace `scratchpad/design/scratch-contract/` (offline, Skarn's `Cargo.lock` as the seed):

| Member | Purpose |
|--------|---------|
| `protocols/` | `skarn-protocols` exactly as M1.1 commits it (files below) |
| `check-server/` | server side through Smithay only: `smithay = { version = "0.7.0", default-features = false, features = ["wayland_frontend"] }` + `skarn-protocols` `["server"]`; every `GlobalDispatch`/`Dispatch` impl uses `smithay::reexports::wayland_server`, and `Request::CreateWorkspaceSource { source }` is passed into `fn init_source<D>(data_init: &mut DataInit<'_, D>, id: New<smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1>, …)` |
| `check-client/` | client side: `wayland-client = "0.31.15"`, `wayland-protocols = { version = "0.32.13", features = ["client", "staging"] }`, `skarn-protocols` `["client"]`; every event handled, every request sent |
| `roundtrip/` | binary running both over socketpairs (Smithay `Display`) with assertions |
| `m63-draft/` | the optional M6.3 addition (Appendix A, added by the critic): the §3.2 file plus `skarn_screenshot_manager_v1` and `skarn_color_picker_v1`, all version 1. `tests/versions.rs` runs server and client over a socketpair and asserts that every object created through either global is version 1 and that `picked` arrives — and, for comparison, that the superseded draft's version-2 manager creates a version-2 `ext_image_capture_source_v1` (that interface's maximum is 1) |
| `v2-draft/` | superseded M6.3 draft (every interface bumped to version 2); kept only as the comparison case of `m63-draft` |

```sh
cd scratchpad/design/scratch-contract
CARGO_TARGET_DIR=$PWD/target cargo check --offline -p check-server          # server only   -> ok
CARGO_TARGET_DIR=$PWD/target cargo check --offline -p check-client          # client only   -> ok
CARGO_TARGET_DIR=$PWD/target cargo check --offline --workspace --all-targets # both unified  -> ok
CARGO_TARGET_DIR=$PWD/target cargo run   --offline -p roundtrip             # -> "roundtrip OK"
CARGO_TARGET_DIR=$PWD/target cargo test  --offline -p skarn-protocols --all-features   # M1.1 test -> 1 passed
cargo check -p skarn-protocols --no-default-features [--features server|client]        # each alone -> ok
CARGO_TARGET_DIR=$PWD/target cargo test  --offline -p skarn-protocols-m63-draft        # Appendix A -> 1 passed
cargo tree -p roundtrip -i wayland-protocols@0.32.13   # ONE instance, shared by smithay, skarn-protocols, check-client
```

All of the above were re-run by the critic on the §3.2 file with the changed `reject_reason.unsafe` summary (and
the root-level check below on the Skarn copy with that file); all pass.

Toolchain and resolved versions: rustc/cargo 1.98.1; wayland-scanner 0.31.11, wayland-server 0.31.14,
wayland-client 0.31.15, wayland-backend 0.3.17, wayland-protocols 0.32.13, smithay 0.7.0. `cargo tree -d` shows no
duplicated wayland crate.

Root-level check: the M1.1 root changes below were applied to a copy of the Skarn tree
(`scratchpad/skarn-copy`, from `git archive HEAD`); `cargo check --offline --workspace` compiled
`skarn-protocols` (server) and `skarn`. The lock file gained `skarn-protocols` and `wayland-client` entries (and
cargo re-resolved `libredox` 0.1.23 → 0.1.25; harmless, commit it with M1.1).

#### 3.3.2 `protocols/Cargo.toml`

```toml
[package]
name = "skarn-protocols"
version = "0.1.0"
edition = "2021"
license = "MIT"
publish = false
description = "Skarn's private Wayland protocols (skarn_portal_v1)"

[features]
server = ["dep:wayland-server", "wayland-protocols/server"]
client = ["dep:wayland-client", "wayland-protocols/client"]

[dependencies]
bitflags = "2"
wayland-backend = "0.3.17"
wayland-scanner = "0.31.11"
wayland-server = { version = "0.31.14", optional = true }   # the crate Smithay 0.7 re-exports
wayland-client = { version = "0.31.15", optional = true }
wayland-protocols = { version = "0.32.13", features = ["staging"] }   # same crate instance as Smithay's

[dev-dependencies]
wayland-server = "0.31.14"
wayland-client = "0.31.15"
wayland-protocols = { version = "0.32.13", features = ["staging", "server", "client"] }

[[test]]
name = "roundtrip"
required-features = ["server", "client"]
```

The version requirements are semver-compatible with Smithay 0.7's (`wayland-server 0.31.9+`,
`wayland-protocols 0.32.8+`), so Cargo resolves one crate instance of each: the generated server code and
`smithay::reexports` name the same types. Never pin a different minor.

#### 3.3.3 `protocols/build.rs` and `protocols/src/lib.rs`

```rust
// build.rs
fn main() {
    // wayland-scanner reads the XML inside a proc macro, which cargo does not track: without
    // this line an edited XML does not rebuild the bindings.
    println!("cargo:rerun-if-changed=protocols");
}
```

```rust
// src/lib.rs
//! Skarn's private Wayland protocols.
#![forbid(unsafe_code)]

/// Crate-private copy of wayland-protocols' `wayland_protocol!` macro (it is not exported).
macro_rules! skarn_protocol {
    ($path:expr, [$($imports:path),*]) => {
        #[cfg(feature = "client")]
        pub use self::generated::client;
        #[cfg(feature = "server")]
        pub use self::generated::server;

        mod generated {
            #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
            #![allow(non_upper_case_globals, non_snake_case, unused_imports)]
            #![allow(missing_docs, clippy::all)]

            #[cfg(feature = "client")]
            pub mod client {
                //! Client-side API of this protocol
                use wayland_client;
                use wayland_client::protocol::*;
                $(use $imports::{client::*};)*
                pub mod __interfaces {
                    use wayland_client::protocol::__interfaces::*;
                    $(use $imports::{client::__interfaces::*};)*
                    wayland_scanner::generate_interfaces!($path);
                }
                use self::__interfaces::*;
                wayland_scanner::generate_client_code!($path);
            }

            #[cfg(feature = "server")]
            pub mod server {
                //! Server-side API of this protocol
                use wayland_server;
                use wayland_server::protocol::*;
                $(use $imports::{server::*};)*
                pub mod __interfaces {
                    use wayland_server::protocol::__interfaces::*;
                    $(use $imports::{server::__interfaces::*};)*
                    wayland_scanner::generate_interfaces!($path);
                }
                use self::__interfaces::*;
                wayland_scanner::generate_server_code!($path);
            }
        }
    };
}

/// `skarn_portal_v1`: the link between Skarn and xdg-desktop-portal-skarn.
pub mod portal {
    pub mod v1 {
        skarn_protocol!(
            "protocols/skarn-portal-v1.xml",
            [wayland_protocols::ext::image_capture_source::v1]
        );
    }
}
```

Only `ext::image_capture_source::v1` is imported: the final XML references no other external interface
(02 §3.1 also imported `ext::foreign_toplevel_list::v1`, which the string-based protocol no longer needs).
`protocols/tests/roundtrip.rs` is the file of the same name in the scratch crate (privileged/regular visibility,
workspace-source `new_id`, fd passing, nullable strings).

#### 3.3.4 Consumers

```toml
# root Cargo.toml (M1.1) — tested on the scratch copy
[dependencies]
skarn-protocols = { path = "protocols", features = ["server"] }

[workspace]
members = ["protocols"]          # M2.3 appends "portal", M5.3 appends "file-chooser"
resolver = "2"

# portal/Cargo.toml (M2.3)
skarn-protocols = { path = "../protocols", features = ["client"] }
wayland-client = "0.31.15"
wayland-protocols = { version = "0.32.13", features = ["client", "staging", "unstable"] }
```

Paths used in code: server `skarn_protocols::portal::v1::server::{skarn_portal_manager_v1::SkarnPortalManagerV1, …}`;
client `skarn_protocols::portal::v1::client::…`. Generated names used by the contract: `Capability`,
`DialogFlags`, `skarn_screencast_picker_v1::{SourceType, PersistMode, CancelReason}`,
`skarn_shortcut_v1::RejectReason`, `skarn_shortcuts_dialog_v1::{Mode, RowFlags, CancelReason}`.

#### 3.3.5 Changes against 02 §3.2

The wire format (interfaces, versions, messages, argument names, types, enums and values) is **unchanged**; 02's
runtime probe therefore still applies. Only documentation text changed: the protocol description (sandboxed clients
named, the "names not objects" and "errors versus events" paragraphs), the manager description (later identities and
batches), `capabilities` (value fixed while bound), `output_identity` (make = PNP id, identity semantics),
`export_environment` (XDG_CURRENT_DESKTOP rule), `ready` (frontend restart), `create_workspace_source` (inert without
the capability), `register_shortcut` (1024-grab limit), `create_shortcuts_dialog` (empty `app_name`),
`create_dialog_client` (pointer not blocked), `set_source_types` (exclusivity), `preselect_output` (16 honoured),
`selected_toplevel` (client-area size), `done` (remember 0 without persistence), `reject_reason.unavailable`
summary (grab limit), `deactivated` (clock), `parent_closed` (portal behaviour), and — critic — the
`reject_reason.unsafe` summary (Super, Ctrl or Alt required; Shift alone is not a modifier for this rule, D33).

### 3.4 Versioning

All interfaces are version 1 **and stay version 1.** A `new_id` inherits the version of the object whose request
creates it (wayland-backend 0.3.17 copies it without checking it against the interface, `rs/client_impl/mod.rs`),
and `skarn_portal_manager_v1.create_workspace_source` creates an `ext_image_capture_source_v1`, which only exists in
version 1: a version-2 manager would hand out version-2 sources (shown at runtime by
`scratch-contract/m63-draft/tests/versions.rs`). Every interface the manager creates inherits its version too, so
none of them can be bumped either. **Additions come as new portal-only globals** (same `can_view` rule as the
manager) whose requests create new interfaces, or version-1 objects of existing ones; the portal detects a feature
by the global's presence in the registry. The only planned addition is the optional M6.3
`skarn_screenshot_manager_v1` (Appendix A). The capability bits of the manager (D15) keep describing what the v1
requests do.

---

## 4. JSON IPC between the portal and `skarn-file-chooser` (IPC version 1)

One schema, owned by the chooser crate (`file-chooser/src/ipc.rs`, exported as `skarn_file_chooser::ipc` by the
library target with no default features); the portal builds and parses exactly these types. It is 04 §4.2–4.3 with
the process contract and validation rules below.

### 4.1 Process contract

| Aspect | Contract |
|--------|----------|
| Binary | `$SKARN_FILE_CHOOSER`, else `<dir of the portal's current_exe>/skarn-file-chooser`, else `$SKARN_LIBEXECDIR/skarn-file-chooser` (D54). Not found → response 2. |
| argv | `skarn-file-chooser`, no arguments. (`--request FILE\|-`, `--check`, `--version` exist for standalone tests, 04 §4.6.) |
| fd 0 (stdin) | Pipe. The portal writes one compact JSON request + `\n` (≤ 4 MiB) and closes it. The chooser reads to EOF. |
| fd 1 (stdout) | Pipe. The chooser writes **exactly one line**: compact JSON response + `\n`. Nothing else is ever written to stdout. |
| fd 2 (stderr) | Inherited from the portal (ends in Skarn's log). Filter `SKARN_FILE_CHOOSER_LOG`, default `warn,skarn_file_chooser=info` (D43). |
| fd 3 | Dialog path only: the chooser end of the socketpair given to `create_dialog_client`, installed with `dup2(fd, 3)` in `pre_exec` (if it already is fd 3, clear `FD_CLOEXEC` instead). No other fd is inherited: the same `pre_exec` calls `libc::close_range(4, u32::MAX, libc::CLOSE_RANGE_CLOEXEC)` (Linux ≥ 5.11, glibc ≥ 2.34; rustix 1.1 has no wrapper, so the portal adds `libc = "0.2"`; the CLOEXEC flag keeps std's exec-error pipe working), so GBM dma-buf, PipeWire and D-Bus fds reach the chooser whatever flags third-party libraries opened them with. The fallback path runs the same call with 3 instead of 4. |
| Environment | The portal's environment (`HOME`, `LANG`, `XDG_*`, …). Dialog path: `WAYLAND_SOCKET=3` set, `WAYLAND_DISPLAY` removed. Fallback path (no `dialog_clients` capability or no manager): `WAYLAND_DISPLAY` inherited, no `WAYLAND_SOCKET`. |
| cwd | `$HOME` |
| Process | Own process group (`process_group(0)`); `prctl(PR_SET_PDEATHSIG, SIGTERM)` in `pre_exec`; spawned from the portal's runtime (main) thread, because the death signal follows the spawning thread; `kill_on_drop(true)`. |
| Parent info | The portal sends `create_dialog_client` and waits ≤ 1 s for `parent(found, app_id)` before spawning; `app_id` goes into `context.parent_app_id`. |
| Concurrency | ≤ 16 live choosers per portal; beyond → the method returns 2 (logged). |
| Timeout | None (the frontend calls with `G_MAXINT`). |
| Result | **The first complete stdout line wins.** The portal may reply as soon as it arrives; it still reaps the child. EOF without a line → response 2 (exit status or signal logged). Output beyond 16 MiB → response 2. |
| Cancel | Frontend `Request.Close` or session cancel → SIGTERM to the process group, SIGKILL after 1 s, method returns `(1, {})`. `skarn_portal_dialog_v1.parent_closed` → same kill, method returns `(2, {})` — unless the response line was already read, in which case that result is returned (the first complete line wins). |
| SIGTERM in the chooser | No handler (default action): the process ends, writes nothing, persists no state. |
| Threads in the chooser | `WAYLAND_SOCKET` is consumed by winit/wayland-client `connect_to_env` inside `iced::application(..).run()`, which calls `env::remove_var`; threads started before it (the font prewarm) must be pure Rust (std's env lock), never calling libc `getenv`/`setenv` directly. |

**Exit codes** (the portal logs them; only the stdout line decides the reply):

| Code | Meaning | stdout |
|------|---------|--------|
| 0 | a response line was written (response 0, 1 or 2) | 1 line |
| 1 | the request was unreadable/invalid (JSON syntax or type error, `version` ≠ 1, fatal sanitising error) | 1 line, response 2 with `error` (best effort) |
| 2 | the UI could not start: neither `WAYLAND_SOCKET` nor `WAYLAND_DISPLAY`, or `iced::Error` | 1 line, response 2 |
| 3 | stdout could not be written (EPIPE: the portal died) | none |
| 101 | panic; the panic hook writes a response-2 line first if none was written | usually 1 line |
| signal | SIGTERM from the portal (cancel) | none |

### 4.2 Request (stdin)

Top level:

| Field | JSON type | Required | Meaning |
|-------|-----------|----------|---------|
| `version` | number | yes | IPC version, must be `1` (else response 2, exit 1) |
| `kind` | `"open_file"` \| `"save_file"` \| `"save_files"` | yes | the impl method |
| `handle` | string | no (`""`) | impl Request object path; logging only |
| `app_id` | string | no (`""`) | requesting app (`""` for host apps); per-app memory key |
| `parent_window` | string | no (`""`) | logging only (Skarn does the parenting) |
| `title` | string | no (`""`) | window title; empty → "Open File" / "Select Folder" / "Save File" / "Save Files" |
| `options` | object | no (`{}`) | the D-Bus options, same key names (below) |
| `context` | object | no (`{}`) | portal-computed context (below) |

`options` (every key optional; a key the portal does not know is dropped, never forwarded untyped):

| Key | D-Bus | JSON | Methods | Semantics |
|-----|-------|------|---------|-----------|
| `accept_label` | `s` | string | all | mnemonic `_` kept; the chooser strips it (`__` → `_`) |
| `modal` | `b` | bool | all | informational; modality is Skarn's: the portal passes it as the `modal` flag of `create_dialog_client`, **absent = true** (the D-Bus default) |
| `multiple` | `b` | bool | open_file | several files may be chosen |
| `directory` | `b` | bool | open_file | choose folders |
| `filters` | `a(sa(us))` | `[[name, [[kind, pattern], …]], …]` | open_file, save_file | `kind` 0 = glob, 1 = MIME type |
| `current_filter` | `(sa(us))` | `[name, [[kind, pattern], …]]` | open_file, save_file | with non-empty `filters` it equals one of them; with empty `filters` it applies unconditionally |
| `choices` | `a(ssa(ss)s)` | `[[id, label, [[option_id, option_label], …], initial], …]` | all | empty option list = boolean checkbox, `initial` `"true"`/`"false"`/`""` |
| `current_name` | `s` | string | save_file | suggested name (ignored for save_files) |
| `current_folder` | `ay` | FsPath | all | initial folder |
| `current_file` | `ay` | FsPath | save_file | existing file to save over |
| `files` | `aay` | `[FsPath, …]` | save_files | names to save, in order |

**FsPath**: a D-Bus `ay` without its trailing NUL — a JSON string when the bytes are UTF-8, otherwise a JSON array
of byte values (0–255). Readers accept either form.

`context`:

| Key | JSON | Meaning |
|-----|------|---------|
| `parent_app_id` | string | `app_id` from `skarn_portal_dialog_v1.parent` (X11: WM_CLASS class); absent/empty when unknown. Per-app memory key when `app_id` is empty. |

**Sanitising in the chooser** (clamp and log, never fatal): stdin ≤ 4 MiB; `title` ≤ 512 bytes; `accept_label` ≤ 128;
≤ 128 filters, ≤ 256 patterns each, pattern ≤ 256 bytes, filter name ≤ 256; ≤ 32 choices, ≤ 256 options each,
labels ≤ 256; `current_name` ≤ 1024; paths ≤ 4096; `files` ≤ 10 000 names of ≤ 255 bytes. Display strings get
C0/C1 controls and bidi overrides (U+202A–202E, U+2066–2069) replaced by U+FFFD; ids and file names are never
rewritten; a `files` name containing `/` or equal to `.`/`..` is replaced by its last component, and if that is
empty the request fails with response 2 (`"invalid file name"`); empty patterns and unknown pattern kinds are dropped.

### 4.3 Response (stdout, one line)

| Field | JSON type | Presence | Meaning |
|-------|-----------|----------|---------|
| `version` | number | always | `1` |
| `response` | number | always | the D-Bus `u`: 0 success, 1 cancelled by the user, 2 other/error |
| `results` | object | when non-empty | keys below; omitted for 1 and 2 |
| `error` | string | response 2 only | human-readable, for the portal's log |

`results`:

| Key | JSON | D-Bus | Guarantee from the chooser |
|-----|------|-------|----------------------------|
| `uris` | array of strings | `as` | `file:///…` URIs percent-encoded from the raw bytes (GLib `g_filename_to_uri` compatible); open_file 1..n (exactly 1 unless `multiple`), save_file exactly 1, save_files exactly `files.len()` in `files` order (unique names already applied) |
| `choices` | `[[id, value], …]` | `a(ss)` | present iff the request had choices; every id once, request order; value = option id or `"true"`/`"false"` |
| `current_filter` | `[name, [[kind, pattern], …]]` | `(sa(us))` | present iff `filters` or `current_filter` was given; the selected tuple exactly as received |
| `writable` | bool | `b` | open_file success only; always `true` in v1 (no read-only checkbox, D46) |

The chooser only returns paths the user confirmed (default button, Enter, row activation, prompt answer), asks before
replacing an existing file (Enter = Replace, D48), and resolves save_files conflicts (Replace / Keep both).

### 4.4 Portal side: D-Bus ↔ JSON

Request: every option the frontend forwarded is copied under its own name with the type mapping above (`ay`: strip
one trailing NUL → `FsPath`). `current_filter` is passed through unchanged (the frontend already validated it). The
portal adds `handle`, `app_id`, `parent_window`, `title` and `context.parent_app_id`.

Response validation before replying (03 §10.2, adapted):

| Item | Rule |
|------|------|
| `response` | 0/1/2 as given; anything else, bad JSON or no line → 2 |
| `uris` | each must parse as a URL with scheme `file`, empty or `localhost` host, and an absolute `to_file_path()`; invalid entries dropped (log scheme and length only). open_file without `multiple`: keep the first; save_file: exactly 1 else 2; save_files: exactly `files.len()` else 2; response 0 with no valid URI → 2 |
| `choices` | each pair must name a requested choice and one of its option ids (`"true"`/`"false"` for booleans); others dropped |
| `current_filter` | must equal one of the request's `filters` entries or its `current_filter`; the portal replies with **its own copy**; no match → key omitted |
| `writable` | open_file only, forwarded as `b` |

Replies: open_file `(0, {uris, choices?, current_filter?, writable?})`; save_file `(0, {uris[1], choices?, current_filter?})`;
save_files `(0, {uris[n], choices?})`; non-zero responses carry an empty `a{sv}` (the frontend adds `uris: []`).

### 4.5 Examples

```json
{"version":1,"kind":"open_file","handle":"/org/freedesktop/portal/desktop/request/1_73/gtk3829","app_id":"","parent_window":"wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv","title":"Open Images","options":{"accept_label":"_Open","modal":true,"multiple":true,"filters":[["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],["All files",[[0,"*"]]]],"current_filter":["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],"choices":[["encoding","Encoding",[["utf8","Unicode (UTF-8)"],["latin15","Western"]],"latin15"],["reencode","Reencode",[],"false"]],"current_folder":"/mnt/HDD/Pictures"},"context":{"parent_app_id":"org.gnome.Loupe"}}
{"version":1,"kind":"save_files","title":"Export","options":{"current_folder":"/home/u","files":["report.pdf",[100,97,116,97,255,46,98,105,110]]}}
{"version":1,"kind":"open_file"}
```

```json
{"version":1,"response":0,"results":{"uris":["file:///mnt/HDD/Pictures/a%20b.png"],"choices":[["encoding","utf8"],["reencode","true"]],"current_filter":["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],"writable":true}}
{"version":1,"response":1}
{"version":1,"response":2,"error":"invalid request: missing field `kind` at line 1 column 14"}
```

### 4.6 Rust types (`file-chooser/src/ipc.rs`)

```rust
pub const IPC_VERSION: u32 = 1;

/// D-Bus `(sa(us))`: (user-visible name, [(0 = glob | 1 = MIME type, pattern)]).
pub type Filter = (String, Vec<(u32, String)>);
/// D-Bus `(ssa(ss)s)`: (id, label, [(option id, option label)], initial option id or "").
pub type Choice = (String, String, Vec<(String, String)>, String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind { OpenFile, SaveFile, SaveFiles }

/// A D-Bus `ay` path/name without its trailing NUL: a JSON string when UTF-8, else an array of bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FsPath { Utf8(String), Bytes(Vec<u8>) }
impl FsPath {
    pub fn from_dbus(bytes: Vec<u8>) -> FsPath;             // strips one trailing NUL
    pub fn to_os_string(&self) -> std::ffi::OsString;       // lossless
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub accept_label: Option<String>,
    pub modal: Option<bool>,
    pub multiple: Option<bool>,
    pub directory: Option<bool>,
    pub filters: Option<Vec<Filter>>,
    pub current_filter: Option<Filter>,
    pub choices: Option<Vec<Choice>>,
    pub current_name: Option<String>,
    pub current_folder: Option<FsPath>,
    pub current_file: Option<FsPath>,
    pub files: Option<Vec<FsPath>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Context { pub parent_app_id: Option<String> }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,
    pub kind: RequestKind,
    #[serde(default)] pub handle: String,
    #[serde(default)] pub app_id: String,
    #[serde(default)] pub parent_window: String,
    #[serde(default)] pub title: String,
    #[serde(default)] pub options: Options,
    #[serde(default)] pub context: Context,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub version: u32,
    pub response: u32,                                   // 0, 1, 2
    #[serde(default, skip_serializing_if = "Results::is_empty")]
    pub results: Results,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Results {
    #[serde(skip_serializing_if = "Option::is_none")] pub uris: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")] pub choices: Option<Vec<(String, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")] pub current_filter: Option<Filter>,
    #[serde(skip_serializing_if = "Option::is_none")] pub writable: Option<bool>,
}
```

No `deny_unknown_fields` anywhere: newer portals keep working with older choosers and vice versa. A golden-file test
in `file-chooser/tests/ipc.rs` pins the examples of §4.5; the portal's private-bus tests use fake choosers
(`portal/tests/fixtures/chooser-*.sh`) that print these exact lines.

---

## 5. Packaging, install layout and runtime environment

### 5.1 Workspace and crates

| Crate (package name) | Path | Targets | Edition / rust-version | Key dependencies | Created by |
|----------------------|------|---------|------------------------|------------------|------------|
| `skarn` | `.` | bin `skarn`, example `capture-probe` | 2021 / 1.80 (unchanged) | smithay 0.7.0, `skarn-protocols` `["server"]` | exists; M1.1 adds the workspace |
| `skarn-protocols` | `protocols/` | lib, test `roundtrip`, example `portal-probe` (M2.2) | 2021 | wayland-scanner 0.31.11, wayland-server 0.31.14 / wayland-client 0.31.15 (optional), wayland-protocols 0.32.13 | M1.1 |
| `xdg-desktop-portal-skarn` | `portal/` | bin, examples `screencast`/`shortcuts`/`file_chooser` (ashpd dev-dep), tests | 2024 / 1.87 | `skarn-protocols` `["client"]`, `skarn-file-chooser` (no default features), zbus 5.19 (`tokio`), tokio 1, pipewire 0.10.1 (`v0_3_49`), gbm 0.18 (no default features), calloop 0.14 + calloop-wayland-source 0.4, wayland-protocols `client,staging,unstable` | M2.3 |
| `skarn-file-chooser` | `file-chooser/` | lib `skarn_file_chooser` (`pub mod ipc;` only, serde), bin (feature `ui`, default) | 2021 / 1.88 | iced 0.14 (`tiny-skia, wayland, svg, image-without-codecs, advanced, thread-pool, crisp`), roxmltree 0.21 (KDE places), freedesktop-icons 0.4, glob, dirs, chrono, rustix, toml, image (png) | M5.3 |

Final root `Cargo.toml` additions (M1.1, M2.3, M5.3):

```toml
[dependencies]
skarn-protocols = { path = "protocols", features = ["server"] }

[workspace]
members = ["protocols", "portal", "file-chooser"]   # the root package is a member implicitly
resolver = "2"
# no default-members: `cargo build` builds Skarn only (no PipeWire/libclang needed);
# `cargo build --workspace` builds everything into target/<profile>/ side by side.

[profile.dev.package.iced_tiny_skia]
opt-level = 3
[profile.dev.package.iced_graphics]
opt-level = 3
```

Building the whole workspace needs a toolchain ≥ 1.88, libclang and the libpipewire-0.3 headers (portal). The
`.cargo/config.toml` `target-cpu=native` applies to all crates (packagers remove it, as today). Member manifests
carry no `[profile.*]` sections (Cargo ignores them in a workspace; 04's prototype had one): the root profiles (fat
LTO, `debug = 1`) apply to every binary.

### 5.2 Install layout

| Installed path (Makefile defaults `PREFIX=/usr/local`) | Source | Mode |
|--------------------------------------------------------|--------|------|
| `$(BINDIR)/skarn` | `target/release/skarn` | 755 |
| `$(LIBEXECDIR)/skarn/xdg-desktop-portal-skarn` | `target/release/xdg-desktop-portal-skarn` | 755 |
| `$(LIBEXECDIR)/skarn/skarn-file-chooser` | `target/release/skarn-file-chooser` | 755 |
| `$(DATADIR)/xdg-desktop-portal/portals/skarn.portal` | `data/skarn.portal` | 644 |
| `$(DATADIR)/xdg-desktop-portal/skarn-portals.conf` | `data/skarn-portals.conf` | 644 |
| `$(DATADIR)/wayland-sessions/skarn.desktop` | `data/skarn.desktop` | 644 |
| `$(DATADIR)/applications/skarn-file-chooser.desktop` | `data/skarn-file-chooser.desktop` | 644 |

Not installed: any D-Bus `.service` file, any systemd unit (D55). Arch-style packages use
`PREFIX=/usr LIBEXECDIR=/usr/lib`, Fedora/Debian-style `LIBEXECDIR=/usr/libexec`. `/usr/local/share` is in the default
`XDG_DATA_DIRS`, so a `/usr/local` install is found by xdg-desktop-portal (03 F1).

`SKARN_LIBEXECDIR` is read at **compile time** with
`option_env!("SKARN_LIBEXECDIR").unwrap_or("/usr/lib/skarn")` in `src/portal/supervisor.rs` (Skarn) and
`portal/src/paths.rs` (portal); the Makefile exports `SKARN_LIBEXECDIR=$(LIBEXECDIR)/skarn` for the build.
`option_env!` is tracked by cargo, so no build script is involved.

### 5.3 Binary lookup (D54)

| Who looks | Order (first existing executable wins; `PATH` never) |
|-----------|---------------------------------------------------|
| Skarn → portal | 1. `$SKARN_PORTAL` · 2. `<dir of current_exe>/xdg-desktop-portal-skarn` · 3. `$SKARN_LIBEXECDIR/xdg-desktop-portal-skarn` |
| portal → chooser | 1. `$SKARN_FILE_CHOOSER` · 2. `<dir of current_exe>/skarn-file-chooser` · 3. `$SKARN_LIBEXECDIR/skarn-file-chooser` |

A dev tree finds both helpers in `target/<profile>/` through step 2; an installed portal finds its sibling chooser in
`$(LIBEXECDIR)/skarn/` through step 2 as well. A missing portal binary puts the supervisor in `Failed` at once (warn,
environment fallback, startup gate released); a missing chooser makes the FileChooser method return 2.

### 5.4 Data files

`data/skarn.portal` (no `UseIn`, which is deprecated):

```ini
[portal]
DBusName=org.freedesktop.impl.portal.desktop.skarn
Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;org.freedesktop.impl.portal.FileChooser;
```

`data/skarn-portals.conf`:

```ini
[preferred]
default=gtk
org.freedesktop.impl.portal.ScreenCast=skarn
org.freedesktop.impl.portal.GlobalShortcuts=skarn
org.freedesktop.impl.portal.FileChooser=skarn
# xdg-desktop-portal-gtk implements neither Screenshot nor RemoteDesktop. If M6.3 is built, add
# org.freedesktop.impl.portal.Screenshot=skarn here and to skarn.portal's Interfaces.
# A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.
```

`data/skarn.desktop` (session entry; display managers export `XDG_CURRENT_DESKTOP` from `DesktopNames`):

```ini
[Desktop Entry]
Type=Application
Name=Skarn
Comment=KMS/DRM-only Wayland compositor
Exec=skarn
DesktopNames=skarn
```

`data/skarn-file-chooser.desktop` (only for the titlebar icon lookup by app id `skarn-file-chooser`):

```ini
[Desktop Entry]
Type=Application
Name=File Chooser
Comment=File dialog of xdg-desktop-portal-skarn
Exec=skarn-file-chooser
Icon=system-file-manager
NoDisplay=true
StartupWMClass=skarn-file-chooser
```

### 5.5 Why no D-Bus service file and no systemd unit

The backend is only useful with the privileged socket Skarn hands down; an activatable service would start an
unprivileged instance (no picker, no capture consent path) or race the real one for the name. Without a service file
the frontend finds no owner until Skarn's portal claims the name; a frontend that started earlier is restarted by the
portal (D38). The frontend (`xdg-desktop-portal`) and `xdg-desktop-portal-gtk` keep their own distro-provided
activation.

### 5.6 `Makefile` (repository root, created by M2.5, extended by M5.13)

```make
PREFIX           ?= /usr/local
BINDIR           ?= $(PREFIX)/bin
LIBEXECDIR       ?= $(PREFIX)/lib
DATADIR          ?= $(PREFIX)/share
SKARN_LIBEXECDIR ?= $(LIBEXECDIR)/skarn
CARGO            ?= cargo

build:
	SKARN_LIBEXECDIR=$(SKARN_LIBEXECDIR) $(CARGO) build --release --workspace

install: build
	install -Dm755 target/release/skarn                    $(DESTDIR)$(BINDIR)/skarn
	install -Dm755 target/release/xdg-desktop-portal-skarn $(DESTDIR)$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn
	install -Dm755 target/release/skarn-file-chooser       $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-file-chooser
	install -Dm644 data/skarn.portal               $(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf         $(DESTDIR)$(DATADIR)/xdg-desktop-portal/skarn-portals.conf
	install -Dm644 data/skarn.desktop              $(DESTDIR)$(DATADIR)/wayland-sessions/skarn.desktop
	install -Dm644 data/skarn-file-chooser.desktop $(DESTDIR)$(DATADIR)/applications/skarn-file-chooser.desktop

install-user:   # development: routing files only, no root (xdg-desktop-portal reads $XDG_DATA_HOME)
	install -Dm644 data/skarn.portal       $(HOME)/.local/share/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf $(HOME)/.local/share/xdg-desktop-portal/skarn-portals.conf

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/skarn $(DESTDIR)$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn \
	      $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-file-chooser \
	      $(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/skarn.portal \
	      $(DESTDIR)$(DATADIR)/xdg-desktop-portal/skarn-portals.conf \
	      $(DESTDIR)$(DATADIR)/wayland-sessions/skarn.desktop \
	      $(DESTDIR)$(DATADIR)/applications/skarn-file-chooser.desktop
	-rmdir $(DESTDIR)$(SKARN_LIBEXECDIR)

check:
	$(CARGO) test --workspace

.PHONY: build install install-user uninstall check
```

(M2.5 writes it without the chooser lines; M5.13 adds them.)

### 5.7 Environment variables

**Read by Skarn**

| Variable | Effect | Package |
|----------|--------|---------|
| `SKARN_PORTAL=/path` | portal binary override (development) | M2.1 |
| `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` | development: `Regular` clients may also bind `skarn_portal_manager_v1`; `error!` on every such bind (D5) | M2.2 |
| `SKARN_DEBUG_THUMBNAILS=1` | thumbnail strip overlay | M3.3 |
| `XDG_CURRENT_DESKTOP` (inherited) | kept if one entry is `skarn` (D37) | M2.1 |
| `SKARN_LIBEXECDIR` (**build time**) | helper directory, default `/usr/lib/skarn` | M2.1 |

**Given by Skarn to the portal** (spawn, 02 §2.3): Skarn's environment with `DISPLAY` removed, then `child_env()`
(`XCURSOR_THEME`/`XCURSOR_SIZE` when configured, `DISPLAY` when XWayland is ready, `XDG_CURRENT_DESKTOP`,
`XDG_SESSION_DESKTOP=skarn`, `XDG_SESSION_TYPE=wayland`), plus `WAYLAND_SOCKET=<fd>` (the privileged connection).
`WAYLAND_DISPLAY` stays set (used only for the chooser fallback and `--dev`). stdin/stdout `/dev/null`, stderr
inherited (Skarn's log pipe), own process group. Spawned on the main thread only.

**Read by the portal**

| Variable | Effect | Package |
|----------|--------|---------|
| `WAYLAND_SOCKET` | required (consumed first thing, D42); absent without `--dev` → exit 1 | M2.3 |
| `SKARN_PORTAL_LOG` | log filter, default `info,xdg_desktop_portal_skarn=debug` (D43) | M2.3 |
| `SKARN_PORTAL_LOG_STDERR=1` | also log to stderr when it is not a TTY | M2.3 |
| `SKARN_PORTAL_AUTOPICK=<connector>\|first` | development, **debug builds only** (release builds ignore it with one `warn!`): Start skips the picker and shares that output (D31) | M2.10 |
| `SKARN_PORTAL_FORCE_SHM=1` | never announce dma-buf formats | M2.9 |
| `SKARN_PORTAL_TEST_FAIL_IMPORT=1` | test: fail the linux-dmabuf import to exercise the shm fallback | M2.9 |
| `SKARN_PORTAL_MAX_FPS=N` | cap the announced `maxFramerate` (default: refresh, ≤ 240) | M2.8 |
| `SKARN_PORTAL_NO_METADATA=1` | never advertise Metadata cursor mode | M6.2 |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | skip the stale-frontend restart | M2.5 |
| `SKARN_FILE_CHOOSER=/abs/path` | chooser override | M5.12 |
| `PIPEWIRE_DEBUG` | libpipewire's own logging | — |

**Given by the portal to the chooser**: §4.1 (dialog path `WAYLAND_SOCKET=3` without `WAYLAND_DISPLAY`; fallback
`WAYLAND_DISPLAY`).

**Read by the chooser**

| Variable | Effect |
|----------|--------|
| `WAYLAND_SOCKET` / `WAYLAND_DISPLAY` | connection (one must exist, else exit 2) |
| `SKARN_FILE_CHOOSER_LOG` | log filter, default `warn,skarn_file_chooser=info` |
| `SKARN_FC_TRACE_STARTUP=1` | log process start → first frame (M5.13) |
| `ICED_BACKEND` | only with the opt-in `gpu` feature |
| `XDG_CONFIG_HOME` | Skarn's `config.toml` (`[decorations]`), `gtk-3.0/bookmarks` |
| `XDG_DATA_HOME` | KDE `user-places.xbel`; `XDG_DATA_DIRS`: MIME database, icon themes |
| `XDG_STATE_HOME` | `skarn/file-chooser.json` (per-app memory) |

### 5.8 Portal lifecycle summary

**Supervisor** (Skarn, M2.1; 02 §2.3 with D39/D40): `Idle` (before `start_portal()`; config changes are only
recorded) · `Disabled` (`[general] portal = false`) · `Running { child, pidfd, client, started, term_sent }` ·
`Backoff { timer }` · `Failed` (with the exit code that caused it: 3 suppresses the environment fallback, D36). Spawn: `UnixStream::pair()` (CLOEXEC) →
`make_ping()` → `insert_client(server_end, ClientState { role: Portal, disconnect: Some(ping), program })` → clear
CLOEXEC on the child end → `Command` (env above) → drop the child end → `pidfd_open` in calloop. Wayland disconnect
without exit → SIGTERM, SIGKILL after 2 s. Exit → policy D40. Config reload toggles `portal`. Compositor exit →
SIGTERM, no wait.

**Portal startup** (M2.3–M2.6; 03 §3.2 reordered by D42/D36):

1. Parse the CLI (no thread exists yet).
2. `wayland_client::Connection::connect_to_env()` (consumes and removes `WAYLAND_SOCKET`). Missing: `--dev` →
   `WAYLAND_DISPLAY`; else exit 1.
3. Logging (`SKARN_PORTAL_LOG`, journald `xdg-desktop-portal-skarn`, daily file
   `$XDG_STATE_HOME/skarn/portal.<date>.log`), panic hook.
4. Registry roundtrip; bind the globals of 03 §8.1; second roundtrip → `capabilities`, identities, first environment
   batch, outputs/xdg-output, toplevels.
5. Capabilities (D15/§2.10); `pw::init()`; spawn the media thread with the connection.
6. tokio current-thread runtime: session bus (fail → exit 2) → apply the first environment batch → serve
   ScreenCast/GlobalShortcuts/FileChooser at `/org/freedesktop/portal/desktop` → `RequestName(DoNotQueue)` (5 × 500 ms
   retries, then exit 3) → `Session.Closed` for the paths in `$XDG_RUNTIME_DIR/xdg-desktop-portal-skarn/sessions` →
   stale-frontend restart (D38: environment or `version` 0, never start time; wait ≤ 1 s for the restart job) →
   `skarn_portal_manager_v1.ready` → sender-owner watcher → serve. Later batches are applied as they arrive.
7. Shutdown on Wayland EOF, SIGTERM/SIGINT or `NameLost` (03 §3.6), exit codes D41.

**Skarn startup order** (M2.1, `src/backend/mod.rs:250-261`): `apply_config` → `apply_input_config` →
`start_xwayland()` → `start_portal()` → `config::watch::install` → `portal.gate.arm(config.general.startup)`
(released by `ready`, 2 s, or `Disabled`/`Failed`).

---

## 6. Work-package graph

### 6.0 Rules, tracks and hot files

* Ids are `M<milestone>.<n>`; the original ids follow in parentheses. A package is done when its acceptance test
  passes, `cargo test` of the touched crates and `cargo clippy` pass, renderer packages keep
  `skarn --test-renderer` green, and every config key it adds is in `config.example.toml`.
* **Four tracks** run side by side; within a track packages are mostly sequential:
  * **C** compositor capture: M1.2–M1.12 → M3.2 → M3.3 → M6.1
  * **U** compositor portal/UI: M1.6 → M2.1 → M2.2 → M3.1 → M3.4 → M3.5 → M3.6/M3.7 → M3.8 → M4.1 → M4.2 → M4.3 → M5.1 → M5.2 → M6.4 (→ M6.3)
  * **P** portal daemon (`portal/`): M2.3 → … → M2.10 → M3.9 → M3.10 → M4.4 → M5.12 → M6.2 → M6.5
  * **F** file chooser (`file-chooser/`): M5.3 → … → M5.11 → M5.13 → M6.6 — **may start right after M1.1**
  Everything hangs off M1.1 (workspace + protocol crate). Tracks P and F only share root `Cargo.toml`
  (`members`), `Makefile` and `data/` with the others.
* **Parallel rule.** Two packages may run at the same time only if they edit no common file, except the
  *append-only* files marked (A) below, where each package adds independent lines and the later merge is a trivial
  rebase. Files marked [H] in the tables are hot.

| Hot file | Packages that edit it (in order) | Kind |
|----------|----------------------------------|------|
| `Cargo.toml` (root) + `Cargo.lock` | M1.1, M1.9, M1.11, M2.3, M3.2, M5.1, M5.3 | (A) one-line deps/members; lock regenerated on merge |
| `src/state.rs` | M1.6, M1.7, M1.12, M2.1, M3.1, M5.1, M5.2 | serialize |
| `src/main.rs` | M1.6, M1.7, M2.1, M3.1, M3.4, M5.1 | (A) for `mod` lines; M3.4's CLI flag serialize |
| `src/input.rs` | M3.5, M4.2, M6.4 | serialize |
| `src/shell.rs` | M1.7, M3.5, M5.2 | serialize |
| `src/xwayland.rs` | M1.7, M2.1 | serialize |
| `src/backend/mod.rs` | M1.7, M2.1, M4.2 | serialize |
| `src/backend/apply.rs` | M1.6, M2.1 | serialize |
| `src/backend/surface.rs` | M1.10, M3.1 | serialize |
| `src/backend/render_elements.rs` | M1.5, M3.1, M5.2 | serialize |
| `src/backend/device.rs` | M1.10, M2.2 | serialize |
| `src/render/{mod,frame,selftest,export,texture}.rs` | M1.2 → M1.3 → M1.4 | one lane |
| `src/config/mod.rs`, `config.example.toml` | M1.6, M2.1, M4.1, M4.2, M6.4, M6.7 | serialize |
| `src/decor/mod.rs` | M3.1, M5.2 | serialize |
| `src/hooks.rs` | M1.7, M1.9, M1.10, M2.2, M3.3, M3.7, M3.8, M5.2, M6.4 | (A) |
| `src/backend/overlay.rs` | M3.1, M3.3, M3.5, M6.3, M6.4 | (A) |
| `src/portal/mod.rs` (`capabilities()`, `mod` lines) | M2.1, M2.2, M3.2, M3.6, M3.7, M4.1, M4.3, M5.2, M6.1, M6.3 | (A) one-line flips / `mod` lines after M2.2 |
| `src/portal/protocol.rs` | M2.2, M3.7, M4.2, M4.3, M5.2, M6.3 | serialize |
| `src/capture/mod.rs` | M1.6–M1.12, M3.2, M3.3, M6.1 | track C, serial |
| `src/ui/mod.rs` | M3.1, M3.4, M3.5, M3.7, M4.2, M4.3, M6.3 (M6.4: `mod` line only) | serialize; `mod` lines (A) |
| `portal/src/media/skarn_portal.rs` | M2.6, M2.10, M3.9, M4.4, M5.12, M6.3 | serialize (track P) |
| `portal/src/main.rs`, `portal/src/dbus/mod.rs` | M2.3/M2.4 (create), M2.5 (`dbus/mod.rs`), M2.6 (`main.rs`), M6.3 (`dbus/mod.rs`: serve Screenshot), M6.5 | serialize (M6.3 and M6.5 are not parallel) |
| `portal/src/media/{api,mod}.rs` | M2.4 (`api.rs`: every command/event of §2.10), M2.6 (`mod.rs`), M6.3 (Screenshot/PickColor commands) | serialize (track P) |
| `portal/src/capture/mod.rs`, `portal/src/screencast/start.rs` | M2.7–M2.10, M3.9, M3.10, M6.2 | serialize (track P) |
| `portal/Cargo.toml` | M2.3, M2.10, M5.12, M6.3 | (A) |
| `Makefile`, `data/*` | M2.5, M5.13, M6.3 | serialize |
| `README.md`, `docs/ARCHITECTURE.md` | M6.7 only (docs are consolidated) | — |

### 6.1 M1 — capture protocols work with grim / wl-screenrec-style clients

**Milestone test (human):** on a TTY session — `grim -o <each output> x.png` is correct (HDR output looks SDR,
rotated output upright, fractional 1.5 output at native size); `grim -T <identifier>` (identifier from `lswt`)
captures a window's client area without Skarn's titlebar/border, also when occluded; `capture-probe --output <name>
--dmabuf --frames <30 s worth at the refresh rate>` streams at display rate with and without `--paint-cursors`
(GBM dma-bufs on the advertised device and modifiers, the path the portal uses), and Skarn does no capture work
while the screen is idle — wl-screenrec is only an extra check where VA-API encoding exists (it needs VA-API
encode, which NVIDIA does not provide; `--no-hw` otherwise);
`lswt` lists xdg and X11 windows and follows title changes; a Flatpak `wayland-info` lists none of the capture
globals; `[capture] clients = "portal"` (live reload) hides them from grim too; `skarn --test-renderer` passes;
`cargo test -p skarn-protocols --all-features` passes.

Lanes: `M1.1` ∥ `M1.2→M1.3→M1.4` ∥ `M1.5` ∥ `M1.6→M1.7→M1.8→M1.9`; then `M1.10` (needs M1.4, M1.5, M1.9) ∥
`M1.11`; then `M1.12`.

| Id (orig) | Package | Files | Depends on | Parallel with | Acceptance |
|-----------|---------|-------|------------|---------------|------------|
| M1.1 (WP-U1, W-0, EXT-WORKSPACE) | Cargo workspace + `skarn-protocols` with the final XML | `Cargo.toml` [H], `Cargo.lock` [H], `protocols/{Cargo.toml, build.rs, src/lib.rs, protocols/skarn-portal-v1.xml, tests/roundtrip.rs}` (§3.3) | — | M1.2–M1.8 | `cargo test -p skarn-protocols --all-features` (roundtrip); `cargo build` of Skarn unchanged; `cargo tree -i wayland-protocols` shows one 0.32.13; XML SHA-256 as §3.2 |
| M1.2 (CAP-01) | Growable frame-slot ring | `src/render/{mod,frame,selftest}.rs` [H] | — | M1.1, M1.5, M1.6–M1.9 | unit test `pick_free_slot`; selftest: 32 back-to-back frames grow the ring with correct results; normal session unchanged |
| M1.3 (CAP-02) | Offscreen textures (`Offscreen`/`Bind<VulkanTexture>`, `TargetBacking`, barriers, ExportMem) | `src/render/{texture,offscreen (new),mod,frame,export,format,selftest}.rs` [H] | M1.2 | M1.5, M1.6–M1.9 | selftest: offscreen render → sample into a dma-buf → readback; persistence across two frames with partial damage; `copy_framebuffer` from a texture target |
| M1.4 (CAP-03) | Async readback with `sync_file` | `src/render/{export,texture,mod,selftest}.rs` [H] | M1.3 | M1.5, M1.6–M1.9 | selftest: fd becomes readable, pixels match, `map_texture` does not wait; X/A byte orders |
| M1.5 (CAP-04) | `output_elements_at` + `capture_pointer_elements` (both in render_elements.rs, §2.4) | `src/backend/render_elements.rs` [H] | — | all of M1 before M1.10 | `cargo test`; a session looks unchanged (decorations, fullscreen, HDR) |
| M1.6 (CAP-05 + ClientState of WP-U2) | `src/client.rs`, `wp_security_context_v1`, `[capture]` config, policy, `CaptureState` skeleton | `src/client.rs` (new), `src/state.rs` [H], `src/main.rs` [H], `src/config/mod.rs` [H], `config.example.toml` [H], `src/backend/apply.rs` [H], `src/capture/{mod,policy}.rs` (new) | — | M1.1–M1.5 | policy/config unit tests (incl. `ClientClass::Dialog`); a Flatpak client is logged with role `Sandboxed`; `skarn --check-config config.example.toml` passes |
| M1.7 (CAP-06) | ext-foreign-toplevel-list, `src/hooks.rs`, capture pass | `src/capture/{toplevels (new),mod}.rs`, `src/hooks.rs` (new, A), `src/state.rs` [H], `src/shell.rs` [H], `src/xwayland.rs` [H], `src/backend/mod.rs` [H], `src/main.rs` [H] | M1.6 | M1.2–M1.5 | listing-predicate/sync unit tests; `lswt`: xdg + X11 windows, titles follow, closed windows vanish, nothing before the first buffer |
| M1.8 (CAP-07) | Source managers, `CaptureSource`, `init_source` | `src/capture/{source (new),mod}.rs` | M1.7 | M1.2–M1.5 | `wayland-info` (regular client) lists both source managers; not after `clients = "portal"`; `CaptureSource` unit tests |
| M1.9 (CAP-08) | ext-image-copy-capture layer, `CaptureHandler` (+ `capture_sessions_changed`, §2.4), inert cursor-session stub (§2.4), harness | `src/capture/{protocol,session,geometry,tests}.rs` (new), `src/capture/mod.rs`, `src/hooks.rs` (A, empty `on_capture_sessions_changed`), `Cargo.toml` [H] (dev-deps `wayland-client 0.31.15`, `wayland-protocols` client+staging) | M1.8, M1.1 | M1.2–M1.5 | harness cases 01 §17.2 (constraint order, all errors of 01 §8.4, stopped sessions, mismatches, visibility per role incl. `PortalDialog`, carried damage); a cursor session's capture session is stopped at once; the fake state counts `capture_sessions_changed` on create/stop/destroy; geometry unit tests |
| M1.10 (CAP-09) | Output capture rendering: pipeline, dma-buf + shm, fences, output hook, render device, output removal | `src/capture/{pipeline,render,scene}.rs` (new), `src/capture/mod.rs`, `src/backend/surface.rs` [H], `src/backend/device.rs` [H], `src/hooks.rs` (A) | M1.4, M1.5, M1.9 | M1.11 | `DamageHistory` unit tests; grim per output (HDR, rotated, 1.5); capture-probe dma-buf 600 frames: first frame full damage, idle no frames, latency < 1 frame |
| M1.11 (CAP-10) | `examples/capture-probe.rs` | `examples/capture-probe.rs` (new), `Cargo.toml` [H] (dev-dep `gbm 0.18`) | M1.9, M1.1 | M1.10 | `cargo build --examples`; prints constraints/damage/latency, writes PNGs (shm and GBM dma-buf) |
| M1.12 (CAP-11) | Toplevel capture (+ X11 companions, hidden-window frame callbacks, resize fit/debounce) | `src/capture/{scene,render,mod,geometry}.rs`, `src/state.rs` [H] (commit → `client_committed`) | M1.10 | M1.11 | `grim -T`; capture-probe `--toplevel`: occluded window streams at consumer rate, resize letterboxed then one constraints change, close → `stopped`, X11 menus visible |

### 6.2 M2 — portal ScreenCast of a monitor through PipeWire (shm, then DMA-BUF), temporary auto-pick

**Milestone test (human):** `make install-user`; build the workspace in the dev profile (`cargo build --workspace`)
and start `target/debug/skarn` (it finds `target/debug/xdg-desktop-portal-skarn` through D54 step 2) with
`SKARN_PORTAL_AUTOPICK=DP-1` in its environment — a release build ignores the knob (D31).
Skarn spawns the portal (log: portal ready); `busctl --user list` shows `org.freedesktop.impl.portal.desktop.skarn`;
`systemctl --user show-environment` contains `WAYLAND_DISPLAY` and `XDG_CURRENT_DESKTOP=skarn`; an
`xdg-desktop-portal` that was running before Skarn (public ScreenCast `version` 0, or another desktop's environment)
was restarted; `[general] startup` programs start after `ready`;
`pkill -f xdg-desktop-portal-skarn` → restarted within ~1 s, **without** restarting xdg-desktop-portal again (D38). OBS "Screen Capture (PipeWire)" (or
`cargo run -p xdg-desktop-portal-skarn --example screencast` + gst) shows DP-1 live; `pw-dump` shows a DMA-BUF
modifier (block-linear on NVIDIA); with `SKARN_PORTAL_FORCE_SHM=1` it still streams (MemFd); unplugging DP-1 ends the
session. Without the knob, Start fails (no picker yet) — expected until M3.

Lanes: compositor `M2.1→M2.2` ∥ portal `M2.3→M2.4→{M2.5 ∥ M2.6→M2.7→M2.8→M2.9}→M2.10`. The portal lane can start as
soon as M1.1 is merged (M2.3 edits root `Cargo.toml` members only); its live tests need M1 and M2.2.

| Id (orig) | Package | Files | Depends on | Parallel with | Acceptance |
|-----------|---------|-------|------------|---------------|------------|
| M2.1 (WP-U2) | Supervisor, spawn contract, restart policy, env export + fallback, startup gate, `[general] portal`, `child_env` desktop variables | `src/portal/{mod,supervisor}.rs` (new), `src/state.rs` [H], `src/main.rs` [H], `src/config/mod.rs` [H], `config.example.toml` [H], `src/backend/mod.rs` [H], `src/backend/apply.rs` [H], `src/xwayland.rs` [H] | M1.6; after M1.7 (shared hot files) | track P, track F, M1.8–M1.11 (not M1.12: `src/state.rs`) | unit: restart policy with a fake clock (codes 0/1/2/3/signal, 5-in-60 s), binary lookup (temp dirs), env diff, D37 rule; manual: `SKARN_PORTAL=<script running wayland-info>` gets `WAYLAND_SOCKET`, is restarted with backoff, `Failed` after 5; startup commands run after 2 s; `portal = false` stops it; missing binary → `dbus-update-activation-environment` fallback visible in `systemctl --user show-environment` |
| M2.2 (WP-U3 + EDID serial) | Manager dispatch: capabilities (all 0), output identities, env batches, `ready`, `create_workspace_source` → `init_source` (inert), validated picker/shortcut requests answered `unavailable`, `create_dialog_client` inserting an unparented `PortalDialog` client and answering `parent(0, "")` (§2.2); `portal-probe` example with the **full command set** (`pick …`, `workspace`, `shortcut <app> <id> <trigger>`, `shortcuts-dialog bind\|configure …`, `dialog <parent> <cmd…>`): every request exists from M1.1, and M3.7, M4.2, M4.3 and M5.2 use the probe without editing it | `src/portal/{protocol (new),mod}.rs`, `src/backend/scanner.rs`, `src/backend/device.rs` [H], `src/hooks.rs` (A), `protocols/examples/portal-probe.rs` (new), `protocols/Cargo.toml` (`[[example]] required-features = ["client"]`) | M2.1, M1.8, M1.1; after M1.10 (`src/backend/device.rs`) | track P, track F, M1.11, M1.12 | EDID serial unit tests; `SKARN_PORTAL=target/debug/examples/portal-probe`: prints capabilities, one identity per output (hotplug adds one), the env batch; `ready` releases the gate; picker → `cancelled(unavailable)`; 5000-byte string → `invalid_string`; regular client cannot see the manager, can with `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` (error logged) |
| M2.3 (P1) | Portal crate skeleton, CLI, logging, paths | `portal/{Cargo.toml, src/{main,cli,logging,paths}.rs}` (new), `Cargo.toml` [H] (members) | M1.1 | tracks C, U, F | CLI/paths unit tests; `--help`; exit 1 "must be started by Skarn" without `WAYLAND_SOCKET`; `connect_to_env` precedes logging init (D42) |
| M2.4 (P2) | D-Bus core, Request/Session objects, sender check, options, media API types (§2.10), private-bus harness | `portal/src/dbus/{mod,request,session,sender,options}.rs`, `portal/src/media/api.rs`, `portal/tests/{common/mod.rs,dbus_core.rs}` | M2.3 | tracks C, U, F | 03 §15.2 core scenarios: name claim + `Exists` → exit 3, `Request.Close` → `(1,{})`, `Session.Close` prompt, `Closed`, sender rejection |
| M2.5 (P3) | Environment application + stale-frontend restart; `data/{skarn.portal, skarn-portals.conf, skarn.desktop}`, `Makefile` | `portal/src/session_env.rs` (new), `portal/src/dbus/mod.rs` (calls it from `dbus_main`), `data/*` (new), `Makefile` (new) | M2.4 | M2.6–M2.9 | `/proc` parsing + staleness unit tests (D38: environment and `version` 0 criteria, start time ignored); live: batch visible in `systemctl --user show-environment`; pre-started frontend restarted, its log names skarn.portal for ScreenCast; a frontend started after the portal's first claim is **not** restarted when the portal restarts; `make install DESTDIR=/tmp/x` matches §5.2 (minus chooser) |
| M2.6 (P4) | Media thread, Wayland model, `skarn_portal` client (capabilities, identities, env, ready), PipeWire loop source, `debug model` | `portal/src/media/{mod,wayland,model,skarn_portal}.rs`, `portal/src/pipewire/mod.rs`, `portal/src/main.rs` | M2.4; live M2.2 | M2.5 | model unit tests (identity pairing in both orders, hotplug, titles); `debug model` lists outputs with identity and toplevels; Skarn exit → portal exits 0; `ready` sent once, after the batch |
| M2.7 (P5) | Capture engine with shm, damage, pacing, failures; `debug capture` | `portal/src/capture/{mod,constraints,frame,buffers,shm,pacing}.rs`, `portal/src/debug.rs` | M2.6; live M1.10 | M2.5 | constraints/damage/pacing unit tests; `debug capture --output DP-1 --frames 5 --out f.ppm` matches the screen; idle screen → no frames after the first |
| M2.8 (P6) | PipeWire MemFd streams, formats, metas, node id + serial, renegotiation, `debug stream` | `portal/src/pipewire/{stream,params,formats,meta}.rs`, `portal/src/capture/mod.rs` | M2.7 | M2.5 | pod/format unit tests; `debug stream` + `gst-launch-1.0 pipewiresrc path=<id> ! videoconvert ! autovideosink` plays |
| M2.9 (P7) | DMA-BUF: GBM devices, probe cache, allocation ladder, DONT_FIXATE, non-immediate linux-dmabuf, shm fallback | `portal/src/capture/{dmabuf (new),buffers}.rs`, `portal/src/pipewire/{stream,params}.rs` | M2.8 | M2.5 | ladder/sysfs unit tests; NVIDIA: modifier `0x0300000000606014` with OBS, LINEAR-only consumer gets LINEAR, `FORCE_SHM` and `TEST_FAIL_IMPORT` fall back to shm |
| M2.10 (P8, part 1) | ScreenCast interface: sessions, SelectSources, Start (auto-pick knob D31, else picker → `unavailable` → 2), monitor streams, teardown, ashpd example | `portal/src/screencast/{mod,session,start}.rs` (new), `portal/src/media/skarn_portal.rs`, `portal/examples/screencast.rs`, `portal/tests/screencast.rs`, `portal/Cargo.toml` (ashpd dev-dep) | M2.4, M2.6, M2.9 | — | private-bus ScreenCast tests with the fake media thread; properties `AvailableSourceTypes=3`, `AvailableCursorModes=3`, `version=6`; milestone test |

### 6.3 M3 — compositor UI kit, picker with live thumbnails, window + workspace sources, restore data, cursor toggle

**Milestone test (human):** Firefox and Chromium `getDisplayMedia` show Skarn's picker on the requesting window's
output (X11 parents resolved; Wayland parents fall back to the focused window's output until M5.1), scrim on every
output, live thumbnails ≤ 15 fps; keyboard-only operation works; Esc cancels (the page gets NotAllowedError);
Super+Shift+E and VT switching work while it is up; sharing a monitor, a window (client area only, resize
renegotiates ≤ 4/s, closing it ends the stream) and "All monitors" (with 2+ monitors) works; the cursor switch toggles
the cursor in the stream; OBS with a persistent token restores without the picker after an OBS restart and after a
reboot (EDID match); `SKARN_DEBUG_THUMBNAILS=1` shows the strip, never inside a capture.

Lanes: U `M3.1→M3.4→M3.5→M3.7→M3.8` ∥ C `M3.2→M3.3` (M3.3 also after M3.1) ∥ `M3.6` (any time after M2.2) ∥ P
`M3.9→M3.10`.

| Id (orig) | Package | Files | Depends on | Parallel with | Acceptance |
|-----------|---------|-------|------------|---------------|------------|
| M3.1 (WP-U6 + the `Thumbnail` variant of CAP-13) | Render/decor plumbing: `Thumbnail` variant, `RenderContext {ui, capture}`, `overlay.rs`, `Ui` stub, `ui_cursor`, decor accessors, `SolidPart`, `render_glyph`, `DesktopIndex::name_for` | `src/backend/render_elements.rs` [H], `src/backend/surface.rs` [H], `src/backend/overlay.rs` (new, A), `src/ui/mod.rs` (new), `src/state.rs` [H], `src/main.rs` [H], `src/decor/{mod.rs [H], buttons.rs, icons.rs}` | M1.10, M1.12 | M3.2, M3.6, M3.9 | existing tests; glyph and `.desktop` `Name=` tests; session unchanged |
| M3.2 (CAP-12) | Workspace source (mirrors, composition, first-frame wait); sets `workspace_source`; capture-probe `--workspace` | `src/capture/{views (new),render,source,scene,mod}.rs`, `src/portal/mod.rs` (A), `examples/capture-probe.rs`, `Cargo.toml` [H] (dev-dep `skarn-protocols` client) | M1.12, M2.2 | M3.1, M3.4, M3.6, M3.9 | 01 §9.2 geometry tests (2560x1440@1 + 1920x1080@2 → 8192x2633; rotated); with `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`, `capture-probe --workspace` PNG: gap black, no double-drawn window; hotplug → new constraints |
| M3.3 (CAP-13) | Thumbnails API (§2.5), 2:1 downscale, `SKARN_DEBUG_THUMBNAILS` strip | `src/capture/{views,mod}.rs`, `src/backend/overlay.rs` (A), `src/hooks.rs` (A) | M3.1, M3.2 | M3.4, M3.5, M3.6 | strip shows live output/window thumbnails ≤ 15 fps, never inside thumbnails or grim captures, correct on HDR; idle → no renders |
| M3.4 (WP-U7) | Widget kit + `--ui-preview` | `src/ui/kit/{mod,widgets,paint,nav}.rs` (new), `src/ui/{preview,strings}.rs` (new), `src/ui/mod.rs`, `src/main.rs` [H] | M3.1 | M3.2, M3.3, M3.6 | cropping/nav/contrast/layout unit tests; preview PNGs at 1/1.5/2, SDR and HDR, with pixel assertions; idle second render has no damage |
| M3.5 (WP-U8) | Modal manager, grabs, focus restore, key repeat, deferred commands, tick, scrim | `src/ui/{mod,grab (new)}.rs`, `src/input.rs` [H], `src/shell.rs` [H], `src/backend/overlay.rs` (A) | M3.4 | M3.2, M3.3, M3.6 | queue/lifecycle/focus-restore unit tests with a fake clock; `--ui-preview` of scrim + card (live checks in M3.7) |
| M3.6 (WP-U4, parser part) | `resolve_parent_window` (x11 now, wayland in M5.1), `window::x11_window_id` | `src/portal/parent.rs` (new), `src/portal/mod.rs` (A, `mod` line), `src/window.rs` | M2.2 | everything in M3 | parsing unit tests (`wayland:`, `x11:` with/without `0x`, garbage); an xterm's `x11:` id resolves |
| M3.7 (WP-U9) | Screencast picker; protocol answer path; `on_window_closed` → `parent_closed`; excludes `PortalDialog` windows; sets `picker` | `src/ui/picker.rs` (new), `src/ui/mod.rs`, `src/portal/protocol.rs` [H], `src/portal/mod.rs` (A), `src/hooks.rs` (A) | M3.5, M3.6, M2.2 | M3.3, M3.9 | selection/layout unit tests (single/multiple, workspace exclusivity, ≥ 2 outputs, order, dead sources, 500 ms guard); preview PNGs; portal-probe: every interaction of 02 §6.6, Esc, parent closed, destroy while queued/visible, hotplug; keys never reach clients; exit/VT work; focus restored |
| M3.8 (WP-U10) | Live thumbnails in the picker | `src/ui/thumbs.rs` (new), `src/ui/kit/paint.rs`, `src/ui/picker.rs`, `src/hooks.rs` (A) | M3.3, M3.7 | M3.9, M3.10 | visibility/hysteresis unit tests; tiles live ≤ 15 fps, host thumbnail without the picker, cropped tiles keep rounded corners |
| M3.9 (P8, part 2) | Portal: full picker request (§3.1), window + workspace streams, multiple, cursor switch (Hidden/Embedded), stream properties (D21) | `portal/src/screencast/{start,mod}.rs`, `portal/src/media/skarn_portal.rs`, `portal/src/capture/mod.rs`, `portal/tests/screencast.rs` | M2.10; live M3.7, M3.2 | all compositor M3 | private-bus tests (cancel reasons → 1/2 per D32, multi-stream, properties); live part of the milestone test |
| M3.10 (P9) | Restore data: codec, matching, preselection, remember switch (`REMEMBER_DEFAULT`) | `portal/src/screencast/restore.rs` (new), `portal/src/media/restore_match.rs` (new), `portal/src/screencast/start.rs` | M3.9 | M3.8 | codec + matching matrix (03 §15.1); OBS restore after restart and reboot; port change still matches; partial restore preselects; Remember off → no token |

### 6.4 M4 — GlobalShortcuts

**Milestone test (human):** the ashpd GlobalShortcuts example (or ashpd-demo) binds "Ctrl+Alt+R" → Skarn's dialog
(app name and icon, the suggested trigger pre-filled) → Allow → pressing Ctrl+Alt+R prints `Activated`/`Deactivated`
and the focused app never sees the key; a trigger used by a `[binds]` entry shows a conflict and blocks Allow; adding
the same chord to `[binds]` and reloading → the app gets `ShortcutsChanged` with an empty trigger; ConfigureShortcuts
opens the dialog in Save mode; `~/.config/skarn/global-shortcuts.toml` survives app and portal restarts; VT switch
while holding the trigger → `Deactivated`.

Lanes: `M4.1` (pure logic; may start any time after M2.1) → `M4.2` (after M3.5, M3.7) → `M4.3`; `M4.4` ∥ all.

| Id (orig) | Package | Files | Depends on | Parallel with | Acceptance |
|-----------|---------|-------|------------|---------------|------------|
| M4.1 (WP-U11, logic) | `Chord`/`parse_chord` split, `ShortcutGrabs` (validate, conflict, match/press/release, release_all, revalidate) | `src/config/mod.rs` [H], `src/portal/shortcuts.rs` (new), `src/portal/mod.rs` (A, `mod` line) | M2.1 | M3.x (no M3 package edits config/mod.rs), M4.4 | Chord tests (XDG and Skarn spellings, NUM, bare keys, XF86, canonical/describe, VT); grab unit tests; existing input/config tests unchanged |
| M4.2 (WP-U11, wiring) | `register_shortcut` dispatch, keyboard filter order (02 §5.3), `release_all` on session pause and modal open, `revalidate` on reload | `src/portal/protocol.rs` [H], `src/input.rs` [H], `src/backend/mod.rs` [H], `src/config/mod.rs` [H], `src/ui/mod.rs` | M4.1, M3.5, M3.7 | M4.4 | portal-probe `shortcut <app> <id> <trigger>`: registered, monotonic times, swallowed keys, `[binds]` → `rejected(reserved)`, reload → `rejected(reserved)`, VT switch → `deactivated` |
| M4.3 (WP-U12) | Shortcuts dialog; sets `shortcuts` | `src/ui/shortcuts.rs` (new), `src/ui/mod.rs`, `src/portal/protocol.rs` [H], `src/portal/mod.rs` (A) | M4.2 | M4.4 | capture-mode/conflict unit tests; preview PNG; portal-probe in bind and configure modes |
| M4.4 (P11) | GlobalShortcuts backend: store (with `trigger_description`), trigger conversion, registry/fan-out, dialog client | `portal/src/shortcuts/{mod,store,trigger,registry}.rs` (new), `portal/src/media/skarn_portal.rs`, `portal/examples/shortcuts.rs`, `portal/tests/shortcuts.rs` | M2.4, M2.6; live M4.3 | M4.1–M4.3 | trigger/store unit tests; private-bus GlobalShortcuts scenarios (03 §15.2); milestone test |

### 6.5 M5 — file chooser, xdg-foreign, dialog clients

**Milestone test (human):** `GDK_DEBUG=portals gtk4-demo` (File → Open; GTK 4.22 has no `GTK_USE_PORTAL`, only
`GDK_DEBUG=portals`/`no-portals`), Firefox Save Page As (`widget.use-xdg-desktop-portal.file-picker=1`) and an X11
app through XWayland (a GTK 3 app with `GDK_BACKEND=x11 GTK_USE_PORTAL=1`) open `skarn-file-chooser`: centred
over the app window, above it (also when the app is fullscreen), keyboard-modal (clicking the parent keeps the keys in
the dialog), Skarn titlebar in the `[decorations]` colours with the chooser icon; Open with `multiple`, Save with the
overwrite prompt (Enter = Replace), SaveFiles with Keep both all return correct URIs; the sidebar shows GTK and KDE
bookmarks; closing the parent window or `Request.Close` removes the chooser; Wayland apps' pickers (M3) now open on the
requesting window's output.

Lanes: F `M5.3→{M5.4, M5.6, M5.7}→M5.5→M5.8→M5.9→M5.10→M5.11→M5.13` (from M1.1 on) ∥ U `M5.1→M5.2` ∥ P `M5.12`.

| Id (orig) | Package | Files | Depends on | Parallel with | Acceptance |
|-----------|---------|-------|------------|---------------|------------|
| M5.1 (WP-U4, C-1) | In-tree xdg-foreign v2 + v1, `ForeignState::surface_for_handle`, wayland branch of `resolve_parent_window` | `src/foreign.rs` (new), `src/state.rs` [H], `src/main.rs` [H], `src/portal/parent.rs`, `Cargo.toml` [H] (rustix `rand`) | M3.6 | track F, M5.12 | handle/table unit tests; a GTK 4 export resolves; xdg-desktop-portal-gtk dialogs parent through the importer |
| M5.2 (WP-U5, C-2) | Dialog clients (`ClientRole::PortalDialog`), `Transient` policy (placement, family raise, modal redirect, fullscreen parent draw + input), `parent`/`parent_closed`; sets `dialog_clients` | `src/portal/{dialog (new),protocol [H],mod (A)}.rs`, `src/shell.rs` [H], `src/state.rs` [H], `src/window.rs`, `src/backend/render_elements.rs` [H], `src/decor/mod.rs` [H], `src/hooks.rs` (A) | M5.1, M2.2 | track F, M5.12 | `centre_over` unit tests; portal-probe `dialog <parent> foot` over normal, maximized, fullscreen (mpv) and X11 parents; parent closed → `parent_closed`; the dialog client sees neither the manager nor capture globals |
| M5.3 (FC-1) | Chooser crate skeleton, `ipc` library (§4.6), URIs, CLI (`--check`, exit codes) | `file-chooser/{Cargo.toml, src/{lib,ipc,uri,main}.rs, examples/requests/*.json, tests/ipc.rs}` (new), `Cargo.toml` [H] (members, dev profile overrides) | M1.1 | everything | ipc/uri unit tests incl. the §4.5 golden lines; `--check` spawn test; `cargo tree -p skarn-file-chooser --no-default-features` has no iced |
| M5.4 (FC-2) | shared-mime-info reader + filters | `file-chooser/src/{mime,model/filter}.rs`, `tests/fixtures/mime/*` | M5.3 | M5.6, M5.7 | 04 §16 mime/filter tests; < 2 µs per lookup (ignored bench) |
| M5.5 (FC-3) | Entries, scanning, sorting, formatting | `file-chooser/src/{model/entry,scan,model/sort,model/format}.rs` | M5.4 | M5.6, M5.7 | sort/format tests; tempdir scan tests (symlinks, `.hidden`, chmod 000, cancellation, batching) |
| M5.6 (FC-4) | Places (xdg dirs, GTK bookmarks, **KDE user-places.xbel**, mounts) and paths | `file-chooser/src/{places,model/path}.rs` | M5.3 | M5.4, M5.5, M5.7 | 04 §16 places/path tests + an XBEL fixture (hidden, `OnlyInApp`, non-file entries, duplicates) |
| M5.7 (FC-5) | Theme from `[decorations]` + per-app state | `file-chooser/src/{theme,state_store}.rs` | M5.3 | M5.4–M5.6 | theme tests incl. parity with `config.example.toml`; state store tests |
| M5.8 (FC-6) | Model core (modes, selection, keys, accept rules, save logic; no read-only; Enter = Replace) | `file-chooser/src/model/{mod,selection,save,keys,fsprobe}.rs`, `tests/model_sessions.rs` | M5.4, M5.5, M5.6 | M5.9 prep | selection/save tests; the 11 model sessions of 04 §16 (writable always true) |
| M5.9 (FC-7) | Icon resolver worker | `file-chooser/src/icons.rs`, `assets/*.svg` | M5.4, M5.7 | M5.8 | name-chain, theme-chain, cache, worker tests |
| M5.10 (FC-8) | iced shell: app glue, virtualised list, footer, `finish()` | `file-chooser/src/{app,view/mod,view/list,view/footer,view/style}.rs`, `src/main.rs`, `tests/view.rs` | M5.7, M5.8, M5.9 | M5.12 | iced_test view tests; runs standalone with `examples/requests/*.json` on Skarn |
| M5.11 (FC-9) | Header, breadcrumbs, location + completion, sidebar, overlays | `file-chooser/src/view/{header,sidebar,overlays}.rs`, `src/app.rs`, `tests/view.rs` | M5.10, M5.6 | M5.12 | view tests; manual completion, `file://` paste, new folder, overwrite prompt |
| M5.12 (P12, P-1) | FileChooser backend: JSON mapping + validation (§4.4), `create_dialog_client` + wait for `parent`, spawn (§4.1), cancel/`parent_closed` | `portal/src/file_chooser/{mod,convert,child}.rs` (new), `portal/src/media/skarn_portal.rs`, `portal/Cargo.toml` (A), `portal/examples/file_chooser.rs`, `portal/tests/file_chooser.rs`, `portal/tests/fixtures/chooser-*.sh` | M5.3, M2.4, M2.6; live M5.2, M5.10 | M5.1, M5.2, track F | conversion/validation unit tests; private-bus tests with fake choosers (ok, cancelled, garbage, non-zero exit, hang + Close → gone within 2 s, non-file URIs, own filter copy); milestone test |
| M5.13 (FC-10) | Startup trace, packaging (`data/skarn-file-chooser.desktop`, Makefile lines), benchmark | `file-chooser/src/main.rs`, `file-chooser/bench-startup.sh` (new), `data/skarn-file-chooser.desktop` (new), `Makefile` [H] | M5.11, M2.5 | M5.12 | median ≤ 60 ms to first frame; ≤ 10 MB stripped; 100k-file folder smooth, RSS < 60 MB; `make install DESTDIR=/tmp/x` matches §5.2 |

### 6.6 M6 — Metadata cursor, optional Screenshot/PickColor, indicator, robustness, documentation

**Milestone test (human):** OBS and Chromium with cursor mode Metadata: moving the pointer over a static screen
updates the cursor without new video frames; `AvailableCursorModes = 7`; the sharing indicator (if enabled) shows on
every output during a screencast and never in the stream; `stop-sharing` ends all sessions; `kill -9` of the portal
during a cast ends the app's session and the next Start works; README/ARCHITECTURE/PORTAL docs describe everything.
Optional (M6.3, only if approved): ashpd-demo Screenshot (interactive and not) and PickColor work.

| Id (orig) | Package | Files | Depends on | Parallel with | Acceptance |
|-----------|---------|-------|------------|---------------|------------|
| M6.1 (CAP-14) | Cursor sessions; sets `cursor_sessions` | `src/capture/{cursor (new),protocol,render,mod}.rs`, `src/portal/mod.rs` (A) | M1.4, M1.9, M1.10 | M6.2 (coding), M6.4–M6.6 | harness (`duplicate_session`, enter/leave order); capture-probe `--cursor`: positions, hotspots, animated cursors, hidden → leave |
| M6.2 (P10) | Metadata cursor mode (SPA_META_Cursor, cursor-only buffers), `AvailableCursorModes = 7` | `portal/src/capture/{cursor (new),mod}.rs`, `portal/src/pipewire/{params,meta}.rs`, `portal/src/screencast/mod.rs`, `portal/src/media/wayland.rs` | M3.9, M2.9; live M6.1 | M6.1 | meta layout/bitmap tests; OBS + Chromium cursor-only updates; if a consumer misbehaves keep 3 and document |
| M6.3 (new, optional; needs the user's go) | Screenshot + PickColor: `skarn_screenshot_manager_v1` + `skarn_color_picker_v1` at version 1 (Appendix A), screenshot pickers, compositor color picker, impl Screenshot v3 in the portal (capture one shm frame, PNG), routing | `protocols/protocols/skarn-portal-v1.xml` [H], `protocols/tests/roundtrip.rs`, `src/ui/{picker.rs, color_picker.rs (new), mod.rs}`, `src/backend/overlay.rs` (A), `src/portal/{protocol [H], mod (A: the second global)}.rs`, `portal/src/screenshot/{mod,png}.rs` (new), `portal/src/media/{skarn_portal,api,mod}.rs` (Screenshot/PickColor commands and their dispatch), `portal/src/dbus/mod.rs` [H] (serve the interface), `portal/Cargo.toml` (A, `png`), `data/{skarn.portal, skarn-portals.conf}` | M3.7, M3.9 | M6.1, M6.2, M6.4, M6.6 (**not M6.5**: `portal/src/dbus/mod.rs`/`main.rs` lane) | protocol roundtrip including the second global (every created object version 1, as `m63-draft/tests/versions.rs`); ashpd-demo Screenshot interactive (screenshot picker) and non-interactive (all monitors; `permission_store_checked` absent → picker), PickColor returns the clicked pixel |
| M6.4 (new, Q3) | Sharing indicator (`[capture] indicator`, default true; shown 500 ms after `on_capture_sessions_changed` reports a session, hidden when the count drops to 0) + `stop-sharing` action | `src/ui/indicator.rs` (new), `src/ui/mod.rs` (A, `mod` line), `src/backend/overlay.rs` (A), `src/hooks.rs` (A, the `on_capture_sessions_changed` body), `src/config/mod.rs` [H], `config.example.toml` [H], `src/input.rs` [H] | M3.5, M1.9 | M6.1–M6.3, M6.5, M6.6 | indicator only after 500 ms (a grim screenshot never shows it), never captured; `indicator = false` hides it (live reload); `stop-sharing` stops every session |
| M6.5 (P13) | Portal robustness and tools: stale-session reaping, PipeWire reconnect, graceful shutdown, `permissions list/revoke` | `portal/src/{runtime_state (new),main,cli}.rs`, `portal/src/pipewire/mod.rs` | M3.10, M4.4, M5.12 | M6.1, M6.4, M6.6 (not M6.3) | kill -9 during a cast → app gets `Closed` after restart; `systemctl --user restart pipewire` → session closed, new Start works; `permissions revoke <app>` → picker again |
| M6.6 (FC-11, optional) | Live folder updates (inotify) | `file-chooser/src/{watch (new),app}.rs` | M5.10 | all | model session with a synthetic change; `touch` while open |
| M6.7 (CAP-15, WP-U13, docs of P3/P13/FC-10) | Documentation | `README.md`, `docs/ARCHITECTURE.md`, `docs/PORTAL.md` (new), `config.example.toml` [H] | all | — | review; `skarn --check-config config.example.toml`; README covers §5.7's variables, `[capture]`, `[general] portal`, GTK/KDE bookmarks, routing and the no-service-file rule |

### 6.7 Original id → contract id

| Original | Contract | Original | Contract | Original | Contract |
|----------|----------|----------|----------|----------|----------|
| CAP-01 | M1.2 | WP-U1 | M1.1 | P1 | M2.3 |
| CAP-02 | M1.3 | WP-U2 | M1.6 (ClientState) + M2.1 | P2 | M2.4 |
| CAP-03 | M1.4 | WP-U3 | M2.2 | P3 | M2.5 (+ README part in M6.7) |
| CAP-04 | M1.5 | WP-U4 | M3.6 (parser) + M5.1 (xdg-foreign) | P4 | M2.6 |
| CAP-05 | M1.6 | WP-U5 | M5.2 (+ picker `parent_closed` in M3.7) | P5 | M2.7 |
| CAP-06 | M1.7 | WP-U6 | M3.1 | P6 | M2.8 |
| CAP-07 | M1.8 | WP-U7 | M3.4 | P7 | M2.9 |
| CAP-08 | M1.9 | WP-U8 | M3.5 | P8 | M2.10 + M3.9 |
| CAP-09 | M1.10 | WP-U9 | M3.7 | P9 | M3.10 |
| CAP-10 | M1.11 | WP-U10 | M3.8 | P10 | M6.2 |
| CAP-11 | M1.12 | WP-U11 | M4.1 + M4.2 | P11 | M4.4 |
| CAP-12 | M3.2 | WP-U12 | M4.3 | P12 | M5.12 |
| CAP-13 | M3.1 (variant) + M3.3 | WP-U13 | M6.7 | P13 | M6.5 (+ docs in M6.7) |
| CAP-14 | M6.1 | W-0 | M1.1 | FC-1…FC-9 | M5.3…M5.11 |
| CAP-15 | M6.7 | C-1 / C-2 | M5.1 / M5.2 | FC-10 / FC-11 | M5.13 / M6.6 |
| EXT-WORKSPACE | M1.1 | EXT-PORTAL-PROTO | M2.2 (+ M3.7, M4.2/M4.3, M5.2) | P-1 | M5.12 |
| EXT-CAPTURE | M1.7–M1.12 | EXT-SPAWN | M2.1 | EXT-CURSOR-SESSIONS / EXT-CHOOSER | M6.1 / M5.3–M5.11 |

---

## 7. Conflict log

Every inconsistency found between the four designs (and against the lead's decisions or the code), with its
resolution. "→ Dn" points to §1.

| # | Topic | What the docs said | Resolution |
|---|-------|--------------------|------------|
| 1 | Privilege marker | 01 §5.1 `ClientRole {Regular, Portal, Sandboxed}` in state.rs; 02 §2.1 adds `PortalDialog { dialog }`, `disconnect`, `program`; 03 §3.1 `ClientState { privileged: true }`; 04 §5.3 dialog clients as `ClientState::default()` | One enum with all four variants, one struct with all fields, in `src/client.rs`, created once by M1.6 → D1, D2 |
| 2 | Dialog clients and capture | 04's `ClientState::default()` would make the chooser a `Regular` client, i.e. able to capture under the default policy; 01's `ClientClass` had no dialog class | `ClientRole::PortalDialog` → `ClientClass::Dialog`: toplevel list yes, capture no → D3 |
| 3 | Dev switch scope | 02 §2.2 and 03 §11.2: the manager becomes visible to every client | Only `Regular` clients additionally; never sandboxed, dialog or XWayland → D5 |
| 4 | Dialog parenting | 03 D9/§10.1/§11.1 `dialog_parent(new, pid, parent_window, modal)` applied when a toplevel of that pid maps; 02 U6 and 04 D5 `create_dialog_client(new, fd, parent_window, flags)` | Socket-based request (no pid race, role known at connect) → D16 |
| 5 | Dialog enum/error placement | 02: `dialog_flags` on the manager, error `invalid_socket`; 04 §5.2: `flags` on `skarn_portal_dialog_v1`, error `invalid_dialog_socket`, and calls the manager "skarn_portal_v1" | 02's placement and names (the protocol owner's) → D12 |
| 6 | Parent window closes | 02: `parent_closed` event, portal ends the request; 04 §5.3: dialog stays, the frontend will Close | Event + portal replies 2 and SIGTERMs → D17 |
| 7 | Chooser's Wayland connection | 03 §2/§10.1: inherits `WAYLAND_DISPLAY` ("ordinary Wayland client"); 04 §4.1: fd 3, `WAYLAND_SOCKET=3`, `WAYLAND_DISPLAY` removed | 04's → D16, §4.1 |
| 8 | Chooser spawn order | 03: spawn, then send `DialogParent`; 04: `create_dialog_client`, wait for `parent`, then spawn | 04's (needed for `context.parent_app_id`), ≤ 1 s wait → D16 |
| 9 | Output identity transport | 03 §11.1 `get_output_identity(new, wl_output)` → `identity(connector, make, model, serial)`; 02 pushed `output_identity(name, …)` | Pushed events paired by name → D14 |
| 10 | Identity `make` | 02: vendor name for well-known PNP ids (Skarn's `EdidInfo::make()`); 03: PNP id | Raw PNP id: restore keys must not change when Skarn's vendor table grows → D14 |
| 11 | Picker results | 03: `selected_output(object wl_output)`, `selected_toplevel(object handle, w, h)`, `done(flags)`, `cancelled`; 02 and 01 §7.4: names/identifiers, `done(cursor_visible, remember)`, `cancelled(reason)` | Strings (no races with the portal's proxies, restore matcher works on names) → D13 |
| 12 | Picker configuration | 03: one `pick_sources(app_id, parent_window, source_types, flags, persist_mode)`; 02: `set_*` + `show` | Setters + mandatory `show` → D13 |
| 13 | Source-type bits | 03: `1 = monitor (+ workspace), 2 = window`; 02: `monitor=1, window=2, workspace=4` | Protocol keeps 02's bits; the portal maps D-Bus MONITOR → `monitor \| workspace` → D21 |
| 14 | Preselection | 03: object references; 02: names, identifiers, `preselect_workspace` | Names; ≤ 16 honoured → D13, §3.2 |
| 15 | Workspace naming | 02: tile "All screens"; 03: node "Entire workspace"; lead: "All monitors" | The lead's "All monitors" as the tile label and the PipeWire node description (critic; this contract first kept 02's "All screens") → D22 |
| 16 | Capability names | 03: `dialog_parent`; 02: `dialog_clients` (+ `cursor_sessions` in both) | 02's names → D15 |
| 17 | Shortcut grab shape | 03: `skarn_portal_shortcut_v1` without `registered`, `rejected(invalid\|conflict\|reserved)`, token `""`; 02: `skarn_shortcut_v1`, `registered(trigger, description)`, `rejected(invalid\|unsafe\|reserved\|taken\|unavailable)`, nullable token | 02's → D18, D35 |
| 18 | Shortcuts dialog shape | 03: `shortcuts_dialog(app_id, parent_window, mode)`, `add_shortcut` with 4 strings, `assigned(id, trigger)`, reasonless `cancelled`; 02: `create_shortcuts_dialog(…, app_name, …)`, nullable triggers + `row_flags`, `assigned(id, trigger, description)`, `cancelled(reason)` | 02's → D18 |
| 19 | Where descriptions come from | 03 §9.1: `trigger_description` = the Skarn chord computed by the portal; 02: Skarn sends `trigger_description` | Skarn's string, stored in the TOML so `ListShortcuts` works offline → D34 |
| 20 | Environment export | 03 §3.4: the portal exports its own environment (and a Skarn-side export must finish before the spawn); 02 U3: Skarn sends `export_environment` batches, fallback `dbus-update-activation-environment` | 02's (DISPLAY appears only after XWayland starts, so the portal cannot know it) → D36 |
| 21 | Exported variables | 02 adds `XDG_SESSION_DESKTOP`; 03 does not | Included → D37 |
| 22 | `XDG_CURRENT_DESKTOP` value | 02: always `skarn`, which would clobber a user's `skarn:wlroots` | Keep an inherited list that contains `skarn`, else set `skarn` → D37 |
| 23 | Restart policy | 03 §3.1/§3.6: 0 and 3 not restarted, fixed 1 s delay; 02 U2: 2 and 3 not restarted, 0 restarted, 1 s·2ⁿ ≤ 30 s | 02's (0 while Skarn runs means an unintended disconnect; `pkill` dev loop still works) → D40 |
| 24 | Portal startup order | 03 §3.2: logging initialised before `connect_to_env` although `connect_to_env` must run before any thread (tracing-appender spawns one; wayland-client removes `WAYLAND_SOCKET` with `env::remove_var`) | Connect first → D42 |
| 25 | Log filter inheritance | 03 and 04 read `RUST_LOG`, which they inherit from Skarn (`RUST_LOG=skarn=debug` silences them) | `SKARN_PORTAL_LOG`, `SKARN_FILE_CHOOSER_LOG` → D43 |
| 26 | Helper install dir | 02/03: `$SKARN_LIBEXECDIR` default `/usr/lib`, binaries directly in `$(LIBEXECDIR)`; 04: `/usr/lib/skarn/skarn-file-chooser` | `$(LIBEXECDIR)/skarn/` for both, default `/usr/lib/skarn` → D53 |
| 27 | `PATH` fallback | 04 §4.1 falls back to `PATH`; 02/03 never | Never → D54 |
| 28 | Baking the dir | 03 §4 adds `portal/build.rs` | `option_env!` (cargo tracks it); no build script → D53 |
| 29 | JSON schema | 03 §10.3: `kind` = `open\|save\|save_files`, `response` = `"ok"\|"cancelled"\|"error"`, `current_filter` = index, paths as `file://` URIs, flat options, `modal` default true; 04 §4.2: `open_file\|save_file\|save_files`, numeric `response`, filter tuples, `FsPath`, nested `options`, `handle`/`parent_window`/`context` | 04's schema + 03's result validation (own filter copy) → D44, §4 |
| 30 | Where the IPC types live | 03: `skarn-protocols` feature `file-chooser-ipc`; 04: chooser library target | Chooser library (`default-features = false` for the portal); `skarn-protocols` stays Wayland-only → D44 |
| 31 | SIGKILL delay | 03: 1 s; 04: 2 s | 1 s (the portal owns the kill; its test expects "gone within 2 s") → D45 |
| 32 | Reply after `Request.Close` | 03: `(1, {})`; 04: response 2 | `(1, {})`; the frontend discards it (`xdp-request.c` unexports the request) → D32 |
| 33 | Chooser exit codes | 03: "writes one response and exits 0"; 04: 0/1/2/3/101 table | 04's table; the first stdout line decides → §4.1 |
| 34 | `writable` | 04: "Open read-only" checkbox; lead: none | Always `true` → D46 |
| 35 | Bookmarks | 04: GTK only; lead: GTK + KDE | Both, KDE via `roxmltree` → D47 |
| 36 | xdg-foreign | 03 §11.2: Smithay's `wayland::xdg_foreign` (its handle table is private — the blocker 02/04 found); 04 C-1: v2 only, `lookup`; 02: v2 + v1, `surface_for_handle` | In tree, v2 + v1, `surface_for_handle`; M5.1 (lead grouping) with an x11-only resolver from M3.6 → D51 |
| 37 | Transient marker | 02: `Transient` user data; 04: `WindowState.dialog_of` | 02's (also covers same-client and xdg-foreign parents) → D50 |
| 38 | Thumbnail API | 01 §12: `element(location, size, alpha)`, buffer private; 02 §6.8 needs `buffer()` or a `src` for cropping | `buffer()` + `element(location, src, size, alpha)`, buffers at scale 1/Normal → §2.5 |
| 39 | `Thumbnail` element variant | added by 01 CAP-13 and by 02 WP-U6 | Only M3.1 → D10 |
| 40 | Capture pointer helper | 01 CAP-04 puts it in `src/capture/scene.rs`, but `mod capture` is created by CAP-05 which "can start in parallel" | In `src/backend/render_elements.rs` (M1.5 has no dependency) → §2.4 |
| 41 | `src/state.rs` contention | 01 (delegates, fields, commit hook) and 02 (globals, fields, focus, cursor) both edit it heavily | Subsystem ownership rule → D7; remaining edits serialized (§6.0) |
| 42 | Window teardown notifications | 01: dirty marks at `toplevel_destroyed`/`remove_x11_window`; 02: new `on_window_closed` hook | One hook in `src/hooks.rs` created by M1.7 → D8 |
| 43 | XWayland exit loop | 02 calls the hook for space windows; the loop also drops minimized X11 windows (`src/xwayland.rs:629-640`) | Call `on_window_closed` for both → §2.7 |
| 44 | `capture::create_source` | 01 §7.3 provides server-created sources for events; no event of the final protocol creates objects | Not implemented → D20 |
| 45 | HDR in captures | 03 §11.2 "tone-mapped"; 01 §0.3 clip at reference white | Clip (existing path) → D30 |
| 46 | M2 auto-pick | Requested by the lead, designed by nobody | Portal knob `SKARN_PORTAL_AUTOPICK`; Skarn answers pickers `unavailable` until M3.7 → D31 |
| 47 | Failure responses | Cancel reasons and dialog `parent_closed` had no D-Bus mapping | → D32 |
| 48 | Data files and Makefile | 03: root `data/` + `Makefile`; 04: `file-chooser/data/skarn-file-chooser.desktop`, not installed by 03's Makefile | All in root `data/`, one Makefile installs the chooser `.desktop` too → D56, §5.6 |
| 49 | Workspace members | 02: `[".", "protocols", "portal", "file-chooser"]`; 03/04 without `"."`; `default-members` unspecified | Root is implicit; no `default-members` → D52 |
| 50 | `portal-probe` | 02 WP-U1 ships it with the protocol crate in M1, but it only works once the supervisor spawns it | Ships with M2.2 |
| 51 | Portal `debug` subcommands | 03 §3.7: "work when started by Skarn, e.g. from a bind" — a bind-spawned process is a regular client without `WAYLAND_SOCKET` | They connect through `WAYLAND_DISPLAY` like `--dev`: outputs/windows need `clients = "unsandboxed"`, identities/`--workspace` need `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` |
| 52 | Service file / unit | The lead's checklist mentions a D-Bus service file and a systemd unit; 03 §14 ships neither | Neither, with the rationale of §5.5 → D55 |
| 53 | Root `rust-version` | root 1.80, portal 1.87 (edition 2024), chooser 1.88 (iced) | Per-crate values kept; workspace toolchain ≥ 1.88 → D52 |
| 54 | `ready` meaning | 02: batch applied + name owned; 03: after session integration (incl. frontend restart) | Both: batch applied, name owned, stale sessions closed, restart requested → §3.1, §5.8 |
| 55 | `program` of dialog clients | 02 fills it from `SO_PEERCRED`, which for the portal's socketpair names the portal | `None` for dialog clients; listening-socket and security-context peers are named → §2.2 |
| 56 | wf-recorder | The lead's M1 names "wf-recorder-style" clients; Skarn implements no wlr-screencopy | ext-image-copy-capture clients only (grim ≥ 1.5, wl-screenrec) → D11 |
| 57 | `PR_SET_PDEATHSIG` | 03 sets it in `pre_exec`; the signal follows the spawning *thread* | Spawn from the portal's runtime (main) thread → §4.1 |
| 58 | fd 3 hand-over | 04: `dup2` to 3 clears CLOEXEC — not when the fd already is 3 | Clear `FD_CLOEXEC` explicitly in that case → §4.1 |
| 59 | Chooser threads vs `WAYLAND_SOCKET` | 04 starts the font prewarm thread before winit's `connect_to_env` removes the variable | Allowed only because the prewarm is pure Rust (std's env lock); no libc `getenv` users before `run()` → §4.1 |
| 60 | 03's media API | `SourceRef::Output { global }`, `DialogParent { pid }`, no environment/registration/parent-closed events | Deltas in §2.10 |
| 61 | Render borrow | 02 adds `capture: &CaptureState` to `RenderContext`; 01's output hook needs `&mut` capture inside the same `render_surface` | `RenderContext` is dropped before `capture_after_output_render` runs (after `queue_frame`) → §2.6 |
| 62 | Remember default | 03: on; open for the user | Portal constant `REMEMBER_DEFAULT = true` → D27 |
| 63 | Indicator | 01 Q4 open; 02 offers the UI kit | `[capture] indicator`, default true, M6.4 → D59 |

---

## 8. Open user questions — parameters with recommended defaults

Implementers build the recommended default; flipping it is a one-line change in the named place.

| Q | Question | Parameter | Recommended | Where |
|---|----------|-----------|-------------|-------|
| Q1 | May unsandboxed clients (grim, wl-screenrec, OBS wlrobs) capture directly, without the picker? | `[capture] clients = "unsandboxed" \| "portal"` | `"unsandboxed"` (Flatpak apps are always forced through the portal) | `CaptureConfig::default`, M1.6 |
| Q2 | Does "Remember this selection" start switched on? | `REMEMBER_DEFAULT` | `true` (the app explicitly asked for persistence; the switch only appears then) | `portal/src/screencast/start.rs`, introduced by M3.9 |
| Q3 | Show a "screen is being shared" indicator? | `[capture] indicator = true \| false` | `true` | `CaptureConfig::default`, M6.4 |
| Q4 | Build Screenshot + PickColor? | milestone M6.3 go/no-go | build only on approval; until then Screenshot is unrouted (gtk does not implement it here) | §6.6, Appendix A |
| Q5 | Accept that restarting a stale `xdg-desktop-portal` at Skarn start also retargets a second concurrent graphical session of the same user? | `SKARN_PORTAL_NO_XDP_RESTART=1` | accept (rare), keep the escape hatch | M2.5 |

RemoteDesktop remains out of scope.

---

## 9. Critic changes

A critic pass re-read the four designs and this contract against the frontend's D-Bus interfaces
(`/usr/share/dbus-1/interfaces`, xdg-desktop-portal 1.22.1, whose `screen-cast.c`, `screenshot.c` and
`xdp-session-persistence.c` were checked where noted) and the Skarn tree at `e871593`. These are all the changes it
made; everything else is the reconciler's text.

| # | Where | Change | Why |
|---|-------|--------|-----|
| C1 | D33, §2.8, §3.2 XML (`reject_reason.unsafe` summary), §3.3.5 | `Chord::is_safe` needs Super, Ctrl or Alt (or an F1–F24 / `XF86*` key); Shift alone no longer makes an app trigger safe; the dialog hint reads "Add Super, Ctrl or Alt" | Security: with "any modifier", an app could hold grabs on `Shift+a` … `Shift+z`, swallowing every capital the user types and learning when it was typed — the keylogger the rule exists to prevent |
| C2 | §3.2, §3.3.1, header | XML SHA-256 now `cf43ee6b…7f36`; server-only, client-only and unified checks, roundtrip, M1.1 test, per-feature checks and the root-level check on the Skarn copy re-run and passing; the previous file is kept as `scratchpad/skarn-portal-v1.reconciler.xml` | C1 changed one summary (wire format unchanged) |
| C3 | D38, §5.8, M2 milestone, M2.5 | Staleness = environment mismatch, or (frontend) public ScreenCast `version` 0; start time is no criterion; wait ≤ 1 s for the restart job before `ready` | "Started before the claim" is true of every frontend at every portal restart (crash, `pkill`, config toggle), so each restart would have restarted xdg-desktop-portal and -gtk and broken other apps' portal requests. `version` is copied once at frontend start, source types and cursor modes are bound live (`screen-cast.c`, checked). Consequence: after a portal crash, apps learn that their sessions are gone from M6.5's session file (`Closed` on restart); before M6.5 they only see their PipeWire nodes disappear |
| C4 | D36, §2.8, §5.8 | Exported map built from `WAYLAND_DISPLAY` + D37 + `child_env()` at spawn and every bind; fallback whenever `Disabled`/`Failed` (not only before the first `ready`); no fallback after exit 3 | `apply_cursor_config` returns early at startup (`cursor_selection` is preset in `src/backend/mod.rs`), so `XCURSOR_*` were never exported; a `DISPLAY` from an XWayland restart was lost after `Failed`; after exit 3 the activation environment belongs to another session |
| C5 | D40, §5.8 | Supervisor `Idle` state; `apply_config` acts on `portal` only after `start_portal()` ran | `apply_config` runs before `start_portal()` at startup (`src/backend/mod.rs:250-261`); a naive toggle spawns the portal twice |
| C6 | §3.1 GlobalShortcuts, §2.10 | Changed/cleared grabs are destroyed before new triggers are registered; BindShortcuts (and the no-dialog and Configure paths) wait ≤ 1 s for `registered`/`rejected` and return rejected rows with `""`; `RegisterShortcut` gets a reply channel (`MediaEvent::ShortcutRegistered` dropped) | Swapping two triggers of one app would be `rejected(taken)`; results could claim triggers Skarn refused |
| C7 | D32, §2.7 | Shortcuts dialogs are not cancelled when their parent closes | `skarn_shortcuts_dialog_v1.cancel_reason` has no `parent_closed`, yet §2.7 and D32 promised it |
| C8 | §3.1 "Errors versus events" | Unknown bitfield bits ignored; unknown `mode` / `persist_mode` handled as value 0 | The generated code yields `WEnum::Unknown`; the contract defined neither an error nor a behaviour |
| C9 | D21, §3.1 | The picker gets `workspace` only with the `workspace_source` capability; preselects of disallowed types are ignored, a single selection keeps the first | Otherwise the "All monitors" tile could lead to an inert source and a failed Start |
| C10 | D27 | Remember off → explicit `persist_mode = u 0` | The spec reads an absent `persist_mode` as "as requested"; only 1.22's implementation drops to 0 without `restore_data` (`xdp-session-persistence.c`, checked) |
| C11 | §3.1 FileChooser, §4.1, §4.2 | `modal` absent = true (D-Bus default); `parent_closed` arriving after the response line keeps the result | The flow's `modal ? modal : 0` left the default open; the answer and the parent's closing can race |
| C12 | §4.1 | `libc::close_range(4, …, CLOSE_RANGE_CLOEXEC)` in the chooser's `pre_exec` | "No other fd is inherited" was asserted, not arranged: libraries in the portal (GBM, PipeWire) own fds whose flags the portal does not control |
| C13 | D31, §5.7, M2 milestone | `SKARN_PORTAL_AUTOPICK` honoured only by debug builds; the M2 milestone runs the dev build | A forgotten variable would be a consent bypass for every app, sandboxed ones included |
| C14 | §2.4, §2.7, §2.9, §6.0, M1.9, M6.4 | `CaptureHandler::capture_sessions_changed` and the hook `on_capture_sessions_changed` (M1.9 calls it, M6.4 fills it) | The indicator (D59) had no way to learn that sessions started or ended on an idle screen; without the hook M6.4 would have edited `src/capture/*` in parallel with M6.1 |
| C15 | §2.4, M1.9 | Inert cursor-session stub until M6.1 | `create_pointer_cursor_session` is part of the version-1 manager; nothing said what Skarn does with it before M6.1 |
| C16 | §2.2, M2.2 | `create_dialog_client` inserts an unparented `PortalDialog` client from M2.2 on (`parent(0, "")`) | D15 and the XML promise "accepted without a parent" before `dialog_clients`, but the insertion site was only scheduled for M5.2 |
| C17 | M2.2 | `portal-probe` ships with its full command set | M3.7, M4.2, M4.3 and M5.2 test with probe commands, but none of them lists the probe among its files |
| C18 | §2.7 | `on_output_added` runs at the end of a successful `connector_connected` | `create_global` is followed by `initialize_output`, which can fail and remove the global again |
| C19 | M1 milestone | Display-rate streaming is checked with `capture-probe --dmabuf`; wl-screenrec is optional | wl-screenrec needs VA-API encoding, which NVIDIA (the target machine) lacks: the milestone was not executable there |
| C20 | M5 milestone | `GDK_DEBUG=portals gtk4-demo`; the X11 case is a GTK 3 app with `GDK_BACKEND=x11 GTK_USE_PORTAL=1` | GTK 4.22 has no `GTK_USE_PORTAL` (only `GDK_DEBUG=portals`/`no-portals`, checked in `libgtk-4.so.1`) |
| C21 | §3.4, D12, D58, §3.3.1, Appendix A, `scratch-contract/m63-draft` | Interfaces never change version; M6.3 adds a portal-only global `skarn_screenshot_manager_v1` and `skarn_color_picker_v1` (version 1), compile- and runtime-checked; impl Screenshot version 3 with `AvailableTargets = 3`; a non-interactive request without `permission_store_checked` shows the picker | The version-2 draft made `create_workspace_source` hand out version-2 `ext_image_capture_source_v1` objects (that interface's maximum is 1; wayland-backend does not check) — shown at runtime by `m63-draft/tests/versions.rs`; the installed impl Screenshot interface is version 3; without the hint a non-interactive screenshot would have no consent step |
| C22 | M6.3, M6.5, §6.0 | M6.3 also edits `portal/src/dbus/mod.rs` and `portal/src/media/{api,mod}.rs`; M6.3 and M6.5 are no longer parallel | Serving a new D-Bus interface and adding media commands touch those files; M6.5 works in the same `main.rs`/`dbus/mod.rs` lane |
| C23 | D22, §7 #15, M3 milestone | The tile is labelled "All monitors" | The lead's default names the tile "All monitors"; the contract had relabelled it "All screens" without a reason |

---

## Appendix A — optional M6.3: `skarn_screenshot_manager_v1` (Screenshot, PickColor)

Only if Q4 is approved. It replaces the earlier draft that bumped every interface to version 2 (kept as
`scratch-contract/v2-draft/` for comparison only): a version-2 `skarn_portal_manager_v1` would create version-2
`ext_image_capture_source_v1` objects through `create_workspace_source`, although that interface only has version 1
(§3.4).

Compile- and runtime-checked as `scratchpad/design/scratch-contract/m63-draft/protocols/skarn-portal-v1-m63-draft.xml`
(SHA-256 `a0b302f449036bc74c652c8d0460b4c677a288b2e629ca39b63274d6e694e294`;
`cargo test --offline -p skarn-protocols-m63-draft`). It is the §3.2 file with:

* the protocol description's first sentence naming both globals ("Its globals, skarn_portal_manager_v1 and (only
  when Skarn implements screenshots) skarn_screenshot_manager_v1, are advertised to and bindable by exactly one kind
  of client …");
* a new global **`skarn_screenshot_manager_v1`, version 1**, with the manager's visibility rule
  (`ClientRole::Portal`, plus the D5 development switch); its presence is the capability. `error { invalid_string =
  0 }`; `destroy` (objects created through it are not affected); `create_screenshot_picker(new
  skarn_screencast_picker_v1)` — a picker configured and answered like one from `create_screencast_picker`, except
  heading "Take a screenshot", button "Take Screenshot", a single selection (`set_multiple` ignored) and no remember
  switch (`set_persist` ignored, `done` reports remember 0); `create_color_picker(new skarn_color_picker_v1, string
  parent_window)`;
* a new interface **`skarn_color_picker_v1`, version 1**: `destroy`; events `picked(string output, int x, int y)`
  (the pixel in the buffer an output capture of that output produces: upright, native resolution) and
  `cancelled(uint reason)` with `cancel_reason { dismissed = 0, unavailable = 1 }`.

Skarn: `PortalState::new` creates the second global only when M6.3 ships; pickers created through it carry the
screenshot purpose in their user data; `ModalOwner` gains `ColorPicker(ObjectId)`; the color picker is a modal
crosshair overlay (Esc cancels, a click picks; drawn by `overlay_elements`, never captured).

Portal: impl `org.freedesktop.impl.portal.Screenshot` **version 3** (the version the installed interface file
documents), `AvailableTargets = 3` (Screen, Window; Area and Active Window are not offered).

* `interactive`, or `target = 2` (a window has to be chosen) → a screenshot picker (types: `target` 1 →
  monitor|workspace, 2 → window, absent → both), then one frame of the chosen source with the cursor switch applied.
* Otherwise (non-interactive, `target` 1 or absent) → one shm frame of the workspace source (the only output when
  there is one), `paint_cursors = 0` — **only when `permission_store_checked` is true.** xdg-desktop-portal 1.22
  asks for the `screenshot` permission itself (Access dialog, host apps included) before it calls a version ≥ 2
  backend with a non-interactive request and then sets that hint (`screenshot.c`, checked); without the hint the
  request is handled as interactive, so the picker is the consent.

The PNG goes to `$XDG_PICTURES_DIR/Screenshots/Screenshot from YYYY-MM-DD HH-MM-SS.png` (fallback `$HOME`), returned
as a `file://` `uri` (the frontend registers it in the document portal for sandboxed apps). PickColor →
`create_color_picker` → `picked(output, x, y)` → capture that output once (shm, no cursor) and return
`color = (r/255, g/255, b/255)` from the SDR capture. Add `org.freedesktop.impl.portal.Screenshot` to `skarn.portal`
and route it in `skarn-portals.conf`.
