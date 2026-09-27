# 01 — S2 native panel: architecture, the two helpers and their protocol

> **Contract.** This draft is amended by `00-contract.md`, whose §0 wins over it. Sections that 00
> overrides start with a **Contract** note naming the amendment; everything else stands as
> written. Package ids, dependencies, lanes, hot files and waves are 00 §2's; decisions to revisit
> are settled in 00 §0.3.

Design document for milestone S2, area **architecture / helpers / protocol**. It follows the house
style of `docs/design/shell/00-contract.md` and `docs/design/portal/00-contract.md`: decisions with
ids, exact interfaces, work packages with files, dependencies, lanes, hot files and acceptance tests,
then risks, decisions the user might revisit, and the interfaces this area provides and consumes.

Nothing in the repository, the user's files or the running session was changed to write it. The
only commands run were read-only (`grep`, `sed`, `ls`, `pacman -Q`, `nm -D`, `systemctl is-active`,
and `qalc -t` on constant expressions, whose config file was checked to be untouched afterwards).

**Sources.** Research reports under `target/shell-reports/s2/`: `architecture-protocol.md` (cited
**[AP §n]**), `helper-services.md` (**[HS §n]**), `ux-spec.md` (**[UX §n]**), `kit-renderer.md`
(**[KR §n]**). Code is cited as `path:line` and was read for this document. **[U]** marks a claim
not verified here.

**Scope.** The panel *core* in Skarn at the level of boundaries (state ownership, the per-turn step,
hooks, the API the drawing areas use), the supervision of the helpers, the transport, the complete
message catalogue, the two helper binaries and their services, security, performance, tests and the
work packages that build all of it. Drawing (the bar, popups, the kit's new primitives, the native
lock screen's pixels, the polkit dialog's pixels) belongs to the other S2 documents; this one says
exactly what they get and what they call. Cross-area package ids are written `S2.KIT.*`, `S2.UI.*`,
`S2.LOCK.*` as placeholders for the integrator.

---

## 0. Decisions

> **Contract (00):** ARC-20 is narrowed by A11 (locking is refused when skarn-auth is missing,
> `Failed` or reports PAM unavailable; a held lock never needs it). ARC-6's pixel format, ARC-7
> and ARC-18 stand; the store that receives the pixels is the kit's (A8).

| Id | Decision | Why / source |
|----|----------|--------------|
| ARC-1 | **Skarn owns every piece of panel state and draws every pixel.** Helpers own only what needs the outside world: buses, PipeWire, network, `/proc` and NVML, files of foreign formats, PAM. Skarn's panel code never does D-Bus, network, image decoding of foreign formats, markup parsing of foreign text, or blocking file I/O. | user decision; [AP §2.1] (GNOME's stalls came from I/O and parsing in the compositor, not drawing); contract rule 1.1 (`docs/design/shell/00-contract.md:982-1007`) |
| ARC-2 | **Two helpers**: `skarn-panel-helper` (unprivileged, sandboxed with Landlock, "the world") and `skarn-auth` (PAM for the lock screen and the polkit agent, nothing else, no network, no decoders, not sandboxed with `no_new_privs` because PAM and polkit's fallback need setuid helpers). | user decision; [AP §6]; [HS §1.4, §7] (`/usr/bin/unix_chkpwd` is setuid, NNP would break it) |
| ARC-3 | **Two crates**, `panel-helper/` (`skarn-panel-helper`) and `auth/` (`skarn-auth`), each a lib + one bin, plus a shared crate `panel-proto/` (`skarn-panel-proto`). Two crates rather than one crate with two binaries, so that `skarn-auth` cannot link a decoder, an HTTP client or PipeWire by accident and can be audited alone. | [AP §6] "skarn-auth can be tiny and hardened … audited on its own" |
| ARC-4 | **Transport: one `socketpair(AF_UNIX, SOCK_SEQPACKET)` per helper**, inherited by the child, named in `SKARN_HELPER_FD`; frames of at most 64 KiB, messages of at most 4 MiB, postcard-encoded Rust enums from `skarn-panel-proto`, fds with `SCM_RIGHTS` bound to one message. Not a Wayland protocol (4096-byte cap, `protocols/protocols/skarn-portal-v1.xml`), not the IPC socket (public, JSON). | [AP §4.3] |
| ARC-5 | **Message model: per-domain `Snapshot` + whole-object `Upsert`/`Remove` + `Done{seq}`**, applied atomically at `Done`, one repaint per turn; the replica survives helper restarts, marked stale. The IPC's proven model (`ipc/src/replica.rs:1-3`, `docs/IPC.md:836-866`). | [AP §4.4] |
| ARC-6 | **Images are sealed memfds of decoded, premultiplied ARGB8888** (the kit's in-memory format, `src/decor/image.rs:1-3`), content-addressed by a 128-bit `ImageId`, pre-scaled by the helper to the physical size Skarn asked for. Theme icon *names* never travel as pixels: Skarn resolves them with `skarn-icons`. Icons from app-supplied paths (`IconThemePath`, `file://` notification icons) are decoded by the helper. | [AP §4.5] |
| ARC-7 | **The wallpaper is drawn by Skarn and decoded by the helper**: Skarn asks for the current wallpaper cover-scaled to each output's physical size and keeps the GPU texture; a helper restart does not blank it. Skarn gains no JPEG/WebP decoder. This overrides [KR §5 K.7]'s decode thread in Skarn and follows [AP §4.5] ("decoding only in the helper"). | task ("decoding only in the helper"); [HS §14] proposed the opposite, see §16 D-R4 |
| ARC-8 | **Launching: Skarn spawns.** The catalogue carries each entry's and action's argv with field codes already expanded for "no files"; Skarn runs it through `Skarn::spawn_in` (`src/config/mod.rs:1407`), which adds a granted xdg-activation token (`src/config/mod.rs:1440`, `src/activation.rs:74`). `DBusActivatable` entries go to the helper with a token Skarn minted; web search and links are `xdg-open` spawned by Skarn. | [HS §11]; S1 spawn semantics |
| ARC-9 | **Tokens for foreign activations** (tray `Activate`, notification actions, D-Bus activation) are minted by Skarn at the click (`ActivationState::child_token`, granted) and travel inside the request; the helper never asks Skarn for one. | removes a round trip; the click is the user's intent |
| ARC-10 | **Supervision reuses the portal's machinery**, extracted into `src/helpers/` (restart policy 1 s .. 30 s, 5 restarts per 60 s, pidfd watch, SIGTERM then SIGKILL after 2 s, binary lookup in three fixed places, never `PATH`). The portal keeps its behaviour. | `src/portal/supervisor.rs:208-344`, [AP §5] |
| ARC-11 | **Exact-build matching** by a `BuildId` computed at build time from the source of `skarn-panel-proto` and the workspace version; both ends compare it in `Hello`; a mismatch makes the helper exit 2 ("cannot run here") and Skarn stop restarting it. | [AP §7] |
| ARC-12 | **D-Bus names are claimed with `DoNotQueue` and without `ReplaceExisting`/`AllowReplacement`**: never take a name from an owner, report `Taken{owner}` per service, claim it later if it becomes free. A taken `StatusNotifierWatcher` still leaves the tray working as a *host* of the other watcher. | task; [AP §8]; [HS §1.2] |
| ARC-13 | **`[general] panel = false` (default) starts no helper** and draws nothing; switching it on or off at reload starts or stops both helpers. | task; S1 `[general] portal` precedent (`src/config/mod.rs:232`) |
| ARC-14 | **Secrets travel only Skarn → skarn-auth**, in a `Secret` type that zeroes itself, has a redacting `Debug`, and is encoded into a zeroed-on-drop buffer; the auth link logs variant names only. | [AP §4.6] |
| ARC-15 | **Continuous controls are latest-value-wins, one request in flight per control**; the slider draws from local state, echoes are ignored for 250 ms after release. | [AP §4.6] |
| ARC-16 | **HTTP by `curl` child processes**, not an in-process TLS stack: four low-rate uses (weather, IP location, currency rates, MPRIS art), no TLS crypto crate in the workspace today (`Cargo.lock` has no rustls, ring or aws-lc-rs), `file://` for tests for free, and the curl process inherits the helper's sandbox. | [HS §10] offered it; §16 D-R2 |
| ARC-17 | **Calculator: `qalc -t` with `LC_NUMERIC=C.UTF-8`** (decimal point, verified: `qalc -t "2^0.5"` prints `1,414213562` under the user's `en_SE` and `1.414213562` with `LC_NUMERIC=C.UTF-8`), input commas between digits normalised to points when the user's locale uses a decimal comma, `fend-core` in-process as the fallback with ECB rates. | [HS §12]; measured here |
| ARC-18 | **Clipboard history: Skarn feeds, the helper stores.** Skarn hands the helper a pipe read end for each new clipboard selection (never reading it itself); restoring an entry comes back as sealed memfds that Skarn offers through its owned selection (`src/selection.rs:480`). | [HS §13]; [AP §6] |
| ARC-19 | **Notification timers belong to Skarn** (it knows visibility, hover, fullscreen, lock, DND); the helper never expires a notification on its own, and a hidden toast is not a close. | [HS §17 Q1]; [UX §6.3] |
| ARC-20 | **The lock never depends on a helper to lock, only to unlock.** A dead `skarn-auth` leaves the session locked and says so on the lock screen; it is restarted by the policy. | [AP §5]; S1 lock semantics (`src/lock.rs:17-20`) |

---

## 1. Processes and ownership

### 1.1 Picture

```
                                Skarn (calloop main thread)
 ┌─────────────────────────────────────────────────────────────────────────────────────────┐
 │ src/panel/   PanelState: model replica · image store · requests · controls · auth state  │
 │              per-turn panel_refresh() · hook bodies · API for the drawing areas          │
 │ src/helpers/ HelperSupervisor ×2 (policy, pidfd, kill timer, binary lookup)              │
 │ src/panel/link.rs  SEQPACKET peer (Generic source, non-blocking, budgeted)               │
 │ worker `skarn-panel-img`: maps and copies images > 4 MiB (wallpapers)                    │
 └──────────────┬───────────────────────────────────────────────────────┬──────────────────┘
      fd (SKARN_HELPER_FD), SEQPACKET                          fd (SKARN_HELPER_FD), SEQPACKET
 ┌──────────────▼─────────────────────────────────┐   ┌───────────────▼──────────────────────┐
 │ skarn-panel-helper   (Landlock, NNP)           │   │ skarn-auth   (not NNP, non-dumpable) │
 │ tokio current-thread: link, publisher,         │   │ tokio current-thread: link, polkit   │
 │   session bus: SNI watcher+host, dbusmenu,     │   │   agent on the system bus, agent-    │
 │   Notifications server, MPRIS, app D-Bus       │   │   helper socket / setuid fallback    │
 │   activation; system bus: logind              │   │ thread `skarn-auth-pam`: PAM for the │
 │ thread `panel-pw`: PipeWire main loop          │   │   lock screen (pam_start_confdir)    │
 │ blocking pool (≤ 4): desktop scan, decode,     │   │ no network, no decoders, no session  │
 │   thumbnails, NVML, persistence                │   │   bus                                │
 │ children: qalc, curl (inherit the sandbox)     │   │ child: polkit-agent-helper-1 (only   │
 └────────────────────────────────────────────────┘   │   when the socket is unavailable)    │
                                                      └──────────────────────────────────────┘
```

Both binaries live in `LIBEXECDIR` (`/usr/lib/skarn` by default, baked in at build time,
`src/portal/supervisor.rs:111-117`) next to the portal and are found like it (§3.2).

### 1.2 What lives where

| Feature | Skarn | skarn-panel-helper | skarn-auth |
|---------|-------|--------------------|------------|
| Bar, popups, toasts, lock screen, polkit dialog, power grid, pickers: layout, hover, focus, text fields, animations | all | – | – |
| Clock, calendar, notification ages, toast reading-time timers, doughnut ring, MPRIS position extrapolation | all (local clocks) | position samples only | – |
| Opened apps, previews, per-window matching of audio streams and MPRIS players | all (matches by pid chain, then app id) | supplies pid chains, `application.*` props, player pids | – |
| Launcher filtering and ranking | all (over the replicated catalogue, same frame) | catalogue, favourites persistence | – |
| App launch | spawns argv with a token | expands field codes; D-Bus activation | – |
| Calculator | debounce, result display, copy through the owned selection | `qalc` / `fend-core`, rates | – |
| Tray | icons, menus drawn, hit-tests | watcher, host, `Activate`, dbusmenu | – |
| Notifications | history list, toasts, timers, DND effect | `org.freedesktop.Notifications`, markup → spans, images, history and DND persistence | – |
| Mixer, devices | sliders (local while dragging) | PipeWire nodes, devices, profiles, defaults | – |
| MPRIS | cards, controls, seek slider | players, metadata, art fetch/decode, blurred art variant | – |
| Stats | dials | `/proc`, NVML, amdgpu sysfs (only while watched) | – |
| Weather | card, bundled SVG backgrounds | Open-Meteo, IP location, cache | – |
| Clipboard manager | UI; feeds new selections (pipe fds); offers restored entries | store, dedupe, thumbnails, file icons, persistence | – |
| Wallpaper | texture per output, crossfade, picker UI | folder scan, thumbnails, full decode to output size | – |
| Power grid | UI; logout is Skarn's `exit` | logind `Can*`, `Suspend`/`Hibernate`/`Reboot`/`PowerOff` | – |
| Lock | native locker, idle timers (existing idle core), DPMS | logind `Lock` signal, `PrepareForSleep` delay inhibitor, `SetLockedHint` | PAM conversation |
| Polkit | dialog | – | agent registration, `BeginAuthentication`, helper conversation |

### 1.3 `panel = false`

* No helper process is started, no `src/panel` source is registered, no image is held, the model is
  empty, no exclusive zone is reserved, and no hook body does more than test `self.panel.enabled`.
  The Quickshell port keeps working exactly as in S1 and owns the D-Bus names it claims.
* `false → true` at reload: both helpers start (clean restart history), a fresh model fills from
  their snapshots. `true → false`: both get SIGTERM (SIGKILL 2 s later), the model and images are
  dropped at once, the UI areas are told through `on_panel_enabled_changed(false)` (§2.5).
* The startup gate (`src/portal/supervisor.rs:527`) waits for the panel helper's name claims only
  when the panel is enabled at startup (§2.3).

---

## 2. Skarn side: the panel core (`src/panel/`)

### 2.1 Files

> **Contract (00):** A2: these files live under `src/panel/core/` (`src/panel/mod.rs` is CFG.1's
> `Panel`); `images.rs` is the protocol glue only, the store is KIT.3's (A8); `PanelConfig` is
> CFG.1's `src/panel/config.rs`.

| File | Holds | Package |
|------|-------|---------|
| `src/panel/mod.rs` | `PanelState`, `PanelConfig` (`[panel]`), lifecycle (`start_panel`, `set_panel_enabled`, `stop_panel`), `panel_refresh`, hook bodies, `PanelStatus` | CORE.2 |
| `src/panel/link.rs` | `Link`: the SEQPACKET peer as a calloop `Generic` source; frame reassembly, fd collection, the outbound queue, protocol-error detection | CORE.2 |
| `src/panel/model.rs` | `PanelModel`: one replica per domain, staged batches, `apply_done`, stale flags, bounds | CORE.2 |
| `src/panel/requests.rs` | `Requests` (ids, reply targets, timeouts) and `Controls` (latest-wins) | CORE.2 |
| `src/panel/images.rs` | `ImageStore`: memfd validation, import, LRU, release, the `skarn-panel-img` worker | CORE.3 |
| `src/panel/clipboard.rs` | the feed (offers, pipes) and restore (owned selection) | CORE.4 |
| `src/panel/auth.rs` | the auth link: unlock attempts, polkit request queue, secrets, sleep lock | CORE.5 |
| `src/panel/launch.rs` | argv spawning, terminal wrapping, D-Bus activation requests, `xdg-open`, search URL encoding | CORE.6 |
| `src/panel/tests.rs` (+ `tests/` fixtures) | the in-process harness with a fake helper peer (§13.2) | CORE.2–CORE.6 |
| `src/helpers/{mod,policy,process}.rs` | generic supervision extracted from the portal (§3) | CORE.1 |

The drawing areas add their own files under `src/panel/ui/` (bar, popups, toasts, pickers) or
`src/ui/` (dialogs); they read `PanelState` through the API of §2.6 only, never the link.

### 2.2 `PanelState`

> **Contract (00):** A2: this struct is `PanelCore`, the `core` field of `Panel`; `enabled` and
> `config` are `Panel`'s own fields; `images` is the kit's `ImageStore` in `Decorations` (A8).

```rust
/// `Skarn::panel`. Everything the native panel knows that is not drawing state.
pub struct PanelState {
    /// `[general] panel`.
    pub enabled: bool,
    /// `[panel]`, as last applied.
    pub config: PanelConfig,
    /// The two supervised processes (src/helpers).
    helper: HelperSupervisor,
    auth: HelperSupervisor,
    /// The links while their process runs and the handshake passed.
    link: Option<Link<ToSkarn, ToHelper>>,
    auth_link: Option<Link<FromAuth, ToAuth>>,
    /// Replicas of the helper's domains (survive restarts, marked stale).
    pub model: PanelModel,
    /// Decoded images the helper sent, by id.
    pub images: ImageStore,
    requests: Requests,
    controls: Controls,
    /// What the UI areas have not looked at yet (`panel_take_changes`).
    changed: DomainSet,
    events: Vec<PanelEvent>,
    /// The auth side's state machine (unlock attempts, polkit queue).
    pub auth_state: AuthState,
    /// What is visible (the helper throttles what nobody sees).
    watch: WatchSet,
    watch_sent: WatchSet,
    /// Clipboard feed state (current offer serial, pending pipes).
    clipboard: ClipboardFeed,
    /// Per-service status from both helpers.
    pub services: BTreeMap<Service, ServiceState>,
}
```

`Skarn` gains one field `pub panel: PanelState` (`src/state.rs:248`, append-only, next to
`pub portal: PortalState` at `src/state.rs:361`).

### 2.3 Lifecycle

> **Contract (00):** A16: the gate's waiters are `{Portal, PanelNames, AuthAgent}` (CORE.1 builds
> it, CORE.2 and CORE.5 report); `set_panel_enabled` runs from the body of
> `on_panel_config_changed` (A24).

| Moment | What happens |
|--------|--------------|
| `finish_startup` (`src/backend/mod.rs:304-327`) | after `state.start_portal()` and before `arm_startup_gate`: `state.start_panel()`. It starts both helpers when `[general] panel = true`, else only records the config (the supervisor's `Idle` → `Disabled`, as the portal's `start_portal`, `src/portal/supervisor.rs:984-995`). |
| startup gate | `StartupGate` (`src/portal/supervisor.rs:527-557`) becomes a set of pending conditions: `Portal` (as today) and `PanelNames` (only when the panel starts enabled). `PanelNames` clears when the panel helper has reported a final state (`Ready`, `Taken` or `Unavailable`) for `Notifications` and `TrayWatcher`, when the helper fails, or when the panel is disabled. The existing 2 s timeout (`:123`) still opens the gate whatever is pending. So `[general] startup` can never race the helper for `org.freedesktop.Notifications`, and a notification sent by a startup program cannot D-Bus-activate Plasma's `plasma_waitforname` ([HS §1.2]). |
| `apply_config` | `set_panel_enabled(general.panel)` and, when enabled, `panel_config_changed(&config.panel)` → a `Config` message to the helper when the part it uses changed. |
| helper process exits | supervisor → `RestartPolicy`; the link is dropped; every domain is marked stale; pending requests are answered `Failure::HelperGone` to their targets; controls release their slots; open tray menus close (event `MenuGone`). |
| auth process exits | unlock attempt in flight → `UnlockOutcome::ServiceRestarting` shown by the lock UI, session stays locked; open polkit dialog is cancelled (polkitd times the request out itself). |
| exit (`main_loop`, `src/backend/mod.rs:377-384`) | `state.stop_panel()` right after `state.stop_portal()`: SIGTERM to both, no wait. The helpers also exit on link EOF. |

### 2.4 The per-turn step

`src/backend/mod.rs:333-376` gains one line, **after `state.idle_refresh()` and before
`state.ipc_refresh()`**:

```rust
// After everything that changes windows, focus, the lock and idle this turn: helper batches
// that completed (`Done`) are applied, the UI is told once, and what the panel queued goes out.
state.panel_refresh();
```

`panel_refresh` returns at once when `!self.panel.enabled` or nothing is dirty. Otherwise, in order:

1. **Apply staged batches.** Link callbacks only *decode and stage*; every `Done` received this turn
   is applied here, in order, atomically per `Done` (§5.2). Images imported this turn are
   registered. The union of changed domains goes into `changed`.
2. **Expire.** Requests past their deadline are answered `Failure::Timeout` (§5.3); control echo
   windows that ended are closed.
3. **Tell the UI once.** If `changed` or `events` is non-empty, call the UI area's
   `panel_ui_changed()` (a function the UI area defines, empty until it exists), which calls
   `panel_take_changes()` and schedules the repaints it needs. One call per turn whatever the number
   of messages.
4. **Watch.** If `watch != watch_sent`, send `ToHelper::Watch(watch)`.
5. **Controls.** Send the pending value of each control whose slot is free (§5.4).
6. **Flush.** Write the outbound queues of both links as far as the sockets take (§4.3).

The step never blocks and never allocates in proportion to anything but what changed.

### 2.5 Hooks

> **Contract (00):** A24: `on_panel_enabled_changed` is replaced by CFG.3's
> `on_panel_config_changed(&PanelConfigDiff)` (its `enabled` field). The power-hook body (the
> sleep lock's check) is CORE.5's; the others CORE.2's (00 §1.6).

Bodies this area adds to existing hooks (`src/hooks.rs`, append-only):

| Hook | Body | Why |
|------|------|-----|
| `on_lock_changed(locked)` (`src/hooks.rs:186`) | `self.panel_lock_changed(locked)` | `LockState` to both helpers (logind `SetLockedHint`, polkit dialogs wait while locked); a sleep lock waiting for `lock_ready` is re-checked |
| `on_output_added`, `on_output_removed` (`:219`, `:230`) | `self.panel_outputs_changed()` | the image sizes the helper renders at depend on the largest scale; wallpaper decodes per output size |
| `on_config_reloaded(result)` (`:265`) | none: `apply_config` already calls `set_panel_enabled` and `panel_config_changed` | – |
| `on_output_power_changed` (`:175`) | `self.panel_lock_check()` | a sleep lock counts an output going dark as locked, like `lock_check` |

New hooks this area creates (with their call sites):

| Hook | Called from | Bodies |
|------|-------------|--------|
| `on_clipboard_changed(owner: ClipboardOwner)` | `SelectionHandler::new_selection` (`src/selection.rs:515`, Wayland and data-control sources), `XwmHandler::new_selection` (`src/xwayland.rs:700`, X clients), `Skarn::set_owned_selection` (`src/selection.rs:480`, Skarn's own) — clipboard target only | CORE.4 `panel_clipboard_changed` |
| `on_panel_enabled_changed(enabled)` | `set_panel_enabled` | the UI areas (exclusive zone, drop textures), the IPC area (if it publishes panel status) |
| `on_panel_service_changed(service, &ServiceState)` | `panel_refresh` when a `Status` changed | the UI areas ("Handled by another program" hints), the IPC area |

```rust
/// Who owns the clipboard now, for the clipboard history (S2 CORE.4).
pub enum ClipboardOwner {
    /// A Wayland or data-control client: its source (to ask for data), pid and the app id of its
    /// most recently focused toplevel.
    Client { source: SelectionSource, pid: Option<u32>, app_id: Option<String>, sandboxed: bool },
    /// An X client through the XWM: `mime_types` as offered.
    X11 { mime_types: Vec<String> },
    /// Skarn itself (a screenshot, OCR text, a calculator result, a restored history entry).
    Skarn { selection: Arc<OwnedSelection>, from_history: bool },
    /// Cleared.
    None,
}
```

### 2.6 API for the drawing areas

> **Contract (00):** A2, A8: `panel.model` is `panel.core.model`; `panel.images.get` is the kit's
> `ImageStore::get` (KIT.3). The functions stand; `panel_copy_text` is CORE.6's.

All on `impl Skarn` unless noted; none blocks; none needs the helper to be up (they degrade).

| Function | Meaning |
|----------|---------|
| `panel_take_changes(&mut self) -> (DomainSet, Vec<PanelEvent>)` | what changed since the UI last looked, and the transient events (toasts to show, menu trees, replies) |
| `panel.model` (field, read-only by convention) | the replicas: `apps`, `favourites`, `tray`, `notifications`, `prefs`, `audio`, `players`, `stats`, `weather`, `clipboard`, `wallpapers`, `power`; each with `synced: bool`, `stale: bool` |
| `panel.images.get(id) -> Option<&PanelImage>` | pixels and size for the kit's image primitive (`S2.KIT` image package); `touch(id)` on draw for the LRU |
| `panel_request(&mut self, req: Req, target: ReplyTarget) -> Result<ReqId, NotConnected>` | send one request; its `Reply` comes back as `PanelEvent::Reply{target, result}` |
| `panel_set_control(&mut self, key: ControlKey, value: ControlValue)` | latest-wins (volume, seek); `panel_release_control(key)` on drag end |
| `panel_set_watch(&mut self, watch: WatchSet)` | the UI says what is visible: stats card, weather card, MPRIS positions, wallpaper picker, clipboard manager |
| `panel_want_images(&mut self, ids: &[ImageId])` | ask for images the store evicted but that became visible again |
| `panel_launch(&mut self, app: &AppId, action: Option<&str>)` | spawn an app or one of its desktop actions (§6.4) |
| `panel_open_url(&mut self, url: &str)` | `xdg-open` for `http`, `https`, `mailto` only |
| `panel_web_search(&mut self, query: &str)` | `search_url` with `%s` percent-encoded (RFC 3986 unreserved kept) |
| `panel_copy_text(&mut self, text: &str)` | calculator result etc.: `set_owned_selection(Clipboard, OwnedSelection::text(..))` |
| `panel_tray_activate(&mut self, item, gen, kind, pos)`, `panel_notification_invoke(&mut self, id, key)` | mint a token and send the request (ARC-9) |
| `panel_unlock(&mut self, secret: Secret) -> AttemptId`, `panel_unlock_respond`, `panel_unlock_cancel` | the native lock screen's side of PAM (CORE.5) |
| `panel_polkit_start(&mut self, req, identity)`, `panel_polkit_respond(req, secret)`, `panel_polkit_cancel(req)` | the polkit dialog's side |
| `panel_status(&self) -> PanelStatus` | enabled, both helpers' process states, services; for the IPC area and the test socket |

`PanelEvent`:

```rust
pub enum PanelEvent {
    /// A request's answer (or its failure) for whoever sent it.
    Reply { target: ReplyTarget, result: Result<Answer, Failure> },
    /// A notification arrived (not a snapshot replay): the toast decision is Skarn's.
    NotificationArrived { id: NotifId, replaced: bool },
    /// An open tray menu's layout changed.
    MenuChanged { item: ItemId, gen: u32, tree: MenuTree },
    /// A tray menu can no longer be shown (item gone, helper gone).
    MenuGone { item: ItemId },
    /// logind asked to lock (`loginctl lock-session`).
    LockRequested,
    /// The session is about to sleep: lock now; the core answers the helper itself (§7.3.12).
    SleepImminent,
    /// The auth side: prompts, messages and outcomes (§6.5).
    Unlock(UnlockEvent),
    Polkit(PolkitEvent),
}

/// Where a reply goes. The UI areas add variants as they need them (append-only).
pub enum ReplyTarget { None, Menu { item: ItemId, popup: u64 }, Calc { generation: u64 },
    ClipboardRestore { entry: ClipId }, Wallpaper { output: String, generation: u64 },
    WallpaperThumbs, Control(ControlKey), Power, DbusLaunch { app: AppId, action: Option<String> } }
```

### 2.7 Threads in Skarn

> **Contract (00):** A8: `skarn-panel-img` only copies clipboard-restore memfds larger than 4 MiB
> into `Arc<[u8]>`; images are mapped and uploaded in bands by the kit, never copied on the main
> thread.

| Thread | Owner | Blocks on |
|--------|-------|-----------|
| `skarn-panel-img` (1, started lazily) | CORE.3 | `mmap` + copy of images larger than 4 MiB (wallpapers ≤ 256 MiB); results through a calloop channel |

Nothing else: the links are non-blocking `Generic` sources on the main thread, spawns happen on the
main thread like every spawn (`src/portal/supervisor.rs:326-332`), and memfd validation (`fstat`,
`F_GET_SEALS`) is two cheap syscalls.

---

## 3. Supervision (`src/helpers/`)

### 3.1 Extraction from the portal

`src/portal/supervisor.rs` (2380 lines) mixes three things: generic process supervision, the
portal's Wayland client, and the session environment. CORE.1 moves the generic part, unchanged in
behaviour, into `src/helpers/`:

| Item | From | To |
|------|------|----|
| `RestartPolicy`, `Verdict`, `PortalExit` → `HelperExit` (alias kept) | `supervisor.rs:135-270` | `src/helpers/policy.rs`; `after_exit(exit, now, fatal: &[i32])` returns `Verdict::Fail(FatalExit(code))` for codes in `fatal`; the portal passes `&[2, 3]` and maps them to its `FailReason` as today |
| `resolve_override`, `find_portal_binary`, `is_executable` | `:299-322` | `src/helpers/process.rs::find_binary(name, env_var) -> Option<PathBuf>` (same three places: `$ENV`, next to `current_exe`, `LIBEXECDIR`); `portal_binary()` becomes a one-line call |
| pidfd watch, SIGTERM/SIGKILL with `KILL_TIMEOUT` (2 s), reaping | `:963-978`, `:1213-1350` | `HelperProcess { serial, child, pidfd, started, kill_timer }` and `HelperSupervisor { state, enabled, policy, stopping, serial }` with the same `ProcState` (`Idle`, `Disabled`, `Running`, `Backoff`, `Failed`) |
| `LIBEXECDIR` | `:114-117` | `src/helpers/mod.rs` (re-exported from `portal::supervisor` for existing users) |

The portal's `Supervisor` keeps its environment export and startup gate and holds a
`HelperSupervisor` for the process part. Every existing supervisor test keeps passing untouched
(they are the acceptance of CORE.1).

### 3.2 Spawning a helper

```rust
pub struct HelperSpec {
    pub binary: &'static str,       // "skarn-panel-helper", "skarn-auth"
    pub env_override: &'static str, // "SKARN_PANEL_HELPER", "SKARN_AUTH_HELPER"
    pub fatal_codes: &'static [i32],// [2]
}
```

* `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC)` (rustix `net`); the child's end has
  `CLOEXEC` cleared right before the spawn, as the portal does (`src/portal/supervisor.rs:333-344`,
  which keeps `std` on `posix_spawn`; every spawn is on the main thread so no other child inherits
  it in between). Skarn's copy of the child end is closed on return.
* Environment: `Skarn::child_env()` (`src/config/mod.rs:1422`) **minus** `WAYLAND_DISPLAY`,
  `DISPLAY` and `SKARN_SOCKET` (the helpers talk to Skarn only over their link; the children they
  run, `qalc` and `curl`, need neither), plus:
  `SKARN_HELPER_FD=<n>`, `SKARN_PID=<skarn's pid>`, and the test overrides of §13.1 that Skarn
  itself inherited (it passes them on unchanged; it never sets them).
  `DBUS_SESSION_BUS_ADDRESS` and `DBUS_SYSTEM_BUS_ADDRESS` come with Skarn's own environment, which
  is how the e2e harness puts both helpers on private buses (`e2e/src/dirs.rs:151-153`).
* stdin, stdout `/dev/null`; stderr inherited (a panic lands in Skarn's log, as for the portal);
  `process_group(0)`.
* **In the child, first thing in `main`:** `prctl(PR_SET_PDEATHSIG, SIGTERM)`, then exit 0 if
  `getppid() != $SKARN_PID` (Skarn died before the prctl); verify the fd is an `AF_UNIX`
  `SOCK_SEQPACKET` socket (`SO_TYPE`, `SO_DOMAIN`) whose peer (`SO_PEERCRED`) is `$SKARN_PID`, else
  exit 2; set `CLOEXEC` on it; `close_range(3, ~0, CLOSE_RANGE_CLOEXEC)` for everything else. Doing
  the death signal in the child keeps Skarn's spawn on `posix_spawn` (no `pre_exec`).
* **Exit codes** (both helpers): 0 normal end (link EOF, `Shutdown`, SIGTERM), 1 fatal error, 2
  cannot run here (build mismatch, no valid link fd), 101 panic. The policy restarts everything
  but 2.

### 3.3 Restart and what survives

| State | Survives a panel-helper restart? | How |
|-------|----------------------------------|-----|
| Everything Skarn-only (layout, open popups, window list, clock, toasts on screen, timers, the lock) | yes | untouched |
| Replicated domains | yes, **stale** until the new snapshot's `Done` replaces each domain atomically (no flicker: absent objects are removed at `Done`, not before) | §5.2 |
| Images | yes (Skarn's store); the new helper is told which ids Skarn holds (`Hello.held_images`) and does not resend them | §5.6 |
| The wallpaper texture | yes | ARC-7 |
| Notification history, favourites, DND, wallpaper choice, clipboard history, weather cache | yes, on disk in the helper's state/cache dirs | §7.4 |
| In-flight requests | no: answered `Failure::HelperGone`; the UI shows its failure state | §5.3 |
| D-Bus names | re-claimed by the new process; tray items re-register on the watcher's `NameOwnerChanged` **[U: libappindicator, KStatusNotifierItem and ksni do]** | §7.5 |
| Notification ids | continue from the persisted counter, so an app's `replaces_id` never hits another notification | §7.3.3 |

A skarn-auth restart: the polkit agent re-registers; an unlock attempt in flight fails with
`ServiceRestarting`; nothing else is lost.

### 3.4 Exact-build matching

> **Contract (00):** A6: both helpers also answer `--build-info` (`<name> <version> build=<hex>
> test-seams=<yes|no>`).

* `panel-proto/build.rs` computes `BUILD_ID: [u8; 16]` = the first 16 bytes of SHA-256 over
  `CARGO_PKG_VERSION`, then every file under `panel-proto/src/` in sorted path order (path bytes,
  NUL, contents), and emits it with `cargo:rustc-env=SKARN_PANEL_BUILD_ID=<hex>` plus
  `cargo:rerun-if-changed=src`. Both ends link the same compiled crate in a workspace build, so a
  helper built from the same tree always matches, and any edit to a message type, a limit or
  `PROTO_REVISION` (a constant in `lib.rs` to bump for a semantic change with no type change)
  breaks the match.
* Skarn sends `Hello { build }` first; the helper compares, and on mismatch logs both ids to stderr
  (`"skarn-panel-helper was built from another tree (build 3f…, skarn has 9a…); rebuild with cargo
  build --workspace"`) and exits 2. Skarn also checks the helper's `Hello` (defence against a helper
  that skipped the check) and treats a mismatch as a protocol error with no restart
  (`FailReason::CannotRun`).
* `SKARN_PANEL_HELPER` / `SKARN_AUTH_HELPER` override the lookup for development, like
  `SKARN_PORTAL` (`src/portal/supervisor.rs:109`). A relative override is relative to Skarn's
  working directory, never `PATH`.

---

## 4. Transport

### 4.1 Socket and framing

* `SOCK_SEQPACKET` keeps message boundaries and binds `SCM_RIGHTS` fds to exactly one packet
  (unlike the IPC's stream rule, `docs/IPC.md:153-160`).
* **Frame** = one packet: a 4-byte header then postcard bytes.

```rust
pub const FRAME_HEADER: usize = 4;
pub const MAX_FRAME: usize = 64 * 1024;            // header included
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;    // reassembled postcard bytes
pub const MAX_FDS_PER_MESSAGE: usize = 4;

#[repr(C)] pub struct FrameHeader {
    pub flags: u8,     // bit 0 MORE: another frame of this message follows; other bits 0
    pub nfds: u8,      // fds attached to this frame; non-zero only on the last frame
    pub reserved: u16, // 0
}
```

* A message is the concatenation of the payloads of its frames up to the first frame without
  `MORE`. The receiver keeps one reassembly buffer per link (≤ `MAX_MESSAGE`).
* **Encoding:** `postcard` 1.x (MIT/Apache, new dependency) with serde derives on plain enums and
  structs. Enum variant order is wire format: new variants are appended, never inserted; the
  golden-bytes test (PROTO.1) fails on any reorder. Build matching (§3.4) makes compatibility code
  unnecessary.

### 4.2 File descriptors

* Sent with `sendmsg` + `SCM_RIGHTS` on the last frame of the message; received with
  `recvmsg(MSG_CMSG_CLOEXEC)` into a control buffer sized for `MAX_FDS_PER_MESSAGE`.
* Each message type declares its fd count (`fn fds(&self) -> FdCount` generated in the proto
  crate): `ToSkarn::Image` exactly 1, `Reply` with `Answer::ClipboardContent` 1..=4, `ToHelper::
  ClipboardData` exactly 1, every other message 0. A mismatch (`MSG_CTRUNC`, fewer or more fds than
  declared, fds on a non-final frame) is a protocol error; received fds are always wrapped in
  `OwnedFd` first, so an error path closes them.

### 4.3 The link in Skarn (`src/panel/link.rs`)

* The socket is non-blocking and registered as `Generic(fd, Interest::READ, Mode::Level)`; write
  interest is added only while the outbound queue is non-empty.
* **Read budget per dispatch:** at most 256 frames, 2 MiB of payload and 16 image fds; then the
  callback returns `PostAction::Continue` and level triggering brings it back next turn, so a
  flooding helper cannot starve input or rendering.
* Decoding happens in the callback (bounded CPU: postcard over ≤ 2 MiB); decoded messages are
  **staged**; `Done` applies only in `panel_refresh` (§2.4).
* **Outbound:** an unbounded producer is impossible (Skarn sends only in response to the user or to
  the helper), but the queue is capped: 1 MiB or 4096 frames. A helper that has not drained any of a
  non-empty queue for 10 s, or lets it grow past the cap, is stuck: SIGTERM, then the policy.
* `EPIPE`/`ECONNRESET`/EOF on the link: the link is dropped at once (the pidfd will report the exit;
  a process that lingers gets SIGTERM, as the portal's `portal_disconnected` does,
  `src/portal/supervisor.rs:1313-1331`).

### 4.4 The link in the helpers

`skarn-panel-proto` with feature `tokio` provides `AsyncLink`: the fd in a `tokio::io::unix::AsyncFd`,
a reader task that reassembles and decodes into an `mpsc::Receiver<ToHelper>`, a writer task that
drains an `mpsc::Sender<Outgoing>` (message + fds). The writer awaits writability, so a busy Skarn
back-pressures the helper's publisher rather than growing memory: the publisher coalesces while it
waits (§7.2).

### 4.5 Protocol errors

Any of these ends the link and restarts the helper through the policy (logged at `warn` with the
reason and the message kind, never the content): a truncated packet (`MSG_TRUNC`), a frame larger
than `MAX_FRAME`, a message larger than `MAX_MESSAGE`, a non-zero reserved field, an fd-count
mismatch, a postcard decode error or trailing bytes, a message not allowed in the current state
(anything before `Hello`, a second `Hello`, a second `Snapshot` of a domain whose snapshot is still
open, a `Reply` for a `ReqId` that was never sent — a reply after its deadline is dropped quietly), a bound violated (§5.7), an image failing validation
(§5.6). **Skarn never panics on helper input**: the decoder is fuzzed (PROTO.1).

---

## 5. Message model

### 5.1 Handshake

1. Skarn writes `ToHelper::Hello(SkarnHello)` right after the spawn (the socket buffers it).
2. The helper checks `build`, then answers `ToSkarn::Hello(HelperHello)`, then per service a
   `Status`, then each domain's snapshot as it becomes ready (apps after the first scan,
   notifications after the history file was read, …), each closed by a `Done`.
3. Skarn accepts the helper's `Hello` within 5 s of the spawn, else SIGTERM and the policy.

```rust
pub struct SkarnHello {
    pub build: BuildId,
    pub skarn_pid: u32,
    pub config: HelperConfig,          // §11.2
    pub sizes: ImageSizes,             // §5.6
    pub held_images: Vec<ImageId>,     // ≤ 4096; ids Skarn still has from a previous helper
    pub locked: bool,
    pub watch: WatchSet,
}
pub struct HelperHello {
    pub build: BuildId,
    pub pid: u32,
    pub version: String,               // CARGO_PKG_VERSION + " (" + git describe or "" + ")"
    pub services: Vec<Service>,        // compiled in
}
```

### 5.2 Snapshot, deltas, `Done`

* **Domains** are independent replicas: `Apps`, `Favourites`, `Tray`, `Notifications`, `Prefs`,
  `Audio`, `Players`, `Stats`, `Weather`, `Clipboard`, `Wallpapers`, `Power`.
* `Snapshot { domain }` opens a replacement of that domain: until the next `Done`, `Upsert`s of the
  domain go into a fresh map, and at `Done` the fresh map *replaces* the old one (objects not
  upserted since the `Snapshot` are gone). Singletons (`Favourites`, `Prefs`, `AudioDefaults`,
  `Stats`, `Weather`, `WallpaperFolder`, `PowerCaps`) not upserted in a snapshot become `None`.
* Outside a snapshot, `Upsert` replaces one object whole (never a field patch) and `Remove` deletes
  one. Removing an unknown id is not an error (idempotent); upserting a new id adds it.
* `Done { seq }`: `seq` strictly increases per helper process. Everything staged since the previous
  `Done` is applied at once in `panel_refresh`; the UI hears one change per turn. The property the
  tests check (as `ipc/src/replica.rs` does for the IPC): *a replica fed a snapshot and every delta
  after it equals a fresh snapshot*.
* **Stale:** when the link drops, every domain is `stale = true` (UI dims tray icons, disables
  controls and notification actions); a domain's `Done` after its `Snapshot` sets `stale = false`
  and `synced = true`. A service that becomes unavailable sends an empty snapshot of its domain with
  its `Status`.

### 5.3 Requests and replies

* `ToHelper::Request { req: ReqId, body: Req }`; `ReqId` is a `u32` from 1, wrapping, unique among
  pending ones. **Every request gets exactly one `ToSkarn::Reply { req, result }`**, even the ones
  with nothing to say (`Answer::Ok`), which keeps the latest-wins slots and timeouts uniform.
* Deadlines (Skarn side; on expiry the target gets `Failure::Timeout` and a late reply is dropped
  quietly):

| Request | Deadline | Note |
|---------|----------|------|
| default | 5 s | |
| `MenuOpen`, `MenuEvent{Opened}` | 2 s | a spinner after 100 ms is the UI's |
| `Calc` | 3 s | the helper kills `qalc` at 2 s |
| `WallpaperDecode` | 20 s | 8K PNG decode |
| `WallpaperThumbs` | 30 s | streamed: thumbnails arrive as `Upsert`s before the reply |
| `Power` | 120 s | a polkit challenge may be answered in our own dialog |
| `DbusActivate` | 10 s | on failure Skarn falls back to the entry's argv |

* Three consecutive timeouts with no message from the helper in between mean a hung helper:
  SIGTERM and the policy.

```rust
pub enum Failure {
    Timeout, HelperGone, Gone /* object or generation no longer exists */, Busy,
    Unavailable(Service), Denied /* polkit / logind refused */, Invalid(String), Failed(String),
}
```

### 5.4 Latest-wins controls

```rust
pub enum ControlKey { Volume(NodeId), Seek(PlayerId), Brightness /* reserved */ }
pub enum ControlValue { Volume(f32 /* 0.0..=1.5, cubic UI scale */), SeekUs(i64) }
```

* The UI calls `panel_set_control(key, value)` on every pointer motion. If no request of that key is
  in flight, the corresponding `Req` (`SetVolume`, `MprisSetPosition`) goes out in this turn's step 5;
  otherwise the value overwrites the key's pending slot. The `Reply` frees the slot and the pending
  value (if any) goes out. So PipeWire sees at most one change per round trip and the final value
  always lands.
* While a key is held (between the first `set` and `panel_release_control` + 250 ms), `Upsert`s of
  the node or player do not change what the slider shows: the model stores them, but the UI reads
  `Controls::shown(key)` first.
* Seek sends at most 10 per second while dragging (the key's minimum interval) and always the
  release value.

### 5.5 Transient events

`ToSkarn::Event(Event)`: things that are not state. `NotificationArrived { id, replaced }` (sent after
the `Upsert` in the same batch, never during a snapshot), `MenuChanged { item, gen, tree }`,
`LockRequested`, `SleepImminent { cookie: u64 }`. Events are applied at their batch's `Done` in
order.

### 5.6 Images

> **Contract (00):** A8: this format (premultiplied ARGB8888, sealed memfds) and these per-use
> limits stand; the validation, mapping, LRU and uploads are KIT.3's `ImageStore::define(key, fd,
> w, h, stride, limit)`; import is by mapping, not by copy.

```rust
pub struct ImageId(pub [u8; 16]);    // SHA-256(format, w, h, packed rows)[..16], by the helper
pub enum ImageUse { TrayIcon, NotifIcon, NotifImage, MenuIcon, Art, ArtBlurred, ClipThumb, FileThumb,
                    WallThumb, Wallpaper, WallpaperBlurred }
pub struct ImageDef { pub id: ImageId, pub usage: ImageUse, pub width: u32, pub height: u32,
                      pub stride: u32 }            // + exactly 1 memfd
pub struct ImageSizes {                            // physical px, from the largest output scale
    pub tray: u32, pub notif_icon: u32, pub notif_image: u32, pub menu_icon: u32, pub art: u32,
    pub clip_thumb: u32, pub wall_thumb: (u32, u32),
}
```

* **Format:** premultiplied ARGB8888, bytes B, G, R, A (little-endian `DRM_FORMAT_ARGB8888`), sRGB:
  what `MemoryRenderBuffer` uploads without conversion (`src/decor/image.rs:1-3`), tagged SDR sRGB
  by the kit like all panel content ([KR §3.4]).
* **Carrier:** `memfd_create("skarn-image", MFD_CLOEXEC | MFD_ALLOW_SEALING)`, written, then sealed
  `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`. The helper keeps no writable mapping.
* **Validation in Skarn** (main thread, before anything else): `fstat` size == `stride * height`;
  `F_GET_SEALS` contains the four seals; `stride >= width * 4`, `stride % 4 == 0`; `width`, `height`
  in `1..=max(usage)`:

| Usage | Max side (px) | Max bytes |
|-------|---------------|-----------|
| `TrayIcon`, `MenuIcon`, `NotifIcon` | 256 | 256 KiB |
| `NotifImage`, `Art`, `ArtBlurred`, `ClipThumb`, `FileThumb` | 1024 | 4 MiB |
| `WallThumb` | 1024 | 4 MiB |
| `Wallpaper`, `WallpaperBlurred` | 8192 | 256 MiB |

  A sealed memfd cannot be shrunk under the renderer, so a mapping can never `SIGBUS`.
* **Import:** ≤ 4 MiB: `mmap(PROT_READ, MAP_SHARED)`, copy into the store's buffer, `munmap`, close,
  on the main thread (≤ 1 ms). Larger: handed to `skarn-panel-img`, which does the same and returns
  an `Arc<[u8]>` through a calloop channel; the image is usable from the turn it arrives (the UI
  shows its placeholder until then). The GPU upload is the kit's, on first draw.
* **Identity and reuse:** the same pixels are defined once (a cover shared by an album's tracks, a
  tray icon after a helper restart). The helper keeps the set of ids Skarn holds; Skarn sends
  `ImageRelease { ids }` when it evicts. Objects referencing an id Skarn does not have draw a
  placeholder; the UI calls `panel_want_images` when such an object is visible, and the helper
  answers each id with `Image` or `ImageGone { id }` (it re-decodes from its source or its disk
  cache).
* **Budget:** an LRU over *unreferenced-first, then least recently drawn* under 96 MiB for all
  usages except the two wallpaper usages, which are held per output (the current texture, plus one
  during a crossfade, plus the blurred variant for the lock screen) outside the LRU.
* The helper never sends an image Skarn did not ask for or that no object references, except the
  objects' own images (tray, notification, art, clipboard and file thumbnails in the clipboard
  manager only while `Watch.clipboard`).

### 5.7 Bounds

The helper truncates (on a character boundary) and caps before sending; Skarn verifies the same
bounds and treats a violation as a protocol error (a bug must be loud, §4.5).

| Item | Bound |
|------|-------|
| any `String` not listed | 1 KiB |
| app name, generic name, comment | 256 B, 256 B, 1 KiB |
| app keywords | 32 × 64 B |
| apps | 5000 |
| app actions per app | 32 |
| argv | 64 args × 4 KiB |
| tray items | 64 |
| menu tree | 1000 nodes, depth 8, label 256 B |
| notification summary, body | 1 KiB, 16 KiB (spans ≤ 512, links ≤ 32 × 2 KiB) |
| notification actions | 16, label 128 B |
| notifications in history | 1000 (the helper keeps ≤ 200 by default, §11) |
| audio nodes, devices, profiles per device | 512, 64, 64 |
| players | 32 |
| hourly weather | 48 |
| clipboard entries | 1000; preview text 4 KiB; file rows 5 |
| wallpapers | 20 000 |
| `held_images`, `ImageRelease.ids`, `WallpaperThumbs.ids` | 4096, 4096, 256 |

---

## 6. Message catalogue

All types live in `skarn-panel-proto` (`panel-proto/src/`), derive `Clone, Debug, PartialEq,
Serialize, Deserialize` (except `Secret`, §6.5). Modules: `wire` (framing, fds, limits, build id),
`common` (ids, `Service`, `ServiceState`, `IconRef`, `ImageDef`, `Failure`, `Secret`), `panel` (the
panel link), `auth` (the auth link). Feature `panel` and `auth` gate the two link modules so that
`skarn-auth` compiles only `common` + `auth`; Skarn enables both.

### 6.1 Common types

```rust
pub struct BuildId(pub [u8; 16]);
pub struct ReqId(pub u32);

pub enum Service {
    SessionBus, SystemBus, Apps, Tray, TrayWatcher, Notifications, Mpris, Audio, Stats, Weather,
    Calc, Clipboard, Wallpapers, Power, SleepLock,          // panel helper
    Pam, Polkit,                                            // auth
}
pub enum ServiceState {
    Starting,
    Ready,
    Disabled,                                               // switched off in [panel]
    Taken { owner_pid: Option<u32>, owner: Option<String> },// a name another program holds
    Unavailable { reason: Unavailable, detail: String },
}
pub enum Unavailable { NoSessionBus, NoSystemBus, NoPipeWire, NoGpu, NotInstalled, Offline,
                       NoPlace, NotInSession, Denied, Failed }

/// How to draw an icon.
pub enum IconRef {
    None,
    /// A theme icon name: Skarn resolves it (skarn-icons) at the exact physical size.
    Name(String),
    /// Pixels the helper decoded (app-supplied files, pixmaps, IconThemePath lookups).
    Image(ImageId),
}
pub enum DomainSet /* bitflags u16 */ { APPS, FAVOURITES, TRAY, NOTIFICATIONS, PREFS, AUDIO, PLAYERS,
    STATS, WEATHER, CLIPBOARD, WALLPAPERS, POWER }
pub enum Domain { Apps, Favourites, Tray, Notifications, Prefs, Audio, Players, Stats, Weather,
                  Clipboard, Wallpapers, Power }
pub struct WatchSet /* bitflags u16 */ { STATS, WEATHER, PLAYER_POSITIONS, CLIPBOARD, WALLPAPERS,
    TRAY_TOOLTIPS }
```

### 6.2 The panel link envelopes

> **Contract (00):** A6: `HelperConfig` and `AuthConfig` are `PanelHelperConfig` and
> `AuthHelperConfig` (04 §1.8's names, the union of both drafts' fields) in
> `panel-proto/src/config.rs`; `Notification.sender_pid` is `sender_pids` (00 §1.5).

```rust
/// Helper → Skarn.
pub enum ToSkarn {
    Hello(HelperHello),
    Status { service: Service, state: ServiceState },
    Snapshot { domain: Domain },
    Upsert(Object),
    Remove(ObjectRef),
    Done { seq: u64 },
    Image(ImageDef),                   // 1 fd
    ImageGone { id: ImageId },
    Reply { req: ReqId, result: Result<Answer, Failure> },   // fds per Answer
    Event(Event),
    ClipboardWant { serial: u64, mime_type: String },        // answer to ClipboardOffered
}

/// Skarn → helper.
pub enum ToHelper {
    Hello(SkarnHello),
    Config(HelperConfig),
    Sizes(ImageSizes),
    Watch(WatchSet),
    LockState { locked: bool },
    Request { req: ReqId, body: Req },
    ImageRelease { ids: Vec<ImageId> },
    ImageWanted { ids: Vec<ImageId> },
    ClipboardOffered { serial: u64, mime_types: Vec<String>, source: ClipSource },
    ClipboardData { serial: u64, mime_type: String },        // 1 fd: the pipe's read end
    ClipboardCleared,
    SleepLockReady { cookie: u64 },
    Shutdown,
}

pub enum Object {
    App(App), Favourites(Favourites), TrayItem(TrayItem), Notification(Notification), Prefs(Prefs),
    AudioNode(AudioNode), AudioDevice(AudioDevice), AudioDefaults(AudioDefaults), Player(Player),
    Stats(Stats), Weather(Weather), ClipEntry(ClipEntry), WallpaperFolder(WallpaperFolder),
    Wallpaper(WallpaperItem), PowerCaps(PowerCaps),
}
pub enum ObjectRef {
    App(AppId), TrayItem(ItemId), Notification(NotifId), AudioNode(NodeId), AudioDevice(DeviceId),
    Player(PlayerId), ClipEntry(ClipId), Wallpaper(WallpaperId),
}

pub enum Event {
    NotificationArrived { id: NotifId, replaced: bool },
    MenuChanged { item: ItemId, gen: u32, tree: MenuTree },
    LockRequested,
    SleepImminent { cookie: u64 },
}

pub enum Req {
    // apps (§6.3.1)
    DbusActivate { app: AppId, action: Option<String>, token: String },
    SetFavourite { app: AppId, favourite: bool },
    Launched { app: AppId },
    // tray (§6.3.2)
    TrayActivate { item: ItemId, gen: u32, kind: ActivateKind, x: i32, y: i32, token: String },
    TrayScroll { item: ItemId, gen: u32, delta: i32, horizontal: bool },
    MenuOpen { item: ItemId, gen: u32 },
    MenuEvent { item: ItemId, gen: u32, node: i32, event: MenuEventKind, token: Option<String> },
    MenuClosed { item: ItemId },
    // notifications (§6.3.3)
    NotifInvoke { id: NotifId, key: String, token: String },
    NotifDismiss { ids: Vec<NotifId> },
    NotifClearAll,
    SetDnd { on: bool },
    // audio (§6.3.5)
    SetVolume { node: NodeId, volume: f32 },
    SetMute { node: NodeId, mute: bool },
    SetDefault { node: NodeId },
    SetProfile { device: DeviceId, index: u32 },
    // MPRIS (§6.3.4)
    Mpris { player: PlayerId, gen: u32, cmd: MprisCmd },
    MprisSetPosition { player: PlayerId, gen: u32, track: String, position_us: i64 },
    // calculator (§6.3.8)
    Calc { generation: u64, query: String },
    // weather (§6.3.7)
    WeatherRefresh,
    // clipboard (§6.3.9)
    ClipboardRestore { entry: ClipId },
    ClipboardDelete { entry: ClipId },
    ClipboardWipe,
    // wallpapers (§6.3.10)
    WallpaperScan,
    WallpaperThumbs { ids: Vec<WallpaperId> },
    WallpaperSet { id: WallpaperId },
    WallpaperDecode { path: String, width: u32, height: u32, blurred: bool },
    // power (§6.3.11)
    Power { action: PowerAction },
}

pub enum Answer {
    Ok,
    Menu(MenuTree),
    Calc(Option<CalcResult>),
    ClipboardContent { entries: Vec<Vec<String>> },   // 1..=4 memfds, one per entry, same order
    Image(ImageId),                                  // the Image was sent before the Reply
}
```

### 6.3 Domains

#### 6.3.1 Apps and favourites

```rust
pub struct AppId(pub String);          // the desktop file id ("org.kde.dolphin.desktop" → "org.kde.dolphin")
pub struct App {
    pub id: AppId,
    pub name: String, pub generic_name: String, pub comment: String,   // localised (LC_MESSAGES)
    pub keywords: Vec<String>,
    pub icon: IconRef,                 // Name, or Image for an absolute Icon= path
    pub categories: MainCategories,    // bitflags: AUDIO_VIDEO DEVELOPMENT EDUCATION GAME GRAPHICS
                                       // NETWORK OFFICE SCIENCE SETTINGS SYSTEM UTILITY; empty = Other
    pub startup_wm_class: Option<String>,
    pub launch: Launch,
    pub actions: Vec<AppAction>,
    pub path: String,                  // the .desktop file, for "Edit application" later
}
pub struct AppAction { pub id: String, pub name: String, pub icon: IconRef, pub launch: Launch }
pub enum Launch {
    /// argv with field codes expanded for no files (%f %F %u %U removed, %i → --icon <Icon>,
    /// %c → Name, %k → path, %% → %), cwd from Path=.
    Exec { argv: Vec<String>, cwd: Option<String>, terminal: bool },
    /// DBusActivatable=true: the helper activates; `fallback` is Exec= for when it fails.
    Dbus { bus_name: String, fallback: Option<Vec<String>> },
}
pub struct Favourites { pub ids: Vec<AppId> }   // in add order; ids of uninstalled apps are kept
```

* The helper filters `NoDisplay=true`, `Hidden=true`, `OnlyShowIn`/`NotShowIn` against
  `XDG_CURRENT_DESKTOP` (Skarn's child env sets it), and `TryExec` not found in `PATH`
  (checked on the blocking pool).
* **Launch in Skarn** (`panel_launch`): `Exec` → `spawn_in(Command::Argv(argv), cwd, &[])`, which
  adds the token; `terminal` → prefix `[panel] terminal` (default `["xdg-terminal-exec"]`); `Dbus` →
  mint a token, `Req::DbusActivate`, and on `Failure` spawn `fallback`. Every launch also sends
  `Req::Launched` (reserved for ranking; the helper records nothing in S2 but the counter).
* Favourites: `SetFavourite` → the helper updates `favourites.json`, upserts `Favourites`.

#### 6.3.2 Tray and menus

```rust
pub struct ItemId(pub u64);            // helper-issued, never reused in a helper's life
pub struct TrayItem {
    pub id: ItemId, pub gen: u32,      // gen bumps when the same service re-registers
    pub title: String, pub sni_id: String,
    pub category: TrayCategory,        // ApplicationStatus, Communications, SystemServices, Hardware
    pub status: TrayStatus,            // Passive, Active, NeedsAttention
    pub icon: IconRef,                 // already chosen: attention icon while NeedsAttention
    pub overlay: IconRef,
    pub tooltip: Option<Tooltip>,      // only while Watch.TRAY_TOOLTIPS (plain text; markup stripped)
    pub item_is_menu: bool, pub has_menu: bool,
    pub pid: Option<u32>,
}
pub struct Tooltip { pub title: String, pub body: String }
pub enum ActivateKind { Primary, Secondary, ContextMenu }
pub struct MenuTree { pub revision: u32, pub root: MenuNode }
pub struct MenuNode {
    pub id: i32, pub label: String,    // mnemonics resolved: "_File" → "File", "__" → "_"
    pub access_key: Option<char>,
    pub kind: MenuKind,                // Normal, Separator
    pub enabled: bool,                 // invisible nodes are not sent
    pub icon: IconRef,
    pub toggle: Toggle,                // None, Check(bool), Radio(bool)
    pub shortcut: Option<String>,      // "Ctrl+Q", rendered by the helper from dbusmenu's shortcut list
    pub submenu: bool, pub children: Vec<MenuNode>,  // children only as far as fetched
}
pub enum MenuEventKind { Clicked, Hovered, Opened, Closed }
```

* `TrayActivate{Primary}`: the helper calls `ProvideXdgActivationToken(token)` (KDE extension,
  `UnknownMethod` ignored) then `Activate(x, y)`; when `item_is_menu && has_menu` the UI sends
  `MenuOpen` instead ([UX §5]). `Secondary` → `SecondaryActivate`; `ContextMenu` → `ContextMenu(x, y)`
  for items without a menu.
* `MenuOpen`: `AboutToShow(0)` (300 ms budget, then proceed), `GetLayout(0, depth 2, [])` → `Answer::
  Menu`. `MenuEvent{Opened, node}` for a submenu → `AboutToShow(node)`, `GetLayout(node, 1)` →
  `Event::MenuChanged`. `LayoutUpdated` / `ItemsPropertiesUpdated` while a menu is open → re-fetch and
  `MenuChanged` (coalesced to 10 Hz). `MenuEvent{Clicked}` → `Event(node, "clicked", 0, timestamp)`
  after `ProvideXdgActivationToken(token)` on the item when a token is given. `MenuClosed` →
  `Event(0, "closed")`. A stale `gen` → `Failure::Gone`.

#### 6.3.3 Notifications and DND

> **Contract (00):** 00 §1.5: `sender_pid` is `sender_pids: Vec<u32>` (the pid, then its ancestors
> up to 8). A18: transient notifications toast only, never enter the history; the 60 s removal
> stands.

```rust
pub struct NotifId(pub u32);           // the D-Bus id
pub struct Notification {
    pub id: NotifId,
    pub app_name: String,
    pub app_icon: IconRef,             // resolved: desktop-entry hint → app name → app_icon → none
    pub desktop_entry: Option<AppId>,
    pub sender_pid: Option<u32>,       // GetConnectionUnixProcessID of the sender (unforgeable)
    pub summary: String,
    pub body: RichText,
    pub actions: Vec<NotifAction>,     // without "default"; see default_action
    pub default_action: bool,          // a "default" key, or a single action with an empty label
    pub action_icons: bool,
    pub image: Option<ImageId>,        // image-data > image-path > icon_data (spec §5.1)
    pub urgency: Urgency,              // Low, Normal, Critical
    pub category: Option<String>,
    pub resident: bool, pub transient: bool,
    pub expire_timeout_ms: i32,        // as sent; Skarn's timer policy decides (ARC-19)
    pub received_unix_ms: i64,
    pub alive: bool,                   // the sender is still connected: actions can be invoked
}
pub struct NotifAction { pub key: String, pub label: String }
pub struct RichText { pub spans: Vec<Span>, pub links: Vec<String> }
pub struct Span { pub text: String, pub bold: bool, pub italic: bool, pub underline: bool,
                  pub link: Option<u16> }
pub struct Prefs { pub dnd: bool, pub wallpaper: Option<String> }
```

* Arrival: the helper upserts the notification and, in the same batch, `Event::
  NotificationArrived{id, replaced}`; Skarn decides toast vs history (DND, fullscreen, lock, history
  popup open: [UX §6.3], ARC-19). `transient` notifications are upserted, toasted by Skarn, and
  removed by the helper after 60 s without being persisted.
* `NotifInvoke{id, key, token}`: emit `ActivationToken(id, token)` then `ActionInvoked(id, key)`
  (spec 1.3 order), then close with reason 2 (dismissed) unless `resident` → `Remove`.
* `NotifDismiss{ids}` → `NotificationClosed(id, 2)` each, `Remove`. `NotifClearAll` the same for all.
  App `CloseNotification(id)` → `NotificationClosed(id, 3)`, `Remove`; unknown id → empty D-Bus
  error (spec). Toasts that time out are **not** closes.
* `SetDnd` → persisted, `Prefs` upserted.

#### 6.3.4 MPRIS

```rust
pub struct PlayerId(pub u64);
pub struct Player {
    pub id: PlayerId, pub gen: u32,
    pub bus_name: String, pub identity: String, pub desktop_entry: Option<AppId>,
    pub pids: Vec<u32>,                // the owner's pid, then its ancestors up to 8 (§7.3.5)
    pub status: Playback,              // Playing, Paused, Stopped
    pub loop_status: Option<LoopStatus>, pub shuffle: Option<bool>,
    pub can: PlayerCaps,               // bitflags: PLAY PAUSE NEXT PREVIOUS SEEK CONTROL RAISE
    pub track: Track,
    pub position: PositionSample,
}
pub struct Track {
    pub id: String,                    // mpris:trackid ("" when missing or NoTrack)
    pub title: String, pub artists: Vec<String>, pub album: String,
    pub length_us: Option<i64>,
    pub art: Option<ImageId>, pub art_blurred: Option<ImageId>,   // filled in by a later Upsert
}
pub struct PositionSample {
    pub position_us: i64,
    pub rate: f64,
    /// CLOCK_MONOTONIC (system-wide, the same clock in Skarn) when the position was read.
    pub sampled_mono_us: u64,
}
pub enum MprisCmd { PlayPause, Play, Pause, Next, Previous, SetShuffle(bool), SetLoop(LoopStatus),
                    Raise }
```

* **Extrapolation (Skarn):** `pos = position_us + (now_mono_us - sampled_mono_us) * rate` while
  `Playing`, clamped to `0..=length_us`; frozen otherwise. The helper resamples on `Seeked`,
  `PlaybackStatus`, `Rate` and `Metadata` changes, and — only while `Watch.PLAYER_POSITIONS` and the
  player is Playing — polls `Get(Position)` at 1 Hz, sending an `Upsert` only when the sample differs
  from the extrapolation by more than 250 ms. So a well-behaved player costs no traffic at all.
* Seek: `MprisSetPosition{track, position_us}` → `SetPosition(trackid, pos)`; when the track id is
  empty or `/org/mpris/MediaPlayer2/TrackList/NoTrack`, relative `Seek(pos − current)`.

#### 6.3.5 Audio (PipeWire)

> **Contract (00):** A29: `StreamApp.pids` starts from the stream's Client: `application.process.id`
> for a `client.api = "pipewire-pulse"` client (its `pipewire.sec.pid` is the pulse daemon's),
> `pipewire.sec.pid` for a native client with `application.process.id` as the fallback, then the
> ancestors.

```rust
pub struct NodeId(pub u64);            // PipeWire object.serial (never reused), not the global id
pub struct DeviceId(pub u64);          // object.serial of the Device
pub struct AudioNode {
    pub id: NodeId,
    pub kind: NodeKind,                // Sink, Source, Playback, Capture
    pub name: String,                  // node.name (stable key for defaults)
    pub description: String,           // node.description / node.nick
    pub icon_name: Option<String>,     // device.icon-name, application.icon-name
    pub volume: f32,                   // cubic UI scale 0.0..=1.5 (max of channels; balance kept)
    pub mute: bool,
    pub device: Option<DeviceId>,      // for Sink/Source backed by a card
    pub target: Option<NodeId>,        // for streams: the sink/source they are linked to
    pub running: bool,                 // node state == running ("playing" in the UI)
    pub app: Option<StreamApp>,
}
pub struct StreamApp {
    pub name: String,                  // application.name
    pub binary: Option<String>,        // application.process.binary
    pub pids: Vec<u32>,                // pipewire.sec.pid (server-set) or application.process.id,
                                       // then ancestors up to 8
    pub app_id: Option<String>,        // pipewire.access.portal.app_id / application.id (Flatpak)
    pub media_name: Option<String>,
}
pub struct AudioDevice {
    pub id: DeviceId, pub name: String, pub description: String, pub icon_name: Option<String>,
    pub profiles: Vec<Profile>,        // by priority, "off" last
    pub active: u32,                   // index
}
pub struct Profile { pub index: u32, pub name: String, pub description: String, pub priority: u32,
                     pub available: Availability /* Yes, No, Unknown */ }
pub struct AudioDefaults { pub sink: Option<NodeId>, pub source: Option<NodeId> }
```

* `SetVolume` on a device-backed node writes the Device's `Route` param `{index, device, props:
  {channelVolumes, mute}, save: true}`; on a stream or virtual node the Node's `Props` — exactly
  WirePlumber's mixer-api branch on `card.profile.device` ([HS §4], wireplumber
  `module-mixer-api.c:192-227, 505-522`). All channels are scaled by the same factor.
* `SetDefault{node}` writes metadata `default.configured.audio.sink` / `.source` =
  `{"name":"<node.name>"}` **[U: key names from wpctl, not re-read here]**.
* `SetProfile{device, index}` → Device `Profile` param `{index, save: true}`; choosing "off"
  removes the card's nodes, which removes them from the mixer by itself.
* Volume and state changes are coalesced by the publisher to at most 30 Hz per node.

#### 6.3.6 System statistics

```rust
pub struct Stats {
    pub cpu_percent: Option<f32>,      // /proc/stat delta, idle + iowait vs total
    pub ram_used: u64, pub ram_total: u64,               // MemTotal − MemAvailable
    pub gpu: GpuStats,
    pub sampled_mono_us: u64,
}
pub enum GpuStats {
    None,                              // no supported GPU: the UI shows "–" / "No GPU" ([UX §8.6])
    Unsupported { name: String },      // Intel in S2
    Some { name: String, util_percent: f32, vram_used: u64, vram_total: u64, vendor: GpuVendor },
}
```

Sampled at 1 Hz **only while `Watch.STATS`**; the first sample is sent at once when the watch
starts (CPU needs two readings: the first `Upsert` has `cpu_percent: None`).

#### 6.3.7 Weather

```rust
pub struct Weather {
    pub state: WeatherState,           // Loading, NoPlace, Ok, Failed
    pub place: String,
    pub units: TempUnit,               // Celsius, Fahrenheit
    pub current: Option<Current>,      // temperature, humidity %, WMO code, is_day
    pub today_max: Option<f32>, pub today_min: Option<f32>,
    pub hourly: Vec<Hour>,             // next 24 h: unix_s, temperature, code, is_day
    pub fetched_unix_s: Option<i64>,
    pub stale: bool,                   // the last fetch failed; data is the cache's
}
```

Fetched every `weather_refresh_minutes` (15) and on `WeatherRefresh` or `Watch.WEATHER` becoming set
when the data is older than that; the WMO → condition mapping is Skarn's (pure, for the SVG choice).

#### 6.3.8 Calculator

```rust
pub struct CalcResult {
    pub display: String,               // "= 11", "110.15 SEK"
    pub copy: String,                  // what Enter copies: "11", "110.15 SEK"
    pub kind: CalcKind,                // Math, Conversion, Currency
    pub engine: CalcEngine,            // Qalc, Fend
}
```

* Skarn debounces 150 ms (the port's value, [UX §2.4]) and sends `Calc{generation, query}`; a new
  `Calc` cancels the previous one in the helper (kills its `qalc`). Replies of old generations are
  dropped by Skarn. `Answer::Calc(None)` = not a calculation (the helper's classifier and qalc's
  "no change" output, §7.3.8).
* Copy: Skarn's `panel_copy_text(copy)`; web search: Skarn only.

#### 6.3.9 Clipboard

```rust
pub struct ClipId(pub u64);            // increasing; newest = largest
pub struct ClipSource { pub app_id: Option<String>, pub pid: Option<u32>, pub sandboxed: bool,
                        pub x11: bool }
pub struct ClipEntry {
    pub id: ClipId,
    pub kind: ClipKind,
    pub search_text: String,           // lowercase, ≤ 4 KiB: text, file names and paths
    pub copied_unix_ms: i64,
    pub source_app: Option<String>,
}
pub enum ClipKind {
    Text { preview: String /* ≤ 4 KiB, ≤ 4 lines' worth */, bytes: u64 },
    Image { thumb: Option<ImageId>, width: u32, height: u32, mime: String, bytes: u64 },
    Files { items: Vec<FileItem> /* ≤ 5 */, more: u32 },
    Color { rgba: [u8; 4], text: String },
    Link { url: String },
}
pub struct FileItem { pub name: String, pub path: String, pub icon: IconRef, pub exists: bool,
                      pub thumb: Option<ImageId> }
```

* **Feed:** `on_clipboard_changed` → Skarn filters (§9.4) → `ToHelper::ClipboardOffered{serial,
  mime_types, source}` → the helper chooses at most one mime (§7.3.9) and answers with
  `ToSkarn::ClipboardWant{serial, mime_type}` (or nothing, when it records nothing). Offers are not
  requests: they carry no `ReqId`, need no reply and have no deadline. Skarn creates `pipe2(O_CLOEXEC)` (blocking ends: the source may write synchronously), gives the
  write end to the source (`request_data_device_client_selection`, smithay
  `data_device/mod.rs:307`; the XWM path `wayland_selection_requested`, `src/xwayland.rs:799`; its
  own `write_owned_selection`, `src/selection.rs:506`), closes its copy, and sends the read end in
  `ClipboardData{serial, mime_type}`. A stale serial (the selection changed meanwhile) → Skarn drops
  the want. Skarn never reads the pipe.
* **Restore:** `ClipboardRestore{entry}` → `Answer::ClipboardContent{entries}` with one sealed memfd
  per entry (text: one entry offered as every `TEXT_MIME_TYPES`; image: `image/png`; files:
  `text/uri-list` + `text/plain;charset=utf-8`). Skarn copies them (≤ 4 MiB inline, larger on the
  worker) into an `OwnedSelection` and calls `set_owned_selection(Clipboard, …)`; the resulting
  `on_clipboard_changed(Skarn{from_history: true})` is not fed back.
* `ClipboardDelete`, `ClipboardWipe` → the helper deletes and `Remove`s.

#### 6.3.10 Wallpapers

> **Contract (00):** A6, A23: `WallpaperDecode` gains `fill: WallpaperFill { Cover, Contain,
> Stretch }`; CORE.3 requests both variants per output (the blurred one at one eighth of the size)
> whenever the choice or an output's size changes, and holds them for CMP.13 and CMP.14.

```rust
pub struct WallpaperId(pub u64);       // SipHash-1-3 of the canonical path, fixed keys
pub struct WallpaperFolder { pub path: String, pub state: FolderState /* Scanning, Ready, Missing,
                                                                      Empty */, pub count: u32 }
pub struct WallpaperItem { pub id: WallpaperId, pub path: String, pub rel_path: String,
                           pub mtime_unix_s: i64, pub thumb: Option<ImageId> }
```

* Scanned on helper start (when `Watch.WALLPAPERS` or a wallpaper is set), on `WallpaperScan`, and
  on inotify changes (debounced 1 s). `thumb` is `None` until asked: the picker sends
  `WallpaperThumbs{ids}` for the cells in view (≤ 256), the helper streams `Image` + `Upsert` per
  finished thumbnail and replies `Ok` at the end.
* `WallpaperSet{id}` → persisted in `Prefs.wallpaper`; Skarn then sends `WallpaperDecode{path,
  width, height, blurred}` per distinct output size (physical, after transform) and, for the lock
  screen, the blurred variant. `Answer::Image(id)` after the `Image`.
* At helper start Skarn sends the decodes for `Prefs.wallpaper` as soon as `Prefs` arrives; until
  then outputs show the `[panel]` background colour.

#### 6.3.11 Power and sleep

> **Contract (00):** A19: `interactive = false`; a `Challenge` capability disables its tile.

```rust
pub struct PowerCaps { pub suspend: Can, pub hibernate: Can, pub reboot: Can, pub power_off: Can }
pub enum Can { Yes, Challenge, No, Na }
pub enum PowerAction { Suspend, Hibernate, Reboot, PowerOff }
```

* `Power{action}` → logind `Manager.<Action>(interactive = true)`: `challenge` then goes through the
  polkit agent, which is our own dialog (skarn-auth). Log out is Skarn's `exit`, never the helper.
  Suspend and Hibernate are preceded by a lock through the sleep inhibitor (§7.3.12).
* `SleepImminent{cookie}` / `SleepLockReady{cookie}`: §7.3.12.

### 6.4 Why the launch is Skarn's

The catalogue already holds expanded argv, so launching needs no round trip and works while the
helper is down (the launcher keeps its replica). Only `DBusActivatable` needs the bus. Skarn's
`spawn_in` gives the child `child_env` and a granted token (`src/config/mod.rs:1407-1446`), exactly
what binds and the IPC's `spawn` get, and logs the launch.

### 6.5 The auth link

> **Contract (00):** A27: `Secret` keeps its bytes in a `SecretPage` (one page, `mlock`ed when the
> limit allows, `MADV_DONTDUMP`, zeroed and unlocked on drop, at most 1 KiB), and so does the auth
> link's decode buffer.

```rust
/// Skarn → skarn-auth.
pub enum ToAuth {
    Hello(SkarnHello),                 // config: AuthConfig only (§11.3)
    LockState { locked: bool },
    UnlockTry { attempt: u64, secret: Secret },
    UnlockRespond { attempt: u64, secret: Secret },   // answer to a further PAM prompt
    UnlockCancel { attempt: u64 },
    PolkitStart { req: u64, identity: u32 },          // index into the request's identities
    PolkitRespond { req: u64, secret: Secret },
    PolkitCancel { req: u64 },
    Shutdown,
}
/// skarn-auth → Skarn.
pub enum FromAuth {
    Hello(HelperHello),
    Status { service: Service, state: ServiceState },
    UnlockPrompt { attempt: u64, echo: bool, text: String },
    UnlockInfo { attempt: u64, error: bool, text: String },
    UnlockResult { attempt: u64, outcome: UnlockOutcome },
    PolkitBegin(PolkitRequest),
    PolkitPrompt { req: u64, echo: bool, text: String },
    PolkitInfo { req: u64, error: bool, text: String },
    PolkitResult { req: u64, outcome: PolkitOutcome },
    PolkitCancelled { req: u64 },
}
pub enum UnlockOutcome { Unlocked, Wrong, Error(String), ServiceRestarting }
pub enum PolkitOutcome { Authorised, Failed, Error(String) }
pub struct PolkitRequest {
    pub req: u64,
    pub action_id: String, pub message: String, pub icon_name: String,
    pub details: Vec<(String, String)>,   // ≤ 16, each ≤ 256 B, for the "Details" expander
    pub identities: Vec<Identity>,        // current user first when offered
}
pub struct Identity { pub kind: IdentityKind /* User, Group */, pub id: u32, pub name: String }

/// A password or other secret. Zeroed on drop; `Debug` prints "Secret(<redacted>)"; serialised as
/// bytes into a `Zeroizing<Vec<u8>>` encode buffer; never implements `Display` or `Clone`.
pub struct Secret(zeroize::Zeroizing<Vec<u8>>);
```

* Only the two `…Respond`/`UnlockTry` variants carry a `Secret`; `ToAuth`'s `Debug` is hand-written
  and prints the variant name only; the link's `trace!` logs `kind()` (a `&'static str`) for both
  links. The receive buffer of the auth link is a `Zeroizing<Vec<u8>>` and is cleared after each
  decode on both sides.
* Secrets longer than 1 KiB or containing `\n` or NUL are refused by Skarn's field (they cannot be
  sent to polkit's line protocol and no PAM password needs them).

---

## 7. skarn-panel-helper

### 7.1 Crate layout (`panel-helper/`)

```
panel-helper/Cargo.toml          edition 2024, publish = false, lib + bin "skarn-panel-helper"
panel-helper/src/main.rs         entry: fd checks (§3.2), logging, sandbox, runtime, exit codes
panel-helper/src/lib.rs          `run(config, link) -> ExitCode`, for tests
panel-helper/src/link.rs         AsyncLink glue, handshake, dispatch of ToHelper to services
panel-helper/src/publisher.rs    batching and coalescing of Upserts/Removes/Events, Done
panel-helper/src/services/mod.rs Service trait, registry, status, panic restart
panel-helper/src/services/{apps,tray,dbusmenu,notifications,markup,mpris,audio/{mod,pods},
                           stats,weather,http,calc,clipboard,wallpapers,power}.rs
panel-helper/src/images.rs       decode, scale, premultiply, memfd, ImageId, helper-side LRU
panel-helper/src/persist.rs      atomic JSON files, debounced writers, port import
panel-helper/src/sandbox.rs      Landlock
panel-helper/src/logging.rs      as portal/src/logging.rs (journald, daily file, stderr)
panel-helper/tests/**            service tests on private buses (§13.3)
```

Dependencies (all MIT/Apache-compatible): `skarn-panel-proto` (features `panel`, `tokio`), `zbus`
5.19 (`tokio`), `tokio` 1 (`rt`, `macros`, `sync`, `time`, `process`, `signal`, `io-util`, `fs`),
`pipewire` 0.10.1 (`v0_3_49`, as the portal), `image` 0.25 (`default-features = false`, `jpeg`,
`png`, `webp`, `bmp`; already locked through iced), `resvg` 0.47 (Skarn's version),
`fast_image_resize` 6, `nvml-wrapper` 0.13 (dlopen), `fend-core` 1.5, `landlock` 0.4, `serde`,
`serde_json`, `sha2`, `rustix`, `tracing*`, `dirs` 6, `inotify` 0.11 (Skarn's version). No HTTP or
TLS crate (ARC-16). No `freedesktop-desktop-entry` (MPL; [HS §11] recommends an own parser): the
desktop-entry parser is the helper's, ~500 lines with tests.

### 7.2 Runtime

* **Main:** tokio current-thread runtime. Tasks: the link reader, the link writer, the publisher,
  one task per service (plus the zbus connections' own tasks).
* **`panel-pw` thread:** the PipeWire main loop (pipewire-rs objects are `!Send`); commands in through
  a `pipewire::channel`, results out through a tokio `mpsc`.
* **Blocking pool:** `spawn_blocking` behind a semaphore of 4 (2 for image decoding): desktop scans,
  `TryExec` checks, decoding and scaling, thumbnails, NVML calls, persistence writes, `/proc` walks.
* **Publisher:** services call `publish.upsert(obj)`, `publish.remove(ref)`, `publish.event(ev)`,
  `publish.snapshot(domain, objs)`. It keeps per-domain dirty maps (the last `Upsert` of an object
  wins), and flushes a batch — objects, then removes, then events, then `Done{seq}` — when the tick
  (16 ms) ends and the writer is ready. Audio nodes have their own 33 ms tick (≤ 30 Hz). A burst of
  10 000 changes becomes a few batches of the final states.
* **Service isolation:** a service task that panics (`JoinError::is_panic`) is restarted after 1 s,
  at most 3 times in 60 s, then its `Status` becomes `Unavailable{Failed}` and its domain an empty
  snapshot. The PipeWire thread the same. The process itself only dies on a link error or a fatal
  startup error; Skarn's policy covers that.

### 7.3 Services

Each service: what it does, its limits, what goes wrong and how it degrades.

#### 7.3.1 Session and system bus

`zbus::Connection::session()` and `::system()` at start. No session bus → `SessionBus:
Unavailable`, and every bus service with it (tray, notifications, MPRIS, D-Bus activation) — the
process keeps running for audio, stats, weather, apps, clipboard, wallpapers. No system bus → power,
sleep lock unavailable. Reconnection: none (a bus that goes away ends the session anyway); the
service is marked unavailable.

#### 7.3.2 Apps

> **Contract (00):** A17: the one-time import of the port's favourites is DEL.3's `migrate.rs`,
> not this service's.

Scans `$XDG_DATA_HOME/applications` then each `$XDG_DATA_DIRS/*/applications` (first id wins), on the
blocking pool; watches them with inotify (debounced 2 s) and rescans. Localised keys by
`LC_MESSAGES` (`Name[sv_SE]` > `Name[sv]` > `Name`). Field-code expansion per the Desktop Entry spec;
an unquoting error drops the entry (logged once). Favourites: `favourites.json` (`["org.kde.dolphin",
…]`); first run imports the port's (`$XDG_STATE_HOME/quickshell/by-shell/*/favourites.json` with the
`skarn` shell's hash **[U: which hash]**; read-only, once, recorded in `prefs.json`). D-Bus
activation: `org.freedesktop.Application.Activate(platform_data)` or `ActivateAction(name, [],
platform_data)` with `{"activation-token": token, "desktop-startup-id": token}` on the bus name
(the desktop id), 10 s timeout.

#### 7.3.3 Notifications (`org.freedesktop.Notifications`, spec 1.3)

* Name claimed per ARC-12. Capabilities: `actions`, `action-icons`, `body`, `body-markup`,
  `body-hyperlinks`, `icon-static`, `persistence`; not `body-images` (remote fetches) nor `sound`
  ([HS §3]). `GetServerInformation` → `("Skarn", "Skarn", <version>, "1.3")`.
* `Notify`: ids from a persisted counter (`notifications.json.next_id`), increasing, wrapping to 1;
  `replaces_id` from another sender than the original's is treated as a new notification
  **[U: KDE's behaviour]**. Markup → `RichText` (b, i, u, a href; entities decoded; everything else
  stripped; `<img>` dropped with its `alt` text kept); links only `http`, `https`, `mailto`.
  `image-data` validated (`w,h ≤ 4096`, `bits == 8`, `channels ∈ {3, 4}`, rowstride and length
  consistent) and decoded on the pool; `image-path` / `app_icon` as `file://` or absolute path →
  decoded; as a name → `IconRef::Name`. `sender-pid` hint ignored: the pid is
  `GetConnectionUnixProcessID(sender)`.
* **History:** `notifications.json` (0600): entries (without images) and `next_id`; images as PNG
  under the cache dir by `ImageId`. Kept ≤ `notification_history` (200) and ≤ `notification_days`
  (7). On restart entries are restored with `alive` = `NameHasOwner(sender unique name)`; the helper
  watches `NameOwnerChanged` of senders to flip `alive` to false.
* **Floods:** more than 20 `Notify` per second from one sender: the excess are stored without
  `NotificationArrived` (history only); `replaces_id` storms coalesce in the publisher.

#### 7.3.4 Tray (StatusNotifierItem watcher + host, dbusmenu)

* Claims `org.kde.StatusNotifierWatcher` (ARC-12) and serves the watcher at
  `/StatusNotifierWatcher` (`RegisterStatusNotifierItem(s)` with a bus name *or* an object path —
  then the item is `sender + path` —, `RegisterStatusNotifierHost`, properties, signals). It also
  registers itself as host `org.kde.StatusNotifierHost-<pid>-1`.
* **Taken:** `TrayWatcher: Taken{…}`, and the host registers with the *other* watcher, reads its
  `RegisteredStatusNotifierItems` and follows its signals: `Tray` stays `Ready`. So the tray works
  next to Quickshell or Plasma.
* Items: properties read once and on `New*` signals; `NameOwnerChanged` drops every item of a
  vanished unique name. Icon choice: `IconName` → `IconRef::Name` unless `IconThemePath` is set, in
  which case the helper resolves the name in that directory and decodes it (app-supplied files are
  never decoded by Skarn); else `IconPixmap` (ARGB32 in network byte order, the smallest size ≥
  `sizes.tray`, scaled, premultiplied); `Attention*` while `NeedsAttention`; `Overlay*`.
* Timeouts: property reads 1 s; an item that does not answer is shown with its id and no icon.

#### 7.3.5 MPRIS

Discovery by `ListNames` + `NameOwnerChanged` on `org.mpris.MediaPlayer2.*`; own `#[proxy]`s (the
`mpris` crate is libdbus-based, [HS §5]). `pids`: `GetConnectionUnixProcessID`, then the parent chain
from `/proc/<pid>/stat` up to 8 levels or pid 1 (Chromium and Electron play from child processes,
[HS §4]). Art: `file://` read (≤ 10 MiB, ENOENT tolerated), `https://` through `http.rs` (≤ 10 MiB,
cached by SHA-256 of the URL under the cache dir, 64 MiB cap LRU), `data:` base64 ≤ 10 MiB; decoded
to ≤ `sizes.art`; the blurred variant is a 64 px downscale with three box-blur passes ([KR §4]),
which Skarn scales up bilinearly.

#### 7.3.6 Audio

> **Contract (00):** A29 overrides "`pipewire.sec.pid` … before `application.process.id`": the
> pid is resolved through the stream's `client.id`, and a pipewire-pulse client's is its
> `application.process.id`.

The portal's pattern: a dedicated thread running the PipeWire loop, registry listener for `Node`,
`Device`, `Metadata` (`default`); `Props`, `Route`, `EnumProfile`, `Profile` params subscribed per
object; a small `pods.rs` building and parsing the pods, unit-tested on captured pod bytes. Keys:
`object.serial` (verified in `pipewire-0.10.1/src/keys.rs:66`) for ids; `pipewire.sec.pid`
(`PW_KEY_SEC_PID`, `keys.rs:38`) before `application.process.id` (`keys.rs:150`). Degrades to
`Audio: Unavailable{NoPipeWire}` and an empty snapshot; reconnects every 5 s while unavailable
(PipeWire restarts with the user session).

#### 7.3.7 Weather and HTTP

* `http.rs`: `curl --proto =https --proto-redir =https --max-time 10 --max-filesize <cap> --silent
  --show-error --location --fail --user-agent "Skarn/<version>" -- <url>` with stdout piped and read
  up to the cap; one process per request, at most 2 at once. With `SKARN_PANEL_TEST_URLS=1` in the
  environment the protocol list becomes `=https,http,file` (tests only; §13.1). No curl → `Weather:
  Unavailable{NotInstalled}`, art over https skipped.
* Place: `[panel] weather_latitude/longitude` > `weather_place` (Open-Meteo geocoding) > IP
  (`https://ipinfo.io/json`, `loc`), cached in `weather-place.json` until the config changes
  ([HS §10]). Forecast: Open-Meteo with the port's parameters (`services/Weather.qml:96-103` in the
  port), cached in `weather.json`; on failure the cache is sent with `stale: true`. `SKARN_PANEL_
  OFFLINE=1` → never fetch (cache or `Failed`).

#### 7.3.8 Calculator

* Classifier (pure, unit-tested): a query is a calculation if it starts with `=`, or contains a digit
  and an operator, a unit or currency word, or `to`/`in` between terms; plain words are not.
  Conversions normalise ` in ` to ` to ` (qalc reads "in" as inches, [HS §12]).
* **qalc** (when `[panel] calculator` is `auto` and `qalc` is in `PATH`, or `qalc`): `qalc -t -m
  2000 <query>` with `LC_NUMERIC=C.UTF-8` in its environment (ARC-17), killed at 2.5 s. If the
  user's `LC_NUMERIC` has a decimal comma (`localeconv()` read once at start), commas between two
  digits in the query become points first. Output equal to the input (qalc's "unchanged") → `None`.
  Rates: once a day, in the background, `qalc -e -t 1` (qalc updates its own exchange-rate files
  under `~/.local/share/qalculate/`, the one place outside Skarn's dirs the sandbox lets it write).
* **fend-core** fallback (`calculator = "builtin"`, or qalc missing or failing): in-process on the
  blocking pool with a 1 s budget; currency through `set_exchange_rate_handler_v2` fed from the ECB
  daily XML (`https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml`), fetched daily and
  cached as `rates.xml`.

#### 7.3.9 Clipboard

* Mime choice for an offer: `image/png` > other `image/*` (converted to PNG on store) > `text/uri-list`
  > `text/plain;charset=utf-8` > `UTF8_STRING` > `text/plain` > `STRING`; nothing else is recorded.
  Reading the pipe: async, caps `clipboard_max_text` (5 MiB) / `clipboard_max_image` (32 MiB), 5 s
  timeout; over the cap → dropped (logged at debug).
* Store: `$XDG_STATE_HOME/skarn/panel/clipboard/` (0700): `index.json` + one blob per entry
  `<sha256>.bin` (0600) + image thumbnails; dedupe by content hash (a re-copy moves the entry to the
  top); ≤ `clipboard_max_entries` (500) and ≤ 256 MiB total, oldest pruned. With
  `clipboard_persist = false` everything stays in memory.
* Kinds: text that is exactly a colour (`#rgb`, `#rrggbb[aa]`, `rgb()`) → `Color`; a single URL →
  `Link`; `text/uri-list` → `Files` (icon by the shared-mime-info glob database, `inode/directory` →
  `folder`; image files get a thumbnail); images → `Image` with a thumbnail.

#### 7.3.10 Wallpapers

> **Contract (00):** A17: the port import is DEL.3's. A23: the decode request also carries
> `[panel.wallpaper] fill`.

Recursive scan of `[panel] wallpaper_folder` (following symlinks with loop detection) for `jpg`,
`jpeg`, `png`, `webp`, `bmp` ([UX §12]); thumbnails per the freedesktop thumbnail spec in
`~/.cache/thumbnails/x-large/<md5(uri)>.png` (reused when `Thumb::MTime` matches; written with
`Thumb::URI`/`Thumb::MTime`, so Dolphin's thumbnails are shared both ways), scaled to
`sizes.wall_thumb` for Skarn. Full decodes: `image` with `Limits` (16384 px, 512 MiB), EXIF
orientation applied, cover-scaled with `fast_image_resize` to the requested size; ICC profiles are
ignored (sRGB assumed, §15). First run imports the port's `wallpaper` state file once.

#### 7.3.11 Stats

`/proc/stat` and `/proc/meminfo` by hand ([HS §9]); NVIDIA through `nvml-wrapper` (`Nvml::init` once,
kept; calls on the pool; init failure → no NVIDIA); AMD through `/sys/class/drm/card*/device/
{gpu_busy_percent,mem_info_vram_used,mem_info_vram_total}`; Intel → `Unsupported`.

#### 7.3.12 Power, sleep lock, session lock signals

> **Contract (00):** A3: `[lock] lock_before_sleep` is `lock_on_sleep`; `lock_on_logind_request`
> gates the `Lock` signal. A19: `interactive = false`. A11: in Skarn, CORE.5 turns `SleepImminent`
> into a `PanelEvent` and answers through `panel_sleep_lock_ready` (4 s cap from the event), CMP.14
> locks or, when locking is refused, answers at once. A15: Skarn's clock needs no resume event (a
> realtime `timerfd` with `TFD_TIMER_CANCEL_ON_SET`).

* `PowerCaps` from `CanSuspend`, `CanHibernate`, `CanReboot`, `CanPowerOff` at start and every time
  the power grid is about to show (`Watch` is not needed: the UI sends `Power` requests only after
  seeing caps; caps are refreshed on each `Power` too).
* **Sleep lock** (when `[lock] lock_before_sleep = true` and the native lock is in use): take
  `Inhibit("sleep", "Skarn", "Lock the screen before sleeping", "delay")`; on `PrepareForSleep(true)`
  send `Event::SleepImminent{cookie}`; Skarn locks (a no-op if already locked by anyone) and sends
  `SleepLockReady{cookie}` when `lock_ready` holds (`src/lock.rs:269`, every output presented a
  locked frame or is off), or after 4 s whatever the state (logind's default
  `InhibitDelayMaxUSec` is 5 s **[U on this machine]**); the helper then closes the inhibitor fd. On
  `PrepareForSleep(false)` it takes a new one.
* **Session signals:** the session object from `GetSessionByPID(getpid())`; `Lock` →
  `Event::LockRequested`; `Unlock` is ignored (never unlock from the bus). `LockState` from Skarn →
  `SetLockedHint(locked)`.

### 7.4 Persistence

> **Contract (00):** A17: `favourites.json` is at `[panel.launcher] favourites_file` when that is
> set (Landlock allows its directory).

| File | Dir | Mode | Content |
|------|-----|------|---------|
| `notifications.json` | `$XDG_STATE_HOME/skarn/panel/` | 0600 | history, `next_id` |
| `favourites.json` | same | 0600 | ordered desktop ids |
| `prefs.json` | same | 0600 | `dnd`, `wallpaper`, `imported` markers |
| `weather.json`, `weather-place.json` | same | 0600 | cache (holds the location) |
| `rates.xml` | same | 0600 | ECB rates for fend |
| `clipboard/` | same | 0700 / 0600 | history (§7.3.9) |
| `notif-images/`, `art/` | `$XDG_CACHE_HOME/skarn/panel/` | 0700 | PNGs by id / URL hash |
| `x-large/…` | `$XDG_CACHE_HOME/thumbnails/` | spec | wallpaper thumbnails |

Writes are write-to-temporary + `fsync` + `rename`, debounced 2 s after the last change, flushed on
SIGTERM and on `Shutdown` (≤ 1 s). A corrupt file is renamed `*.corrupt-<unix time>` and the service
starts empty (logged at `warn`).

### 7.5 D-Bus names (ARC-12)

| Name / registration | Bus | On `Exists` | Later |
|---------------------|-----|-------------|-------|
| `org.freedesktop.Notifications` | session | `Notifications: Taken{owner}` (pid and `/proc/<pid>/comm` via `GetConnectionUnixProcessID` of the owner); domain empty | claim again on `NameOwnerChanged` to "" |
| `org.kde.StatusNotifierWatcher` | session | `TrayWatcher: Taken`; host of the other watcher | claim again when freed; items re-read |
| `org.kde.StatusNotifierHost-<pid>-1` | session | cannot happen (unique) | – |
| polkit agent (skarn-auth) | system | `Polkit: Taken{None}` (polkit does not say who) | retried every 30 s while taken |

The flags are `DoNotQueue` only (zbus `RequestNameFlags`, `zbus-5.19.0/src/connection/mod.rs:444-
500`): no `ReplaceExisting` (never take a name), no `AllowReplacement` (a later program cannot take
it from the panel the user switched on). `NameLost` (should not happen) → `Taken`.

---

## 8. skarn-auth

### 8.1 Crate (`auth/`)

```
auth/Cargo.toml        edition 2024; deps: skarn-panel-proto (auth, tokio), zbus (tokio), tokio
                       (rt, macros, sync, time, io-util, net, process, signal), rustix, libc, zeroize,
                       tracing*, serde; links libpam (hand FFI, ~200 lines)
auth/src/main.rs       fd checks, hardening (§8.4), logging, runtime
auth/src/lib.rs        run(), for tests
auth/src/pam.rs        FFI: pam_start_confdir / pam_start, pam_authenticate, pam_acct_mgmt,
                       pam_setcred(PAM_REFRESH_CRED), pam_end; the conversation callback
auth/src/unlock.rs     the `skarn-auth-pam` thread and the attempt state machine
auth/src/polkit/{agent,session,identity}.rs
```

No image, HTTP, PipeWire or session-bus code; `cargo tree -p skarn-auth` is checked in AUTH.1's
acceptance to contain none of `image`, `resvg`, `pipewire`, `fend-core`, `nvml-wrapper`.

### 8.2 PAM for the lock screen

> **Contract (00):** A10: `pam_config_dir` is unset by default (then `pam_start` with
> `/etc/pam.d`); DEL.1 installs `/etc/pam.d/skarn-lock` with the two `pam_unix` lines (U6); there
> is no baked `SKARN_DATADIR`. skarn-auth refuses an unsafe `pam_config_dir` (04 §1.4). A
> skarn-auth running from a cargo target directory, with no system service file, falls back to the
> tree's `data/pam/` (an installed one never does).

* Service and directory from `[lock] pam_service` (default `"skarn-lock"`) and `[lock] pam_config_dir`
  (default `$SKARN_DATADIR/pam.d`, baked at build time like `LIBEXECDIR`, installed by `make install`
  with `auth required pam_unix.so` + `account required pam_unix.so`: the port's stack, [UX §10],
  `pam/password.conf` in the port). If `<dir>/<service>` exists → `pam_start_confdir` (Linux-PAM ≥
  1.4; exported here as `pam_start_confdir@@LIBPAM_1.4`, verified with `nm -D`); else `pam_start`
  with the system's `/etc/pam.d/<service>` (a distribution can ship its own). Neither → `Pam:
  Unavailable{NotInstalled}` and the lock screen says "Unlocking is not configured" (the session
  stays locked; VT switch and `[lock] recovery` remain, S1 semantics).
* The PAM thread `skarn-auth-pam` runs one attempt at a time. `UnlockTry{attempt, secret}`: the user
  name from `getpwuid_r(getuid())` (once, at start); the conversation answers the **first**
  `PAM_PROMPT_ECHO_OFF` with the secret (then zeroes the copy it handed PAM ownership of: PAM frees
  it; our copy is zeroed); every further prompt → `UnlockPrompt` and waits for `UnlockRespond` or
  `UnlockCancel` (then returns `PAM_CONV_ERR`); `PAM_ERROR_MSG`/`PAM_TEXT_INFO` → `UnlockInfo`.
  Success = `pam_authenticate` and `pam_acct_mgmt` succeed (`PAM_NEW_AUTHTOK_REQD` counts as success
  for unlocking, with an info line); then `pam_setcred(PAM_REFRESH_CRED)`, `pam_end`.
* Skarn gives an attempt 60 s (fingerprint readers wait); at 90 s without a result it kills
  skarn-auth (a hung module cannot be interrupted) and the policy restarts it.

### 8.3 The polkit agent

* Registration: `org.freedesktop.PolicyKit1.Authority.RegisterAuthenticationAgent(subject, locale,
  "/org/skarn/PolicyKit1/AuthenticationAgent")` with `subject = ("unix-session", {"session-id":
  <logind Id of GetSessionByPID(getpid())>})` ([HS §6], hyprpolkitagent's approach). Not in a logind
  session → `Polkit: Unavailable{NotInSession}`. Already registered for the session → `Taken`.
* `BeginAuthentication(action_id, message, icon_name, details, cookie, identities)`: the D-Bus method
  stays pending; `PolkitBegin(PolkitRequest)` to Skarn (the cookie never leaves skarn-auth). One
  request at a time is shown; others queue in Skarn. Skarn shows nothing while locked and starts
  the dialog after unlock ([UX §11]).
* `PolkitStart{req, identity}`: open a helper session: **socket mode** — connect to
  `/run/polkit/agent-helper.socket` (active here, `systemctl is-active polkit-agent-helper.socket`),
  write `<username>\n<cookie>\n`; **spawn mode** (socket missing or `ECONNREFUSED`) — run
  `/usr/lib/polkit-1/polkit-agent-helper-1 <username>` with the cookie on stdin (setuid on older
  polkits; on this machine it is not setuid, so spawn mode would fail here and is only a fallback).
  Lines (`g_strcompress`-escaped): `PAM_PROMPT_ECHO_OFF <text>` → `PolkitPrompt{echo: false}`,
  `…ECHO_ON` → `echo: true`, `PAM_ERROR_MSG`/`PAM_TEXT_INFO` → `PolkitInfo`, `SUCCESS` → the D-Bus
  call returns and `PolkitResult{Authorised}`, `FAILURE` → `PolkitResult{Failed}` (the call stays
  pending: the user may retry with a new `PolkitStart`, up to 3 tries, then the call fails with
  `org.freedesktop.PolicyKit1.Error.Failed`). `PolkitRespond` writes `<secret>\n` and zeroes.
* `PolkitCancel` or polkit's `CancelAuthentication(cookie)` → the call fails with `…Error.Cancelled`,
  the helper session is closed, `PolkitCancelled`.
* Wire format of the helper socket: [HS §6] read it from polkit 127's `polkitagentsession.c:482-
  686` and `polkitagenthelper-*.c`; AUTH.2 re-reads those sources before coding **[U here]**.

### 8.4 Hardening

> **Contract (00):** A27: no `mlockall` (with `MCL_FUTURE` it exhausts the 8 MiB `RLIMIT_MEMLOCK`
> here and threads, allocations and PAM's `dlopen` fail); only the secret pages are locked and
> marked `MADV_DONTDUMP`. `PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0` and the reduced environment stay.

`prctl(PR_SET_DUMPABLE, 0)` (no ptrace by other same-uid processes without `CAP_SYS_PTRACE`, no core
dumps), `setrlimit(RLIMIT_CORE, 0)`, `mlockall(MCL_CURRENT | MCL_FUTURE)` (≤ 16 MiB; failure logged,
not fatal), environment reduced to `PATH`, `LANG`, `LC_*`, `DBUS_SYSTEM_BUS_ADDRESS`, `XDG_*`,
`SKARN_*` (the setuid helper and PAM modules see nothing else). **No `no_new_privs`, no Landlock**:
`pam_unix` runs the setuid `unix_chkpwd` as a non-root user, and polkit's spawn mode is setuid
([HS §1.4]).

---

## 9. Security

### 9.1 Threat model

Same-uid processes are trusted as far as the kernel lets them be (they can already ptrace the
helpers and read their files), exactly as for the portal and the IPC (`docs/IPC.md:934-947`). What
this design defends against: **untrusted data** (network responses, SVG/PNG/JPEG from any app,
dbusmenu trees, notification markup, clipboard contents) crashing or stalling the compositor, or
reaching a secret; **other programs** getting at panel data or actions (there is no socket path to
connect to: the socketpair is the privilege); **secrets** leaking into logs, core dumps or the wrong
process.

### 9.2 Isolation

| Process | Parses untrusted data | Secrets | Sandbox |
|---------|----------------------|---------|---------|
| Skarn | no (postcard from its own helper only; bounded; fuzzed) | passes them to skarn-auth, zeroes its copies | – |
| skarn-panel-helper | yes (everything) | never sees one | Landlock + NNP |
| skarn-auth | polkit helper lines, PAM prompts | yes | non-dumpable, mlock, reduced env; no NNP |

### 9.3 Landlock for the panel helper (`sandbox.rs`)

> **Contract (00):** A17: writes are also allowed beneath the parent directory of
> `[panel.launcher] favourites_file`. A28 overrides the first bullet: Landlock and
> `no_new_privs` are per thread, so both are applied on the main thread right after reading
> Skarn's `Hello` (which carries `sandbox` and `favourites_file`), before the tokio runtime, the
> `panel-pw` thread, the blocking pool and the bus connections exist.

* Applied after the buses are connected and the PipeWire thread started, before the first service
  reads foreign data. `landlock` 0.4 with `CompatLevel::BestEffort` (older kernels get less, never
  a failure); `[panel] sandbox = false` switches it off. Requires `prctl(PR_SET_NO_NEW_PRIVS)`, which
  the helper sets (no setuid child is ever needed by it: `qalc` and `curl` are not setuid).
* Handled accesses: every write-type right (`WriteFile`, `Truncate`, `MakeReg`, `MakeDir`,
  `MakeSym`, `MakeSock`, `MakeFifo`, `MakeChar`, `MakeBlock`, `RemoveFile`, `RemoveDir`, `Refer`) and
  `Execute`. Reads are not restricted (desktop files, icons, wallpapers, `file://` art and `/proc`
  can be anywhere).
* Allowed beneath: write — `$XDG_STATE_HOME/skarn`, `$XDG_CACHE_HOME/skarn`,
  `$XDG_CACHE_HOME/thumbnails`, `$XDG_DATA_HOME/qalculate` (qalc's rates), `/dev/null`,
  `/dev/nvidia*` (NVML opens them read-write); execute — `/usr/bin`, `/usr/lib`, `/usr/lib64`,
  `/usr/libexec`, `/bin`, `/lib*` (for `qalc`, `curl` and their libraries' loaders).
* Not covered by Landlock: connecting to Unix sockets by path (D-Bus, PipeWire, but also Skarn's
  Wayland and IPC sockets — which is why the helper's environment does not name them, §3.2, a speed
  bump only), and the network (ABI 4 TCP rules are not used: HTTPS goes to many hosts).
* seccomp: not in S2 ([HS §1.4]: it adds little for a process that needs D-Bus, PipeWire and HTTP).

### 9.4 Data the panel must not collect

* **Clipboard:** offers with the mime `x-kde-passwordManagerHint` are never offered to the helper
  (KeePassXC sets it **[U]**); `[panel] clipboard_ignore_apps` (default `["org.keepassxc.KeePassXC"]`)
  by app id; sandboxed sources only with `clipboard_record_sandboxed` (default `true`: Flatpak apps are
  ordinary apps to the user; §16); the primary selection is never recorded.
* **Captures:** the clipboard manager, the lock screen and the polkit dialog are never in captures
  (the kit area places them in the overlay path, [KR §3.1]); this area only guarantees their data
  never goes anywhere but the overlay's painter.
* **Logs:** notification contents, clipboard contents, menu labels, weather location and secrets are
  never logged at `info` or above by either side; message kinds only at `trace`. Secrets never at
  any level (enforced by the `Secret` type and checked by the sentinel tests).

### 9.5 Actions from the helper

The helper cannot make Skarn do anything but draw what it sent, offer a clipboard entry the user
picked, or answer `SleepImminent`/`LockRequested` by *locking* (never unlocking). Launches, `xdg-open`
and spawns are Skarn's, from the replicated catalogue and the user's click; Skarn logs each launch at
`info` like any spawn (`src/config/mod.rs:1413`).

---

## 10. Performance budgets

| What | Budget | How it is met / checked |
|------|--------|-------------------------|
| Idle panel, Skarn | no wake-up from the links; the only periodic wake-up is the UI area's 1 Hz wall-clock tick, which repaints only when a visible text changes (the minute; seconds only while the clock tooltip or the calendar shows them; ages only while visible) | links are level sources with no timers; `panel_refresh` returns at once when clean (CORE.2 test counts wake-ups over 10 s of a fake clock) |
| Idle helper | 0 % CPU; timers: weather every 15 min, rates daily, persistence only after changes, polkit retake every 30 s only while taken | `strace -c`-free check: the helper's publisher sends nothing in 60 s with no input (HLP.1 test) |
| Idle auth | no timers | – |
| A `Done` batch in Skarn | decode + apply ≤ 2 ms per MiB; a turn reads ≤ 2 MiB (§4.3) | CORE.2 bench-style test with 100 000 upserts: bounded per turn, one UI call per turn |
| Input → panel feedback | next frame; never waits for a helper | ARC-15; UI areas |
| Launcher keystroke → app results | same frame (local filter) | UI area |
| Calc answer | ≤ 300 ms after the 150 ms debounce (qalc 31–33 ms measured by [HS §12]) | HLP.9 |
| Volume drag → PipeWire | one round trip + PipeWire; ≤ 1 update in flight per node | ARC-15 test |
| Notification → toast | ≤ 1 frame after its `Done`; ≤ 50 ms end to end including a ≤ 256 px image decode | PH-2 scenario timing (loose, 500 ms in CI) |
| Helper crash → panel usable | 0 (replica); fresh snapshot within restart delay + 1 s | PH-4 |
| `PrepareForSleep` → inhibitor released | locked frame presented, ≤ 4 s | PH-9 |
| Wallpaper change | helper decode ≤ 1 s for a 4K JPEG **[U: not measured]**; Skarn main-thread cost ≤ 5 ms (the copy is on `skarn-panel-img`) | CORE.3 |
| Memory, Skarn | model ≤ 16 MiB; image LRU ≤ 96 MiB; wallpapers per output outside it | bounds §5.7, store |
| Memory, helper | ≤ 80 MiB resident steady state; decoders transient | HLP.1 soak check in e2e (RSS read from `/proc`) |

---

## 11. Configuration

> **Contract (00):** A3, A4: the keys are 00 §1.3's tree (`[panel]` with sub-tables; `[lock]
> lock_on_sleep`); §11.4's question is decided by U5: `accent` plus fourteen `panel_*` keys, and
> the titlebar defaults move to Breeze Dark. §11.2's struct is `PanelHelperConfig` (A6).

### 11.1 Keys this area owns

```toml
[general]
# Draw Skarn's own panel (bar, launcher, notifications, tray, mixer, control centre, clipboard
# manager, wallpaper, lock screen, polkit dialog) and start its helpers. false draws nothing and
# starts nothing: a bar like the Quickshell port can be used instead.
panel = false

[panel]
wallpaper_folder = "~/Pictures/Wallpapers"   # the user's: /mnt/HDD/Pictures/Wallpapers
weather_place = ""                           # "" = locate by IP address (cached)
# weather_latitude = 59.33
# weather_longitude = 18.07
weather_units = "celsius"                    # or "fahrenheit"
weather_refresh_minutes = 15
search_url = "https://duckduckgo.com/?q=%s"
terminal = ["xdg-terminal-exec"]             # for Terminal=true applications
calculator = "auto"                          # auto | qalc | builtin | off
notification_history = 200
notification_days = 7
clipboard_history = true
clipboard_persist = true
clipboard_max_entries = 500
clipboard_ignore_apps = ["org.keepassxc.KeePassXC"]
clipboard_record_sandboxed = true
sandbox = true                               # Landlock for skarn-panel-helper
polkit_agent = true

[lock]
lock_before_sleep = true
pam_service = "skarn-lock"
# pam_config_dir = "/usr/share/skarn/pam.d"  # default: the installed data dir
```

`PanelConfig` lives in `src/panel/mod.rs` (A23 convention: a struct in its subsystem, one `Config`
field, one `--check-config` line, one commented section in `config.example.toml`). Every key applies
on reload: helper-facing keys are resent as `Config`; `sandbox` and `polkit_agent` take effect at
the next helper start (the reload log says so). `[panel]` keys this document does not own (sizes,
fonts, colours, positions, bindings) are the UI areas'; the colours live in `[decorations]` by the
user's decision (§11.4).

### 11.2 `HelperConfig` (what the panel helper gets)

```rust
pub struct HelperConfig {
    pub wallpaper_folder: String,      // "~" expanded by Skarn
    pub weather: WeatherConfig,        // place, lat/lon, units, refresh
    pub calculator: CalcMode,
    pub notification_history: u32, pub notification_days: u32,
    pub clipboard: ClipboardConfig,    // enabled, persist, max entries (the filters are Skarn's)
    pub sandbox: bool,
    pub lock_before_sleep: bool,
    pub icon_theme: String,            // [decorations] icon_theme, for IconThemePath fallbacks
}
```

### 11.3 `AuthConfig`

`pam_service`, `pam_config_dir`, `polkit_agent`.

### 11.4 The colours question (flagged)

The user put the panel's colours in `[decorations]` with Breeze Dark defaults. The recommendation of
this area (the UI/kit documents decide): new keys `panel_background`, `popup_background`, `card`,
`card_hover`, `card_active`, `border`, `divider`, `text`, `subtext`, `accent`, `on_accent`, `red`,
`green`, `yellow` in `[decorations]`, defaulting to the port's Breeze Dark table ([UX §14]); the
existing titlebar keys **keep their current defaults** (`src/decor/mod.rs:136-157`), so nobody's
titlebars change colour on upgrade, and the user sets them to Breeze Dark explicitly if wanted. The
alternative — moving titlebar defaults to Breeze Dark too — is §16 D-R9.

---

## 12. Error cases

| Case | Skarn | Helper | User sees |
|------|-------|--------|-----------|
| Helper binary missing | `Failed(NotInstalled)`, warns once with where it looked | – | panel draws; tray/mixer/etc. "unavailable"; launcher "Loading applications…" forever → "Panel helper not installed" |
| Build mismatch | `Failed(CannotRun)`, logs both ids | exit 2 | "Panel helper outdated (rebuild)" |
| Helper crashes | stale domains, restart 1 s · 2ⁿ, give up after 5 in 60 s | – | dimmed tray, disabled controls; back within seconds |
| Helper hangs | 3 timeouts or stuck queue → SIGTERM → policy | – | as a crash |
| Protocol error | log reason + kind, SIGTERM, policy | – | as a crash |
| No session bus | – | `SessionBus: Unavailable`, bus services empty | "Unavailable" hints |
| Name taken | – | `Taken{owner}` | "Handled by another program (qs)" |
| No PipeWire | – | `Audio: Unavailable`, retry every 5 s | mixer "Audio unavailable" |
| No curl / offline | – | weather `Failed` (cache `stale`), art https skipped | stale stamp in yellow |
| qalc missing | – | fend-core | same answers for arithmetic and units; currencies from ECB |
| Corrupt state file | – | renamed `*.corrupt-…`, empty | empty history once |
| Wallpaper missing/undecodable | keeps the previous texture / background colour | `Failure::Failed` | picker marks it |
| auth missing/crashing | unlock attempts fail with `ServiceRestarting`; session stays locked | – | "Authentication service restarting"; VT switch + `[lock] recovery` as in S1 |
| PAM not configured | – | `Pam: Unavailable` | "Unlocking is not configured" |
| Polkit agent taken | – | `Polkit: Taken`, retry 30 s | the other agent's dialog |
| Image over budget / invalid | protocol error | – | as a crash (a bug) |
| Clipboard source never writes | – | pipe read times out at 5 s | nothing recorded |

---

## 13. Testability

### 13.1 Test hooks (environment, read by the helpers; Skarn passes its own environment on)

> **Contract (00):** 00 §1.7's seam table replaces this one: `SKARN_PANEL_PROC_ROOT` is
> `SKARN_PANEL_PROC`; `SKARN_PANEL_GPU_STATS` is a command; the `SKARN_AUTH_*` variables exist
> only in a `test-seams` build; `SKARN_AUTH_PAM_DIR` does not exist.

| Variable | Effect |
|----------|--------|
| `SKARN_PANEL_HELPER`, `SKARN_AUTH_HELPER` | binary paths (like `SKARN_PORTAL`) |
| `SKARN_PANEL_OFFLINE=1` | no network at all |
| `SKARN_PANEL_TEST_URLS=1` + `SKARN_PANEL_WEATHER_URL`, `…_GEO_URL`, `…_GEOCODE_URL`, `…_RATES_URL` | fixture URLs (`file://`, `http://127.0.0.1`) |
| `SKARN_PANEL_PROC_ROOT` | a fake `/proc` for stats |
| `SKARN_PANEL_GPU_STATS="util,used_mib,total_mib"` | fixed GPU numbers (the port's `QS_SKARN_GPU_STATS`) |
| `SKARN_PANEL_QALC` | the qalc path (`none` disables it) |
| `SKARN_AUTH_POLKIT_SOCKET`, `SKARN_AUTH_POLKIT_HELPER` | fake agent-helper socket / binary |
| `SKARN_AUTH_PAM_DIR` | overrides `[lock] pam_config_dir` |

None of these grants anything a same-uid process could not do anyway (§9.1); all are documented in
`docs/PANEL.md`.

### 13.2 Skarn in-process (`src/panel/tests.rs`)

> **Contract (00):** A12: these tests run on the whole-compositor harness
> (`src/input/seat_tests.rs`) with TEST.4's `FakeHelper`/`FakeAuth`; the file is
> `src/panel/core/tests.rs`.

A `TestState` (the existing seat-harness pattern, contract §1.7) with the panel enabled and a
**fake helper peer** on a socketpair (`skarn_panel_proto::testing::Peer`, a blocking writer/reader of
frames with fds) attached with `PanelState::attach_for_test(link_fd, auth_fd)` instead of spawning.
Scenarios: handshake and build mismatch; snapshot + deltas + `Done` applied atomically at the
refresh (not before); the replica property with a random sequence of 10 000 operations (proptest
shape of `ipc/tests/replica.rs`); stale on disconnect and replaced at the next snapshot without an
intermediate empty state; one `panel_ui_changed` per turn for 100 000 upserts spread by the read
budget; every protocol error of §4.5 kills the link and goes through the policy (with a fake clock);
fds: count mismatch, unsealed memfd, wrong size, oversize image; latest-wins: 1000 `set_control`
calls produce one in-flight request at a time and the last value always sent; echo suppression;
request timeouts and three-timeout hang detection; clipboard feed (a wayland-client source in the
selection harness, `src/selection/tests.rs` pattern, writes into the pipe the fake peer reads) and
restore (bytes offered back to a data-control client); the `Secret` never appears in captured
tracing output at `trace`.

### 13.3 Helpers against private buses (`panel-helper/tests/`, `auth/tests/`)

> **Contract (00):** A12: `testkit/` also holds 04's fakes, under 04's names (`FakePolkit`,
> `FakeSniItem`, `NotifyClient`) and 04 §2.6.3's PipeWire objects; e2e uses the same crate.

Run by `cargo test --workspace` like the portal's (`portal/tests/common/mod.rs:46-108`), skipping
with `SKIP: dbus-daemon` when missing. A new workspace crate `testkit/` (`skarn-testkit`, publish =
false, edition 2024) provides: `PrivateBus::session()` and `PrivateBus::system()` (a second daemon
with `<type>system</type>`, pointed at by `DBUS_SYSTEM_BUS_ADDRESS`, so no test can reach the real
logind or polkitd); `PrivatePipeWire` (moved from `portal/tests/common/pipewire.rs` by copy, the
portal's tests untouched); fakes: `FakeLogind` (records `Suspend`/`Reboot`/`PowerOff`/`Inhibit`,
emits `PrepareForSleep`, `Lock`), `FakePolkitAuthority` (records `RegisterAuthenticationAgent`, calls
`BeginAuthentication` on the agent), `FakeAgentHelper` (a socket speaking the line protocol, accepts
a sentinel), `FakeSni` (ksni 0.3 items with pixmaps, names and menus), `FakeMpris` (own zbus
player, as `e2e/src/services.rs` does), `FakeNotifier` (raw zbus calls); a `FakeSkarn` (the proto
`testing::Peer`).

### 13.4 Headless end-to-end (`e2e/tests/panel.rs`, `make e2e`)

> **Contract (00):** A13, A14: the `panel-status` verb is folded into TEST.2's `panel-stats`;
> PH-1…PH-13 are PN scenarios (00 §1.7's map) owned by TEST.6–TEST.8; TKIT.2 does not exist.

The session gets both private buses (the harness's `dirs.rs` sets `DBUS_SYSTEM_BUS_ADDRESS` to a
private daemon for these scenarios instead of the dead address, `e2e/src/dirs.rs:153`) and, where
named, a private PipeWire; `[general] panel = true`; the real helpers. New test-socket verb
`panel-status` (headless only, `src/backend/testctl.rs`) returns `PanelStatus` as JSON: helper
process states, services, domain counts and `synced`/`stale` flags.

| Id | Scenario |
|----|----------|
| PH-1 | panel = false: no helper process in the session (processes by `XDG_RUNTIME_DIR`, `e2e/src/session.rs:1039`); reload to true: both start, `panel-status` synced; back to false: both gone within 3 s |
| PH-2 | a `Notify` with an action → `panel-status` shows it; a toast is drawn (readback probe in the toast rect); clicking the action (headless pointer) → the fake records `ActivationToken(non-empty)` then `ActionInvoked` in that order |
| PH-3 | a fake daemon owns `org.freedesktop.Notifications` first → `Notifications: Taken`; it exits → `Ready` within 1 s |
| PH-4 | `kill -9` the helper → the bar is still drawn, domains stale; restart; history restored from disk |
| PH-5 | a ksni item → tray icon; left click → `ProvideXdgActivationToken` + `Activate` recorded; right click → menu drawn; click an entry → `Event("clicked")` |
| PH-6 | a fake MPRIS player with `file://` art → `Player` synced with `art`; play/pause recorded |
| PH-7 | native lock through the test socket; `pam_config_dir` = a test dir with `auth required pam_exec.so expose_authtok quiet <check script>` comparing to a sentinel; typing the sentinel unlocks, a wrong one does not; **every log** (Skarn, helpers, buses) is grepped for the sentinel: absent |
| PH-8 | polkit: the fake authority begins an authentication; the dialog is drawn; typing the sentinel → the fake agent-helper socket receives it → `SUCCESS` → the authority's call returns; logs grepped for the sentinel |
| PH-9 | the fake logind emits `PrepareForSleep(true)` → Skarn locks → the inhibitor fd is closed within 4 s after a locked frame |
| PH-10 | clipboard: a data-control client sets text → entry stored; restoring it → a second client reads the same bytes; an offer with `x-kde-passwordManagerHint` is not stored |
| PH-11 | private PipeWire with a null sink: node in `panel-status`; `SetVolume` through a slider drag → the node's props change (read back with `pw-dump` if installed, else `SKIP`) |
| PH-12 | the environment of both helpers has no `WAYLAND_DISPLAY`, `SKARN_SOCKET`, and the system bus address is the private one |
| PH-13 | with the Quickshell port running first (`SKIP: qs` when missing): `Notifications: Taken`, `TrayWatcher: Taken`, `Tray: Ready` (host of qs's watcher) |

### 13.5 Rendering validation

This area draws nothing of its own; CORE.3 adds a `--ui-preview` case (with the kit's image
primitive, once it exists) that imports a fixture image through `ImageStore` from a sealed memfd and
draws it at scales 1, 1.5 and 2 into sRGB and PQ targets, run under the validation layer with the
contract's variables (§1.7 of the S1 contract): no `VUID-`, no hazard.

### 13.6 Never

No test starts Skarn or `qs` in the user's session, talks to the user's session or system bus, reads
`~/.config/skarn`, or runs a real power action: `FakeLogind` only, on a private system bus, and the
helper refuses `Power` when `DBUS_SYSTEM_BUS_ADDRESS` is unset in test builds (`cfg(test)` and the
e2e harness always set it).

---

## 14. Work packages

> **Contract (00):** 00 §2 is the plan: the ids stand except TKIT.2 (dissolved into TEST.6–TEST.8)
> and HDOC.1 (DOC.1); files, dependencies, lanes, hot files and waves are 00's (§2.5 lists each
> change).

Ids `S2.<AREA>.<n>`; this document's areas: **CORE** (Skarn side), **PROTO**, **HLP** (panel
helper), **AUTH**, **TKIT** (test kit), **HDOC**. Cross-area dependencies name the other documents'
packages by capability (placeholders).

### 14.1 Lanes

| Lane | Packages |
|------|----------|
| `proto` | PROTO.1 → PROTO.2 |
| `core` | CORE.1 → CORE.2 → CORE.3 → CORE.6 |
| `core-io` | CORE.4 → CORE.5 |
| `helper` | HLP.1 → HLP.2 → HLP.13 → HLP.3 → HLP.4 → HLP.5 |
| `helper-sys` | HLP.6 → HLP.7 → HLP.12 |
| `helper-net` | HLP.8 → HLP.9 |
| `helper-files` | HLP.10 → HLP.11 |
| `auth` | AUTH.1 → AUTH.2 |
| `tkit` | TKIT.1 → TKIT.2 |
| `docs` | HDOC.1 |

### 14.2 Packages

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| CORE.1 | Extract generic supervision into `src/helpers/` (§3.1); portal uses it; `StartupGate` with a set of conditions | `src/helpers/{mod,policy,process}.rs` (new), `src/portal/supervisor.rs` [H] serialize, `src/portal/mod.rs`, `src/main.rs` (A) | — | every existing `supervisor.rs` test passes unchanged; new unit tests: `find_binary` looks in three places never `PATH` (the portal's test generalised), `after_exit` with `fatal = [2]` restarts 3; a gate with two conditions opens when both clear or at 2 s |
| PROTO.1 | `panel-proto/` crate: `wire` (framing, `send`/`recv` with fds over rustix, reassembly, limits), `BuildId` build script, `common` types, `Secret`, `testing::Peer`, feature `tokio` (`AsyncLink`) | `panel-proto/**` (new), `Cargo.toml` (A: member, `postcard`, `zeroize`), `Cargo.lock` (A) | — | round trip of frames 0 B .. 4 MiB over a real SEQPACKET pair with 0..4 fds; every violation of §4.1–4.2 is an error, never a panic; `BuildId` changes when a file in `src/` changes (build-script unit test on a temp tree); `Secret`'s `Debug` is redacted and its buffer is zero after drop (unsafe read in the test); a `cargo fuzz` target `decode_to_skarn` (not in `make check`) |
| PROTO.2 | The whole message catalogue (§5, §6), `fds()` per message, bounds validation (`Validate` trait) | `panel-proto/src/{panel,auth,common}.rs` | PROTO.1 | every variant round-trips; golden bytes for one instance of each variant (fails on a reorder); every bound of §5.7 has a passing and a failing case |
| CORE.2 | Panel core: `PanelState`, `[general] panel`, `[panel]` (`PanelConfig`), `set_panel_enabled`, `start_panel`/`stop_panel`, the link source, staging, `panel_refresh`, `Requests`, `Controls`, hooks of §2.5, `PanelStatus`, the `panel-status` test verb, `attach_for_test` | `src/panel/{mod,link,model,requests,tests}.rs` (new), `src/state.rs` (A), `src/config/mod.rs` (A), `src/main.rs` (A), `src/backend/mod.rs` (A: three lines), `src/hooks.rs` (A), `src/backend/testctl.rs` (A), `config.example.toml` (A), `Cargo.toml` (A) | CORE.1, PROTO.2 | §13.2 scenarios except images, clipboard, auth; `skarn --check-config config.example.toml` passes; with `panel = false` no source is registered (test inspects the loop's source count before/after) and no hook body runs past its first test |
| CORE.3 | `ImageStore`: validation, import (inline and worker), LRU, release, wanted; `ImageSizes` from output scales; wallpaper holding per output | `src/panel/images.rs` (new), `src/panel/mod.rs` | CORE.2; KIT image primitive for the preview case | unit: every validation rule; LRU evicts unreferenced first; `ImageRelease` sent for each eviction; `held_images` in the next `Hello`; worker path for a 64 MiB image does not run on the main thread (thread-name assertion); §13.5 under validation once KIT's primitive exists |
| CORE.4 | Clipboard glue: `on_clipboard_changed` hook and its three call sites, filters (§9.4), offers, pipes, restore into the owned selection | `src/panel/clipboard.rs` (new), `src/hooks.rs` (A), `src/selection.rs` [H] (A: one call in `new_selection`, one in `set_owned_selection`), `src/xwayland.rs` [H] (A: one call in `new_selection`) | CORE.2 | selection-harness tests: a Wayland source's bytes reach the fake peer through the pipe without Skarn reading them (Skarn's fd table has no copy after the send); X11 path covered by a unit test of the call; a password-hint offer is not sent; a stale serial is dropped; a restored entry is readable by a data-control client and is not fed back |
| CORE.5 | Auth glue: auth link, `AuthState` (attempts, polkit queue, wait-while-locked), the unlock/polkit API for the LOCK and dialog areas, `SleepImminent` → lock → `SleepLockReady`, `LockRequested`, `LockState` | `src/panel/auth.rs` (new), `src/panel/mod.rs`, `src/lock.rs` [H] (A: `lock_ready` exposed for the sleep check) | CORE.2; LOCK native locker for PH-7/PH-9 | in-process: attempt timeline (60 s timeout, 90 s kill with a fake clock); polkit requests queue and wait for unlock; secrets zeroed after send (buffer inspection) and never in tracing output; sleep: `SleepLockReady` only after every output presented a locked frame, or at 4 s |
| CORE.6 | Launching: `panel_launch` (Exec, terminal, Dbus with fallback), `panel_open_url`, `panel_web_search`, token minting for tray and notification requests | `src/panel/launch.rs` (new) | CORE.2 | unit: argv spawned with `XDG_ACTIVATION_TOKEN` (spawn harness of `src/activation.rs` tests); terminal prefix; D-Bus failure falls back to argv; URL scheme allowlist; `%s` encoding of `a b&c` → `a%20b%26c` |
| HLP.1 | Helper skeleton: crate, entry checks (§3.2), logging, runtime, `AsyncLink`, handshake, publisher, service registry/status/panic restart, persistence utilities, Landlock, env hooks | `panel-helper/{Cargo.toml, src/{main,lib,link,publisher,persist,sandbox,logging}.rs, src/services/mod.rs}` (new), `Cargo.toml` (A), `Cargo.lock` (A), `Makefile` (install line) | PROTO.2 | with `FakeSkarn`: build mismatch → exit 2; handshake; a service panicking 4 times → `Unavailable{Failed}`; publisher coalesces 10 000 upserts of 10 objects into ≤ 10 per batch; no message in 60 s idle (fake clock); a write outside the allowed dirs fails with `EACCES` under Landlock (test skips if the kernel lacks Landlock); atomic persistence survives a kill between write and rename |
| HLP.2 | Apps catalogue, field codes, favourites (+ port import), D-Bus activation, inotify rescan | `panel-helper/src/services/apps.rs` (+ `desktop.rs` parser) | HLP.1, TKIT.1 | parser unit tests (spec examples, localisation, quoting, actions, `TryExec`, `OnlyShowIn`); a temp `XDG_DATA_DIRS` tree snapshot; favourites persist; `Activate` with the token recorded by a fake `org.freedesktop.Application` on the private bus |
| HLP.13 | Image pipeline: decoders with limits, scaling, premultiply, memfd sealing, `ImageId`, helper LRU, blurred variant | `panel-helper/src/images.rs` | HLP.1 | decode fixtures (PNG, JPEG with EXIF rotation, WebP, BMP, SVG, SNI ARGB32 pixmap, notification `image-data` 3 and 4 channels); oversize and malformed inputs rejected without panic (`cargo fuzz` target `decode`); seals verified with `F_GET_SEALS`; equal pixels → equal id |
| HLP.3 | Notifications server (§7.3.3) | `panel-helper/src/services/{notifications,markup}.rs` | HLP.13, TKIT.1 | private bus: capabilities; ids increase and persist across a restart; `replaces_id`; `CloseNotification` → reason 3; invoke → `ActivationToken` then `ActionInvoked`; markup fixtures; flood rule; `Taken` and re-claim |
| HLP.4 | Tray watcher + host + dbusmenu (§7.3.4, §6.3.2) | `panel-helper/src/services/{tray,dbusmenu}.rs` | HLP.13, TKIT.1 | ksni items: registration by name and by path; pixmap choice; `IconThemePath` decoded by the helper; menus with submenus/radio/check/separators/mnemonics; `LayoutUpdated` while open → `MenuChanged`; host mode with a foreign watcher |
| HLP.5 | MPRIS (§7.3.5, §6.3.4) | `panel-helper/src/services/mpris.rs` | HLP.13, TKIT.1 | fake players: discovery, pids, extrapolation samples only on drift > 250 ms, `SetPosition` vs relative `Seek`, art `file://` and `https` via a local fixture server with `SKARN_PANEL_TEST_URLS=1` |
| HLP.6 | PipeWire audio (§7.3.6, §6.3.5) | `panel-helper/src/services/audio/{mod,pods}.rs` | HLP.1, TKIT.1 | pod builder/parser tests on captured bytes; private PipeWire: null sink appears with `object.serial` id, `SetVolume`/`SetMute` change `Props`; default sink metadata written; `Unavailable` when no daemon and recovery within 5 s |
| HLP.7 | Stats (§7.3.11, §6.3.6) | `panel-helper/src/services/stats.rs` | HLP.1 | fake `/proc` root: CPU and RAM numbers; `SKARN_PANEL_GPU_STATS`; sampling only while watched (no upsert after the watch ends) |
| HLP.8 | HTTP via curl, weather, geolocation, caches (§7.3.7, §6.3.7) | `panel-helper/src/services/{http,weather}.rs` | HLP.1 | fixture server + `e2e/fixtures/open-meteo.json`; offline mode; stale cache on failure; https-only without the test flag (a `http://` URL is refused) |
| HLP.9 | Calculator (§7.3.8, §6.3.8) | `panel-helper/src/services/calc.rs` | HLP.8 | classifier table; with qalc installed (`SKIP: qalc` otherwise) `2^0.5` → `1.414213562` whatever the test's `LC_NUMERIC`; `1,5 + 1` under a comma locale → `2.5`; newer generation cancels the older process; fend fallback answers `10 eur to sek` from a fixture `rates.xml` |
| HLP.10 | Clipboard store (§7.3.9, §6.3.9) | `panel-helper/src/services/clipboard.rs` | HLP.13 | pipes from `FakeSkarn`: mime choice, caps, timeout, dedupe/move-to-top, kinds (colour, link, files with icons), persistence 0700/0600, wipe removes files, restore answers memfds with the right mimes |
| HLP.11 | Wallpapers (§7.3.10, §6.3.10) | `panel-helper/src/services/wallpapers.rs` | HLP.13 | temp folder: scan with a symlink loop; thumbnails written per the thumbnail spec and reused; `WallpaperThumbs` streams; decode cover-scales to the requested size; port import once |
| HLP.12 | logind power, sleep inhibitor, session signals (§7.3.12, §6.3.11) | `panel-helper/src/services/power.rs` | HLP.1, TKIT.1 | `FakeLogind`: caps; `Power` calls with `interactive = true`; inhibitor taken, released after `SleepLockReady`, retaken after `PrepareForSleep(false)`; `Lock` → `LockRequested`; `LockState` → `SetLockedHint` |
| AUTH.1 | `skarn-auth` crate: entry checks, hardening, PAM thread and attempts, `pam_start_confdir`/`pam_start`, the shipped `data/pam.d/skarn-lock`, `SKARN_DATADIR` | `auth/**` (new), `data/pam.d/skarn-lock` (new), `Cargo.toml` (A), `Cargo.lock` (A), `Makefile` (install lines) | PROTO.2 | with a test confdir: `pam_permit` → `Unlocked`, `pam_deny` → `Wrong`, `pam_exec` sentinel check; a two-prompt stack (`pam_exec` + a second `pam_exec` prompting) yields `UnlockPrompt`; secret buffers zeroed; `/proc/self/status` shows `NoNewPrivs: 0` and dumpable 0; `cargo tree -p skarn-auth` has none of the crates of §8.1 |
| AUTH.2 | Polkit agent (§8.3) | `auth/src/polkit/**` | AUTH.1, TKIT.1 | `FakePolkitAuthority` + `FakeAgentHelper` on the private system bus: registration subject from `FakeLogind`; begin → prompt → respond sentinel → `SUCCESS` → the call returns; `FAILURE` then retry; cancel from either side; `Taken` when the authority refuses; spawn mode with a fake helper binary |
| TKIT.1 | `testkit/` crate: private session and system buses, private PipeWire, fakes of §13.3 | `testkit/**` (new), `Cargo.toml` (A) | PROTO.1 | its own smoke tests; the system-bus fake refuses to start when `DBUS_SYSTEM_BUS_ADDRESS` would point at `/run/dbus/system_bus_socket` |
| TKIT.2 | e2e scenarios PH-1 … PH-13; the harness's private system bus option | `e2e/tests/panel.rs` (new), `e2e/src/{dirs,session,bus}.rs` [H] (A) | CORE.2–CORE.6, HLP.*, AUTH.*, UI bar/toast/menu packages, LOCK native locker, dialog polkit package | `make e2e` passes the scenarios (skips named); none touches the user's session (the harness's HL-8 check) |
| HDOC.1 | `docs/PANEL.md` (new): helpers, protocol overview, security, config keys of §11.1, test hooks, D-Bus coexistence, PAM setup; README and ARCHITECTURE sections | `docs/PANEL.md` (new), `README.md`, `docs/ARCHITECTURE.md` | all of the above | review: every key of §11.1, every env hook of §13.1, every service and its failure mode appear |

### 14.3 Hot files

| File | Packages (merge order) | Kind |
|------|------------------------|------|
| `Cargo.toml`, `Cargo.lock` | PROTO.1, TKIT.1, HLP.1, AUTH.1, CORE.2, then helper packages adding deps | (A) |
| `src/portal/supervisor.rs` | CORE.1 | serialize |
| `src/backend/mod.rs` | CORE.2 (three lines: `start_panel`, `panel_refresh`, `stop_panel`) | (A) |
| `src/state.rs`, `src/main.rs`, `src/config/mod.rs`, `config.example.toml` | CORE.2 | (A) |
| `src/hooks.rs` | CORE.2, CORE.4 | (A) |
| `src/selection.rs`, `src/xwayland.rs` | CORE.4 | (A) |
| `src/lock.rs` | CORE.5, then the LOCK area's native locker (serialize with it) | mixed |
| `src/backend/testctl.rs` | CORE.2 | (A) |
| `Makefile` | HLP.1, AUTH.1 | (A) |
| `e2e/src/dirs.rs` | TKIT.2 | (A) |

### 14.4 Waves (suggested)

1. PROTO.1, CORE.1, TKIT.1 (parallel: no shared file but `Cargo.toml` (A)).
2. PROTO.2; then HLP.1, AUTH.1, CORE.2 in parallel.
3. CORE.3, CORE.6, HLP.2, HLP.13, HLP.6, HLP.7, HLP.8, AUTH.2.
4. CORE.4, CORE.5, HLP.3, HLP.4, HLP.5, HLP.9, HLP.10, HLP.11, HLP.12.
5. TKIT.2 (after the UI and LOCK packages it needs), HDOC.1.

---

## 15. Risks

| Risk | Mitigation |
|------|------------|
| **Tray items that do not re-register** after a watcher restart | the host re-reads `RegisteredStatusNotifierItems` of whichever watcher exists; our watcher restores nothing it did not see; documented as a known limit **[U per app]** |
| **zbus method concurrency** (a pending `BeginAuthentication` must not block `CancelAuthentication`) | handlers never hold `&mut self` across awaits; state behind a `Mutex`, answers via oneshot ([HS §6]); AUTH.2 tests cancel during a pending begin |
| **pipewire-rs API churn** and pod handling | pinned to the portal's 0.10.1; pods isolated in `pods.rs` with captured-byte tests |
| **Landlock surprises** (a library writing somewhere, NVML device opens) | `BestEffort`, `[panel] sandbox = false` escape hatch, EACCES logged with the path; the allowlist is one table in `sandbox.rs` |
| **Big wallpaper imports** stalling a frame | worker thread for > 4 MiB; upload cost is the kit's (staging copy) — measured in CORE.3 |
| **postcard order changes** silently breaking installed helpers | build id (ARC-11) + golden bytes |
| **PAM faillock** if a distribution's `skarn-lock` includes `system-auth` | the shipped stack is `pam_unix` only (the port's); documented in `docs/PANEL.md`; §16 D-R6 |
| **Polkit agent-helper socket protocol** misread | AUTH.2 re-reads polkit 127's sources; spawn-mode fallback; fake helper follows the documented lines |
| **Clipboard sources writing to a blocking pipe slowly** | Skarn does not touch the pipe; the helper's read is async with a 5 s timeout |
| **Privacy of clipboard history on disk** (plain files) | 0700/0600, password-hint and ignore list, `clipboard_persist = false`; not encrypted (§16 D-R7) |
| **Art fetched over https** reveals listening to CDNs | https only, size capped; only when an MPRIS player names such a URL (the player already fetched it) |
| **A helper outliving a crashed Skarn** holding D-Bus names | link EOF → exit; `PR_SET_PDEATHSIG` backup; `getppid` check |
| **Plasma's notification service activation** before the helper owns the name | startup gate waits for `PanelNames` (§2.3) |
| **Two agents** (hyprpolkitagent in `startup`) | `Taken` reported; retry; the user removes theirs |
| **`qalc` writing its config** (`~/.config/qalculate/qalc.cfg`) | verified untouched by `-t` runs here; Landlock denies writes there anyway |
| **Exit-code semantics** differ between portal (2, 3) and helpers (2) | `fatal_codes` per `HelperSpec` (CORE.1) |

---

## 16. Decisions the user might revisit

> **Contract (00):** Settled in 00 §0.3: D-R9 and D-R10 changed (U5, A19), the rest accepted.

| Id | Decision here | Alternative |
|----|---------------|-------------|
| D-R1 | Two helpers (ARC-2) | one helper with PAM in a Skarn-spawned per-attempt child ([HS §7]) |
| D-R2 | HTTP by `curl` processes (ARC-16) | `reqwest` + rustls in-process (adds a TLS stack and its build requirements) |
| D-R3 | `[general] panel`, next to `[general] portal` (ARC-13) | `[panel] enable` ([AP §8]) |
| D-R4 | Wallpaper decoded by the helper, drawn by Skarn (ARC-7) | decoded by Skarn on a worker ([HS §14], [KR K.7]): survives without the helper at startup, but puts JPEG/WebP decoders in the compositor |
| D-R5 | Calculator results always with a decimal point (ARC-17) | the locale's decimal comma, as the port shows it today |
| D-R6 | Lock-screen PAM stack = `pam_unix` only (the port's), in Skarn's own confdir | `auth include login` (faillock locks the account for 10 minutes after 3 typos, [HS §7]) |
| D-R7 | Clipboard history persisted on disk, unencrypted, sandboxed apps recorded | memory only by default; skip sandboxed sources |
| D-R8 | D-Bus names: `DoNotQueue`, no replacement either way (ARC-12) | allow replacement so a later-started bar can take over |
| D-R9 | Titlebar colour defaults unchanged; panel colours new `[decorations]` keys with Breeze Dark defaults (§11.4) | move titlebar defaults to Breeze Dark too, so everything matches out of the box |
| D-R10 | Power actions `interactive = true` (a challenge shows our polkit dialog) | `false` ([HS §8]): a challenge simply fails |
| D-R11 | Transient toasts never expire by the app's `expire_timeout` (ARC-19, the port's behaviour) | honour `expire_timeout > 0` as a minimum ([HS §3]) |
| D-R12 | Notification history persisted (200 entries, 7 days) | memory only, as the port |

---

## 17. Interfaces

### 17.1 Provided

| Interface | To |
|-----------|----|
| `PanelState` fields `model`, `images`, `services`, `auth_state`; `Skarn::{panel_take_changes, panel_request, panel_set_control, panel_release_control, panel_set_watch, panel_want_images, panel_launch, panel_open_url, panel_web_search, panel_copy_text, panel_tray_activate, panel_notification_invoke, panel_status}` | UI areas (bar, launcher, tray, notifications, mixer, control centre, pickers, power grid) |
| `Skarn::{panel_unlock, panel_unlock_respond, panel_unlock_cancel}`, `PanelEvent::{Unlock, LockRequested, SleepImminent}` | LOCK area (native locker) |
| `Skarn::{panel_polkit_start, panel_polkit_respond, panel_polkit_cancel}`, `PanelEvent::Polkit` | the polkit dialog's area |
| `ImageStore::get/touch`, `PanelImage { width, height, stride, bytes: Arc<[u8]> }`, the wallpaper textures' source per output | KIT (image primitive, wallpaper band, blur) |
| hooks `on_clipboard_changed`, `on_panel_enabled_changed`, `on_panel_service_changed` | UI areas, IPC area |
| `PanelStatus` (serde) and the `panel-status` test verb | IPC area (optional `panel` object), e2e |
| `src/helpers::{HelperSupervisor, HelperSpec, RestartPolicy, find_binary}` | the portal, any later helper |
| `skarn-panel-proto` crate | both helpers, Skarn, tests |
| `skarn-testkit` crate | helper and auth tests, later areas |

### 17.2 Consumed

| Interface | From |
|-----------|------|
| `Skarn::{spawn_in, child_env}` (`src/config/mod.rs:1407, 1422`), `ActivationState::child_token` (`src/activation.rs:74`) | S1 |
| `Skarn::{set_owned_selection, write_owned_selection}` (`src/selection.rs:480, 506`), `request_data_device_client_selection` (Smithay), `wayland_selection_requested` (`src/xwayland.rs:799`) | S1 / Smithay |
| `lock_ready`, `Skarn::is_locked`, `on_lock_changed` (`src/lock.rs:269, 391`; `src/hooks.rs:186`) | S1 |
| `StartupGate`, `LIBEXECDIR`, the portal's supervision code (moved, CORE.1) | portal |
| the idle core's lock-at-5-min / DPMS-at-10-min wiring | LOCK area (not this one) |
| the kit's image primitive, wallpaper band, overlay placement of private surfaces | KIT area |
| `panel_ui_changed()` defined by the UI area (an empty stub until then) | UI area |
| `skarn-icons` name resolution at physical sizes, async ([KR K.8]) | KIT area |

---

## 18. Not verified here

* The helper-socket wire details of polkit 127 beyond [HS §6]'s reading (AUTH.2 re-reads the source).
* WirePlumber's metadata key names for the configured default (`default.configured.audio.sink`).
* Which third-party SNI libraries re-register after a watcher restart.
* Whether `SelectionHandler::new_selection` fires for ext/wlr data-control sources in Smithay 0.7
  (CORE.4 checks it in the selection harness; if not, the data-control handlers get the call too).
* Landlock's treatment of `/dev/nvidia*` opens with `WriteFile` handled, on NVIDIA 615.
* logind's `InhibitDelayMaxUSec` on this machine; the 4 s budget assumes the 5 s default.
* The Quickshell state directory hash used for the one-time imports.
* Wallpaper decode time for the user's largest file (11 MB PNG, [HS §14]).
