# xdg-desktop-portal-skarn

Applications do not talk to the compositor to share the screen, take a screenshot, bind a global
shortcut or open a file dialog: they ask xdg-desktop-portal on the session bus, and the portal
frontend hands each request to a backend chosen for the desktop. Skarn brings its own backend,
`xdg-desktop-portal-skarn`, for the requests that need the compositor:

| Interface | What the user sees |
|-----------|--------------------|
| ScreenCast (version 6) | Skarn's picker: which monitors, "All monitors" or windows to share; streams through PipeWire; restore tokens |
| Screenshot (version 3) | the picker again, for one source; PickColor with Skarn's colour picker |
| GlobalShortcuts (version 2) | Skarn's shortcuts dialog: which keys an application gets |
| FileChooser | `skarn-file-chooser`, an iced dialog over the application's window |

Everything else (Settings, OpenURI, Notification, Access, ...) goes to xdg-desktop-portal-gtk.

This document describes how the pieces fit together, how to configure and debug them, and how to
test them. The design and every decision behind it are in `docs/design/portal/`
(`00-contract.md` is authoritative); `docs/ARCHITECTURE.md` has the module-level design.

```
 application ──D-Bus──▶ xdg-desktop-portal ──D-Bus──▶ xdg-desktop-portal-skarn ──skarn_portal_v1──▶ Skarn
 (browser, OBS,          (the frontend:     │         (portal/)                  ext-image-copy-     (dialogs,
  Flatpak app)            permissions,      │            │   ▲                    capture-v1          capture,
      ▲                   restore tokens)   │            │   └─ skarn-file-chooser (file-chooser/)    grabs)
      └──────── PipeWire stream ────────────┼────────────┘      its window parented by Skarn
                                            └──▶ xdg-desktop-portal-gtk (every other interface)
```

## Why it is built this way

The consent dialogs are drawn by Skarn itself, not by a client. No application can cover,
imitate or click them: they are overlays in front of every client (a fullscreen window and the
overlay layer included), they never appear in a screen capture, and while one is up the keyboard
and the pointer are the dialog's alone. The portal decides *when* to ask and what to remember;
Skarn draws the question and enforces the result.

The portal is the one privileged Wayland client. Skarn starts it itself and hands it one end of
a socket pair as its Wayland connection; the role that connection was inserted with is the whole
privilege. There is no second socket, no pid check and no way for another process to connect as
the portal.

## Starting and supervision

### Who starts the portal

Skarn does, never D-Bus or systemd. With `[general] portal = true` (the default) Skarn starts the
portal once the outputs exist and XWayland has been started, on the main thread like every process
it spawns:

1. `UnixStream::pair()`; one end is inserted as a Wayland client with the role `Portal`, the other
   is inherited by the process as `WAYLAND_SOCKET=<fd>`.
2. The binary is the first executable of `$SKARN_PORTAL` (relative to the directory Skarn was
   started in unless absolute), `xdg-desktop-portal-skarn` next to Skarn's own executable (a
   development tree's `target/<profile>/`), and `$SKARN_LIBEXECDIR/xdg-desktop-portal-skarn`
   (baked in at build time, default `/usr/lib/skarn`). `PATH` is never searched: a program named
   like the portal earlier in `PATH` would get the privileged connection.
3. The environment is Skarn's without `DISPLAY`, plus what every child gets (the desktop
   variables, the configured cursor, `CHROME_EXTRA_FLAGS`, `DISPLAY` once XWayland is up) and
   `WAYLAND_SOCKET`. stdin and stdout are `/dev/null`; stderr is Skarn's, which Skarn captures into
   its own log, so a panic message lands there. The portal gets a process group of its own.

The portal takes `WAYLAND_SOCKET` out of the environment before it starts a single thread, then
starts logging, binds Skarn's globals and waits for Skarn's answers: its capabilities, the
identity of every output and the first batch of the session environment.

`cargo run [--release]` builds the portal and the file chooser next to Skarn (through
`tools/cargo-runner.sh`, the Cargo runner of `.cargo/config.toml`), and so does
`cargo build --release --workspace` and `make`. A plain `cargo build` builds Skarn alone, and Skarn
then starts whichever portal it finds: one an earlier `cargo run` or `--workspace` build left next
to it in `target/<profile>/`, however old, else the one in the helper directory. With neither,
Skarn logs that it found none and runs without one (its startup commands start at once).

### The startup order

The portal's startup order matters to the frontend, which reads its routing files and copies each
backend's properties once, when it starts or first sees the backend's name:

1. The routing files are put in place ([Routing](#routing)).
2. The first environment batch is exported ([The session environment](#the-session-environment)),
   unless another process owns the portal's bus name; then it waits for the claim.
3. The interfaces are served at `/org/freedesktop/portal/desktop`.
4. The name `org.freedesktop.impl.portal.desktop.skarn` is claimed without queueing. A taken name
   is asked for five more times, 500 ms apart (a previous instance may still be exiting), then
   the portal exits with 3.
5. Sessions a crashed instance left open are closed: their object paths are in
   `$XDG_RUNTIME_DIR/xdg-desktop-portal-skarn/sessions`, and each gets `Session.Closed`, which the
   frontend forwards to the application.
6. A stale frontend is restarted ([The stale-frontend restart](#the-stale-frontend-restart)).
7. The portal sends `ready`, which releases Skarn's `[general] startup` commands.

`[general] startup` waits for that `ready`, for 2 s at most, or until the portal is disabled or
has failed, so that a browser restoring its windows or a screenshot tool binding its shortcut at
login finds the portal.

### Restarts and exit codes

Skarn watches the process through a pidfd, and its Wayland connection through the client's
disconnect. A portal whose connection is gone but which lingers gets SIGTERM, and SIGKILL 2 s
later.

| Exit | Meaning | Skarn |
|------|---------|-------|
| 0 | normal shutdown: Skarn closed the connection, SIGTERM, SIGINT or SIGHUP, the bus name was lost | restarts it |
| 1 | fatal: no `WAYLAND_SOCKET` without `--dev`, the Wayland connection failed, the media thread panicked, the session bus went away while running | restarts it |
| 2 | no session bus at startup, or the bus refused the name | gives up (`Failed`) |
| 3 | the bus name belongs to another live instance: another Skarn session of the same user | gives up, and does not export the environment itself |
| 101 | a panic on the main thread | restarts it |
| signal | killed | restarts it |

A restart waits `1 s · 2ⁿ`, at most 30 s, where `n` counts the restarts of the last 60 s; the
sixth end within 60 s is given up on. Code 0 is restarted too: the portal only exits 0 when its
connection closed, its name was lost or it was signalled, none of which is meant to happen while
Skarn runs. `[general] portal = false` stops the portal (SIGTERM) and turns it back on at the next
reload that sets it `true`. When Skarn exits it sends SIGTERM and does not wait.

On SIGTERM, SIGINT, SIGHUP or the end of the Wayland connection the portal closes every session
with `Closed`, opens no new one (a `CreateSession` that comes meanwhile fails), stops its streams
and removes its session record. SIGHUP counts because logind sends it right after SIGTERM when it
stops a session (`loginctl terminate-session`), and Skarn handles it the same way.

### Running it by hand

`xdg-desktop-portal-skarn --dev` connects through `WAYLAND_DISPLAY` as an ordinary client. Skarn
shows it the portal protocol only when Skarn itself was started with
`SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`, a development switch that logs an error for every such bind.
A session's own portal must not be running (the bus name is taken otherwise). `--dev` never writes
routing files, but once Skarn shows it the protocol it is otherwise the portal: Skarn hands it the
whole session environment, which it exports to D-Bus and systemd and uses to check the frontend,
restarting a stale one ([The stale-frontend restart](#the-stale-frontend-restart);
`export_environment = false` and `SKARN_PORTAL_NO_XDP_RESTART=1` apply as usual), and its file
choosers are parented through Skarn. Everything else about the portal's command line:

```text
xdg-desktop-portal-skarn [--dev] [--allow-any-sender]
xdg-desktop-portal-skarn debug model
xdg-desktop-portal-skarn debug capture SOURCE [--frames N] [--out FILE.ppm] [--cursor]
xdg-desktop-portal-skarn debug stream SOURCE [--cursor hidden|embedded|metadata]
xdg-desktop-portal-skarn permissions list [APP_ID]
xdg-desktop-portal-skarn permissions revoke APP_ID
xdg-desktop-portal-skarn --help | --version
```

`--allow-any-sender` accepts calls from any D-Bus peer rather than only from the frontend (tests
on a private bus). The `debug` tools drive the capture engine and PipeWire without D-Bus:
`SOURCE` is `--output NAME`, `--all-outputs` (every output at once, "All monitors") or
`--window ID` (an identifier from `debug model`, or an app id only one window has); `--workspace`
is still accepted as the old name of `--all-outputs`, from before "workspace" came to mean a
virtual desktop. From a terminal they are ordinary clients, so outputs and windows need
`[capture] clients = "unsandboxed"`, and output identities and `--all-outputs` need
`SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`.

## Routing

### The two files

The frontend reaches a backend only through two files in `data/`, which it reads once, when it
starts:

* `skarn.portal` (under `xdg-desktop-portal/portals/`) names the bus name and the interfaces the
  portal implements:

  ```ini
  [portal]
  DBusName=org.freedesktop.impl.portal.desktop.skarn
  Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;org.freedesktop.impl.portal.FileChooser;org.freedesktop.impl.portal.Screenshot;org.freedesktop.impl.portal.RemoteDesktop;
  ```

* `skarn-portals.conf` (under `xdg-desktop-portal/`) routes those interfaces to Skarn's portal and
  everything else to xdg-desktop-portal-gtk, while `XDG_CURRENT_DESKTOP` names `skarn`:

  ```ini
  [preferred]
  default=gtk
  org.freedesktop.impl.portal.ScreenCast=skarn
  org.freedesktop.impl.portal.GlobalShortcuts=skarn
  org.freedesktop.impl.portal.FileChooser=skarn
  org.freedesktop.impl.portal.Screenshot=skarn
  org.freedesktop.impl.portal.RemoteDesktop=skarn
  ```

The frontend routes statically: an interface routed to a backend that does not serve it fails
instead of falling back. So the files list exactly what the portal serves, and nothing is routed
here before it is implemented.

`XDG_CURRENT_DESKTOP=skarn` is what makes the frontend read `skarn-portals.conf`. Skarn gives it to
every child and exports it: an inherited value is kept when one of its `:`-separated entries is
`skarn` (case-insensitively), so `skarn:wlroots` still reaches the settings of the desktops listed
after it; anything else is replaced by `skarn`. A display manager starting `data/skarn.desktop`
sets it from `DesktopNames=skarn`.

### Where the files come from

`make install` installs both system-wide (`$(DATADIR)/xdg-desktop-portal/`, with
`PREFIX=/usr/local` by default, which is in the default `XDG_DATA_DIRS`), and packages do the same.

A development build needs nothing installed. At every start the portal looks where the frontend
looks (for `skarn.portal`: `$XDG_DATA_HOME`, `$XDG_DATA_DIRS`, `/usr/share`, the first copy
winning; for `skarn-portals.conf`: `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS`, `/etc`, then the data
directories) and:

* when copies outside `$XDG_DATA_HOME` provide both files (a system-wide installation), it writes
  nothing. A copy of its own in `$XDG_DATA_HOME` that differs is left alone with a warning (it would
  shadow the installation; delete it if an earlier `make install-user` or run left it behind);
* otherwise it keeps its own copies, built into it from `data/`, in
  `$XDG_DATA_HOME/xdg-desktop-portal/` (`~/.local/share/xdg-desktop-portal/`), which the frontend
  reads before the system directories. A missing copy is installed; a copy that is the portal's
  (one it wrote, which begins with `# Installed by xdg-desktop-portal-skarn`, or a byte-for-byte
  copy of an earlier `data/` that `make install-user` made) is replaced when its routing differs;
  a copy whose routing lines match is left as it is, whatever its comments say. Any other copy is
  the user's own and stays as it is, with a warning saying how it differs: to keep changes of your
  own in a copy the portal wrote, delete its two comment lines at the top.

Files are written atomically (a hidden temporary file renamed over the old one) with mode 0644.
Nothing here is fatal: a failure is a warning, and the portal serves whatever the files say.
`SKARN_PORTAL_NO_ROUTING_INSTALL=1` keeps the portal from writing at all (it still logs what it
would have done), and `--dev` never writes.

`make install-user` copies `data/` into `$XDG_DATA_HOME/xdg-desktop-portal/` by hand, and
`make uninstall-user` removes those two files. Both are optional now.

A frontend that already runs read the files before the portal wrote them; the stale-frontend
restart below has systemd restart it once.

### Routing FileChooser to GTK

The iced chooser is English only and has no AT-SPI accessibility. Users who need either can route
FileChooser to xdg-desktop-portal-gtk: copy `data/skarn-portals.conf` to
`~/.config/xdg-desktop-portal/skarn-portals.conf` (the frontend reads `$XDG_CONFIG_HOME` before the
data directories), change the FileChooser line to `gtk`, and run
`systemctl --user restart xdg-desktop-portal`.

### Why there is no D-Bus service file

There is no `org.freedesktop.impl.portal.desktop.skarn.service` and no systemd unit, on purpose.
The portal is only useful with the privileged socket Skarn hands down: an activatable service
would start an unprivileged instance (no picker, no capture, no consent path) or race the real
one for the name. Without a service file the frontend finds no owner until Skarn's portal claims
the name, and a frontend that started earlier is restarted by the portal. The frontend and
xdg-desktop-portal-gtk keep their own activation as the distribution installs it.

## The session environment

D-Bus-activated services (xdg-desktop-portal and its backends, notification daemons, ...) are
started by the bus or by systemd with their activation environment, not Skarn's, and only find the
display if somebody exports it there.

### Export

With `[general] export_environment = true` (the default) Skarn decides what to export and the
portal, which has a bus connection anyway, applies it:

* the map is `WAYLAND_DISPLAY`, `XDG_CURRENT_DESKTOP`, `XDG_SESSION_DESKTOP=skarn`,
  `XDG_SESSION_TYPE=wayland`, `XCURSOR_THEME`/`XCURSOR_SIZE` when configured,
  `CHROME_EXTRA_FLAGS` when `[general] chromium_prefer_qt6` makes one,
  `GNOME_DESKTOP_SESSION_ID` under `[general] chromium_keyring`, and `DISPLAY`: empty until
  XWayland is up (so the first map the portal gets may carry it empty, followed by XWayland's
  `:N` as soon as it is ready), and empty for good with `[general] xwayland = false` or once
  XWayland is gone for good. An empty value unsets whatever an earlier session left there;
* the whole map goes to the portal at every bind of its manager, then each change as a batch: a
  new `DISPLAY` after XWayland restarted, and what a config reload changed (the cursor, Chromium's
  flags) together in one batch. A cursor variable the config no longer sets goes back to the value
  Skarn inherited, or is unset;
* the portal applies each batch with `org.freedesktop.DBus.UpdateActivationEnvironment` and
  `org.freedesktop.systemd1.Manager.SetEnvironment`; an empty value means "unset", which systemd
  gets as `UnsetEnvironment` (D-Bus cannot unset, so it gets `""`). The first batch goes out before
  the portal claims its name, so a frontend activated for the name finds it, except while another
  process owns the name: a portal that then gives up (exit 3) leaves the other session alone;
* while the portal is disabled or has failed, Skarn runs
  `dbus-update-activation-environment --systemd NAME=value…` itself, for the whole map and for
  every change, except after exit code 3, when the name and the environment belong to another
  Skarn session of the same user.

`export_environment = false` exports nothing (the portal's batches are empty, so it restarts no
frontend either): only programs Skarn starts itself get the variables. Screen sharing and portal
dialogs then work only in the session whose frontend runs. Switched on by a reload, the whole map
goes out at once; switched off in a running session, it only stops later exports, and what was
exported stays until Skarn exits and puts it back.

Both environments are shared by every graphical session of the user and outlive Skarn: while Skarn
runs, services another desktop of the same user starts end up talking to Skarn. To try Skarn from
a TTY next to a running Plasma session without touching it, set `export_environment = false`
before Skarn starts.

### Restore on exit

Before Skarn first exports a variable it records what the systemd user manager holds for it. When
Skarn exits gracefully (the `exit` binding, SIGTERM, SIGINT, SIGHUP) it puts that back:

* a variable that still holds the value Skarn exported gets its old value back, or is unset if it
  had none; one another session changed since is left alone (ownership goes by value);
* the D-Bus activation environment gets the same values (an unset one as `NAME=`);
* an xdg-desktop-portal or xdg-desktop-portal-gtk still running with Skarn's environment (its
  `/proc/<pid>/environ` holds Skarn's `WAYLAND_DISPLAY`, or an `XDG_CURRENT_DESKTOP` listing
  `skarn`) is restarted with `systemctl --user try-restart`, so that the next application finds a
  frontend for the desktop that runs then. `SKARN_PORTAL_NO_XDP_RESTART=1` turns this off.

Nothing is put back when Skarn never exported anything, after the portal found its name held by
another Skarn session (exit 3), or after a crash or SIGKILL. What Skarn read for a batch its portal
held back because the name was taken is the other session's export, so exit 3 also forgets it: if
a portal of this session gets the name later, its first export reads the environment afresh, and
the exit puts back what was there before either Skarn. By hand that is:

```sh
dbus-update-activation-environment --systemd WAYLAND_DISPLAY=… XDG_CURRENT_DESKTOP=…
systemctl --user restart xdg-desktop-portal
```

### The stale-frontend restart

A frontend that already runs keeps the environment and the routing it started with. So once the
portal owns its name, it looks at the owners of `org.freedesktop.portal.Desktop` and
`org.freedesktop.impl.portal.desktop.gtk` (without starting either) and has systemd restart one
that is stale:

1. its `XDG_CURRENT_DESKTOP` has no `skarn` entry, or its `WAYLAND_DISPLAY` is not the one Skarn
   exported, as `/proc/<pid>/environ` shows: it belongs to another session;
2. the frontend only: its public `org.freedesktop.portal.ScreenCast` `version` is 0 while the
   portal serves ScreenCast. xdg-desktop-portal copies the backend's version once, when it creates
   its proxy, so 0 means it started while nobody owned the portal's name, and stays 0 for good;
3. the frontend only: a routing file it reads (the first `skarn.portal` it finds, every
   `skarn-portals.conf`) changed after it started, comparing the file's ctime (package managers keep
   a package's mtimes; the ctime is when the file was written here) with the start time in
   `/proc/<pid>/stat` on the boot clock. xdg-desktop-portal 1.22 without the routing offers no
   ScreenCast interface at all, not version 0, so criterion 2 misses it; this one has a frontend
   that started before the portal installed its files read them.

When a frontend started does not count otherwise. One started after an earlier instance of the
portal claimed the name is healthy, since its proxies follow the name to each new owner:
restarting it whenever the portal restarts (a crash, `pkill`, `portal = false` then `true`) would
break the portals other applications are using. The routing files change only when they are
installed or updated, so criterion 3 restarts a frontend once.

The restart is `TryRestartUnit(<unit>, "replace")` of the unit that runs the stale process
(`xdg-desktop-portal.service` or `xdg-desktop-portal-gtk.service`, never another), and the portal
waits up to a second for the job before it sends `ready`. The portal never kills a process: one
that runs outside its unit gets a warning to restart it by hand. A frontend that still offers no
ScreenCast afterwards gets a warning naming the routing files and where the portal looked for
them. `SKARN_PORTAL_NO_XDP_RESTART=1` turns the whole check off.

Two graphical sessions of the same user share one systemd user manager, so this retargets the
other session's frontend too; see `export_environment` above.

## ScreenCast

The portal serves `org.freedesktop.impl.portal.ScreenCast` version 6 (restore data, `mapping_id`,
`pipewire-serial`), with `AvailableSourceTypes = 3` (monitors and windows) and
`AvailableCursorModes = 7` (hidden, embedded and metadata; 3 without Skarn's cursor sessions or a
pointer, or with `SKARN_PORTAL_NO_METADATA=1`).

### The picker

Start shows Skarn's picker on the output of the window the application named as its parent
(`wayland:` handles exported through xdg-foreign, `x11:` window ids), else of the window the user
was working in, else under the pointer:

* a tile per monitor, left to right as laid out, named as its EDID names it with its connector,
  mode and scale; "All monitors" (every output as laid out, in one stream) with two outputs or
  more; a tile per window, topmost first, with its title, application name and icon, minus the
  portal's own dialogs. Every tile shows a live thumbnail (at most 15 frames a second, only while
  its source changes, never with Skarn's overlays in it);
* one source or several, as the application asked. With several, "All monitors" and single
  monitors exclude each other; windows go with either;
* "Show cursor" starts on unless the application asked for a hidden cursor. Off hides the pointer;
  on shows it as metadata beside the frames for an application that asked for metadata, and
  embedded for any other;
* a Remember switch appears only when the application asked to keep the choice, and starts on:
  "Remember this selection" for `persist_mode` 2, "Remember while the app runs" for 1;
* a click or Space selects a tile, Enter or a double click selects and shares (single selection),
  Ctrl+Enter shares from anywhere, Esc and Cancel cancel. Share does nothing in the first half
  second after the picker appeared, or appeared anew (back from another VT, moved to another
  output), so a click meant for the window underneath cannot share the screen.

Cancelled, Start answers 1. The requesting window went away, Skarn cannot show a picker or no
stream could start: 2.

### Streams

Each chosen source is one PipeWire stream, numbered in the order the sources were chosen. A
stream offers the layouts Skarn renders into as dma-bufs first (only modifiers a test allocation
on Skarn's render node proved), then shm memfds; a consumer that takes dma-bufs gets frames with
no copy anywhere. Frames come only when the source changes: an idle screen costs nothing. The rate
is the source's refresh (the fastest output's for a window or "All monitors"), capped at 240 or by
`SKARN_PORTAL_MAX_FPS`. A change of size (mode, scale, a resized window) renegotiates the stream,
at most four times a second.

What a stream shows:

* a monitor: the output at its native resolution, upright, including a directly scanned-out
  fullscreen window and the pointer when it is embedded;
* "All monitors": every output in the global layout at the largest output scale (lowered so that
  no side exceeds 8192 pixels), opaque black where no output is; reported to the application as a
  monitor at the layout's logical bounding box;
* a window: its client area as the client drew it, with its popups, without Skarn's titlebar,
  border and rounded corners and without client-side shadows; a minimized window freezes on its
  last frame.

Captures are always 8-bit sRGB: HDR content is clipped at SDR reference white, the way an SDR
output shows it. Skarn's dialogs and the sharing indicator never appear in a stream.

With the pointer as metadata, every buffer says where the pointer is, and carries its image when
the application does not have it yet: the image as the source's scale shows it, but no larger than
256 logical pixels a side (a larger client cursor is scaled down), and scaled down further to fit
the metadata's room of 256 × 256 pixels. An image the portal gets larger than 1024 pixels a side
(never from Skarn) is not taken: the application keeps the last image it had, at the new positions.

A session ends when the application closes it, or when its last stream ends (the monitor was
unplugged, the window closed, `stop-sharing`, PipeWire restarted), which the application hears as
`Closed`. A portal that crashed has its sessions closed by the next instance.

### Remembering a choice

With the Remember switch on, Start returns restore data, which the frontend stores under a
restore token (in its permission store for `persist_mode` 2, in memory while the application runs
for 1) and hands back to SelectSources when the application presents the token. With the switch
off, Start answers `persist_mode` 0 explicitly. The data names the sources: a monitor by its
connector and the identity Skarn reads from its EDID (make, model, serial), a window by its app
id, title and identifier, and "All monitors"; plus the application it was issued to and the cursor
switch. No restore data of another portal, of another application or that cannot be decoded is
used.

A restore finds each source again among the outputs and windows there are now: a monitor that was
the only one of its identity by its serial wherever it is plugged in, else on its connector; twins
only on their connectors; a window by its identifier while Skarn runs, else as the one window of
its application with the same title, else the one window of its application. When every source is
found, the application asks for no source type it did not ask for then, and it may share that
many, Start shares them again without the picker. Otherwise the picker opens with what was found
selected.

## Screenshot and PickColor

The portal serves `org.freedesktop.impl.portal.Screenshot` version 3 with `AvailableTargets = 3`
(the screen and a window; an area and the active window are not offered).

* An interactive request, one for a window (`target` 2), or one the frontend did not check
  (`permission_store_checked` absent) shows Skarn's picker for a screenshot: heading "Take a
  screenshot", button "Take Screenshot", one source (a monitor, "All monitors" or a window, as
  `target` allows), no Remember switch, "Show cursor" off at first.
* A non-interactive request for the screen that the frontend checked against its permission store
  is taken without asking: every monitor as laid out (the only one when there is one), without
  the pointer. xdg-desktop-portal 1.22 asks the user itself before it passes such a request on,
  once per application (its Access dialog, drawn by xdg-desktop-portal-gtk, host applications
  included), and remembers the answer.

The screenshot is one frame of the source, written as an 8-bit sRGB PNG (RGB for a monitor, RGBA
for a window) to `Screenshots/` in the pictures directory (`XDG_PICTURES_DIR` from
`~/.config/user-dirs.dirs`), else `~/Screenshots/`, named `Screenshot from YYYY-MM-DD HH-MM-SS.png`
in local time; a name already taken gets ` - 2`, ` - 3`, ..., up to ` - 100`. No file is ever
overwritten: once all hundred names of one second are taken, the request answers 2. The result is
the file's `file://` URI, which the frontend hands a sandboxed application through the document
portal.

PickColor shows Skarn's colour picker: nothing is dimmed, a small card at the top of the output
says what to do and for which application, the pointer is a crosshair, and lines across the output
under the pointer mark the pixel. A click anywhere but on the card, Enter or Space picks the pixel
under the pointer (not in the first half second); Esc cancels. The portal then captures that output
once, without the pointer, and returns the pixel's colour as red, green and blue from 0 to 1 (sRGB;
an HDR output clipped at reference white). Until that capture is done the picker keeps the keyboard
and the pointer, its card and lines gone and every click and key ignored, so that the window under
the pointer cannot change the pixel (a button lighting up, a click that went on) before the portal
looked; Skarn gives them back after two seconds at the latest.

Cancelled: 1. The window went away, no picker, the capture failed or the file could not be
written (no free name included): 2.

## GlobalShortcuts

The portal serves `org.freedesktop.impl.portal.GlobalShortcuts` version 2.

* The first time an application binds shortcuts, Skarn's shortcuts dialog asks: one row per
  shortcut with what it does, the trigger the application suggests or the user gave it before, and
  a "NEW" badge for a shortcut asked for the first time. Activating a row's chip waits for a key:
  the chord pressed becomes the trigger; Backspace or Delete leaves the row unassigned, and Esc
  only stops the waiting, leaving the trigger as it was. Allow (Save when configuring) answers
  every row, and does nothing in the dialog's first half second, as the picker's Share; Esc while
  no row waits, or Cancel, answers 1.
* BindShortcuts takes at most 64 shortcuts (the rest are ignored), each with an id of 1 to 256
  bytes (one with an empty or longer id, or asked for twice, is skipped); descriptions are cut to
  1024 bytes. Without Skarn's shortcuts capability (a `--dev` portal Skarn does not show its
  protocol) BindShortcuts answers 2 and ConfigureShortcuts shows nothing.
* The answer is stored, unassigned shortcuts too (as declined), so later sessions bind the same
  shortcuts without asking, and a declined one is not asked for again. ConfigureShortcuts opens the
  dialog to change them. ListShortcuts answers from the store.
* Pressing a trigger activates the shortcut in every session of the application that bound it
  (`Activated`, then `Deactivated` on release, with the key's CLOCK_MONOTONIC time in
  milliseconds). The key never reaches the focused client. A grab the portal releases while its
  trigger is held (the trigger changed, the shortcut was unbound) gets `Deactivated` from the
  portal itself.

What an application may grab (Skarn's rule, which the portal applies as well):

* a trigger needs Super, Ctrl or Alt, or a key that types nothing: F1–F24, an `XF86` key, Print,
  Pause or Scroll Lock. Shift alone does not count (`Shift+a` … `Shift+z` would swallow every
  capital the user types). The dialog says "Add Super, Ctrl or Alt";
* a modifier or lock key is never the key, whatever the modifiers (`Ctrl+Control_L`,
  `Alt+Shift+Shift_L`): a grab on one would swallow every press of that modifier;
* Skarn's own `[binds]` and the VT switches come first: a trigger they use is refused
  (`reserved`), and a config reload that gives a grabbed chord to `[binds]` takes it from the
  application, whose sessions then hear `ShortcutsChanged` with an empty `trigger_description`;
* two grabs never share a chord: a trigger another application holds is refused (`taken`). The
  dialog shows every clash under its row ("Used by Skarn: reload-config", "Used by Firefox: mute",
  "Switches to virtual terminal 2") and Allow does not work while one is left.

The assignments are in `$XDG_CONFIG_HOME/skarn/global-shortcuts.toml`
(`~/.config/skarn/global-shortcuts.toml`), mode 0600, written atomically:

```toml
# Written by xdg-desktop-portal-skarn. Triggers use the [binds] chord syntax; "" = unassigned.
[apps."com.obsproject.Studio"]
"toggle-recording" = { description = "Toggle recording", trigger = "Super+Shift+r", trigger_description = "Super+Shift+R" }
"push-to-talk" = { description = "Push to talk", trigger = "", trigger_description = "" }
```

It may be edited by hand: the portal reads it again when its modification time, size or inode
changed, before it reads and before it writes, and brings the grabs in line at the next
GlobalShortcuts call. A file that does not parse or cannot be read (not UTF-8, over 1 MiB) is not
overwritten unseen: the portal keeps what it knew and moves it aside to
`global-shortcuts.toml.bad` before it next writes. Skarn's config watcher ignores the file.

GlobalShortcuts is refused to a process without an application id by the frontend itself; the
`shortcuts` example below shows how to give a terminal program one.

## FileChooser

OpenFile, SaveFile and SaveFiles each run `skarn-file-chooser` once, found like the portal (first
`$SKARN_FILE_CHOOSER`, an absolute path; then next to the portal; then `$SKARN_LIBEXECDIR`; never
`PATH`). At most 16 run at once.

* **Parenting.** The portal hands Skarn one end of a socket pair as a dialog client, names the
  application's `parent_window`, and waits up to a second for Skarn's answer; the chooser gets the
  other end as `WAYLAND_SOCKET=3`, without `WAYLAND_DISPLAY`. Skarn centres the dialog over the
  parent, keeps it above it (also above a fullscreen parent) and, unless the application asked for
  a modeless dialog, gives it the keyboard whenever the parent would get it; clicks on the parent
  still reach the parent, but open no menu that would take the keyboard. When the parent window
  closes, the chooser is ended and the method answers 2. The dialog client may list windows like
  any client but never capture.
* **The request** goes in as one JSON line on stdin and the answer comes back as one JSON line on
  stdout (`file-chooser/src/ipc.rs`); the portal checks every URI, choice and filter against what
  it asked before it answers. Closing the request sends SIGTERM to the chooser's process group,
  and SIGKILL a second later.
* **Places.** The sidebar shows Home and the user directories, the bookmarks of GTK
  (`$XDG_CONFIG_HOME/gtk-3.0/bookmarks`, else `~/.gtk-bookmarks`) and of KDE
  (`$XDG_DATA_HOME/user-places.xbel`, Dolphin's places; entries the user hid, entries for another
  application and non-local ones are left out), the mounted volumes and the whole computer. Only
  local folders count, and a bookmark of a folder the sidebar shows already is left out.
* **Live folders.** The folder on show is watched with inotify: a file that appears, changes or
  goes shows within about 0.15 s, where it sorts, with the cursor, the selection and the rows in
  view kept. When the entry under the cursor goes, the cursor moves on to its neighbour, which the
  user did not choose: Enter does nothing there, and Open does not go into it, until the user
  moves the cursor or selects that row; what is still selected, Open still takes. Bursts of more
  than 256 names, a change to `.hidden` and a folder deleted, moved or replaced list the folder
  again quietly. The watch follows the path, not the folder first there: a folder moved away is
  heard of no more, and one deleted or missing is waited for (the nearest folder up the path is
  watched), so a folder made again at the path (`rm -rf build && mkdir build`) is listed and
  followed again with no F5. When inotify's limits (`fs.inotify.max_user_instances`,
  `fs.inotify.max_user_watches`) are used up the list stays static and a line is logged.
* **Look and memory.** The colours, font and icon theme come from Skarn's `[decorations]`, read
  leniently from `~/.config/skarn/config.toml`. For each application the folder its last accepted
  dialog ended in and its window size are remembered, and for every dialog whether hidden files
  show and how the list is sorted, in `$XDG_STATE_HOME/skarn/file-chooser.json`.
* **Limits.** English only, no Recent, no search, no thumbnails, no "Open read-only" (OpenFile
  answers `writable: true`); Enter on the overwrite prompt replaces.

| Key | Does |
|-----|------|
| Ctrl+L | type a location (`/` or `~` in the list does too, except in a Save dialog) |
| Ctrl+H | show or hide hidden files |
| F5, Ctrl+R | list the folder again |
| Ctrl+Shift+N | new folder |
| Backspace, Alt+Up | parent folder |
| Alt+Left, Alt+Right, Alt+Home | back, forward, home |
| Ctrl+A | select every row that can be chosen, when several can |
| typing in the list | jump to the name typed |

## Consent dialogs and repeated requests

Every dialog Skarn draws (the screencast and screenshot picker, the shortcuts dialog, the colour
picker) is system-modal: the keyboard and pointer are its alone, no client has the focus, and a
scrim dims every output (except for the colour picker). Only VT switching (Ctrl+Alt+F1…F12 and
`vt` bindings) and the `exit` binding still work, so a dialog can never trap the user, and Esc
cancels (in the shortcuts dialog, a row waiting for a key takes the first Esc). Share, Allow or
Save and the colour picker's pick do nothing in a dialog's first half second, and again after it
reappears, so a click meant for the window underneath cannot answer it. One dialog shows at a
time; the others wait in the order they came, eight in all, and the next one is refused.

An application could answer every dismissal by asking again and leave the user nothing but VT
switching. Two rules stop that:

* **One dialog per application.** An application with an application id has at most one picker
  (screencast and screenshot pickers count together) and one shortcuts dialog up or waiting;
  another one it asks for meanwhile is refused (Start, Screenshot and BindShortcuts answer 2). Host
  applications without an id are not told apart here and meet only the limit of eight dialogs in
  all, and the colour picker has no per-application limit.
* **Dismissal cooldowns.** Once the user dismissed a dialog of an application, its calls that would
  show that kind of dialog again are cancelled without asking (response 1): for 3 s at first,
  twice as long for each dismissal that follows within a minute after the last cooldown ended, at
  most 60 s. Each kind of dialog keeps its own: the screencast picker (Start), the shortcuts dialog
  (BindShortcuts answers 1, ConfigureShortcuts shows nothing), the screenshot picker and the
  colour picker. An answer through the dialog forgets the application's dismissals; closing the
  request is no dismissal; a restore without the picker and a screenshot taken without asking are
  never held back. Applications are told apart by their application id, host applications by their
  bus connection.

## Capture policy

Screen capture itself happens through the standard protocols ext-image-copy-capture-v1,
ext-image-capture-source-v1 and ext-foreign-toplevel-list-v1, which grim ≥ 1.5, wl-screenrec and
the portal speak. wlr-screencopy is not implemented. Who may use them is `[capture] clients`:

| Client | Capture protocols | Window list |
|--------|-------------------|-------------|
| the portal Skarn started | always | yes |
| a regular client (`WAYLAND_DISPLAY`) | with `clients = "unsandboxed"` (the default) | yes |
| the file chooser (a dialog client) | never | yes |
| a sandboxed client (Flatpak, through `wp_security_context_v1`) | never | no |
| XWayland | never | no |

`"unsandboxed"` lets the tools users of a wlroots-style compositor expect capture directly (an
unsandboxed process can read the user's files anyway); `"portal"` makes every capture go through
the picker. Sandboxed applications always go through the portal. A reload applies at once: new
binds see the new policy, and sessions of clients that may no longer capture are stopped.

## The sharing indicator and stop-sharing

`[capture] indicator = true` (the default) shows a "Sharing your screen" pill with a dot in the
danger colour (`[decorations] close_hover`, red by default) in the top-right corner of every
output once image capture sessions have existed for half a second without a break (so a grim
screenshot does not flash it), and hides it the moment the last one ends. It counts every
capture session, the portal's and direct ones alike; the pointer-only sessions of the Metadata
cursor mode and the picker's thumbnails do not count. Skarn counts once per turn of its event
loop, so a session that a client replaces with another in one go, as the portal does whenever a
shared window changes size, is no break. It never appears in a capture and takes no clicks.

The `stop-sharing` action (`[binds]`, e.g. `"Super+Shift+Escape" = "stop-sharing"`) stops every
capture session: portal streams end and their applications hear `Closed`, direct recorders see
their session stop. It holds: a session or pointer session opened afterwards on a source object
whose sessions it stopped opens stopped, so a replacement the portal had already sent (a stream
renegotiating as the key was pressed) cannot take sharing up again. A new share, which always
makes a new source object, captures as usual.

## Permissions: list and revoke

Two kinds of consent outlive a session: screencasts remembered with `persist_mode` 2 (kept by the
frontend in its permission store, table `screencast`) and the global shortcuts in the portal's
store. The portal's command line shows and takes them back; it needs the session bus, not Skarn.
The portal is not in `PATH`: it is `$(LIBEXECDIR)/skarn/xdg-desktop-portal-skarn` once installed
(`/usr/lib/skarn/` on Arch, `/usr/libexec/skarn/` elsewhere, `/usr/local/lib/skarn/` with the
Makefile's defaults), `target/<profile>/xdg-desktop-portal-skarn` in a source tree:

```sh
xdg-desktop-portal-skarn permissions list                 # every application
xdg-desktop-portal-skarn permissions list com.obsproject.Studio
xdg-desktop-portal-skarn permissions revoke com.obsproject.Studio
xdg-desktop-portal-skarn permissions revoke ""            # host applications (no app id)
```

`list` names monitors by connector and windows by application, never window titles or a monitor's
make, model or serial, and escapes control characters. `revoke` deletes the application's entries
of this portal (vendor `skarn`) from the permission store (only its own permission where other
applications share the entry) and its shortcuts from the store, so that its next Start shows the
picker and its next BindShortcuts the dialog. A running portal lets go of revoked grabs at its next
GlobalShortcuts call. Entries of other desktops' portals in the shared table are listed but left
alone. Choices remembered with `persist_mode` 1 live in the frontend's memory and go with the
application. The screenshot permission is the frontend's own (its Access dialog) and is not
covered. Both commands log to stderr only and exit 1 when they could not read or change
everything, after doing what they could: `revoke` goes on past an entry the permission store
fails to delete, and counts only what it forgot. The frontend gives an entry a new token each
time the application restores it, so when an entry is gone by the time `revoke` gets to it,
`revoke` reads the table again for the new one. Tokens are never printed, not even in the
store's error messages.

## Environment variables

Read by Skarn:

| Variable | Effect |
|----------|--------|
| `SKARN_PORTAL=/path` | the portal binary to start (development); relative to the directory Skarn was started in |
| `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` | development: regular clients may bind the portal protocol too (`--dev`, `portal-probe`); an error is logged for every such bind. Never sandboxed clients, dialog clients or XWayland |
| `SKARN_DEBUG_THUMBNAILS=1` | give every output, every window and all outputs together a live thumbnail and show them in a strip at the top-left of every output |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | at exit, do not restart a frontend still running with Skarn's environment |
| `XDG_CURRENT_DESKTOP` (inherited) | kept for children and the export when one entry is `skarn`, else replaced by `skarn` |
| `CHROME_EXTRA_FLAGS` (inherited) | handed on; `[general] chromium_prefer_qt6` adds `--qt-version=6` (see the README) |
| `GNOME_DESKTOP_SESSION_ID` (inherited) | replaced for children and the export under `[general] chromium_keyring`, and put back when that is switched off or Skarn exits |
| `SKARN_LIBEXECDIR` (**build time**) | the helper directory baked into Skarn and the portal, default `/usr/lib/skarn`; the Makefile sets `$(LIBEXECDIR)/skarn` |

Given by Skarn to the portal: its own environment without `DISPLAY`, the child environment and
`WAYLAND_SOCKET` (see [Who starts the portal](#who-starts-the-portal)).

Read by the portal:

| Variable | Effect |
|----------|--------|
| `WAYLAND_SOCKET` | the privileged connection, required (taken first thing); without it and without `--dev` the portal exits 1 |
| `SKARN_PORTAL_LOG` | log filter in `RUST_LOG` syntax, default `info,xdg_desktop_portal_skarn=debug`. `RUST_LOG`, which the portal inherits from Skarn, is not read |
| `SKARN_PORTAL_LOG_STDERR=1` | log to stderr (Skarn's log) as well, even when it is not a terminal |
| `SKARN_PORTAL_NO_ROUTING_INSTALL=1` | never write `skarn.portal` and `skarn-portals.conf` into `$XDG_DATA_HOME/xdg-desktop-portal` |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | never restart a stale frontend or xdg-desktop-portal-gtk |
| `SKARN_PORTAL_NO_METADATA=1` | never offer the Metadata cursor mode |
| `SKARN_PORTAL_MAX_FPS=N` | offer streams at most N frames a second (default: the source's refresh, at most 240) |
| `SKARN_PORTAL_FORCE_SHM=1` | never offer dma-bufs; streams use shm memfds |
| `SKARN_PORTAL_TEST_FAIL_IMPORT=1` | test: fail every dma-buf import, to exercise the fallback to shm |
| `SKARN_PORTAL_AUTOPICK=<connector>\|first` | development builds only (release builds ignore it with a warning): Start shares that output without the picker |
| `SKARN_FILE_CHOOSER=/abs/path` | the file chooser to run |
| `XDG_RUNTIME_DIR` | the session record (`xdg-desktop-portal-skarn/sessions`); without it a crash leaves sessions open |
| `XDG_STATE_HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_*_DIRS` | log files, the shortcut store, the routing files and where the frontend looks for them |
| `PIPEWIRE_DEBUG` | libpipewire's own logging |

The portal's switches are on when set to anything but an empty string, `0`, `false` or `no`.

Given by the portal to the chooser: `WAYLAND_SOCKET=3` without `WAYLAND_DISPLAY` whenever Skarn
parents dialogs, which it does for every portal that binds its protocol (a `--dev` portal under
`SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` too); the inherited `WAYLAND_DISPLAY` only for a `--dev` portal
Skarn does not show its protocol.

Read by the chooser:

| Variable | Effect |
|----------|--------|
| `WAYLAND_SOCKET` / `WAYLAND_DISPLAY` | the connection; without either it exits 2 |
| `SKARN_FILE_CHOOSER_LOG` | log filter in `RUST_LOG` syntax, default `warn,skarn_file_chooser=info` (`RUST_LOG` is not read) |
| `SKARN_FC_TRACE_STARTUP=1` | log when each step from the start to the first frame was done (`file-chooser/bench-startup.sh` uses it) |
| `XDG_CONFIG_HOME` | Skarn's `config.toml` (`[decorations]`), GTK's bookmarks, `user-dirs.dirs` |
| `XDG_DATA_HOME`, `XDG_DATA_DIRS` | KDE's `user-places.xbel`; the MIME database and icon themes |
| `XDG_STATE_HOME` | `skarn/file-chooser.json`, the per-application memory |

## Logs

| Program | journald | File | Filter |
|---------|----------|------|--------|
| Skarn | `journalctl --user -t skarn` | `~/.local/state/skarn/skarn.<date>.log` (`skarn.log` links to the current one) | `RUST_LOG` |
| the portal | `journalctl --user -t xdg-desktop-portal-skarn` | `~/.local/state/skarn/portal.<date>.log` (`portal.log`) | `SKARN_PORTAL_LOG` |
| the file chooser | in Skarn's: its stderr goes through the portal's to Skarn, which logs each line | Skarn's | `SKARN_FILE_CHOOSER_LOG` |
| the frontend | `journalctl --user -u xdg-desktop-portal` | | |

The files are in `$XDG_STATE_HOME/skarn/`. A panic of the portal is logged with a backtrace in its
journal and file, and its message in Skarn's log.

## Troubleshooting

**OBS offers no "Screen Capture (PipeWire)" source, or a browser no way to share the screen.** The
frontend offers no ScreenCast. Check:

```sh
busctl --user get-property org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop \
    org.freedesktop.portal.ScreenCast version
journalctl --user -t xdg-desktop-portal-skarn -b | grep -i -e stale -e routing -e installed -e ScreenCast
```

* No such property: the frontend did not route ScreenCast here. The portal's log says where it
  looked for `skarn.portal` and `skarn-portals.conf` and what it found ("offers no ScreenCast ...").
  The frontend must see `XDG_CURRENT_DESKTOP` with `skarn` in it; a systemd user manager whose
  `XDG_DATA_HOME` differs from Skarn's puts the portal's copies where the frontend does not look
  (install them with `make install` then).
* Version 0: the frontend started while no portal owned the name. The portal restarts such a
  frontend unless `SKARN_PORTAL_NO_XDP_RESTART` is set; by hand: `systemctl --user restart
  xdg-desktop-portal`.
* Is the portal running at all? `busctl --user status org.freedesktop.impl.portal.desktop.skarn`,
  and Skarn's log for "portal" (a missing binary: build with `cargo run` or `--workspace`; exit 3:
  another Skarn session of yours owns the name). A supervisor that gave up stays so until
  `[general] portal` is set to `false` and back to `true`, which starts the portal with a clean
  restart history.

**Screen sharing broken in KDE Plasma after running Skarn.** The frontend still runs with Skarn's
environment and looks for Skarn's backends. Skarn restarts it when it exits gracefully; after a
crash, or with `SKARN_PORTAL_NO_XDP_RESTART=1`, run `systemctl --user restart xdg-desktop-portal`
from Plasma (and export Plasma's `WAYLAND_DISPLAY`/`XDG_CURRENT_DESKTOP` again with
`dbus-update-activation-environment --systemd` if its other services misbehave). Running Skarn
with `export_environment = false`, set before it starts, next to a Plasma session avoids all of it.

**A stale frontend is not restarted.** The portal logs its judgement of each owner: "is stale: ..."
at info level, "serves this session" at debug level. It restarts only through systemd: a frontend
started outside `xdg-desktop-portal.service` gets a warning to restart it by hand. With
`export_environment = false`, or a `--dev` portal Skarn does not show its protocol, there is no
exported display to compare with, and nothing is checked; a `--dev` portal under
`SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` checks, and restarts, like the real one.

**Start or Screenshot answers at once without a picker.** The application was held back after a
dismissal (the portal logs "cancelling without asking" once per cooldown), has another picker up or
waiting, or eight dialogs are queued. A release build ignores `SKARN_PORTAL_AUTOPICK`.

**A global shortcut does nothing.** Skarn's log names why a grab was refused (`unsafe`, `reserved`,
`taken`); `ListShortcuts` shows it with an empty `trigger_description`. No global shortcut fires
while one of Skarn's dialogs is up or the session is on another VT.

**The GTK file dialog appears instead of Skarn's.** The application does not use the portal
(GTK 4: `GDK_DEBUG=portals`; GTK 3: `GTK_USE_PORTAL=1`; Firefox:
`widget.use-xdg-desktop-portal.file-picker=1`), or the frontend routes FileChooser elsewhere (see
[Routing FileChooser to GTK](#routing-filechooser-to-gtk)). A missing chooser binary answers 2 and
is logged by the portal.

## Testing

Unit and integration tests run without a session: `cargo test --workspace`. The portal's tests run
the D-Bus side and the real binary on a private bus, against a fake Skarn or a fake media thread,
with temporary XDG directories; the few that need the real frontend or a GPU are `#[ignore]`d
(`cargo test -p xdg-desktop-portal-skarn -- --ignored` inside a session).

By hand, inside a Skarn session, the portal's examples act as applications through ashpd and the
real frontend:

```sh
cargo run -p xdg-desktop-portal-skarn --example screencast -- --cursor embedded --play
cargo run -p xdg-desktop-portal-skarn --example screenshot -- --interactive
cargo run -p xdg-desktop-portal-skarn --example screenshot -- --target window
cargo run -p xdg-desktop-portal-skarn --example screenshot            # non-interactive: Access dialog
cargo run -p xdg-desktop-portal-skarn --example screenshot -- --pick-color
cargo run -p xdg-desktop-portal-skarn --example shortcuts -- \
    --shortcut record='Start recording'=CTRL+ALT+r --shortcut talk='Push to talk' --configure
cargo run -p xdg-desktop-portal-skarn --example file_chooser -- open --multiple \
    --filter 'Images=*.png,*.jpg' --filter 'All files=*' --choices
cargo run -p xdg-desktop-portal-skarn --example file_chooser -- save --name report.pdf
```

`--help`, like any option an example does not know, prints its usage. `screencast --play` plays
the first stream with `gst-launch-1.0`, as a sandboxed application would; `--persist 2` asks for a
restore token. The frontend refuses GlobalShortcuts to a process without an application id, so the
`shortcuts` example registers one (`--app-id`, `org.example.Shortcuts` by default), which needs a
desktop file:

```sh
printf '[Desktop Entry]\nType=Application\nName=Shortcuts example\nExec=true\nNoDisplay=true\n' \
    > ~/.local/share/applications/org.example.Shortcuts.desktop
```

Other ways in:

* **ashpd-demo** (Flathub `com.belmoussaoui.ashpd.demo`) calls the portals from a sandboxed
  application: its screencast, screenshot (interactive or not, and the colour picker), global
  shortcuts and file chooser pages go to this portal.
* **The chooser alone**:
  `cargo run -p skarn-file-chooser -- --request file-chooser/examples/requests/minimal.json` (or
  another request in that directory) shows the dialog through `WAYLAND_DISPLAY` and prints its
  answer; `--check` validates a request without a window.
* **The capture protocols**: `cargo run --example capture-probe -- --output DP-1` (or
  `--toplevel ID`, `--all-outputs`, `--cursor`, `--dmabuf`) reports what Skarn does frame by frame;
  `xdg-desktop-portal-skarn debug capture|stream` does the same through the portal's own capture
  engine and PipeWire.
* **The private protocol**: start Skarn with
  `SKARN_PORTAL=target/debug/examples/portal-probe` (built by `cargo build --workspace --examples`)
  to drive `skarn_portal_v1` by hand in the portal's place.
* **The dialogs offscreen**: `cargo run -- --ui-preview [out-dir]` renders the pickers, the shortcuts
  dialog, the colour picker and the indicator at several scales in SDR and HDR, checks them and
  writes PNGs, without KMS.
