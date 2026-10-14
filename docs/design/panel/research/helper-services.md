# S2 research: the panel helper's services (Rust)

Key: `helper-services`. Research only; nothing in the repository, the user's files or the session
was changed. Commands that were run are read-only (`pacman -Q`, `strings`, `nvidia-smi --query`,
`qalc -t`, `find`, crates.io API). Nothing was started against the user's displays or buses.

Legend: **[V]** verified here (file:line, command output, source read), **[W]** from a web source
named inline, **[U]** not verified (from memory or inference; check before relying on it).

---

## 0. Summary of recommendations

| Service | Recommendation | Crates (version, licence) |
|---|---|---|
| Runtime | One helper process, tokio current-thread + zbus 5 like the portal; PipeWire on its own thread; PAM in a short-lived child **spawned by Skarn**, not the helper | zbus 5.19 (MIT), tokio 1, pipewire 0.10.1 (MIT) — all already in the workspace [V] |
| Tray (SNI + dbusmenu) | Own watcher + host on zbus (≈800 lines); `system-tray` 0.8.9 as a reference, not a dependency | — (ref: system-tray 0.8.9 MIT; ksni 0.3.6 Unlicense as a **test fake**) |
| Notifications | Own `org.freedesktop.Notifications` server, spec 1.3, with `ActivationToken`, persistent history | zbus; notify-rust 4.18 (MIT/Apache) as a **test client** |
| Audio | pipewire-rs 0.10.1 directly (Node `Props`, Device `Route`/`Profile`, `default` metadata), exactly as WirePlumber's mixer-api and wpctl do | pipewire 0.10.1, libspa 0.10.1 |
| MPRIS | Own zbus proxies (`#[proxy]`); position extrapolation + `Seeked` | zbus; image decoders below |
| Polkit agent | Own agent on the system bus with zbus, talking to `/run/polkit/agent-helper.socket` (active here), setuid-helper fallback — the same design as current hyprpolkitagent | zbus (no libpolkit-agent) |
| Lock-screen PAM | A tiny auth child (`skarn-auth`) per attempt, via `pam_start_confdir`-capable FFI; Skarn spawns it | pam-sys-level FFI or `nonstick` 0.1.2 (MIT) [U on build details] |
| logind | zbus proxies (or logind-zbus 5.3.2); delay inhibitor + `PrepareForSleep` → Skarn lock → release | logind-zbus 5.3.2 (Apache/MIT) optional |
| System stats | `/proc` by hand; NVML through nvml-wrapper 0.13 (dlopen, no link-time dep); AMD sysfs; Intel: none/fdinfo | nvml-wrapper 0.13.0 (MIT/Apache) |
| Weather | Open-Meteo + ipinfo.io as the port; cache in state dir; one HTTP client for weather/art/rates | reqwest 0.13 (rustls) or ureq 3.4 or `curl` process |
| Desktop entries | Helper owns the full index (categories, actions, keywords, locales); share matching rules with `src/decor/icons.rs` via a small workspace crate | freedesktop-desktop-entry 0.8.3 (**MPL-2.0**) or own parser |
| Calculator | `qalc -t` process (primary, as the port) + fend-core 1.5.8 in-process fallback with ECB rates | fend-core 1.5.8 (MIT, zero deps) |
| Clipboard history | **Helper** stores; **Skarn** feeds it (it sees every selection) with a pipe fd and restores entries with `set_owned_selection` | image/zune-jpeg, png |
| Wallpaper | **Skarn** draws and decodes it; helper scans (walkdir) and thumbnails (freedesktop thumbnail spec) | walkdir 2.5, notify 8.2, fast_image_resize 6.1 |

---

## 1. Process model, async model, supervision, sandboxing

### 1.1 What the portal already does (to copy)
* `portal/Cargo.toml`: zbus 5.19 (`default-features = false, features = ["tokio"]`), tokio
  current-thread (`rt`, `macros`, `sync`, `time`, `signal`, `process`), tokio-util cancellation
  tokens, calloop 0.14 for the media thread, pipewire 0.10.1 `v0_3_49` [V].
* Supervision: `src/portal/supervisor.rs:1-60` — started by Skarn over a `UnixStream::pair()`
  (`WAYLAND_SOCKET`), role `ClientRole::Portal` (`src/client.rs:69-81`), pidfd exit watch,
  SIGTERM then SIGKILL after 2 s, `RestartPolicy` (first delay 1 s, max 30 s, 5 restarts per 60 s,
  exit codes 2/3 = "cannot run here" / "name taken") at `supervisor.rs:226-257` [V]. The startup
  gate holds `[general] startup` until the portal is ready (≤2 s).
* Tests: private `dbus-daemon` per test (`portal/tests/common/mod.rs:46-108`), private PipeWire
  daemon (`portal/tests/common/pipewire.rs:145`) [V].

### 1.2 Proposed layout
```
skarn (compositor)
 ├─ supervises skarn-panel-helper   (socket pair, private protocol, restart policy as the portal)
 │    tokio current-thread
 │    ├─ session bus: tray watcher+host, notifications, MPRIS
 │    ├─ system bus: polkit agent, logind
 │    ├─ pipewire thread (pipewire-rs MainLoop or calloop, !Send objects stay there)
 │    ├─ blocking pool: desktop scan, wallpaper scan+thumbnails, image decode, NVML, clipboard store
 │    └─ tokio::process: qalc (timeout 2 s), xdg-open via Skarn spawn
 └─ spawns skarn-auth per unlock attempt (PAM), never sandboxed
```
* One process, services as independent tasks. A failing service (name taken, bus down,
  PipeWire absent) must degrade that feature only and be reported to Skarn as a per-service
  status, not kill the process. Panics: `panic = "abort"` + Skarn's restart is simpler than
  `catch_unwind` per task [U: choose in the contract].
* Startup ordering matters for names others may grab: the helper must claim
  `org.freedesktop.Notifications` and `org.kde.StatusNotifierWatcher` before `[general] startup`
  runs (reuse the portal's startup gate). On this machine
  `/usr/share/dbus-1/services/org.kde.plasma.Notifications.service` activates
  `plasma_waitforname org.freedesktop.Notifications` [V]: a notification sent before the helper owns
  the name would D-Bus-activate a Plasma waiter outside Plasma.
* `panel = false`: the helper is not started at all (Quickshell then owns the names).
  `panel = true` while the user still starts qs: whichever claims first wins; request names with
  `DoNotQueue` and report "taken by <pid/program>" per service (as exit code 3 does for the portal).

### 1.3 What survives a helper restart
| Service | On restart |
|---|---|
| Tray | Items re-register when they see `NameOwnerChanged` of the watcher (libappindicator, KStatusNotifierItem and ksni do this [U]); menus are re-fetched. |
| Notifications | History is on disk (§3.6); in-flight IDs die, so later `CloseNotification` from apps hits "no such id" (spec: empty D-Bus error, allowed [V spec §9.1.3]). Keep the ID counter on disk so IDs are not reused. |
| Polkit | Re-register; an auth in flight fails (polkitd times the request out / the caller retries). |
| Lock | Unaffected: the lock is Skarn's; PAM runs in `skarn-auth` children spawned by Skarn. |
| Audio/MPRIS/stats/weather | Rebuilt from sources; weather from cache. |

### 1.4 Sandboxing
* The helper needs: session and system bus sockets, `$XDG_RUNTIME_DIR/pipewire-0`, `/proc`,
  `/dev/nvidia*` (NVML), network (weather, art, rates), read of `$HOME` (desktop files, icons,
  wallpapers, file icons for clipboard entries), write of its state/cache dirs.
* **Landlock requires `no_new_privs`** (or CAP_SYS_ADMIN) [U: kernel doc, `landlock_restrict_self`],
  and `no_new_privs` disables setuid: `pam_unix` as non-root runs the setuid `unix_chkpwd`
  (`/usr/bin/unix_chkpwd` is `rwsr-sr-x` here [V]) and polkit's fallback helper is setuid. So:
  sandbox the helper (landlock 0.4.7: write only to `~/.local/state/skarn`, `~/.cache/skarn`,
  `~/.cache/thumbnails`; read-only elsewhere) **and** keep PAM out of it (`skarn-auth` spawned by
  Skarn). Polkit is fine under NNP as long as the socket helper is used (it is: the
  `polkit-agent-helper.socket` unit is active [V]); the setuid fallback would then not work.
* seccomp (seccompiler 0.5) adds little for a process that must talk to D-Bus, PipeWire and the
  network; skip in S2.
* Env hygiene: the helper should get Skarn's child env (`WAYLAND_DISPLAY` not needed; it talks to
  Skarn over the socket pair), and everything it launches goes through Skarn's `spawn` (activation
  token, child env; `docs/IPC.md:598`) [V].

---

## 2. System tray: StatusNotifierItem watcher/host + com.canonical.dbusmenu

### Protocol
* Watcher `org.kde.StatusNotifierWatcher` at `/StatusNotifierWatcher`: `RegisterStatusNotifierItem(s)`
  (argument is a bus name *or* an object path — Ayatana/libappindicator sends a path, then the
  item is `sender + path`), `RegisterStatusNotifierHost(s)`, properties
  `RegisteredStatusNotifierItems as`, `IsStatusNotifierHostRegistered b`, `ProtocolVersion i`,
  signals `…ItemRegistered/Unregistered`, `…HostRegistered/Unregistered` [W:
  https://specifications.freedesktop.org/status-notifier-item/latest-single/ — the freedesktop
  wiki page returned 403 here].
* Item `org.kde.StatusNotifierItem`: `Category, Id, Title, Status (Passive/Active/NeedsAttention),
  WindowId, IconName, IconPixmap a(iiay), OverlayIcon*, AttentionIcon*, AttentionMovieName,
  ToolTip (sa(iiay)ss), ItemIsMenu b, Menu o, IconThemePath s`; methods `ContextMenu(ii)`,
  `Activate(ii)`, `SecondaryActivate(ii)`, `Scroll(is)`; signals `NewTitle, NewIcon,
  NewAttentionIcon, NewOverlayIcon, NewToolTip, NewStatus(s)`. Pixmaps are **ARGB32 in network
  byte order** [W: spec; KDE converts with `htonl`, plasma-workspace
  `applets/systemtray/statusnotifieritemsource.cpp`].
* **xdg-activation**: KDE's extension `ProvideXdgActivationToken(s)` on the item, called before
  `Activate` so the app can raise its window on Wayland [W: plasma-workspace
  statusnotifieritemsource.cpp]. Call it, ignore `UnknownMethod`. The helper gets the token from
  Skarn over the private protocol (Skarn mints it for the click's serial/seat).
* dbusmenu `com.canonical.dbusmenu`: `GetLayout(i parentId, i depth, as props) → (u revision,
  (ia{sv}av))`, `GetGroupProperties`, `Event(i id, s "clicked"|"hovered"|"opened"|"closed", v, u
  timestamp)`, `EventGroup`, `AboutToShow(i) → b needUpdate`, `AboutToShowGroup`; signals
  `LayoutUpdated(u rev, i parent)`, `ItemsPropertiesUpdated(a(ia{sv}) a(ias))`,
  `ItemActivationRequested(i,u)`. Properties: `type` ("separator"), `label` (mnemonic `_`, `__` =
  literal), `enabled`, `visible`, `icon-name`, `icon-data` (PNG bytes), `toggle-type`
  (checkmark/radio), `toggle-state` (0/1/-1), `children-display` ("submenu"), `shortcut`,
  `disposition` [U: from the libdbusmenu XML; the system-tray crate's proxy has the same surface,
  `system-tray-0.8.9/src/dbus/dbus_menu_proxy.rs:86` for `ItemActivationRequested` V].

### Crates
| Crate | Version / updated | Licence | Notes |
|---|---|---|---|
| system-tray | 0.8.9, 2026-08-29 | MIT | zbus 5 + tokio; runs a watcher if none (`client.rs:168-199`), host, dbusmenu, pixmaps. **No ProvideXdgActivationToken** (grep for "xdg"/"activation" finds none), 9 `expect/unwrap` in `client.rs`, including `expect("Failed to open StatusNotifierWatcherProxy")` at 452 [V source]. Used by ironbar. |
| ksni | 0.3.6, 2026-07-15 | Unlicense | Item-side (an app's tray icon). Ideal **fake item** in tests. |
| stray | 0.1.3, 2023 | MIT | stale. |
| dbusmenu-zbus | 0.1.0, 2024 | MIT/Apache | 1k downloads, proxy only. |

Recommendation: write the watcher, host and dbusmenu client in the helper (zbus `#[interface]` for
the watcher, `#[proxy]` for items and menus), using system-tray as a reading reference. It keeps
token support, error handling and tests in house style; the surface is small.

### What can go wrong
* Items that register before the watcher exists, or with a path instead of a name; items that
  vanish without unregistering (watch `NameOwnerChanged`, drop all items of that unique name).
* Electron/libappindicator items: `Activate` often does nothing; `ItemIsMenu` true or menu-only →
  left click should open the menu (the port does `onlyMenu && hasMenu`, `bar/Tray.qml:42-44` [V]).
* `IconName` with a theme path: `IconThemePath` must be searched; Quickshell exposes this as
  `name?path=dir` which the port resolves by hand (`bar/Tray.qml:29-35` [V]).
* Menus changing while open (`LayoutUpdated`) and `AboutToShow` that is slow or never answers (use a
  short timeout, e.g. 300 ms, then show what we have).
* Huge pixmaps / many sizes: pick the size ≥ the drawn size, convert ARGB→RGBA premultiplied once,
  pass to Skarn via memfd.

### The port today
Quickshell `SystemTray` service; `Tray.qml` left = `activate()`, middle = `secondaryActivate()`,
right = menu popup, `TrayMenu.qml` renders the dbusmenu tree [V `bar/Tray.qml:40-50`].

---

## 3. Notifications server (org.freedesktop.Notifications, spec 1.3)

### Protocol (spec 1.3, 18 Aug 2024) [V: fetched specifications.freedesktop.org/notification/latest-single]
* `Notify(s app_name, u replaces_id, s app_icon, s summary, s body, as actions, a{sv} hints, i
  expire_timeout) → u id`. IDs > 0, never reused until wrap; `replaces_id ≠ 0` → same ID returned
  and the notification replaced in place.
* `expire_timeout`: `-1` = server decides; `0` = never expire; `>0` ms from display.
* `actions` is a flat list of `(key, label)` pairs; the key `"default"` is the click on the
  notification body.
* Images: priority for a single image `image-data` > `image-path` > `app_icon` > `icon_data`; when
  both icon and image are shown, icon = `app_icon`, image = `image-data` > `image-path` > `icon_data`
  (spec §5.1). `image-data` is `(iiibiiay)` width, height, rowstride, has_alpha, bits=8, channels
  3|4, RGB(A) bytes (§5.2). `app_icon`/`image-path`: `file://` URI or icon-theme name.
* Hints (Table 4): `action-icons` (b), `category`, `desktop-entry`, `image-data`, `image-path`,
  `resident` (b), `sound-file`, `sound-name`, `suppress-sound`, `transient` (b), `x`, `y`,
  `urgency` (byte 0/1/2), `sender-pid` [V the table lists these; `sender-pid` is newer — U on version].
* Capabilities (Table 5): `action-icons`, `actions`, `body`, `body-hyperlinks`, `body-images`,
  `body-markup`, `icon-multi`, `icon-static`, `persistence`, `sound`.
* `CloseNotification(u)` → emits `NotificationClosed`; unknown id → empty D-Bus error.
* `GetServerInformation → (name, vendor, version, spec_version)`.
* Signals: `NotificationClosed(u id, u reason)` 1 expired, 2 dismissed by user, 3 closed by
  `CloseNotification`, 4 undefined; `ActionInvoked(u id, s key)`; **`ActivationToken(u id, s
  token)` emitted before `ActionInvoked`**, carrying an X11 startup id or an xdg-activation token.

### Behaviour design
* Advertise: `actions`, `action-icons` (render action keys as icon names when the hint is set),
  `body`, `body-markup` (subset b/i/u/a; strip the rest), `body-hyperlinks`, `icon-static`,
  `persistence`. Do **not** advertise `body-images` (remote `<img>` = tracking/fetching) nor `sound`.
* On every action/click: get a token from Skarn (private protocol) → emit `ActivationToken` →
  emit `ActionInvoked`; then close with reason 2 unless `resident` [U: GNOME/KDE behaviour].
* Single action whose label is empty (or `"default"` with label = key) → whole card clickable, no
  button (as the port: `NotifEntry.qml` `clickAction`, `isUnlabelled`) [V].
* `transient` → toast only, never stored in history. `urgency = 2` → toast does not time out
  (spec's intent; port does the same: `Toasts.qml` animation `running: urgency !== Critical`) [V].
* Toast hides ≠ close: with `persistence` the notification stays in history and **no**
  `NotificationClosed(1)` is emitted when only the toast disappears; `expire_timeout > 0` from the
  app is honoured by removing it (reason 1) [design choice; the port keeps entries in history too].
* Never over fullscreen: Skarn decides visibility (it knows fullscreen per output); the helper's
  timer must be **paused while the toast is not shown** and while hovered (the port hides the window
  when `Skarn.focusedOutputHasFullscreen`, which stops its animation: `modules/Toasts.qml:16-19`) [V].
* Icon resolution (as the port, `NotifEntry.qml resolveIcon`): desktop-entry hint → app name via
  the desktop index → `app_icon` → `dialog-information`. `sender-pid` (or
  `GetConnectionUnixProcessID` of the sender, which cannot be forged) → Skarn window → its icon.
* DND persisted (port: state file `dnd`, critical still toasts) [V `services/Notifs.qml:14-38`].

### History persistence
The port keeps history **in memory only** (`services/Notifs.qml` `history` array; only `dnd` is on
disk) [V]. Proposal: `~/.local/state/skarn/notifications.json` (0600) with id counter, entries
(app, icon name, summary, body, urgency, received timestamp, action labels), images saved as PNG
under `~/.cache/skarn/notifications/`; cap e.g. 200 entries / 7 days; after a restart actions are
shown disabled (the sender's actions cannot be invoked on a new connection — the app may still be
there, but IDs are not recognised by the app after our restart only if it itself restarted; keeping
the same ID space makes `ActionInvoked` still meaningful for long-running apps [U]).
Age labels 1s…59s, 1m…59m, 1h…23h, 1d… are drawn by Skarn from `received`.

### Reading-time algorithm (toast duration)
* Evidence: Brysbaert (2019) meta-analysis, 190 studies / 18 573 participants: adult silent reading
  **238 wpm non-fiction, 260 wpm fiction**; longer words read slower (rate ∝ 1/word length; he uses
  238·4.6/4.2) [V: pdftotext of the paper, lines 29, 524, 3477; W:
  https://gwern.net/doc/psychology/linguistics/2019-brysbaert.pdf].
* The port: `clamp(2500 + words × 240 ms, 4 s, 20 s)` (`services/NotifEntry.qml:29-31`) [V] —
  240 ms/word ≈ 250 wpm.
* Proposal (keeps the port's feel, fixes three gaps):
  ```
  text  = summary + " " + strip_markup(body)
  units = max(words(text), chars_without_spaces(text) / 5.0)   // long words, URLs, CJK (no spaces)
  ms    = 2000                                                  // find the toast, orient (saccade to corner)
        + units * 60000 / 230                                   // ≈ 260 ms per unit; screens, glance reading
        + (has_image ? 1000 : 0) + (visible_buttons ? 1500 : 0) // decide on an action
  ms    = clamp(ms, 4000, 20000)
  if app expire_timeout > 0: ms = max(ms, expire_timeout)        // [design choice]
  if urgency == critical: no timeout
  timer pauses while hovered, while hidden (fullscreen, DND, lock), and while the session is idle
  ```
  The `chars/5` term matters for CJK text (no spaces, so `split(/\s+/)` gives 1 word) and for URLs.
  WCAG 2.2.1 "Timing Adjustable" is met by pause-on-hover and the history [U].
* The shrinking line = `remaining / ms`, drawn by Skarn; helper sends `deadline` + `paused` state or
  Skarn owns the timer entirely (simpler: Skarn owns timers, it knows visibility/hover).

### Crates
None needed server-side (zbus `#[interface]`). notify-rust 4.18.0 (MIT/Apache, 2026-06) as the
test client; the portal's `tests/notify.rs` already serves a fake notification server on a private
bus [V `portal/tests/notify.rs:3`].

### What can go wrong
Name already owned (mako, dunst, qs, Plasma activation §1.2); huge `image-data` (cap e.g. 1024² and
downscale); malformed markup; floods (rate-limit per sender, coalesce by `replaces_id`); apps that
call `Notify` with `replaces_id` of an id they do not own (accept only from the same sender [U: not
in spec, KDE does]).

---

## 4. PipeWire: mixer, devices, profiles

### What pavucontrol / wpctl actually do
* **Volume of a device node** (sink/source backed by a card): set the **Device's `Route` param**
  with `{index, device, props: {channelVolumes, mute}, save: true}`; **volume of a stream or a
  virtual node**: set the **Node's `Props`** `{channelVolumes, mute}`. WirePlumber's mixer-api
  branches on the node property `card.profile.device` [V: wireplumber
  `modules/module-mixer-api.c:192-227` (read), `505-522` (write)].
* UI scale is **cubic** (`volume_from_linear`/`volume_to_linear`, `SCALE_CUBIC`, mixer-api.c:78-83,
  375-390) — the same as pulse's volume curve.
* **Default sink/source**: write metadata `default` key `default.configured.audio.sink` (resp.
  `.source`) = `{"name":"<node.name>"}`; read `default.audio.sink` for the effective one [V wpctl.c:
  `set-default-configured-node-name`, 1064; U on exact key names from memory, but these are the
  documented WirePlumber keys].
* **Card profile**: Device `set_param(Profile, {index, save: true})` [V wpctl.c set-profile
  ~1386-1391]. Profiles come from `EnumProfile` (index, name, description, priority, available).
  "off" is a profile (usually index 0); switching to it removes the card's nodes, which hides them
  from the Mixer automatically.
* Stream ↔ device: `Link` objects (port does `Pipewire.linkGroups`, `services/Audio.qml peer()`) or
  the stream's `target.object`/metadata `target.node` [U].

### pipewire-rs 0.10.1 covers it
`Device::subscribe_params / enum_params / set_param` (`device.rs:43,70,92`), `Node::set_param`
(`node.rs:97`), `Metadata::set_property` + listener (`metadata.rs:48,61`), `ParamType::EnumProfile /
Profile / EnumRoute / Route` (`libspa param/mod.rs:36-47`), pod `ValueArray::Float` for
`channelVolumes` (`libspa pod/mod.rs:1355-1369`) [V local registry sources]. docs.rs has **no
build** of 0.10.1 ("failed to build") [W docs.rs], so read the source.

### Comparison
| Option | Pros | Cons |
|---|---|---|
| **pipewire-rs 0.10.1** (MIT, 2026-08-19, already in workspace) | Native events for everything (registry, params, metadata); same model as Quickshell's service the port uses; no extra daemon (pipewire-pulse) needed; exact WirePlumber semantics | Pod building/parsing by hand; `!Send`, needs its own thread; API churn between minors |
| libpulse-binding 2.30.1 (MIT/Apache, 2025-04) | pavucontrol's API: sink-inputs, `set_card_profile_by_name`, cubic volumes built in, subscribe events | Requires `pipewire-pulse`; own threaded mainloop + callback style; last release 17 months ago; pulse indices ≠ PipeWire ids, so matching to windows needs `application.process.id` anyway |
| `wpctl` / `pactl` processes | trivial | no events (poll or `pw-dump --monitor` JSON), process per change; the port uses `pactl -f json list cards` + `pactl set-card-profile` (`services/Cards.qml:18,24`) [V] |

Recommendation: pipewire-rs on a dedicated thread (the portal's media-thread pattern), a small
`Pod` helper module with unit tests on captured pods.

### Mapping streams to windows (opened-apps volume slider)
Port (`services/Audio.qml:57-78` `streamsFor`) [V]: by `application.process.id` = window pid, then
app class vs `application.process.binary`/`application.name`, then window title vs stream name
(Wine/Proton). Improvements in Rust:
1. `pipewire.sec.pid` (set by the server from socket credentials, unforgeable) before
   `application.process.id` (client-supplied) [U: property name from memory].
2. **Ancestor walk**: Chromium/Electron play audio from a utility child process; walk `/proc/<pid>/stat`
   ppid up to the window's pid.
3. Flatpak: pids are namespaced; fall back to `application.id`/`pipewire.access.portal.app_id`.
"Playing" = stream node state `running` (a corked stream stays but goes `idle`/`suspended`).

### What can go wrong
WirePlumber absent (no policy, no Route restore); Bluetooth profile switching takes seconds and
nodes vanish/reappear with new ids (key by `node.name`/`device.name`); per-channel volumes (keep
the balance: scale all channels by the same factor); `Props` vs soft volumes on some virtual sinks;
pro-audio profile exposing dozens of ports.

---

## 5. MPRIS

### Protocol
Players are names `org.mpris.MediaPlayer2.*`; root iface `org.mpris.MediaPlayer2` (Identity,
DesktopEntry, Raise, CanRaise); `…Player`: PlaybackStatus, LoopStatus (None/Track/Playlist),
Shuffle, Rate, Metadata (`mpris:trackid` o, `mpris:length` x µs, `mpris:artUrl`, `xesam:title`,
`xesam:artist` as, `xesam:album`), Volume, **Position (not signalled by PropertiesChanged)**,
CanGoNext/Previous/Play/Pause/Seek/Control; methods Next, Previous, PlayPause, Seek(x offset),
SetPosition(o trackid, x pos); signal `Seeked(x)` [U: MPRIS 2.2 spec from memory; the port's
comment "MPRIS reports the position only when asked" matches, `controlcentre/MediaCard.qml:53` V].

### Design
* Discover with `ListNames` + `NameOwnerChanged` filtered on the prefix.
* Position: store `(pos, rate, t0)`; extrapolate while Playing; resync on `Seeked`, on
  PlaybackStatus/Metadata change and by a 1 Hz `Get(Position)` only while a seek slider is visible
  (the port polls `positionChanged()` on a timer, `MediaCard.qml:58`, `MediaControls.qml:21`) [V].
* Seek slider: `SetPosition(trackid, µs)` (needs the current `mpris:trackid`), fall back to relative
  `Seek` when the track id is `/org/mpris/MediaPlayer2/TrackList/NoTrack` or missing.
* Player selection: prefer Playing (port: `ControlCentreState.qml:39-44`) [V].
* Player → window: `GetConnectionUnixProcessID(bus name)` → pid (+ ancestor walk) → Skarn window;
  then `DesktopEntry` vs `app_id`; then Identity (port matches on desktopEntry/identity/dbusName,
  `bar/TaskButton.qml:36-41`) [V].
* Art: `file://` → read; `https://` (Spotify's CDN, YouTube thumbnails) → fetch with the shared
  HTTP client, size limit (e.g. 10 MiB), cache by URL; `data:` rarely. Decode (image 0.25 or
  zune-jpeg 0.5 + png 0.18), downscale to ≤512 px, hand RGBA to Skarn via memfd; **blur on the GPU
  in Skarn**. Chromium writes art to `/tmp/.org.chromium.Chromium.*` that disappears — tolerate
  ENOENT [U].

### Crates
`mpris` 2.1.0 (Apache-2.0) is built on the blocking `dbus` crate (libdbus) [V deps] — does not fit
zbus/tokio. `mpris-server` 0.10 is the *server* side (MPL-2.0), useful only as a **fake player in
tests**. Recommendation: hand-written zbus proxies.

---

## 6. Polkit authentication agent

### Protocol [V: polkit sources fetched from github.com/polkit-org/polkit]
* Register on the **system bus**: `org.freedesktop.PolicyKit1.Authority.RegisterAuthenticationAgent(
  (s kind, a{sv} details) subject, s locale, s object_path)` with subject
  `("unix-session", {"session-id": <logind session id>})` (hyprpolkitagent resolves it with
  logind `GetSessionByPID(getpid())`, `PolkitListener.cpp:126-129,160-190`) [V].
  `…WithOptions` exists for `fallback` [U].
* Implement `org.freedesktop.PolicyKit1.AuthenticationAgent`:
  `BeginAuthentication(s action_id, s message, s icon_name, a{ss} details, s cookie,
  a(sa{sv}) identities)` and `CancelAuthentication(s cookie)` [V AuthenticationAgent.xml]. The method
  reply of `BeginAuthentication` is the completion; cancel → error
  `org.freedesktop.PolicyKit1.Error.Cancelled`, no identities → `…Error.Failed` (hyprpolkitagent
  `PolkitListener.cpp:292-321`) [V].
* The agent never answers polkitd itself: **`polkit-agent-helper-1` runs PAM and calls
  `AuthenticationAgentResponse2`** (`polkitagenthelper-pam.c:280-310`) [V].
* Helper protocol (both modes): agent writes `"<username>\n"` (socket mode only) and
  `"<cookie>\n"`; the helper prints lines, `g_strcompress`-escaped: `PAM_PROMPT_ECHO_OFF <prompt>`,
  `PAM_PROMPT_ECHO_ON <prompt>`, `PAM_ERROR_MSG <msg>`, `PAM_TEXT_INFO <msg>`, then `SUCCESS` or
  `FAILURE`; the agent answers a prompt with `"<response>\n"` [V `polkitagentsession.c:482-520,
  555-566, 640-686`, helper.c:346-371].
  * **Socket mode** (polkit ≥ 126): connect to `/run/polkit/agent-helper.socket`; systemd
    socket-activates a hardened, *non-setuid* helper (`--socket-activated`) that takes the caller's
    pidfd/uid via `SO_PEERPIDFD`/`SO_PEERCRED` [V helper.c:143-190]. This machine: polkit 127,
    `polkit-agent-helper-1` is `rwxr-xr-x` (not setuid), `polkit-agent-helper.socket` **active**,
    unit hardened (`PrivateNetwork`, `NoNewPrivileges`, …) [V `systemctl is-active`, unit files].
  * **Spawn mode**: exec setuid `/usr/lib/polkit-1/polkit-agent-helper-1 <username>`, cookie on stdin.
* Identities: `unix-user {uid}` / `unix-group {gid}`; prefer the current euid, else first (as
  hyprpolkitagent `PolkitListener.cpp:303-309`); expand groups to members for a user picker.
* Retries: on `FAILURE`, restart a new helper session with the same cookie (polkit-gnome/KDE allow
  3 tries [U]); one request at a time, queue the rest (hyprpolkitagent keeps `m_queue`).
* Refuse while the session is locked (hyprpolkitagent checks logind `LockedHint`,
  `PolkitListener.cpp:297-299`) [V].
* PAM service for polkit: `/usr/lib/pam.d/polkit-1` → `system-auth` [V] (not ours to choose).

### How others do it
* **hyprpolkitagent (current)**: no polkit-qt anymore — sdbus-c++ talking D-Bus directly, its own
  socket-first/setuid-fallback helper handling (`CMakeLists.txt` deps: hyprutils, hyprtoolkit,
  hyprgraphics, hyprlang, pixman, libdrm, sdbus-c++; `PolkitListener.cpp:330-460`) [V]. This is the
  exact model to port to zbus.
* polkit-kde-agent-1 / Quickshell `PolkitAgent`: libpolkit-agent-1 (`PolkitAgentListener` +
  `PolkitAgentSession`, GObject) via polkit-qt-1 [W api.kde.org PolkitQt1::Agent::Listener].
* Rust crate `polkit-agent-rs` 0.3.0 (MIT, 2025-05, 3.5k downloads) wraps libpolkit-agent-1 via
  glib/gio 0.20 [V deps] — drags a GLib main loop into a tokio process; avoid. `zbus_polkit` 5.1 is
  for *checking* authorizations, not agents.

### What can go wrong
Another agent registered for the session (`RegisterAuthenticationAgent` fails "already exists");
the helper socket denied by an LSM (EACCES); password echo in logs (never log responses); two
dialogs racing with the lock screen; long-running `BeginAuthentication` calls: zbus serves method
calls concurrently only if the handler does not hold `&mut self` across awaits — keep state behind a
`Mutex` and answer via a oneshot [U: check zbus 5 dispatch semantics].

### The port today
Quickshell `PolkitAgent` + a Top/Overlay layer dialog (`modules/Polkit.qml:13`, flow API
`submit`, `cancelAuthenticationRequest`, `failed`, `selectedIdentity`) [V].

---

## 7. PAM for the lock screen

### Facts
* The port: Quickshell `PamContext` with `configDirectory` = `pam/`, `config: "password.conf"`
  containing only `auth required pam_unix.so` [V `modules/Lock.qml:36-55`, `pam/password.conf`].
  That bypasses `pam_faillock` and `pam_systemd_home` of `system-auth` [V `/etc/pam.d/system-auth`].
  `faillock.conf` has only defaults here (deny=3, unlock_time=600 are the documented defaults [U]):
  using `system-auth` would let three typos at the lock screen lock the account for 10 minutes.
* Custom config dirs work through `pam_start_confdir` (Linux-PAM ≥ 1.4; exported by libpam here:
  `pam_start_confdir@@LIBPAM_1.4`) [V `nm -D`]. pam 1.7.2 installed [V].
* As a non-root process `pam_unix` verifies through setuid `unix_chkpwd` (own user only) [V file
  modes] — so the authenticating process must **not** have `no_new_privs`.

### Options
| Option | Notes |
|---|---|
| `pam` 0.8.0 (MIT/Apache, 2023-11) | Client + conversation; depends on `pam-sys 1.0.0-alpha5`; no `pam_start_confdir` [U]; unmaintained-ish. |
| `pam-client` 0.5.0 (MPL-2.0, 2022) | Good conversation API, stale. |
| `nonstick` 0.1.2 (MIT, 2026-03) | New, maintained, both module and client sides [U API]. |
| Hand FFI (~150 lines: `pam_start_confdir`, `pam_authenticate`, `pam_acct_mgmt`, conversation callback) | Full control, zeroize buffers, relay `PAM_TEXT_INFO`/`PAM_ERROR_MSG`/multi-prompt (fprintd). |

Recommendation: a tiny binary `skarn-auth` (hand FFI or nonstick) run **per attempt by Skarn**
(the lock is Skarn's and must not depend on the helper), password piped on stdin, prompts/messages
on stdout (the polkit helper's line protocol is a good template), killed after a timeout (e.g. 15 s;
`pam_unix` sleeps ~2 s on failure, fprintd may wait). Default service: ship
`/etc/pam.d/skarn-lock` = `auth include login` (what hyprlock/swaylock ship [U]); config key to
point to a confdir/service like the port's `password.conf` for users who want no faillock.
Headless tests: `pam_start_confdir` with a test dir containing `pam_permit.so`/`pam_deny.so` stacks.

Idle lock (5 min) and DPMS (10 min) are Skarn-internal (it owns idle: `src/idle.rs` header) — no
helper involvement; the port uses `IdleMonitor` 300/600 s (`modules/Lock.qml:59-67`) [V].

---

## 8. logind

* API (system bus `org.freedesktop.login1`): Manager `Suspend(b)`, `Hibernate(b)`, `Reboot(b)`,
  `PowerOff(b)`, `CanSuspend()`… (`yes|no|challenge|na`), `Inhibit(s what, s who, s why, s mode) →
  h fd`, signal `PrepareForSleep(b)`, `PrepareForShutdown(b)`; Session `Lock`/`Unlock` signals
  (from `loginctl lock-session`), `SetLockedHint(b)`, `SetIdleHint(b)`; `InhibitDelayMaxUSec`
  (default 5 s) [U: systemd docs from memory].
* Flow: at start take a `sleep` **delay** inhibitor; on `PrepareForSleep(true)` tell Skarn "lock
  now", wait for Skarn's "locked" (all outputs presented a locked frame: `src/lock.rs` header
  describes the `locked` event) then close the fd; on `PrepareForSleep(false)` take a new one.
  On `Session.Lock` → Skarn lock; on `Session.Unlock` → ignore or unlock only if policy says so.
  Mirror lock state with `SetLockedHint` (hyprpolkitagent and others read it).
* Power menu: call Manager methods with `interactive=false` (active local session is allowed by
  default polkit rules; `true` would pop *our* polkit agent); show only verbs whose `Can*` is
  `yes`/`challenge`. Log out = Skarn IPC `exit` (as the port). Port runs `systemctl <verb>`
  (`controlcentre/PowerMenu.qml:60`) with a dry-run env for tests (`QS_SKARN_POWER_DRYRUN`) [V].
* Crate: logind-zbus 5.3.2 (zbus ^5.7; Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT;
  2025-05) [V deps]; or ~100 lines of own `#[proxy]` — preferable for fakes (tests serve a fake
  `org.freedesktop.login1` on a private "system" dbus-daemon via `DBUS_SYSTEM_BUS_ADDRESS`, and
  record `Suspend` calls; **never** call the real one in tests).
* Skarn itself only uses libseat for the session (`src/backend/mod.rs:247`) and has no D-Bus [V
  grep: only `backend/mod.rs` and `portal/shared_env.rs` mention logind].

---

## 9. System statistics

* CPU: `/proc/stat` first line, idle+iowait vs total deltas (port `services/SystemStats.qml:55-67`)
  [V]. RAM: `MemTotal - MemAvailable` from `/proc/meminfo` [V]. Hand parsing (~40 lines) beats
  sysinfo 0.39 (large, refreshes much more) or procfs 0.18 (fine but unneeded).
* NVIDIA (RTX 5090 here): NVML via **nvml-wrapper 0.13.0** (MIT/Apache, 2026-08-31;
  `libloading` → dlopen at runtime, so no link-time dependency and a clean "no NVML" error)
  [V deps]. `libnvidia-ml.so.1 → 615.71.09`, NVML 615.71 [V]. Calls: `Nvml::init()` once (keep
  the handle), `device_by_index(0)`, `utilization_rates().gpu`, `memory_info()` (used/total).
  `nvidia-smi` one-shot takes 22 ms here and prints `0, 979, 32607` (util %, used MiB, total MiB)
  [V]; the port runs one long-lived `nvidia-smi -lms 1000` while the control centre is open
  (`SystemStats.qml:150-160`) [V]. NVML avoids a process and parsing; keep a `SKARN_PANEL_GPU_STATS`
  test hook like `QS_SKARN_GPU_STATS`. Note NVML `memory_info` v1 vs v2 (v2 reports reserved memory
  separately) may differ from nvidia-smi by a few hundred MiB [U].
* AMD: `/sys/class/drm/card*/device/gpu_busy_percent`, `mem_info_vram_used/total` (port
  `SystemStats.qml:178-203`) [V].
* Intel (i915/xe): no busy file; options are the perf PMU (needs `perf_event_paranoid` ≤ 0 or
  CAP_PERFMON) or summing `drm-engine-*` from `/proc/*/fdinfo` (what nvtop does [U]). Recommend
  "GPU dials hidden" for Intel in S2, fdinfo later.
* Sample only while the control centre is open (Skarn tells the helper), 1 Hz; NVML calls in
  `spawn_blocking` (they can stall when the GPU wakes up [U]).

---

## 10. Weather

* API: Open-Meteo forecast `current=temperature_2m,relative_humidity_2m,weather_code,is_day
  &hourly=temperature_2m,weather_code&daily=temperature_2m_max,temperature_2m_min&timezone=auto
  &forecast_days=2` (port `services/Weather.qml:96-103`) [V]. Terms: free for non-commercial use,
  no key, < 10 000 calls/day, 5 000/h, 600/min, CC-BY 4.0 attribution [W open-meteo.com/en/terms].
* Place (user chose IP in S1): settings lat/lon > settings place (Open-Meteo geocoding) > IP
  lookup `https://ipinfo.io/json` (`loc` = "lat,lon") (`Weather.qml:160-180,231`) [V]; cached in
  `weather-place.json` until the setting changes; forecast cached in `weather.json`, refreshed every
  15 min and on open when stale (`maxAge`, line 26) [V]. Port cache files exist in
  `~/.local/state/quickshell/by-shell/<hash>/` (weather.json, weather-place.json, wallpaper, dnd)
  [V ls; contents not read — they hold the user's location].
* Rust: `serde_json` + one HTTP client shared with MPRIS art and currency rates:
  reqwest 0.13.5 (tokio-native; use `default-features = false, features = ["rustls-tls"…]` — check
  which crypto provider it pulls, aws-lc-rs needs cmake/nasm [U]) or ureq 3.4.2 in
  `spawn_blocking`, or keep spawning `curl` like the port (no TLS stack in the binary; `file://`
  URLs for tests for free). Recommendation: reqwest+rustls if the protocol researcher is happy with
  the build weight; else `curl`.
* Offline tests: `SKARN_PANEL_WEATHER_URL` (file:// or a local `TcpListener` fake) and
  `SKARN_PANEL_OFFLINE=1` exactly as the port's `QS_SKARN_WEATHER_URL`/`QS_SKARN_OFFLINE`
  (`Weather.qml:12-18`) [V]. WMO code → condition/SVG mapping is pure and unit-testable
  (`Weather.qml:108-137`) [V].
* Migration: import the port's `weather-place.json`/`weather.json` once.

---

## 11. Desktop entries, launching, favourites

* Needs: `Name`/`GenericName`/`Comment`/`Keywords` (localized), `Icon`, `Categories`, `NoDisplay`,
  `Hidden`, `OnlyShowIn`/`NotShowIn`, `TryExec`, `Exec` (+ field codes %f %F %u %U %i %c %k),
  `Terminal`, `DBusActivatable`, `Actions` + `[Desktop Action x]`, `StartupWMClass`. Port lists
  entries with `!noDisplay`, main categories table and "Other" (`services/Apps.qml:10-80`), search
  scoring (`Apps.qml:95-115`) [V].
* Skarn's `src/decor/icons.rs` index reads only `Icon`, `Name`, `StartupWMClass` on the
  `skarn-icons` thread (`icons.rs:14-19`) [V] — not enough for the launcher.
* freedesktop-desktop-entry 0.8.3 (pop-os, 2026-09-12, **MPL-2.0** — file-level copyleft, fine as a
  dependency of a GPL-3.0-or-later project; deps bstr, memchr, unicase, xdg 3) [V]. Provides locale-aware
  getters, actions, exec parsing [U on exact API]. Alternative: extend Skarn's parser into a
  workspace crate `skarn-desktop` used by both Skarn (titlebars/IPC icons) and the helper, so
  window→entry matching is **one** implementation (app_id → `<id>.desktop`, then
  `StartupWMClass`, then heuristics). Recommendation: the shared crate (house style, no MPL), using
  freedesktop-desktop-entry only if its exec/field-code handling saves real work.
* Watch the `applications/` dirs with inotify (Skarn already depends on inotify 0.11; the helper
  can use notify 8.2 or inotify directly) and rescan debounced.
* Launching: Exec expansion in the helper, then **Skarn's `spawn`** so the child gets an activation
  token and Skarn's child env (`docs/IPC.md:598`) [V]. `DBusActivatable=true` → call
  `org.freedesktop.Application.Activate`/`ActivateAction` with `platform-data
  {"activation-token": …}` [U spec detail]. `Terminal=true` needs a configured terminal.
* Favourites: JSON list of desktop ids in state dir, order kept, missing ids kept (port
  `Apps.qml:84-130`, `favourites.json`) [V]; import from the port's state once.

---

## 12. Math, units, currency, web search

* Port: `qalc -t <expr>` per query, 150 ms debounce, 2 s timeout, conversions normalised to
  "to" (qalc reads "in" as inches), JS fallback for arithmetic, daily background `qalc -e` rate
  refresh (`services/Calc.qml:60-120,173`) [V]. Result copied via `Quickshell.clipboardText`
  (`modules/Launcher.qml:81`) [V].
* Measured here: `qalc -t "10 eur to sek"` → `110,15 SEK` in 33 ms; `1 + 5` → `6` in 31 ms;
  `2^0.5` → `1,414213562` — **decimal comma** from `LC_NUMERIC=en_SE.UTF-8` [V]. The rates in use
  are the package's `/usr/share/qalculate/eurofxref-daily.xml` from **14 Jul** (no
  `~/.local/share/qalculate/` exists, so the port's `qalc -e` refresh never stored anything) [V] —
  worth a look in S2.
* Options:
  | Engine | Licence | Currency | Notes |
  |---|---|---|---|
  | qalc process (libqalculate 5.12.0 installed) | GPL (separate process: fine) | ECB etc., `-e` to update | best coverage; external dependency; locale-dependent output |
  | fend-core 1.5.8 | MIT, **no deps** | via `set_exchange_rate_handler_v2` fed by the host (e.g. ECB eurofxref XML) [W search result on fend-core] | in-process, deterministic, fast; units broad |
  | numbat 1.24 | MIT/Apache | ECB via its own fetcher [U] | typed units; heavier |
  | rink-core 0.9 | MPL-2.0 | needs data | — |
* Recommendation: qalc when installed (behaviour parity with the port), **fend-core** as the
  in-process fallback (instead of the JS arithmetic subset) with ECB rates fetched daily by the
  helper and cached (`https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml`). Copy the
  shown string to the clipboard through Skarn's owned selection.
* Web search: `searchUrl` setting with `%s` (default `https://duckduckgo.com/?q=%s`,
  `services/Settings.qml`, `Launcher.qml:28`) [V]; percent-encode with `percent-encoding`
  (NON_ALPHANUMERIC) or `url::form_urlencoded`; open with `xdg-open <url>` through Skarn's `spawn`
  (token → browser raises).

---

## 13. Clipboard history

### Today
cliphist (`wl-paste --watch cliphist store` + a second `--type image` watcher from `[general]
startup`, README.md:57-60) and `scripts/clipboard.py`, which runs `cliphist list/decode`, writes
image entries to `~/.cache/quickshell/clipboard`, and runs `gio info` for file icons
(`scripts/clipboard.py:26,52`) [V]. cliphist DB here: `~/.cache/cliphist` 884 KiB, 46 entries [V].
Skarn: the selection owner for Wayland, X11 and its own selections; data-control is offered to
regular clients only (`src/selection.rs:1-20`, `capture/policy.rs:124`) [V].

### Where should history live?
| Place | For | Against |
|---|---|---|
| Skarn | sees every selection change, no data-control needed | blocking reads from clients, disk persistence, image decode, file-icon lookup: all wrong for the compositor thread; a crash loses nothing but the compositor gets big |
| **Helper** | persistence, decoding, thumbnails, icons, privacy filters, all off Skarn's thread | needs the data |
| cliphist | exists, the port uses it | external, needs two `wl-paste` watchers, stores in a bbolt DB outside our control, no source-app/privacy info |

Recommendation: **the helper stores, Skarn feeds.** On each new clipboard selection Skarn sends the
helper `{serial, mime types, source app_id/pid, sandboxed?}`; the helper picks one text and one image
type and Skarn asks the source to `send(mime, fd)` with a pipe whose read end goes to the helper
over the private protocol (Skarn never blocks; the helper reads with a size cap). Restoring an entry:
the helper sends the bytes (memfd) and Skarn calls `set_owned_selection` (exists since S1:
`Skarn::set_owned_selection`, contract WM.11) [V]. That also gives "content survives the source
closing" (TTY T10) without wl-clip-persist.
* Privacy: skip entries offered with `x-kde-passwordManagerHint` = `secret` (KeePassXC sets it [U]);
  a config deny-list by app_id; skip primary selection; optionally skip sandboxed sources.
* Limits: max entries (cliphist default is 750 [U]), max bytes per entry (e.g. 5 MiB text,
  32 MiB image), dedupe by hash, move-to-top on re-copy.
* Storage: `~/.local/state/skarn/clipboard/` 0700 (or cache, since it is regenerable? It is not —
  it is user data; state is right): index JSON/`redb` 4.3, blobs as files; images thumbnailed to
  ≤256 px PNG for the picker. Files (`text/uri-list`): icon by MIME (`xdg-mime`-style lookup via the
  shared-mime-info DB, or `gio info` like the port) and `inode/directory` → `folder`.
* Migration/compat: when `panel = true`, document removing the `wl-paste --watch cliphist` lines;
  optional one-time import through `cliphist list/decode`.

---

## 14. Wallpaper

* The user's folder: `/mnt/HDD/Pictures/Wallpapers`, 386 files (370 jpg, 15 png, 1 gif), 1008 MiB,
  largest 11 MB (a 3840×2160 PNG), 2 directory levels [V find/du]. Port: `find -L <folder> -type f
  ( jpg jpeg png webp bmp )`, current path in state file `wallpaper` (`services/Wallpaper.qml:15-40`)
  [V]; drawn by a Background layer (`modules/Background.qml`).
* **Skarn draws the wallpaper itself** (a per-output texture under the background layer, colour
  managed with the rest; `docs/HDR.md`) and **decodes it on its own worker thread** — the wallpaper
  must survive helper restarts and a decoded 8K RGBA is 128 MiB, not something to ship over a socket.
  Decoders: zune-jpeg 0.5.15 (fast), png 0.18 (already a dependency), image 0.25 if webp/bmp are wanted.
* Helper: recursive scan with walkdir 2.5 (`follow_links(true)` has loop detection) or jwalk 0.9
  (parallel); watch with notify 8.2; thumbnails per the **freedesktop thumbnail spec**
  (`~/.cache/thumbnails/{normal,large,x-large}/<md5(uri)>.png` with `Thumb::URI`/`Thumb::MTime`
  tEXt chunks) so Dolphin's thumbnails are reused and ours are shared — the dirs exist here [V ls].
  Resize with fast_image_resize 6.1 (SIMD). 370 JPEG thumbnails ≈ a few seconds cold; stream them
  to the picker as they finish.
* Persist the choice in Skarn's state (import the port's `wallpaper` file once).

---

## 15. Testability (headless)

| Service | Fake / harness |
|---|---|
| All D-Bus | private `dbus-daemon` for the session bus **and** a second one as the "system bus" (`DBUS_SYSTEM_BUS_ADDRESS`), as `portal/tests/common/mod.rs:46-108` [V] |
| Tray | ksni 0.3.6 items (pixmap, name, menu with submenus/radio/checkbox) |
| Notifications | notify-rust 4.18 / raw zbus calls: replaces_id, actions, image-data, CloseNotification, signal order ActivationToken → ActionInvoked |
| MPRIS | mpris-server 0.10 fake players (position, Seeked, several players, playing preference) |
| Polkit | fake `org.freedesktop.PolicyKit1.Authority` + a fake helper on a **configurable socket path** speaking the line protocol (never the real polkitd) |
| logind | fake `org.freedesktop.login1` recording Suspend/Reboot/PowerOff and emitting PrepareForSleep |
| PAM | `pam_start_confdir` with a test dir (`pam_permit.so` / `pam_deny.so`); `skarn-auth` protocol tests |
| PipeWire | the portal's private `pipewire` daemon + null sinks and a test stream; profile switching needs a Device — unit-test the Profile/Route pod builders and parsers on captured pods; real card profiles only in the TTY checklist |
| Stats | fake `/proc` root path + `SKARN_PANEL_GPU_STATS` command hook |
| Weather/rates/art | `file://` URLs or a local `TcpListener`; `SKARN_PANEL_OFFLINE=1` |
| Desktop/wallpaper | temp `XDG_DATA_DIRS` / temp folder (like `QS_SKARN_WALLPAPER_DIR`) |
| Clipboard | protocol-level tests with a fake Skarn end (as the portal's media tests do) |

`pam_wrapper`/`umockdev` are not installed here [V pacman].

---

## 16. Crate table (crates.io API, 2026-09-27) [V]

| Crate | Latest | Updated | Licence |
|---|---|---|---|
| zbus | 5.19.0 | 2026-08-09 | MIT |
| pipewire / libspa | 0.10.1 | 2026-08-19 | MIT |
| libpulse-binding | 2.30.1 | 2025-04-19 | MIT OR Apache-2.0 |
| system-tray | 0.8.9 | 2026-08-29 | MIT |
| ksni | 0.3.6 | 2026-07-15 | Unlicense |
| mpris | 2.1.0 | 2026-04-18 | Apache-2.0 (libdbus) |
| mpris-server | 0.10.0 | 2026-04-19 | MPL-2.0 |
| notify-rust | 4.18.0 | 2026-06-16 | MIT OR Apache-2.0 |
| polkit-agent-rs | 0.3.0 | 2025-05-24 | MIT (glib) |
| zbus_polkit | 5.1.0 | 2026-08-31 | MIT |
| logind-zbus | 5.3.2 | 2025-05-20 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT |
| pam | 0.8.0 | 2023-11-01 | MIT OR Apache-2.0 |
| pam-client | 0.5.0 | 2022-07-30 | MPL-2.0 |
| nonstick | 0.1.2 | 2026-03-13 | MIT |
| nvml-wrapper | 0.13.0 | 2026-08-31 | MIT OR Apache-2.0 |
| sysinfo | 0.39.6 | 2026-07-09 | MIT |
| procfs | 0.18.0 | 2025-08-30 | MIT OR Apache-2.0 |
| reqwest | 0.13.5 | 2026-09-08 | MIT OR Apache-2.0 |
| ureq | 3.4.2 | 2026-09-13 | MIT OR Apache-2.0 |
| freedesktop-desktop-entry | 0.8.3 | 2026-09-12 | MPL-2.0 |
| freedesktop-icons | 0.4.0 | 2025-04-16 | MIT (Skarn uses it) |
| fend-core | 1.5.8 | 2026-01-24 | MIT |
| numbat | 1.24.0 | 2026-08-23 | MIT OR Apache-2.0 |
| rink-core | 0.9.0 | 2026-04-25 | MPL-2.0 |
| image | 0.25.10 | 2026-03-10 | MIT OR Apache-2.0 |
| zune-jpeg | 0.5.15 | 2026-09-08 | MIT OR Apache-2.0 OR Zlib |
| resvg | 0.48.1 | 2026-08-02 | Apache-2.0 OR MIT (Skarn pins 0.47) |
| fast_image_resize | 6.1.0 | 2026-07-21 | MIT OR Apache-2.0 |
| walkdir | 2.5.0 | 2024-03-01 | Unlicense/MIT |
| jwalk | 0.9.0 | 2026-08-05 | MIT |
| notify | 8.2.0 | 2026-08-30 | CC0-1.0 |
| redb | 4.3.0 | 2026-09-15 | MIT OR Apache-2.0 |
| landlock | 0.4.7 | 2026-07-27 | MIT OR Apache-2.0 |
| seccompiler | 0.5.0 | 2025-03-07 | Apache-2.0 OR BSD-3-Clause |
| dirs | 7.0.0 | 2026-09-05 | MIT OR Apache-2.0 (workspace uses 6) |

System here: pipewire 1.6.9, wireplumber 0.5.17, polkit 127, pam 1.7.2, libqalculate 5.12.0,
NVIDIA 615.71.09 [V pacman / tools].

## 17. Open questions for the contract
1. Who owns toast timers — Skarn (knows visibility/hover/fullscreen) or the helper? (Recommend Skarn.)
2. `skarn-auth` as a separate binary in the workspace vs a mode of the helper binary run un-sandboxed.
3. HTTP: reqwest+rustls (build weight, crypto provider) vs `curl` processes.
4. Shared desktop-entry crate vs freedesktop-desktop-entry (MPL).
5. Clipboard feed: pipe-fd handoff from Skarn (recommended) vs granting the helper data-control.
6. Default PAM service for the lock (`login` with faillock vs the port's `pam_unix` only).
