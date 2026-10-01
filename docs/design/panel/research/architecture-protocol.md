# S2 research: architecture prior art and the private panel protocol

Key: `architecture-protocol`. Research only; nothing in the repository, the user's files or session
was changed or started. Evidence is cited as `file:line`, URL or command output. **[unverified]**
marks what I could not check here.

---

## 1. Summary of the recommendation

* **Skarn owns every pixel and every piece of UI state** (layout, hover/press, text fields, popups,
  animations, timers, the toast reading-time clock, notification ages, calendar, clock, the opened-apps
  list and its live previews, fullscreen suppression, exclusive zone, lock screen UI, keybinds).
* **Two supervised helpers**, not one:
  * `skarn-panel-helper` (unprivileged, "the world"): session bus (StatusNotifier, DBusMenu,
    org.freedesktop.Notifications, MPRIS), PipeWire, network (weather, IP location), `qalc`,
    `/proc` + NVML stats, desktop-entry catalogue, clipboard history store, wallpaper scan and
    thumbnails, all untrusted decoding (PNG/JPEG/SVG from tray, notifications, album art, clipboard,
    wallpapers), logind power actions and sleep inhibitor.
  * `skarn-auth` (small, no network, no image decoding): PAM for the lock screen, the polkit
    authentication agent (system bus + `/run/polkit/agent-helper.socket`). Secrets only ever travel
    Skarn -> skarn-auth.
* **Transport: a dedicated `socketpair(AF_UNIX, SOCK_SEQPACKET)` per helper with a serde (postcard)
  message enum in a shared crate `skarn-panel-proto`, fds via `SCM_RIGHTS`**, handed to the child
  like the portal's `WAYLAND_SOCKET` (the socket pair is the privilege). Not a new Wayland protocol
  (4096-byte message cap, XML churn for ~15 rich domains, no need for Wayland objects), not the public
  IPC (would publish panel data and secrets paths on a socket every same-uid process can open; 64 KiB
  lines; JSON for pixels).
* **Message model: per-domain snapshot + whole-object deltas + `Done{seq}`**, exactly the IPC's model
  (docs/IPC.md:836-866, ipc/src/replica.rs:1-3). Skarn keeps a `PanelModel` replica that survives
  helper restarts; a new snapshot replaces a domain atomically at its `Done`.
* **Images: sealed memfds of decoded, pre-sized RGBA8 pixels, content-addressed** (`ImageId` =
  SHA-256 of pixels+dims), defined once, referenced by id, LRU-evicted by Skarn under a byte budget.
  Theme icons never move as pixels: Skarn resolves icon *names* with its existing `skarn-icons` thread.
* **Input never waits for a helper**: feedback is local within the next frame; intents go out as
  typed messages; continuous controls (volume, seek) are latest-value-wins coalesced with one message
  in flight per control.
* **Supervision reuses the portal's `RestartPolicy`** (1 s .. 30 s, 5 restarts / 60 s,
  src/portal/supervisor.rs:208-268), pidfd watch, SIGTERM then SIGKILL after 2 s.
* **`panel = true` coexists with layer-shell bars**: the native panel reserves its exclusive zone
  first (outermost), layer surfaces arrange inside what is left; D-Bus singleton names
  (notifications, SNI watcher, polkit agent) are claimed without replacement and reported when taken.

---

## 2. Prior art

### 2.1 GNOME Shell: shell inside the compositor, in a GC'd language

* gnome-shell *is* the compositor (Mutter as a library); UI, extensions, D-Bus clients (MPRIS,
  notifications, network, polkit agent) and the Wayland server share one main loop.
* **Stalls.** A misbehaving MPRIS client that emits unchanged `PropertiesChanged` every second made
  gnome-shell's MPRIS widget re-process metadata and stall the compositor main loop ~300 ms per second;
  p99 input latency fell from ~299 ms to ~3 ms when the client paused
  (https://github.com/acaloiaro/di-tui/issues/61). Synchronous I/O in an extension "blocks the shell's
  main loop, causing mouse to feel sticky, videos to stutter"
  (https://github.com/paradoxxxzero/gnome-shell-system-monitor-applet/issues/496).
* **GC.** The "infamous memory leak" was JS GC not seeing GObject ownership; the fix was queueing a
  GC on every toggle-ref drop: "smaller and more frequent garbage collections", admitted to be a
  band-aid (https://feaneron.com/2018/04/20/the-infamous-gnome-shell-memory-leak/). JS callbacks
  during GC were blocked with log floods (https://bugs.launchpad.net/bugs/1908429).
* **Crashes.** A crash in any shell code is a compositor crash, which on Wayland ends the session
  with every client (e.g. a client's invalid geometry killed the shell, signal 8,
  https://bugs.launchpad.net/bugs/2130963). On X11 the shell could restart in place (`Alt+F2 r`); on
  Wayland it cannot **[from general knowledge; the ArchWiki page returned "Access denied" to the
  fetch]**.
* **Lesson for Skarn:** drawing in the compositor is fine (low latency, perfect frame pacing, direct
  access to window textures); *talking to the outside world* and *parsing untrusted data* in the
  compositor is what hurt GNOME. Skarn's rule 1.1 ("nothing blocks the compositor loop",
  docs/design/shell/00-contract.md:982-1007) already forbids the first; S2 must also forbid the
  second (no D-Bus, no image/SVG/markup decoding of foreign data, no network in Skarn).

### 2.2 KDE Plasma: plasmashell as a separate Wayland client of KWin

* plasmashell is an ordinary (privileged) Wayland client; panels are layer surfaces / Plasma-specific
  shell surfaces; window lists come from private Wayland protocols (plasma-window-management), because
  "the shell and the compositor want to mainly converse about windows, using Wayland posed the least
  friction", while other things go over D-Bus with no clear policy
  (https://blogs.kde.org/2020/10/11/linux-desktop-shell-ipc-wayland-vs-d-bus-and-lack-agreement-when-use-them/).
* **Crash isolation works**: plasmashell crashes and is restarted by systemd
  (`plasma-plasmashell.service`) without losing applications
  (https://discuss.kde.org/t/plasma-shell-crashes-wayland-only/45709,
  https://bbs.archlinux.org/viewtopic.php?id=305159).
* **But** KWin still draws the latency-critical, window-heavy UI itself: Overview, window switcher,
  present-windows are KWin (QML) effects inside the compositor (https://develop.kde.org/docs/plasma/kwineffect/,
  https://en.wikipedia.org/wiki/KWin). Task-manager thumbnails in plasmashell go through a PipeWire
  screencast from KWin **[unverified detail]**, which is heavier than an in-compositor texture.
* **Lesson:** KDE splits by *who owns the data*: windows -> compositor; world -> shell. The price of
  an external panel is re-exporting window state and thumbnails through protocols. Skarn's S2 inverts
  it (panel in compositor, world outside), which is KWin's effects model extended to the panel.

### 2.3 COSMIC: cosmic-comp + cosmic-panel + applets as processes

* Each applet is a separate libcosmic process; cosmic-panel is itself a Smithay-based Wayland
  compositor that hosts applets as clients over a `socketpair` handed in `WAYLAND_SOCKET`, and forwards
  their popups to the host compositor (https://pop-os.github.io/libcosmic-book/panel-applets.html,
  https://deepwiki.com/pop-os/cosmic-panel/8-applet-system).
* **Lessons:** (a) the socketpair-in-`WAYLAND_SOCKET` privilege is the same trick as Skarn's portal
  (src/portal/supervisor.rs:6-11); (b) per-applet processes give fine crash isolation but cost one
  toolkit+renderer per applet, nested compositing and popup forwarding complexity. Skarn does not need
  that: its panel code is Rust in the compositor, and the dangerous parts are the I/O, which can be
  isolated at a coarser grain (two helpers).

### 2.4 Hyprland / niri / sway + external bars (Waybar, Quickshell)

* Bars are layer-shell clients; compositor state comes from a JSON IPC. niri: "give you the complete
  current state up-front, then follow up with updates", fields never renamed or removed, new ones added
  (https://github.com/YaLTeR/niri/wiki/IPC). Skarn's IPC copied this (docs/IPC.md:198-248, 746-866).
* **Lessons:** crash isolation is total and the compositor stays small; but everything is duplicated
  (each bar re-implements tray, notifications, MPRIS), previews need screencopy/toplevel-export
  (the S1 port uses `ScreencopyView`, `~/.config/quickshell/skarn/bar/TaskButton.qml:173`), and
  consistency between the bar's replica and the compositor is eventual. The user already has this
  (Quickshell over Skarn's IPC, working); S2 is the integrated alternative.

### 2.5 Synthesis

| Concern | GNOME | KDE | COSMIC | wlroots-likes + bar | **Skarn S2** |
|---|---|---|---|---|---|
| Panel drawing | compositor | shell process | applet processes + nested compositor | bar process | **compositor (UI kit)** |
| D-Bus/network/PAM | compositor | shell process | applets | bar | **helpers** |
| Shell crash kills session | yes | no | no | no | **only for panel *drawing* bugs (Rust, no foreign parsing); helper crashes never** |
| Frame pacing of panel | perfect | separate client, own vsync | nested | separate client | **perfect (same scene, same damage)** |
| Live previews | in-process textures | PipeWire | n/a | screencopy | **in-process thumbnails (exists: src/ui/thumbs.rs:1-30)** |
| Input latency | direct | Wayland round trip | nested | Wayland | **direct; helper only for side effects** |

---

## 3. What Skarn already has (the split to build on)

* **The portal pattern** (src/portal/supervisor.rs:1-56): child found in 3 fixed places, never
  `PATH` (:282-319); `UnixStream::pair()`, one end inserted as a client with `ClientRole::Portal`, the
  other inherited and named in `WAYLAND_SOCKET` (:333-344); pidfd watch; SIGTERM then SIGKILL after
  `KILL_TIMEOUT` 2 s (:120); `RestartPolicy` with `WINDOW` 60 s, `MAX_RESTARTS` 5, `FIRST_DELAY` 1 s,
  `MAX_DELAY` 30 s, exit codes 2/3 = "cannot run here" (:208-268); startup gate. Note: the child gets
  `process_group(0)` and no `PR_SET_PDEATHSIG` (:342); the portal handles its own exit.
* **skarn_portal_v1** (protocols/protocols/skarn-portal-v1.xml): globals visible only to the spawned
  client (:26-36); every message must fit 4096 bytes, strings <= 4000 bytes (:73-80); interfaces stay
  version 1 (src/portal/notify.rs:52-53). `skarn_notifier_v1` (xml:761-831) shows the cost of the 4096
  cap: summary 256 B, body 1024 B, paths 1024 B, clipping rules (src/portal/notify.rs:19-25, 55-67).
  It also establishes that **Skarn has no D-Bus connection and wants none** (src/portal/notify.rs:3-5).
* **The IPC** (ipc/ crate, docs/IPC.md): JSON Lines, 64 KiB lines (:105), `SCM_RIGHTS` up to 4 per
  recvmsg, used only by `screenshot` (:153-160); ordering guarantees (:162-174); per-object merge for
  slow readers (:854-866); same-uid + sandbox admission and 9 classes (:934-1030). `Replica`
  (ipc/src/replica.rs:1-40) is documented as "what the S2 panel helper uses". The S1 plan reserved
  `IpcState::insert_internal(stream, name, allowed)` for S2 (docs/design/shell/02-ipc.md:3085-3087),
  **but it is not implemented** (`grep -rn insert_internal src` finds nothing).
* **Skarn-side building blocks:** the UI kit (retained display list, stable ids, damage only on change,
  scale and HDR handled: src/ui/kit/mod.rs:1-30); live thumbnails without overlays, capped fps, only
  for tiles in view (src/ui/thumbs.rs:1-30); the icon thread with a desktop index, theme lookup, resvg,
  content-addressed PNG cache (src/ipc/icons.rs:1-27); idle notify with activity throttling
  (src/idle.rs:1-30); session lock state machine that stays locked when the locker dies
  (src/lock.rs:1-32); the synthetic-input gate that keeps scripts out of Skarn's dialogs and lock
  (00-contract.md:1037-1041).
* **Test infrastructure:** private `dbus-daemon` per session (e2e/src/bus.rs:1-45), fake
  Notifications and MPRIS services recording calls (e2e/src/services.rs:1-50), a weather fixture
  (e2e/fixtures/open-meteo.json), headless backend + test socket (00-contract.md:1043-1044).
* **The reference** (`~/.config/quickshell/skarn`, 6365 lines of QML/JS): data sources are
  NotificationServer (services/Notifs.qml:50), SystemTray (bar/Tray.qml:3), Pipewire
  (services/Audio.qml:5), `pactl -f json list cards` for profiles (services/Cards.qml:24), Mpris
  (services/Media.qml:5), PamContext with `auth required pam_unix.so` (modules/Lock.qml:36,
  pam/password.conf), IdleMonitor (modules/Lock.qml:59-64), PolkitAgent (modules/Polkit.qml:13),
  curl to Open-Meteo / ipinfo (services/Weather.qml:85-178), `qalc` (services/Calc.qml:97),
  `nvidia-smi` for GPU (services/SystemStats.qml:199), a Python clipboard script
  (modules/Clipboard.qml:66). Every one of those becomes a helper module.

---

## 4. Proposed S2 architecture

### 4.1 Processes

```
                           Skarn (calloop main thread)
   ┌──────────────────────────────────────────────────────────────────────────┐
   │ panel/  PanelModel (replica of helper domains)  +  compositor state       │
   │         UI: bar, launcher, tasks+previews, clock/calendar, tray, notif    │
   │         history+toasts, mixer, control centre, clipboard, wallpaper, lock │
   │         polkit dialog, power grid          (src/ui/kit, one scene)        │
   │ panel/link.rs   SEQPACKET peer (Generic source, non-blocking)            │
   │ panel/supervisor (portal's RestartPolicy, pidfd)                           │
   └──────────┬─────────────────────────────────────────────┬─────────────────┘
      fd 3 SEQPACKET (SKARN_PANEL_FD)                fd 3 SEQPACKET (SKARN_AUTH_FD)
   ┌──────────▼──────────────────────────┐    ┌─────────────▼──────────────────┐
   │ skarn-panel-helper (tokio current-  │    │ skarn-auth                      │
   │ thread + pipewire thread + blocking │    │ PAM thread (lock), polkit agent │
   │ pool). session bus, PipeWire, HTTPS,│    │ on the system bus, talks to     │
   │ /proc, NVML, qalc, xdg dirs, logind │    │ /run/polkit/agent-helper.socket │
   │ (power + sleep inhibitor), decoding │    │ no network, no decoding         │
   └─────────────────────────────────────┘    └─────────────────────────────────┘
```

Both are in `LIBEXECDIR` (/usr/lib/skarn, src/portal/supervisor.rs:111-117), found like the portal,
started only when `panel = true`, stopped when it is turned off.

### 4.2 What lives where

| Feature | Skarn (state + rendering) | skarn-panel-helper | skarn-auth |
|---|---|---|---|
| Bar layout, 46 px, bottom, JetBrains Mono Nerd 10 px, exclusive zone | all | – | – |
| Clock HH:MM, tooltip HH:MM:SS, calendar with ISO week numbers | all (pure, local time via tz from `/etc/localtime` read once + on reload) | – | – |
| Opened apps | window list, order, icons (names via skarn-icons), hover live preview (existing thumbnails, off-screen), right-click menu layout, close | `.desktop` actions of the entry (argv), per-app audio streams and MPRIS players tagged with pid / app name / binary | – |
| Matching audio / MPRIS to windows | **Skarn** matches by pid (client credentials), then app_id vs desktop id / `application.name` | supplies pid, `application.process.binary`, MPRIS bus pid (`GetConnectionUnixProcessID`) | – |
| Launcher | text field, filtering and ranking over the replicated catalogue (per keystroke, same frame), grid, categories pane, favourites display | catalogue (entries, categories, keywords, actions, `NoDisplay`, `TryExec`), favourites + frecency persistence, `qalc` for math/units/currency (debounced), copy result to clipboard via Skarn | – |
| App launch | **Skarn spawns** (child env, xdg-activation token, same code as the `spawn` action) from argv the helper expanded | field-code expansion | – |
| Web search | Skarn spawns `xdg-open URL` | – | – |
| Tray | icons (names via skarn-icons, pixmaps via ImageId), menu rendering | SNI watcher/host, `Activate`/`ContextMenu`, DBusMenu layout + `AboutToShow` + `Event` | – |
| Notifications | history list, ages (1s..1m..1h..1d computed at paint from receive time), toasts, reading-time duration, shrinking line, "no toast over fullscreen", DND | `org.freedesktop.Notifications` server, markup -> sanitized spans, image-data / image-path decode, action invoke, `CloseNotification`, history persistence | – |
| Mixer / devices | tabs, sliders, optimistic values | PipeWire nodes, default sink/source, volumes, mute, device profiles (incl. off) | – |
| MPRIS card | blurred oversized cover (blur in Skarn's renderer), controls, seek slider interpolated locally from position+rate+timestamp | players, metadata, art download/decode, `Seeked`, methods | – |
| System monitor | dials | 1 Hz samples: CPU `/proc/stat`, RAM `/proc/meminfo`, GPU/VRAM via NVML (dlopen `libnvidia-ml.so`), amdgpu sysfs | – |
| Weather | card, bundled SVG backgrounds (rasterised in skarn-icons) | Open-Meteo + IP location over HTTPS (rustls), 15 min cadence, cached on disk | – |
| Doughnut clock | all (ring animates only while visible) | – | – |
| Power grid | fullscreen grid | logind `PowerOff`/`Reboot`/`Suspend` (never in tests, see §9); logout = Skarn `exit` | – |
| Clipboard manager (Super+C, near pointer) | UI, spawns at pointer | history store, content decode (images -> thumbnails, `text/uri-list` -> file kind + icon name), password-manager hint respected | – |
| Wallpaper (Super+W) | picker UI, wallpaper drawn by Skarn under the background layer | recursive scan of the folder, thumbnails cached in `$XDG_CACHE_HOME/skarn/wallpapers/`, full-size decode to the output size | – |
| Lock (Super+L, 5 min idle, screen off 10 min) | internal locker UI, idle timers (existing idle core), DPMS (existing `set_output_power`) | logind `Lock`/`Unlock` signals, `PrepareForSleep` delay inhibitor | PAM conversation |
| Polkit dialog | dialog UI (identity picker, message, password field) | – | agent registration, `BeginAuthentication`, helper socket conversation |

### 4.3 Transport comparison

| | A. new private Wayland protocol (`skarn_panel_v1`) | B. the IPC socket (`insert_internal`) | **C. dedicated SEQPACKET socketpair + serde** |
|---|---|---|---|
| Privilege | socketpair as client role (proven) | socketpair inserted, admission skipped (planned, not built) | socketpair, fd inherited (same idea, no Wayland) |
| Message size | **4096 B cap** (xml:73-80); notifications already clipped (notify.rs:55-67) | 64 KiB lines | up to `SO_SNDBUF` per packet; we cap at 64 KiB and chunk |
| Rich data (menus trees, 1000-app catalogue, hourly weather, markup spans) | painful: one event per field, XML + codegen per change | JSON, OK | typed Rust enums, zero schema duplication |
| fds (memfd images, clipboard pipes) | native | 4 per recvmsg, ad hoc | native, attached to one packet, count in header |
| Exposure | private | **public socket**: panel data and actions become API surface, classes, audit, stability promises of docs/IPC.md:198-248 | private, no stability promise (same build) |
| Main-loop cost | Smithay dispatch | JSON parse | postcard decode (cheap, bounded) |
| Test fakes | wayland-client fake | JSON fake | a Rust fake peer on a socketpair, trivially |
| Helper needs a Wayland connection? | yes | no | **no** |

**Choose C.** The portal used Wayland because it needed Wayland objects (capture sources,
`ext_image_capture_source_v1`, dialog clients); the panel helper needs none: pixels travel as memfds,
clipboard content as pipes. SEQPACKET preserves message boundaries and binds fds to exactly one message
(no "oldest fd that arrived before the line end" rule as in docs/IPC.md:153-160). The helper still
uses nothing of the IPC: Skarn pushes it the few compositor facts it needs (none, in this design;
matching happens in Skarn). `insert_internal` can stay unbuilt.

Framing: one packet = `Header{kind: u16, nfds: u8, flags: u8}` + postcard body; max 64 KiB; larger
logical messages are chunked by domain (e.g. catalogue upserts in batches) and closed by `Done`.
Skarn reads with `recvmsg(MSG_CMSG_CLOEXEC)`, at most N packets or 1 MiB per loop turn (fairness),
closes unexpected fds, and treats a decode error, a size overrun or an fd count mismatch as a protocol
error: kill the helper (SIGTERM, then SIGKILL) and restart through the policy.

### 4.4 Message model

Helper -> Skarn (per domain `D` in {apps, favourites, tray, tray_menu, notifications, audio_nodes,
audio_devices, mpris, stats, weather, clipboard, wallpapers, power, calc, auth}):

```rust
enum ToSkarn {
    Hello { proto: u32, build: [u8; 20], domains: DomainSet },        // exact build match, §7
    Snapshot { domain: Domain },                                      // domain is being replaced
    Upsert { obj: Object },                                           // whole object (enum per domain)
    Remove { domain: Domain, id: ObjId },
    Done { seq: u64 },                                                // apply atomically, repaint once
    ImageDefine { id: ImageId, w: u32, h: u32, stride: u32 },         // + 1 memfd, sealed
    ImageForget { id: ImageId },                                      // helper hint
    Reply { req: ReqId, result: Result<ReplyBody, ErrCode> },         // for requests that answer
    Event { ev: Transient },                                          // e.g. NewToast{id}, CalcResult
}
```

Skarn -> helper:

```rust
enum ToHelper {
    Hello { proto: u32, build: [u8;20], config: PanelHelperConfig },  // folders, units, search URL...
    Request { req: ReqId, body: Req },     // TrayActivate{id,gen,x,y}, MenuOpen, MenuEvent,
                                           // NotifAction{id,key}, NotifDismiss, SetVolume{node,v},
                                           // SetMute, SetProfile, MprisCmd, Seek, Calc{query},
                                           // Launch/ActionArgv{entry,action}, ClipboardPick{entry},
                                           // Power{kind}, WallpaperSet{path}, Favourite{entry,on}
    ImageRelease { id: ImageId },          // Skarn evicted it
    ClipboardOffer { serial, mimes },      // + pipe fd when the helper asked for one
    Visible { popups: PopupSet },          // helper may throttle work nobody sees (stats, art)
}
```

Rules (copied from the IPC where it already proved itself):
* Objects are **whole** (no field patches): simpler, and the replica property "snapshot + deltas =
  fresh snapshot" (ipc/src/replica.rs:1-3) can be tested with the same proptest shape.
* Ids are helper-issued `ObjId(u64)` plus a `gen` on objects that can be recreated under the same D-Bus
  name (tray items, players); a request naming a stale gen is ignored with `ErrCode::Gone`.
* A `Done` batches everything read in the turn: **one repaint per turn** regardless of message count.
* Flood control on the helper side: PipeWire volume/peak changes coalesced to <= 30 Hz, stats 1 Hz,
  MPRIS position not streamed (Skarn interpolates from `position`, `rate`, `timestamp`; `Seeked` and
  status changes resync), notifications debounced for `replaces_id` storms.
* Skarn bounds the model (e.g. 1000 notifications in history, 500 clipboard entries, 5000 apps,
  64 tray items) and drops the oldest, logging once.

### 4.5 Images

* **What moves as pixels:** tray `IconPixmap`, notification `image-data`/`image-path`/`app_icon` when a
  path, MPRIS `mpris:artUrl` (file:// or https://, downloaded by the helper), clipboard images,
  wallpaper thumbnails and the chosen wallpaper. **What does not:** theme icon *names* (apps, tray
  `IconName`, notification `app_icon` names, folders' freedesktop icons, weather SVGs). Skarn resolves
  names with its existing `skarn-icons` thread (src/ipc/icons.rs:1-27), at the exact physical size for
  the output's scale, off the main thread, with its existing cache.
* **Format:** decoded, straight-alpha RGBA8 sRGB (the kit's colour model, src/ui/kit/mod.rs:26-30),
  already downscaled by the helper to the size requested in the config handshake per use:
  tray 2x 22 px, notification app icon 2x 32 px, notification image <= 256 px, album art <= 512 px
  (it is blurred anyway), clipboard thumbnails <= 256 px, wallpaper thumbnails 320 px, wallpaper = the
  largest output mode (<= 8192 px side).
* **Carrier:** `memfd_create(MFD_CLOEXEC|MFD_ALLOW_SEALING)`, sealed `F_SEAL_SHRINK|F_SEAL_GROW|
  F_SEAL_WRITE|F_SEAL_SEAL` before sending; Skarn checks the seals and `fstat` size = stride*h
  (a helper can then not change pixels under the renderer nor SIGBUS it), mmaps read-only, uploads to a
  Vulkan texture on first paint, unmaps. **[unverified: whether the renderer can import a memfd
  directly as host memory; a copy into a staging buffer is the safe default.]**
* **Identity:** `ImageId` = first 16 bytes of SHA-256 over (w, h, pixels). The same cover for 12 tracks
  or the same tray icon from a restarted helper is defined once. The helper keeps a set of ids Skarn
  holds; Skarn sends `ImageRelease` on eviction; objects referencing an unknown id show a placeholder
  (never an error: eviction races).
* **Budget:** Skarn keeps an LRU under e.g. 96 MiB of CPU+GPU images (wallpaper excluded, counted
  separately) and rejects any single image > 8192x8192 or > 256 MiB as a protocol error.
* **Why the helper decodes:** PNG/JPEG/WebP/SVG from arbitrary applications and the network is exactly
  the untrusted parsing that must not be able to crash the compositor (lesson of §2.1).

### 4.6 User actions flowing back

* **Clicks (tray, notification actions, launch, MPRIS buttons):** Skarn's kit hit-tests locally and
  sends one `Request`; UI feedback (press state, menu closing) is immediate. Tray `Activate` passes
  the pointer's global position; context menus: `MenuOpen{item}` -> helper calls `AboutToShow` +
  `GetLayout`, replies with the tree; Skarn opens the menu when the reply arrives, a spinner after
  100 ms, gives up after 2 s (some apps' DBusMenu is slow **[typical, not measured]**).
* **Continuous controls at 60 Hz (volume, seek):** the slider value is local state while dragging
  (drawn from the pointer, never from echoes). Outgoing: **latest-value-wins, one in flight per
  control**: if nothing is in flight send now; otherwise overwrite the pending value; the helper's
  `Reply` releases the slot. Echoes (`Upsert` of the node) are ignored for that control until release
  + 250 ms. So PipeWire sees at most one update per round trip (< 60 Hz under load) and the final value
  always lands. Seek sends only on release (plus throttled 10 Hz while dragging if the player
  `CanSeek`).
* **Keyboard shortcuts** (Super+C, Super+L, Super+W, launcher key): new actions in the existing action
  vocabulary (e.g. `panel-toggle {popup = "launcher"}`, `lock`), usable from binds and the IPC.
* **Passwords (lock, polkit):**
  * typed into a kit text field in secret mode: no copy/cut/drag, no IME preedit echo, glyphs drawn
    as dots, buffer is `Zeroizing<Vec<u8>>`, the widget's `Debug` impl is redacted, the whole
    field is dropped (zeroed) on submit, cancel, lock-screen hide and after 30 s idle in the field;
  * the synthetic-input gate already closes while the session is locked or a Skarn dialog is up
    (00-contract.md:1037-1041); the polkit dialog must be registered as such a dialog;
  * submitted as one `ToAuth::Respond{conv, secret}` packet on the **auth** link only; the encode
    buffer is zeroed after `sendmsg`; the enum variant carrying the secret has a hand-written
    redacting `Debug`, and the link's trace logging prints variant names only for the auth link;
  * skarn-auth: `prctl(PR_SET_DUMPABLE, 0)`, `RLIMIT_CORE` 0, `mlock` on the secret pages, zeroize
    after `pam_authenticate` / after writing it to the polkit helper socket;
  * an e2e test types a known sentinel password and greps every log (Skarn, helpers, bus) for it.

### 4.7 Latency budgets

| Path | Budget | How |
|---|---|---|
| Pointer/keyboard -> visual feedback in the panel | next frame (<= 1 refresh) | Skarn-local, no helper |
| Launcher keystroke -> app results | same frame | local filter over the replicated catalogue |
| Launcher keystroke -> calc/conversion result | <= 300 ms after 120 ms debounce | helper runs `qalc -t` with a 2 s kill |
| Volume drag -> audible change | <= 1 round trip + PipeWire (~5-20 ms) | coalescing above |
| New D-Bus notification -> toast on screen | <= 1 frame after the `Done` (< 50 ms incl. image decode of <= 256 px) | decode in helper pool |
| Tray left click -> app's `Activate` | < 10 ms to dispatch | |
| Helper crash -> panel still interactive | 0 (Skarn keeps the replica) | §5 |
| Helper restart -> fresh snapshot | < 1 s + backoff | caches on disk (catalogue, weather) |
| `PrepareForSleep` -> locked frame presented | before the inhibitor is released (max 5 s logind default delay **[unverified value on this machine]**) | Skarn sends `Locked` when `lock_ready` (src/lock.rs:14-17) |

Frame pacing: the panel is part of Skarn's scene and damage-tracked by the kit (idle panel damages
nothing: src/ui/kit/mod.rs:16-20). Per-second repaints only where something visibly changes: the
clock minute; tooltip HH:MM:SS and notification ages at 1 Hz only while visible; the doughnut ring and
toast progress line animate per frame but damage only their own rectangles; no animation runs on an
output that is off or fully covered by a fullscreen window.

---

## 5. Supervision and restart without losing panel state

* Generalise `Supervisor` into a `HelperSupervisor<Kind>` (portal, panel, auth) sharing
  `RestartPolicy`, binary lookup, pidfd watch and kill logic (src/portal/supervisor.rs:208-344). Add
  `PR_SET_PDEATHSIG(SIGTERM)` in the child (helpers must not outlive a crashed Skarn; a crash cannot run
  `stop_portal`), `process_group(0)` as today.
* **State ownership decides what survives:**
  * Skarn-only state (layout, open popups, window list, clock, toasts already shown, DND, the lock
    itself) is untouched by a helper crash.
  * The replica keeps the last helper state, marked `stale` per domain: tray icons dim and stop taking
    clicks, sliders stop sending; the launcher keeps working (catalogue replicated; Skarn spawns).
  * On reconnect, each domain's `Snapshot ... Done` replaces the replica's domain atomically (objects
    absent from the snapshot are removed at `Done`, not before, so nothing flickers).
  * Durable helper state lives on disk, not in memory: notification history
    (`$XDG_STATE_HOME/skarn/notifications.json`), clipboard history (`.../clipboard/`, 0700), favourites
    and frecency, weather cache. So a restart of either Skarn or the helper keeps them.
  * Pending interactions are cancelled explicitly: an open tray menu closes, an in-flight slider slot
    is released, a pending calc result is dropped.
* **Auth helper restart during a lock:** the session stays locked (the lock never depends on a helper
  to *lock*, only to *unlock*); the field shows "authentication service restarting"; if the policy
  fails, `[lock] recovery` applies as today (src/lock.rs:18-21). Fail closed.
* **Polkit dialog during an auth crash:** the dialog is cancelled; polkitd times out the request by
  itself.
* D-Bus names are lost on a crash; clients re-register (SNI items watch `NameOwnerChanged` of the
  watcher; notification senders just call again). Notification ids restart from the persisted max+1 so
  a client's `replaces_id` cannot hit a different notification.

---

## 6. Security

* **Privilege of the link:** the socketpair fd is the only way in (portal precedent,
  src/portal/supervisor.rs:6-11). No socket path, no admission code. A same-uid attacker could already
  ptrace the helpers (same as the portal: accepted threat model in docs/IPC.md:936-947).
* **Helpers are unprivileged.** Verified on this machine:
  * `unix_chkpwd` is setuid root (`.rwsr-sr-x /usr/bin/unix_chkpwd`), so `pam_unix` verifies the
    user's own password from an unprivileged process (what Quickshell's PamContext relies on,
    pam/password.conf = `auth required pam_unix.so`).
  * polkit 127: `polkit-agent-helper-1` is **not** setuid (`.rwxr-xr-x`); it is socket-activated at
    `/run/polkit/agent-helper.socket` (`polkit-agent-helper.socket`, `Accept=yes`) and runs as a
    hardened root service (`NoNewPrivileges`, `PrivateNetwork`, `ProtectSystem=strict`,
    `LimitMEMLOCK=0` ...). The agent only needs to connect to the socket and relay the PAM
    conversation. **[unverified: the exact wire format on that socket; libpolkit-agent-1 implements
    it and could be linked, or its protocol reimplemented from polkit's source.]**
* **Why a separate `skarn-auth`:**
  1. The panel helper is the largest attack surface in the design (network JSON, SVG/PNG/JPEG from any
     app, DBusMenu trees, notification markup). A bug there must not be able to read a password or
     answer a polkit challenge.
  2. PAM modules are native code loaded in-process and may block for seconds (faillock delays,
     fingerprint modules); isolating them keeps tray/audio responsive and a crashing module from
     taking notifications down.
  3. skarn-auth can be tiny and hardened (no network, no decoder crates, non-dumpable, mlock, optional
     seccomp) and audited on its own.
  One process per domain (COSMIC-style) is not worth it: the remaining domains share caches (images,
  desktop catalogue) and a tokio runtime; crash isolation inside the panel helper is per-task
  (`catch_unwind` on each domain task, restarting the task and re-snapshotting its domain).
* **PAM service file:** ship `/etc/pam.d/skarn` (`auth include login` as swaylock/hyprlock do
  **[their exact files not checked here]**); beware `pam_faillock` in `system-auth` locking the user
  out after wrong attempts: document it.
* **Polkit agent registration:** one agent per session subject; if hyprpolkitagent or Quickshell's
  agent already registered, `RegisterAuthenticationAgent` fails: report `AuthDomain::AgentTaken` and
  show it in the control centre. The dialog shows the requesting action id, message and the identity
  (for admin-group selection), never lets the helper supply arbitrary UI.
* **Clipboard:** Skarn owns selections (ext/wlr data-control is Skarn's, 00-contract.md:1024).
  Skarn -> helper `ClipboardOffer{mimes}`; the helper asks for a mime and Skarn has the source write
  into a pipe whose read end goes to the helper (Skarn never reads it). Offers carrying
  `x-kde-passwordManagerHint = secret` are not offered at all. Restoring an entry: Skarn creates a
  compositor-owned source; on each `send` it passes the target fd to the helper to write.
* **Launch argv from the helper** is trusted (same uid) but Skarn logs launches in its audit target
  like the IPC's `spawn` (docs/IPC.md:1011-1014).

---

## 7. Versioning

* Private and built from the same tree: **exact match** of `proto` and `build` id (git commit or a
  build-time random) in `Hello`. A mismatch (stale /usr/lib/skarn after a `cargo run`) makes the helper
  exit with code 2 ("cannot run here", the portal's convention, src/portal/supervisor.rs:208-212);
  Skarn logs the two build ids and shows "panel helper outdated" in the bar. No compatibility code.
* `SKARN_PANEL_HELPER` / `SKARN_AUTH_HELPER` override paths for development, like `SKARN_PORTAL`
  (src/portal/supervisor.rs:109).
* The postcard schema is Rust code in `skarn-panel-proto`; a unit test round-trips every variant and
  a golden-bytes test catches accidental reorderings.

---

## 8. `panel = true` next to layer-shell bars

* Config: `[panel] enable = true` (the task's `panel = true`; `[panel]` was already reserved,
  docs/design/shell/research/s1-skarn.md:180). Reload turns helpers on/off; off draws nothing and
  frees the zone.
* **Exclusive zone:** the native panel reserves 46 logical px at the bottom of each output *before*
  layer-shell arrangement (as if it were the first-mapped Top-layer surface); layer surfaces then arrange
  inside the remaining area with the usual rules, so a Waybar at the bottom sits above the panel and a top
  bar is unaffected. Windows get the area left by both. The IPC `outputs` usable area and a new
  `panel` object (enabled, zone per output, helper status) keep Quickshell/scripts informed.
* **Stacking:** panel with the Top layer (below Overlay); its popups (launcher, control centre,
  calendar, mixer) above Overlay and below Skarn's modal dialogs and the lock; a fullscreen window
  covers the panel as it covers Top layer surfaces; toasts are suppressed on an output whose active
  workspace shows a fullscreen window (the reference: services/Skarn.qml:25-31).
* **Running both Quickshell and the native panel:** allowed but singleton D-Bus roles conflict:
  `org.freedesktop.Notifications`, `org.kde.StatusNotifierWatcher`, the polkit agent. The helper
  requests names **without** `ALLOW_REPLACEMENT`/`REPLACE_EXISTING` and reports `taken(owner)` per
  domain; the panel hides that section with a hint. MPRIS, PipeWire and tray *hosts* are not singletons
  and work in both. Idle lock: Skarn's own 5/10 min timers should be off when an external locker holds
  ext-session-lock, and `[panel] lock_on_idle = false` lets Quickshell keep doing it.
* **Keyboard focus:** the launcher, clipboard and wallpaper pickers take the keyboard with the kit's
  existing grab (src/ui/grab.rs) and close on outside click/Escape; the bar itself never takes focus.

---

## 9. Testability

| Layer | What | How |
|---|---|---|
| Unit | proto round trip, framing, fd count checks, image seal checks, coalescer, reading-time and age formatting, calendar week numbers | `skarn-panel-proto`, `src/panel/*` |
| Fuzz | Skarn's packet decoder and image header validation | cargo-fuzz target; the compositor side must never panic on helper input |
| In-process | Skarn `TestState` + a **fake helper** on a SEQPACKET pair: snapshots, deltas, restarts (drop the peer), stale-gen requests, flood (100k upserts -> one repaint per turn) | pattern of src/portal/tests.rs |
| Pixels | `--ui-preview` gains the bar and every popup with a fixture model, scales 1/1.5/2, SDR + PQ, damage checks | src/ui/preview.rs:1-40 pattern |
| Helper alone | real `skarn-panel-helper` against a private `dbus-daemon` (e2e/src/bus.rs) with fake Notifications clients, fake MPRIS (e2e/src/services.rs), a fake SNI item, a **fake login1 on a private *system* bus** (`DBUS_SYSTEM_BUS_ADDRESS` pointed at a second private daemon, so power actions can never reach the real logind), weather via a local HTTP server serving e2e/fixtures/open-meteo.json (URL overridable by env in test builds), PipeWire via a private `PIPEWIRE_RUNTIME_DIR` daemon with null sinks or `SKIP: pipewire` |
| Auth alone | PAM with a test service directory (`pam_start_confdir`, Linux-PAM >= 1.4 **[unverified API availability in the pam crate]**) using `pam_permit`/`pam_deny`; polkit via a fake `org.freedesktop.PolicyKit1` on the private system bus calling `BeginAuthentication`, and a fake agent-helper socket path (test-only override) |
| e2e | headless Skarn with `[panel] enable = true`, real helpers, private buses: send a notification -> toast pixels; click action -> `ActionInvoked` recorded; `kill -9` the helper -> bar still drawn, tray stale, restart, snapshot restores; lock via test socket, type sentinel password (physical keys of the headless seat) -> fake PAM accepts -> unlocked; grep all logs for the sentinel; QS + native panel together -> `taken` reported | `e2e/tests/panel.rs`; rules of 00-contract.md:1204-1233 (never the user's bus or displays) |
| TTY | real PipeWire, NVIDIA NVML, real polkit (`pkexec true`), real PAM, idle 5/10 min, sleep lock | user checklist |

Hard rule for every test and for development: **no test binary may talk to the real system bus**;
power actions are behind a fake login1 only.

---

## 10. Open questions for the contract

1. Should Skarn's own notifications (`skarn_notifier_v1` via the portal) short-circuit into the
   panel model when `panel = true`? Recommendation: no, keep one path through D-Bus (works with
   Quickshell too).
2. Link `libpolkit-agent-1` (C, GObject main loop in skarn-auth) or reimplement the agent-helper socket
   protocol in Rust? Needs reading polkit 127's `polkitagenthelper-*` sources.
3. Internal locker vs ext-session-lock client: the lock state machine (src/lock.rs) is built around a
   client locker; an internal locker needs a `LockOwner::Skarn` variant with the same "locked when every
   output presented a locked frame" guarantee.
4. PipeWire device profiles: native `Profile`/`EnumProfile` params via pipewire-rs (the portal already
   depends on pipewire 0.10.1, portal/Cargo.toml:46) vs libpulse through pipewire-pulse (what `pactl`
   in services/Cards.qml:24 does). Native preferred, **[unverified effort]**.
5. Memfd import directly into Vulkan host memory vs a staging copy.
6. Whether desktop-entry scanning moves wholly to the helper (the task's wording) or the helper reuses
   Skarn's existing index (src/ipc/icons.rs:21-24). Recommendation: helper owns the *catalogue*
   (categories, actions, keywords, favourites, frecency), Skarn keeps its titlebar/icon index; both
   scan the same XDG dirs, which is cheap.
