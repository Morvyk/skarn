# 04 · skarn-file-chooser: the iced FileChooser UI

Subsystem: `file-chooser/` (crate `skarn-file-chooser`, a binary plus a small serde-only library).
It is the dialog behind `org.freedesktop.impl.portal.FileChooser` (`OpenFile`, `SaveFile`,
`SaveFiles`) that `xdg-desktop-portal-skarn` (`portal/`) launches once per request.

Counterparts:

* **Portal designer** (`portal/`): the D-Bus side, spawns this program and maps D-Bus ↔ JSON (§4).
* **Protocol/compositor designer** (`protocols/skarn_portal_v1`, `src/`): the dialog-client request and
  Skarn's placement of dialogs (§5). Their XML is the source of truth; §5.2 is what this subsystem
  needs merged into it.

Prototype used to check the APIs and take the measurements below (throwaway, not part of the repo):
`scratchpad/design/scratch-filechooser/` (`src/main.rs` is a virtualised list, keyboard subscription,
text input, pick list, checkbox, SVG icon, custom theme and exit-with-result; `tests/sim.rs` is a
headless iced_test simulator test; `examples/mimebench.rs` benchmarks the MIME and icon lookups).

---

## 0. Decisions at a glance

| # | Decision | Reason |
|---|----------|--------|
| D1 | **One short-lived process per request.** The portal spawns it, writes a JSON request to stdin, reads **one JSON line** from stdout and uses exit codes as a backstop. `Request.Close` = SIGTERM. | A crash stays in one process, the portal daemon contains no GUI toolkit, and closing a request is trivial. Measured startup is 35 ms to the second frame (§3), so per-request spawning costs nothing noticeable. |
| D2 | The IPC types live in this crate's **library target** `skarn_file_chooser::ipc` (serde only, no iced). The portal depends on it with `default-features = false`. | The schema has one source of truth, so the two sides cannot drift. |
| D3 | **The JSON mirrors D-Bus.** Every option keeps its D-Bus name, D-Bus structs become JSON arrays in D-Bus field order, and `ay` paths become a UTF-8 string or, when not UTF-8, an array of byte values. | The portal's mapping is mechanical and the byte-string paths lose nothing. |
| D4 | **Renderer: tiny-skia only.** `iced` features are `tiny-skia, wayland, svg, image-without-codecs, advanced, thread-pool, crisp`, with no wgpu and no x11. An opt-in cargo feature `gpu` adds wgpu. | Measured: 31–35 ms to the second frame and 7.1 MB, against 158–273 ms and 11 MB with wgpu. There is also no GPU driver or WSI in the dialog's failure modes. |
| D5 | **The Wayland connection is handed down through `WAYLAND_SOCKET`.** The portal creates a socketpair, gives one end to Skarn with `skarn_portal_v1.create_dialog_client(parent_window, modal)` and the other to the chooser. | Skarn knows the dialog's parent and modality before the dialog connects: no pid matching, no race, and no FFI in the chooser. It works for both Wayland (`wayland:`) and X11 (`x11:`) parents. Verified: iced/winit/softbuffer run over `WAYLAND_SOCKET`. |
| D6 | **Skarn needs xdg-foreign-v2 implemented in tree.** Smithay 0.7's `XdgForeignState` keeps its handle table private, so a handle cannot be mapped to a surface. | This is a hard blocker for resolving `wayland:HANDLE` parents. The smallest fix is to port Smithay's handler (≈250 lines) with a public `lookup`, as Skarn already did for `xdg_toplevel_icon_v1`. |
| D7 | **MIME types come from our own shared-mime-info reader** (indexed `globs2` plus `aliases`, `subclasses`, `icons` and `generic-icons`), not from `xdg-mime` or `mime_guess`. | xdg-mime 0.4 scans all ~1540 globs linearly: **21 µs per name**, or 2 s per 100k files (measured). mime_guess has no subclass, alias or icon data and ships a compiled-in table that drifts from the system database. |
| D8 | **Icons:** freedesktop-icons 0.4 on a worker thread, with a per-name cache, the same theme chain as Skarn and built-in SVG fallbacks. | A lookup **miss costs about 3.5 ms** (measured), so it must never run on the UI thread. |
| D9 | **Theme:** the chooser reads Skarn's own config `[decorations]` itself, leniently. | It gets the same colours, font and icon theme as Skarn's titlebars, needs no protocol and works standalone. |
| D10 | **A pure `Model` returns `Effect`s; iced is confined to `app.rs` and `view/`.** | The logic is unit-tested without a window, and the view is tested headless with `iced_test` (verified). |
| D11 | **The list is virtualised:** spacers plus a `keyed_column` of the visible rows, with the row count derived from the window height. The directory scan streams in batches. | 100k-entry folders stay usable. Measured scrolling of 4.8k entries runs at display rate. |
| D12 | **Double-clicks are detected in the model** (same entry within 400 ms), not by `mouse_area`'s per-widget click state. | Virtualised rows are recycled, and the tests stay deterministic. |
| D13 | **Per-app memory** (last folder, window size) lives in `$XDG_STATE_HOME/skarn/file-chooser.json`, under an flock, written by atomic rename, as an LRU of 64 apps. | Short-lived processes can run concurrently. |

---

## 1. Context

```
app ──D-Bus──► xdg-desktop-portal 1.22 (frontend; validates options, resolves document-portal paths)
                  │  org.freedesktop.impl.portal.FileChooser.{OpenFile,SaveFile,SaveFiles}(handle, app_id, parent_window, title, options)
                  ▼
      xdg-desktop-portal-skarn  (portal/, privileged Wayland client of Skarn, owns the Request object)
        1. socketpair() → skarn_portal_v1.create_dialog_client(new skarn_portal_dialog_v1, fd A, parent_window, flags)
                        ◄── skarn_portal_dialog_v1.parent(found, app_id)          (one roundtrip)
        2. spawn skarn-file-chooser   fd 3 = B, WAYLAND_SOCKET=3, stdin = JSON request, stdout = pipe
        3. read one JSON line → a{sv} results → method reply (response u, results a{sv})
        4. Request.Close → SIGTERM the child → reply response 2
                  │
                  ▼
      skarn-file-chooser  (file-chooser/, iced 0.14, ORDINARY Wayland client over B)
        xdg_toplevel app_id "skarn-file-chooser", server-side decorations via xdg-decoration,
        Skarn centres it over the parent, keeps it above the parent, redirects focus if modal
```

Facts checked in the frontend source (`xdg-desktop-portal` 1.22.1, `src/file-chooser.c`):

* **Options the frontend forwards:**
  * OpenFile: `accept_label`, `modal`, `multiple`, `directory`, `filters`, `current_filter`, `choices`, plus
    `current_folder` after document-portal path resolution (lines 472–479, 510–522).
  * SaveFile: `accept_label`, `modal`, `filters`, `current_filter`, `current_name`, `choices`, plus
    `current_file` and `current_folder` after resolution (565–572, 643–668).
  * SaveFiles: `accept_label`, `modal`, `current_name`, `current_folder`, `files`, `choices` (731–737).
* **Validation already done by the frontend:**
  * Filter patterns are non-empty and of type 0 or 1.
  * `current_filter` must equal a member of a non-empty `filters` list.
  * Choice ids and labels are non-empty, and a boolean choice's initial value is `""`, `"true"` or `"false"`.
  * Every `files` name is valid: not empty, not `.` or `..`, and no `/` (`xdp_is_valid_filename`).

  The chooser still re-validates all of it defensively (§14).
* **How results are used:**
  * The frontend keeps only `file://` URIs.
  * `writable = false` removes `XDP_DOCUMENT_FLAG_WRITABLE`. The default is writable.
  * `choices` and `current_filter` are passed through (lines 103–115).

---

## 2. External APIs verified

All of these were read in the crate sources under `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`.
Where marked, they were also compiled or run in the prototype.

### 2.1 iced 0.14.0

iced 0.14.0 uses edition 2024 and needs **rust-version 1.88** (Skarn's root package says 1.80; rustc here is 1.98).
The sub-crates are `iced_widget` 0.14.2, `iced_winit` 0.14.1 (winit 0.30.13), `iced_runtime`, `iced_core`,
`iced_futures`, `iced_renderer` and `iced_program` 0.14.0, and `iced_tiny_skia` 0.14.1.

**Application builder** (`iced/src/application.rs`):

* `iced::application(boot, update, view)` (:79). `boot` is any `Fn() -> State` or `Fn() -> (State, Task<Message>)`
  (`BootFn`/`IntoBoot`, :535–571). It is `Fn`, not `FnOnce`, so request data is moved in through a
  `Mutex<Option<Init>>` and `take()`n.
* `update` is `Fn(&mut State, Message) -> impl Into<Task<Message>>`.
* `view` is `Fn(&State) -> impl Into<Element>`.
* Builder methods: `.title(Fn(&State) -> String)`, `.theme(Fn(&State) -> impl Into<Option<Theme>>)`,
  `.subscription(Fn(&State) -> Subscription<M>)`, `.window(window::Settings)`, `.settings(iced::Settings)`,
  `.default_font(Font)` and `.run() -> iced::Result` (all compiled).

**Settings:**

* `iced::Settings { id, fonts, default_font, default_text_size: Pixels, antialiasing, vsync }` (`iced_core/src/settings.rs`).
* `window::Settings { size, maximized, fullscreen, position, min_size, max_size, visible, resizable, closeable,
  minimizable, decorations, transparent, blur, level, icon, platform_specific, exit_on_close_request }`.
* `window::settings::PlatformSpecific { application_id: String, override_redirect: bool }` (`settings/linux.rs`).

**app_id path:** `iced_winit/src/conversion.rs:150–160` calls `WindowAttributesExtWayland::with_name(app_id, app_id)`,
and `winit/src/platform_impl/linux/wayland/window/mod.rs:127–130` then calls `xdg_toplevel.set_app_id`.

**Decorations:** winit asks for server-side decorations when `decorations: true`
(`wayland/window/state.rs:991–995`). Skarn's xdg-decoration handler answers `ServerSide`, so Skarn draws the titlebar.

**Tasks** (`iced_runtime/src/task.rs`):

* `Task::none`, `done`, `perform(future, f)` and `run(stream, f)`.
* `batch`, `then`, `chain` and `abortable() -> (Task, task::Handle)`.
* `iced::exit()` (compiled; `run()` then returns normally).

**Widget operations** (`iced::widget::operation`, from `iced_runtime/src/widget/operation.rs`):

* `focus(id)`, `is_focused(id) -> Task<bool>`, `select_all(id)`, `select_range(id, start, end)` (grapheme indices)
  and `move_cursor_to_end(id)`.
* `scroll_to(id, AbsoluteOffset { x: Option<f32>, y: Option<f32> })`, `scroll_by(id, AbsoluteOffset { x, y })`
  and `snap_to(id, RelativeOffset)` (compiled and run).

**Subscriptions:**

* `iced::event::listen_with(fn(Event, event::Status, window::Id) -> Option<M>)` takes a **plain fn pointer**
  and sees both captured and ignored events (`iced_futures/src/event.rs:26`). Compiled.
* `iced::keyboard::listen()` sees ignored events only.
* `window::close_requests()`, `window::resize_events()` and `window::frames()`.
* `Subscription::map` statically requires a zero-sized, non-capturing closure (`subscription.rs:282–290`).

**Keyboard:**

* `keyboard::Event::KeyPressed { key, modified_key, physical_key, location, modifiers, text: Option<SmolStr>, repeat }`
  (`iced_core/src/keyboard/event.rs`).
* `Key::to_latin(physical) -> Option<char>` gives layout-independent shortcuts, the same idea as Skarn's
  binding matching.
* `Modifiers::{control, shift, alt, logo, command}`.

**What a focused `text_input` captures** (`iced_widget/src/text_input.rs:901–1245`):

* Captured: printable text, Ctrl+A/C/X/V, Enter (only when `on_submit` is set), Backspace, Delete, Home/End,
  Left/Right and **Escape** (it unfocuses the input).
* **Not captured:** Up/Down/PageUp/PageDown/Tab and Ctrl+L/Ctrl+H. A Ctrl+letter's control-character `text`
  is filtered out.
* There is **no automatic Tab traversal** in 0.14.

**Widgets** (0.14 signatures):

* `text_input(placeholder, value).id(..).on_input(..).on_submit(..)`.
* `checkbox(is_checked).label(..).on_toggle(..)`. The label moved to a method in 0.14.
* `pick_list(options: impl Borrow<[T]>, selected: Option<V>, on_selected)` where
  `T: ToString + PartialEq + Clone`.
* `scrollable(..).id(..).on_scroll(Fn(Viewport))`, where `Viewport::{absolute_offset, bounds, content_bounds}`.
  Also `.horizontal()`, `.anchor_right()` and `scrollable::Scrollbar::hidden()`.
* `keyed_column(iter<(K: Copy + PartialEq, Element)>)`.
* `mouse_area(..).on_press/on_enter/on_exit/on_double_click/interaction`.
* `button(..).style(button::{primary, secondary, text, danger, subtle, background})`.
* `container(..).style(Fn(&Theme) -> container::Style).clip(true)`.
* `svg(svg::Handle::{from_path, from_memory}).style(|_, _| svg::Style { color })`, which recolours symbolic icons.
* `image(image::Handle::from_path)`, `Space::new().width(..).height(..)`, `stack![..]`, `pin(..).x(..).y(..)`,
  `opaque(..)`, `center(..)`.
* `text(..).wrapping(text::Wrapping::None)`. **There is no ellipsis support in 0.14.**
* `table` exists but is neither virtualised nor row-selectable, so it is not used.

**`mouse_area` has a wrinkle:** it runs its child first and returns if the child captured the event
(`mouse_area.rs` `update`). A `button` inside a `mouse_area` therefore swallows double-clicks. Rows are built as
`mouse_area(container(..))` instead, with double-clicks detected in the model (D12).

**`scrollable`** only publishes `on_scroll` when the content is larger than the viewport (`notify_viewport`,
`scrollable.rs:1586`). The virtualised row count therefore comes from the window height, never from the
viewport alone (§8.2).

**Renderer selection:** with both `wgpu` and `tiny-skia`, `iced_renderer::fallback::Compositor` tries wgpu first,
then tiny-skia, and `ICED_BACKEND` overrides the order (`iced_renderer/src/fallback.rs:268–330`).

**tiny-skia present path:** `iced_tiny_skia` computes damage but calls softbuffer's `buffer.present()`
(`window/compositor.rs:149–215`). That damages the whole wl_shm surface every frame.

**Event loop:** `iced_winit::run` calls `EventLoop::with_user_event().build().expect(..)` (`lib.rs:79`), which
**panics without a display**. The chooser therefore checks the environment before calling `run()` (§4.5).

**Theme and fonts:**

* `Theme::custom(name, Palette { background, text, primary, success, warning, danger })`,
  `Theme::custom_with_fn(name, palette, palette::Extended::generate)` and `theme.extended_palette()`.
* `iced::advanced::graphics::text::font_system()` is a `OnceLock` that builds a cosmic-text 0.15
  `FontSystem::new_with_fonts`. It loads the system fonts and sets the sans-serif family to "Open Sans",
  which is the same default Skarn's titlebar text gets (both use cosmic-text 0.15 with `Family::SansSerif`).

**iced_test 0.14.0:** `iced_test::simulator(element)`, with `.click(&str | String | widget::Id | Point)`,
`.typewrite(&str)`, `.tap_key(..)` and `.into_messages()`. It runs headless on the tiny-skia renderer; a test
with our feature set passed.

### 2.2 Other crates

| Crate | Version | API relied on / fact |
|-------|---------|----------------------|
| winit | 0.30.13 | Backend selection accepts `WAYLAND_SOCKET` without `WAYLAND_DISPLAY` (`platform_impl/linux/mod.rs:737–741`). |
| wayland-client | 0.31.15 | `Connection::connect_to_env` reads `WAYLAND_SOCKET`, **removes it from the environment** and sets CLOEXEC (`conn.rs:45–70`). **Verified end to end:** the prototype ran with only `WAYLAND_SOCKET`. |
| softbuffer | 0.4.8 | The wl_shm backend, pulled in by `iced_tiny_skia/wayland` with `wayland-dlopen`. |
| freedesktop-icons | 0.4.0 | `lookup(name).with_size(u16).with_scale(u16).with_theme(&str).with_cache().force_svg().find() -> Option<PathBuf>`. Measured: hits take 16–170 µs, **misses about 3.5 ms**. |
| glob | 0.3.4 | `Pattern::new`, and `Pattern::matches_with(&str, MatchOptions { case_sensitive, require_literal_separator, require_literal_leading_dot })`. Already in the tree (xdg-mime and others use it). |
| dirs | 6.0.0 | `home_dir`, `desktop_dir`, `document_dir`, `download_dir`, `picture_dir`, `audio_dir` and `video_dir` (these read `user-dirs.dirs` through dirs-sys 0.5). |
| chrono | 0.4.45 | With `default-features = false, features = ["clock", "std"]`: `DateTime<Local>::from(SystemTime)` and `.format(..)`. For tests, `FixedOffset`. |
| unicode-segmentation | 1.13 | Grapheme counts for `select_range`. Already a transitive dependency of iced. |
| xdg-mime | 0.4.0 | **Rejected.** `lookup_mime_type_for_file_name` loops over every glob (`glob.rs:282`), measured at 21 µs per name. |
| smithay | 0.7.0 | `wayland::xdg_foreign::XdgForeignState` keeps `exported: HashMap<XdgForeignHandle, ExportedState>` private, and `XdgForeignHandle` is private (`xdg_foreign/mod.rs:52–100`), so a handle can **not** be looked up. `XdgToplevelSurfaceData` → `role.parent` is public and settable (`handlers.rs:196–203`), so an in-tree port can do exactly what Smithay does. |

---

## 3. Renderer choice (measured)

The prototype is a release build (fat LTO, `strip`) of a 900×600 window with a text input, a virtualised list,
a pick list, a checkbox, buttons and an SVG icon. The prewarmed font system uses the machine's full font set.
It ran on the KWin Wayland session currently on this machine.

| Build | Binary | Process start → 2nd frame | Total wall time (spawn → exit) |
|-------|--------|---------------------------|--------------------------------|
| tiny-skia only (chosen) | **7.1 MB** | **31–35 ms** | 36–40 ms |
| wgpu + tiny-skia fallback (wgpu used) | 11 MB | 158–273 ms | 204–321 ms |
| tiny-skia via `WAYLAND_SOCKET` only | 7.1 MB | 40 ms | n/a |

Other measurements:

* **Scrolling:** 4,794 entries (`/usr/lib`), scrolled 1.5 rows per frame for 240 frames. It stayed at the
  compositor's frame pacing (about 4.3 ms per frame), so the CPU render cost is below that.
* **MIME database:** loading takes about 1 ms. Name lookups cost 21 µs each with xdg-mime, which is why D7 exists.

**Why tiny-skia:**

* Startup is about 5× faster.
* The binary is 4 MB smaller.
* Nothing in the dialog depends on the Vulkan ICD, WSI or explicit-sync behaviour: NVIDIA's ICD alone accounts
  for most of the wgpu time.
* A file dialog has no GPU workload worth the cost.

The one downside is that each frame is a full wl_shm upload in Skarn (§18, R2).

**Opt-in GPU:** `[features] gpu = ["iced/wgpu"]` gives the fallback compositor (wgpu first), and `ICED_BACKEND`
still picks. It is **off by default** and not built by the workspace.

---

## 4. Process model and IPC contract (v1)

### 4.1 Spawn contract (the portal's side)

* **Binary lookup:** `$SKARN_FILE_CHOOSER` if set, else `<dir of the portal's current_exe>/skarn-file-chooser`,
  else `/usr/lib/skarn/skarn-file-chooser`, else `PATH`. The portal designer owns this; it is only a recommendation.
* **argv:** `skarn-file-chooser` with no arguments. The request always comes on stdin.
* **stdin:** a pipe. The portal writes the complete request JSON (UTF-8, at most 4 MiB) and **closes** it.
* **stdout:** a pipe. The chooser writes **exactly one line**: compact JSON terminated by `\n`. Nothing else is
  ever written to stdout.
* **stderr:** inherited, or piped and re-logged by the portal. The chooser logs there with `tracing`
  (`RUST_LOG`, default `warn,skarn_file_chooser=info`).
* **Wayland:**
  * **Preferred:** the dialog end of a socketpair on **fd 3**, `WAYLAND_SOCKET=3` and `WAYLAND_DISPLAY`
    *removed* from the environment, so nothing in the child can open a second, non-dialog connection by accident.
    To pass the fd, the portal `dup2`s it to 3 in `pre_exec`, which clears CLOEXEC.
  * **Fallback:** when `skarn_portal_v1` or `create_dialog_client` is unavailable (the portal run by hand, or an
    older Skarn), the portal inherits `WAYLAND_DISPLAY`. The dialog then works but is only centred on the
    output under the pointer.
* **Other process settings:** cwd `$HOME`. The environment otherwise comes from the portal (`XDG_*`, `HOME`, `LANG`,
  `RUST_LOG`). The child runs in its own process group (`process_group(0)`) so signals target only it.
* **Concurrency:** one child per request, and several can run at once; they share only the state file (§12).

### 4.2 Request (stdin)

The Rust types live in `file-chooser/src/ipc.rs` and are exported by the library target. The portal builds
exactly these values.

```rust
pub const IPC_VERSION: u32 = 1;

/// D-Bus `(sa(us))`: (user-visible name, [(0 = glob | 1 = MIME type, pattern)]).
pub type Filter = (String, Vec<(u32, String)>);
/// D-Bus `(ssa(ss)s)`: (id, label, [(option id, option label)], initial option id or "").
pub type Choice = (String, String, Vec<(String, String)>, String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind { OpenFile, SaveFile, SaveFiles }

/// A D-Bus `ay` path/name without its trailing NUL: a JSON string when it is UTF-8,
/// else a JSON array of byte values. Deserialises from either.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FsPath { Utf8(String), Bytes(Vec<u8>) }

impl FsPath {
    /// Strips one trailing NUL (the frontend's `g_variant_new_bytestring` adds it).
    pub fn from_dbus(bytes: Vec<u8>) -> FsPath;
    pub fn to_os_string(&self) -> std::ffi::OsString;   // OsStr::from_bytes, lossless
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub accept_label: Option<String>,
    pub modal: Option<bool>,                 // accepted and ignored: modality is Skarn's job (§5)
    pub multiple: Option<bool>,              // open_file only
    pub directory: Option<bool>,             // open_file only
    pub filters: Option<Vec<Filter>>,        // open_file, save_file
    pub current_filter: Option<Filter>,      // open_file, save_file
    pub choices: Option<Vec<Choice>>,
    pub current_name: Option<String>,        // save_file (save_files: ignored, as in GTK)
    pub current_folder: Option<FsPath>,
    pub current_file: Option<FsPath>,        // save_file
    pub files: Option<Vec<FsPath>>,          // save_files
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Context {
    /// App id of the window named by parent_window, from skarn_portal_dialog_v1.parent
    /// (X11: WM_CLASS class). Used to key per-app memory when `app_id` is empty (host apps).
    pub parent_app_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub version: u32,                        // must be 1
    pub kind: RequestKind,
    #[serde(default)] pub handle: String,    // the impl Request object path; logging only
    #[serde(default)] pub app_id: String,    // "" for host (unsandboxed) apps
    #[serde(default)] pub parent_window: String, // logging only; Skarn already has it (§5)
    #[serde(default)] pub title: String,
    #[serde(default)] pub options: Options,
    #[serde(default)] pub context: Context,
}
```

**Mapping rules for the portal:**

* Each vardict key keeps its name.
* The D-Bus types map as follows:

  | D-Bus | JSON |
  |-------|------|
  | `s` | string |
  | `b` | bool |
  | `as` | array of strings |
  | `(…)` | array in field order |
  | `a(…)` | array of arrays |
  | `u` | number |
  | `ay` | `FsPath` |
  | `aay` | array of `FsPath` |

* A vardict key the portal does not know is **dropped** (it cannot be typed).
* The chooser ignores JSON fields it does not know (no `deny_unknown_fields`), so newer portals keep working
  with older choosers.

An example `open_file` request (pretty-printed here; any JSON formatting is accepted):

```json
{
  "version": 1,
  "kind": "open_file",
  "handle": "/org/freedesktop/portal/desktop/request/1_73/gtk3829",
  "app_id": "",
  "parent_window": "wayland:Rj9sWb5cQ2zhH3X1k0aB8dLmNpQrStUv",
  "title": "Open Images",
  "options": {
    "accept_label": "_Open",
    "modal": true,
    "multiple": true,
    "filters": [
      ["Images", [[0, "*.png"], [0, "*.[jJ][pP][gG]"], [1, "image/*"]]],
      ["All files", [[0, "*"]]]
    ],
    "current_filter": ["Images", [[0, "*.png"], [0, "*.[jJ][pP][gG]"], [1, "image/*"]]],
    "choices": [
      ["encoding", "Encoding", [["utf8", "Unicode (UTF-8)"], ["latin15", "Western"]], "latin15"],
      ["reencode", "Reencode", [], "false"]
    ],
    "current_folder": "/mnt/HDD/Pictures"
  },
  "context": { "parent_app_id": "org.gnome.Loupe" }
}
```

A `save_files` request with a non-UTF-8 name:

```json
{"version":1,"kind":"save_files","title":"Export","options":{"current_folder":"/home/u","files":["report.pdf",[100,97,116,97,255,46,98,105,110]]}}
```

The minimal valid request is `{"version":1,"kind":"open_file"}`.

**Sanitising** happens in `ipc::Request::sanitize(self) -> (Request, Vec<Warning>)`. Oversized values are clamped
and logged, never fatal; only a JSON syntax or type error or a wrong `version` is fatal.

| Field | Limit |
|-------|-------|
| stdin | at most 4 MiB |
| `title` | at most 512 bytes (cut at a char boundary) |
| `accept_label` | at most 128 bytes |
| filters | at most 128 |
| patterns per filter | at most 256 |
| pattern | at most 256 bytes |
| filter name | at most 256 bytes |
| choices | at most 32 |
| options per choice | at most 256 |
| labels | at most 256 bytes |
| `current_name` | at most 1024 bytes |
| paths | at most 4096 bytes |
| `files` | at most 10,000 names, each at most 255 bytes |

Beyond the size limits:

* **Display strings** (title, labels, filter and choice names) have C0/C1 controls and bidi overrides
  (U+202A–202E, U+2066–2069) replaced with U+FFFD.
* **Ids and file names** are never rewritten. A `files` name containing `/`, or equal to `.` or `..`, is replaced
  by its last path component; if that is empty, the whole request fails with response 2 (`"invalid file name"`).
  The frontend already rejects such names.
* **Empty patterns** and unknown pattern types (not 0 or 1) are dropped.

### 4.3 Response (stdout, one line)

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub version: u32,                         // 1
    pub response: u32,                        // 0 success, 1 cancelled by the user, 2 other/error
    #[serde(default, skip_serializing_if = "Results::is_empty")]
    pub results: Results,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,                // response 2 only; for the portal's log
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Results {
    #[serde(skip_serializing_if = "Option::is_none")] pub uris: Option<Vec<String>>,              // `as`, file:// only
    #[serde(skip_serializing_if = "Option::is_none")] pub choices: Option<Vec<(String, String)>>, // `a(ss)`
    #[serde(skip_serializing_if = "Option::is_none")] pub current_filter: Option<Filter>,         // `(sa(us))`
    #[serde(skip_serializing_if = "Option::is_none")] pub writable: Option<bool>,                 // `b`, open_file only
}
```

* `response` is the D-Bus `u` reply as is. `results` become the `a{sv}` with the same keys.
* The portal emits exactly the keys that are present. For response 1 or 2 it replies with an empty `a{sv}`
  (the frontend adds `uris: []` itself).
* The chooser guarantees:
  * **URIs:** every URI starts with `file:///` and is percent-encoded from the raw bytes (§11.8).
  * **URI count:** `open_file` returns 1..n URIs (exactly 1 unless `multiple`). `save_file` returns exactly 1.
    `save_files` returns exactly `files.len()`, in the same order.
  * **`choices`** is present iff the request had choices; every id appears once, in request order.
  * **`current_filter`** is present iff `filters` or `current_filter` was given. It is the selected filter tuple
    **byte-for-byte as received**, so the frontend's equality check holds.
  * **`writable`** is present for `open_file` success only: `true` unless the user ticked "Open read-only".

Examples:

```json
{"version":1,"response":0,"results":{"uris":["file:///mnt/HDD/Pictures/a%20b.png"],"choices":[["encoding","utf8"],["reencode","true"]],"current_filter":["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]],"writable":true}}
{"version":1,"response":1}
{"version":1,"response":2,"error":"invalid request: missing field `kind` at line 1 column 14"}
```

### 4.4 Exit codes

| Code | Meaning | stdout |
|------|---------|--------|
| 0 | A response line was written (response 0, 1 or 2) | 1 line |
| 1 | The request was unreadable or invalid (JSON, type, version or fatal sanitising error) | 1 line, response 2 with `error` (best effort) |
| 2 | The UI could not start: no `WAYLAND_SOCKET`/`WAYLAND_DISPLAY`, or `iced::Error` (window or renderer creation) | 1 line, response 2 |
| 3 | stdout could not be written (the portal died, EPIPE) | none |
| 101 | Panic. The panic hook writes a response-2 line first if none was written yet (the process unwinds; `panic = "abort"` cannot be set per package in a workspace) | usually 1 line |
| killed by a signal | `Request.Close` → SIGTERM from the portal (default action, no handler installed) | none |

**Portal rule:** the **first complete line wins**. Only when EOF arrives without a line does the exit status or
signal matter, and then the reply is response 2. The portal may reply as soon as the line arrives; it still reaps
the child. SIGTERM is followed by SIGKILL after 2 s.

### 4.5 Lifecycle inside the chooser

1. `main` records a start `Instant` and initialises tracing to stderr.
2. It installs the panic hook, which writes a response-2 line if `RESPONDED` (an `AtomicBool`) is false.
3. It spawns the **font prewarm** thread: `let _ = iced::advanced::graphics::text::font_system();`. Loading the
   system fonts then overlaps with the Wayland connection and window creation.
4. It reads stdin to EOF (at most 4 MiB), then parses and sanitises the request, answering with exit code 1 on failure.
5. It checks that `WAYLAND_SOCKET` or `WAYLAND_DISPLAY` is set, answering with exit code 2 if not. Without this
   check iced's event loop panics.
6. It loads the theme (the config TOML, about 1 ms), the state file (about 0.1 ms) and the MIME database
   (our reader, about 1–2 ms).
7. It resolves the initial folder (§9.1) and **starts the first directory scan before the window exists**, so the
   list is usually complete by the first frame. The scan's receiver is moved into `Init`.
8. It runs `iced::application(..)` with `exit_on_close_request: false`.
9. Every finish path goes through `app::finish(response)`:
   1. write the line and flush (a failure sets exit code 3);
   2. set `RESPONDED`;
   3. persist the state (best effort, bounded by a 200 ms flock timeout);
   4. `iced::exit()`.
10. After `run()` returns: if `RESPONDED` is still false (for example `run` returned `Err`), write a response-2
    line with exit code 2; otherwise exit 0 (or 3).

### 4.6 Standalone use

For testing, and for the portal's own tests:

* `skarn-file-chooser [--request FILE|-] [--check] [--version]`.
* `--check` parses and sanitises the request, prints the normalised request to stderr and answers
  `{"version":1,"response":1}` **without opening a window**. The portal's CI uses it to test the spawn and
  pipe plumbing.
* `echo '{"version":1,"kind":"save_file","options":{"current_name":"x.txt"}}' | skarn-file-chooser` shows a real dialog.

---

## 5. Compositor integration (what the chooser needs from Skarn)

### 5.1 Already present in Skarn

* **Server-side decorations:** the xdg-decoration handler (`src/shell.rs`) always uses ServerSide, so the chooser
  gets Skarn's titlebar in the configured colours. The close button sends `xdg_toplevel.close`, which winit turns
  into `CloseRequested` and iced into `window::close_requests()`. The chooser treats that as Cancel.
* **Focus on map:** `new_toplevel` (`src/shell.rs:1028`) sets `awaiting_focus`, and the first-commit path focuses
  the window (`src/shell.rs:1333`). No xdg-activation token is needed.
* **Default placement:** the first commit calls `centre_window(&window, None)` (`src/shell.rs:1330`,
  `centre_window` at `:553`, `placement_output` at `:543`), which centres the window on the output under the
  pointer. This is the fallback when there is no parent.
* **HiDPI:** `wp_fractional_scale_v1` and viewporter; winit renders the softbuffer at physical size.
* **Titlebar icon:** comes from `skarn-file-chooser.desktop` through `decor/icons.rs` `load_for_app_id`. We ship
  the `.desktop` file (WP FC-10).

### 5.2 Additions to `skarn_portal_v1` (for the protocol owner to merge)

```xml
<!-- in <interface name="skarn_portal_v1">: -->
<request name="create_dialog_client">
  <description summary="add a portal dialog process as a Wayland client">
    Adds the given socket as a new client of the compositor, exactly as if it had connected
    to the display socket, except that every xdg_toplevel it creates is a dialog of the
    window named by parent_window. The fd must be the compositor's end of a connected
    AF_UNIX SOCK_STREAM socket; the portal hands the other end to the dialog process as
    WAYLAND_SOCKET. The new client is NOT privileged: it cannot bind skarn_portal_v1.

    parent_window uses the xdg-desktop-portal window identifier syntax: "wayland:HANDLE"
    (a zxdg_exporter_v2 handle), "x11:XID" (hexadecimal X11 window id, without 0x) or ""
    for none. The compositor answers with exactly one skarn_portal_dialog_v1.parent event.
  </description>
  <arg name="id" type="new_id" interface="skarn_portal_dialog_v1"/>
  <arg name="socket" type="fd"/>
  <arg name="parent_window" type="string"/>
  <arg name="flags" type="uint" enum="skarn_portal_dialog_v1.flags"/>
</request>
<!-- and in skarn_portal_v1's <enum name="error">: -->
<entry name="invalid_dialog_socket" value="N" summary="the fd is not a connected AF_UNIX stream socket"/>

<interface name="skarn_portal_dialog_v1" version="1">
  <description summary="a dialog client created by the portal">
    Lives as long as the portal wants the association. Destroying it forgets the parent
    relationship; it does not disconnect the client, which goes away when its process exits.
  </description>
  <enum name="flags" bitfield="true">
    <entry name="modal" value="1" summary="the parent cannot take the keyboard focus while a toplevel of this client is mapped"/>
  </enum>
  <event name="parent">
    <description summary="the parent the compositor resolved">Sent exactly once, right after creation.</description>
    <arg name="found" type="uint" summary="1 if parent_window named a live window, else 0"/>
    <arg name="app_id" type="string" summary="the parent's app id (X11: WM_CLASS class, else instance); empty if unknown"/>
  </event>
  <request name="destroy" type="destructor"/>
</interface>
```

The portal passes `parent.app_id` on as `context.parent_app_id`. If the screencast or global-shortcuts designers
also need the parent's app id, they can reuse the same resolver (§5.4).

### 5.3 Skarn's behaviour for dialog clients (WP C-2)

**Accepting the client:**

* `Skarn` gets a `dialogs: HashMap<ClientId, DialogInfo { parent: Option<Window>, modal: bool, resource: SkarnPortalDialogV1 }>`.
* `create_dialog_client` checks the fd with `rustix::net::sockopt::socket_type == Stream` plus a
  `getsockname` family check, and raises `invalid_dialog_socket` otherwise.
* It then calls `display_handle.insert_client(UnixStream::from(fd), Arc::new(ClientState::default()))`, the same
  call as `src/state.rs:441`, records the `ClientId`, resolves the parent (§5.4) and sends `parent`.
* Entries are removed when the resource is destroyed, and by the per-loop cleanup once the client is gone.
* `ClientState` (`src/state.rs:98`) stays unprivileged; the privilege check that guards `skarn_portal_v1` must
  not match dialog clients.

**Placement:**

* In `new_toplevel` (`src/shell.rs:1028`), if the surface's client is in `dialogs`, the dialog's parent and modal
  flag are copied into the window's `WindowState` (`src/shell.rs:90`) as `dialog_of: Option<(Window, bool)>`.
* At the first commit, if `dialog_of` is set and the parent is alive and mapped, the first-commit placement
  (`src/shell.rs:1330`) calls a new `centre_over(&window, parent_frame, work_area)` instead of
  `centre_window(&window, None)`:
  * `parent_frame` comes from `window_frame(parent)` (`src/decor/mod.rs:986`), and the work area is the
    parent's output's (`Skarn::work_area`).
  * The dialog frame's centre is placed at the parent frame's centre, then clamped into the work area.
    `centre_window`'s `(area - size).max(0)/2` cannot be reused for this, because it pins a dialog larger than
    its parent to the parent's top-left corner.
  * `configure_x11_from_space` does not apply, since the dialog is always Wayland.

**Stacking and modality** (`focus_window`, `src/state.rs:673`):

* After `raise_element(window)`, it raises every window whose `dialog_of.0 == window`.
* If one of them is modal and mapped, it gives the keyboard focus to the topmost such dialog instead of `window`.
* Clicking a modal dialog's parent therefore raises both and keeps the keys in the dialog.
* Pointer events still reach the parent (minimal modality, like most compositors).
* `refocus_topmost` (`:708`) needs no change.

**Fullscreen parent:**

* The fullscreen render branch (`src/backend/render_elements.rs:428`) draws only the fullscreen window and the
  overlay layer, so a dialog of a fullscreen game or browser would be invisible behind it.
* That branch must also draw `dialogs_of(fullscreen window)` above the window and below the overlay layer.
  Direct scanout of the fullscreen window is lost while the dialog is open, which is acceptable.
* The same list goes into `pointer_target` / `layer_target` so the dialog receives input.

**Other cases:**

* **Parent goes away:** `dialog_of` holds a `Window` clone; the check is `parent.alive()`. The dialog stays where
  it is. The frontend will `Close` the request, and the portal SIGTERMs the chooser.
* **No parent** (an empty or unresolvable `parent_window`): the current behaviour, centred on the output under
  the pointer, with no stacking link. `modal` still applies to nothing.

### 5.4 Parent resolution (WP C-1 + C-2)

* **`wayland:HANDLE`:** needs Skarn's **in-tree xdg-foreign-v2** (`src/foreign.rs`), a port of
  `smithay-0.7.0/src/wayland/xdg_foreign/{mod.rs,handlers.rs}` (MIT) that adds
  `XdgForeign::lookup(&self, handle: &str) -> Option<WlSurface>`.
  * Parenting still goes through `XdgToplevelSurfaceData::parent` plus `XdgShellHandler::parent_changed`,
    exactly as Smithay does.
  * The Window is the one in `space.elements()` (or `minimized`) whose `toplevel().wl_surface()` is that surface.
  * GTK 3/4, Qt 6, Firefox and Chromium all export through `zxdg_exporter_v2`. When Skarn does not advertise it,
    they send `""`, so the feature degrades to "centred on the pointer's output" instead of failing.
* **`x11:XID`:** parse the hex as a `u32`, then find the window whose X11 surface has `window_id() == xid`. Add
  `window::x11_window_id(&Window) -> Option<u32>` to `src/window.rs`, which is the module that owns
  xdg-vs-X11 matching per ARCHITECTURE.md.
* **`app_id`:** `window::app_id(&parent)` (`src/window.rs:121`).
* **API:** `Skarn::resolve_parent_window(&self, id: &str) -> Option<Window>` goes in the protocol owner's
  `src/portal/` module so the screencast and global-shortcuts pickers can use it too.

### 5.5 Fallbacks

* **No dialog protocol** (the portal on another compositor, or an older Skarn): `WAYLAND_DISPLAY`, no parent,
  centred on the pointer's output.
* **Chooser run by hand:** the same.
* **Chooser crashes:** the portal gets EOF and replies response 2. Skarn removes the dialog entry when the portal
  destroys `skarn_portal_dialog_v1`.

---

## 6. Crate layout

`file-chooser/Cargo.toml`:

```toml
[package]
name = "skarn-file-chooser"
version = "0.1.0"
edition = "2021"
rust-version = "1.88"            # iced 0.14
license = "GPL-3.0-or-later"
publish = false
description = "File chooser dialog for xdg-desktop-portal-skarn (iced)."

[lib]
path = "src/lib.rs"              # `pub mod ipc;` only: serde types shared with the portal

[[bin]]
name = "skarn-file-chooser"
path = "src/main.rs"
required-features = ["ui"]

[features]
default = ["ui"]
ui = ["dep:iced", "dep:image", "dep:freedesktop-icons", "dep:glob", "dep:dirs", "dep:chrono",
      "dep:rustix", "dep:toml", "dep:tracing", "dep:tracing-subscriber", "dep:unicode-segmentation"]
gpu = ["ui", "iced/wgpu"]        # opt-in; tiny-skia stays as the fallback

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
iced = { version = "0.14", optional = true, default-features = false, features = [
    "tiny-skia", "wayland", "svg", "image-without-codecs", "advanced", "thread-pool", "crisp",
] }
image = { version = "0.25", optional = true, default-features = false, features = ["png"] }   # PNG icons only
freedesktop-icons = { version = "0.4", optional = true }
glob = { version = "0.3", optional = true }
dirs = { version = "6", optional = true }
chrono = { version = "0.4", optional = true, default-features = false, features = ["clock", "std"] }
rustix = { version = "1", optional = true, features = ["fs", "process"] }   # flock, access(W_OK)
toml = { version = "1", optional = true }
tracing = { version = "0.1", optional = true }
tracing-subscriber = { version = "0.3", optional = true, features = ["env-filter"] }
unicode-segmentation = { version = "1", optional = true }

[dev-dependencies]
iced_test = "0.14"
tempfile = "3"
```

* Excluded on purpose: `x11` (a Wayland-only compositor), `linux-theme-detection` (mundy/D-Bus; we set the theme),
  `wgpu`, `tokio`, `xdg-mime` and `mime_guess`.
* iced's `wayland` feature also enables `winit/wayland-csd-adwaita`. That cannot be turned off without losing
  Wayland; it is harmless because Skarn always grants SSD.
* The portal's dependency is
  `skarn-file-chooser = { path = "../file-chooser", default-features = false }`, which pulls in serde only.
  `lib.rs` must never reference a `ui` item, so feature unification in `cargo build --workspace` cannot change
  what the portal links.

**Root `Cargo.toml` changes** (with the workspace skeleton):

* `members += "file-chooser"`.
* `[profile.dev.package.iced_tiny_skia] opt-level = 3` and `[profile.dev.package.iced_graphics] opt-level = 3`.
  The existing `tiny-skia`, `cosmic-text`, `swash`, `resvg` and `png` overrides already cover the rest (Cargo
  applies them to every version), so a debug chooser is usable.
* The release profile (fat LTO, one codegen unit, `target-cpu=native` from `.cargo/config.toml`) applies as is.

**Source tree:**

```
file-chooser/
  Cargo.toml
  data/skarn-file-chooser.desktop      NoDisplay=true, Icon=system-file-manager (Skarn's titlebar icon)
  assets/folder.svg, file.svg, broken-link.svg, (≈1 KB each, own work, GPL-3.0-or-later) built-in fallbacks
  examples/requests/*.json             sample requests for manual testing
  src/
    lib.rs              pub mod ipc;
    ipc.rs              Request/Response/FsPath/Filter/Choice, sanitize(), limits, Response::write_line()
    main.rs             CLI, stdin/stdout, panic hook, env check, prewarm, runs app::run(init)
    uri.rs              path <-> file:// URI (GLib-compatible escaping), percent-decoding for bookmarks
    mime.rs             shared-mime-info reader: MimeDb { lookup(name), unalias, is_a, icon_names }
    places.rs           xdg user dirs, GTK bookmarks, /proc/self/mountinfo volumes, Home/Computer
    scan.rs             directory scan worker (std::thread + futures mpsc), completion lister
    icons.rs            icon theme detection, resolver worker thread, cache, built-in fallbacks
    theme.rs            Skarn [decorations] -> iced Theme, fonts, icon theme name, styles palette
    state_store.rs      persisted per-app memory (JSON, flock, atomic rename, LRU)
    model/
      mod.rs            Model, Mode, Effect, update entry points (pure; no iced types)
      entry.rs          Entry, EntryId, Kind, flags
      filter.rs         CompiledFilter (glob fast paths + mime), choice state
      sort.rs           natural compare, sort keys, sorted-batch merge
      selection.rs      cursor/anchor/set, key navigation, type-ahead
      path.rs           breadcrumbs, location parsing, lexical normalisation, completion prefix
      save.rs           save-target resolution, overwrite check, unique names, extension swap
      keys.rs           KeyPress/KeyCode/Mods/TextFocus (toolkit-independent input)
      fsprobe.rs        trait FsProbe (stat, dir_writable, mkdir) + RealFs; FakeFs in tests
      format.rs         sizes (SI, as g_format_size), dates (chrono, injectable now/offset)
    app.rs              iced glue: Message, boot/update/view/subscription/theme, Effect -> Task
    view/
      mod.rs            top-level layout (header, sidebar, list, footer, overlays)
      header.rs         back/forward/up, breadcrumbs, location entry + completion popup
      sidebar.rs        places sections
      list.rs           column header (sortable) + virtualised rows
      footer.rs         name entry, choices, filter pick list, hidden / read-only toggles, buttons
      overlays.rs       overwrite / conflict prompts, new-folder row, error banner
      style.rs          container/button/text styles derived from theme.rs
  tests/
    ipc.rs              golden request/response JSON, CLI --check spawn test
    model_sessions.rs   scripted interaction sessions against FakeFs
    view.rs             iced_test simulator tests
    fixtures/mime/…     a small shared-mime-info tree (globs2, aliases, subclasses, icons, generic-icons)
```

---

## 7. Internal architecture

### 7.1 Model and effects

`model::Model` is plain data plus pure methods. It never touches iced, threads or the network, and does I/O only
through `FsProbe`: a `stat` on accept, `access(W_OK)` and `mkdir`.

Every input is a method call that returns `Vec<Effect>`:

```rust
pub enum Mode {
    Open { multiple: bool, directory: bool },
    Save,
    SaveFiles { files: Vec<OsString> },
}

pub enum Effect {
    StartScan { dir: PathBuf, generation: u64 },           // app: cancel old worker, spawn scan::spawn
    ListCompletions { dir: PathBuf, generation: u64 },     // app: scan::spawn_names (names only, ≤ 2000)
    ResolveIcons(Vec<IconKey>),                            // app: send to icon worker (deduplicated)
    ScrollTo { y: f32 },                                   // app: operation::scroll_to(LIST, y)
    Focus(Field),                                          // app: operation::focus(id)
    Select(Field, usize, usize),                           // app: operation::select_range (graphemes)
    Finish(ipc::Response),                                 // app: finish() (§4.5 step 9)
}

pub enum Field { Name, Location, NewFolder }

impl Model {
    pub fn new(req: &ipc::Request, env: Env, persisted: &AppMemory) -> (Model, Vec<Effect>);
    pub fn key(&mut self, k: KeyPress, now: Instant) -> Vec<Effect>;
    pub fn row_pressed(&mut self, id: EntryId, now: Instant) -> Vec<Effect>;
    pub fn row_hovered(&mut self, id: Option<EntryId>);
    pub fn header_clicked(&mut self, col: SortColumn) -> Vec<Effect>;
    pub fn scan_batch(&mut self, gen: u64, batch: Vec<Entry>) -> Vec<Effect>;
    pub fn scan_done(&mut self, gen: u64, result: Result<(), ScanError>) -> Vec<Effect>;
    pub fn completions(&mut self, gen: u64, names: Vec<(OsString, bool /*dir*/)>) -> Vec<Effect>;
    pub fn navigate(&mut self, dir: PathBuf, how: NavKind) -> Vec<Effect>;   // place/crumb/back/fwd/up
    pub fn name_edited(&mut self, s: String) -> Vec<Effect>;
    pub fn location_edited(&mut self, s: String) -> Vec<Effect>;
    pub fn location_submitted(&mut self) -> Vec<Effect>;
    pub fn filter_picked(&mut self, idx: usize) -> Vec<Effect>;
    pub fn choice_picked(&mut self, choice: usize, option: usize);
    pub fn choice_toggled(&mut self, choice: usize, on: bool);
    pub fn set_hidden(&mut self, on: bool) -> Vec<Effect>;
    pub fn set_read_only(&mut self, on: bool);
    pub fn new_folder(&mut self) -> Vec<Effect>;            // opens the inline row
    pub fn new_folder_edited(&mut self, s: String);
    pub fn new_folder_submitted(&mut self) -> Vec<Effect>;  // FsProbe::mkdir; rescan; select it
    pub fn prompt_answer(&mut self, answer: PromptAnswer) -> Vec<Effect>;
    pub fn accept(&mut self) -> Vec<Effect>;                // Open/Save/Select button
    pub fn cancel(&mut self) -> Vec<Effect>;                // Cancel button, Esc chain end, CloseRequested
    pub fn scrolled(&mut self, y: f32, viewport_h: f32);
    pub fn resized(&mut self, w: f32, h: f32);
    pub fn memory(&self) -> AppMemory;                      // what state_store persists
    // read-only accessors for the view: rows(range), crumbs(), places(), footer state, …
}
```

`KeyPress` is toolkit-independent; `app.rs` converts iced's `keyboard::Event` into it:

```rust
pub struct KeyPress { pub key: KeyCode, pub mods: Mods, pub text: Option<String>, pub captured: bool, pub focus: TextFocus }
pub enum KeyCode { Up, Down, PageUp, PageDown, Home, End, Enter, Escape, Backspace, Tab, Space, F5, Char(char) /* to_latin, lowercased */, Other }
pub struct Mods { pub ctrl: bool, pub shift: bool, pub alt: bool, pub logo: bool }
pub enum TextFocus { None, Name, Location, NewFolder }
```

### 7.2 Threads

| Thread | Lifetime | Work |
|--------|----------|------|
| main (UI) | the process | winit event loop, iced update/view, tiny-skia rendering, model |
| iced executor (`thread-pool`, futures ThreadPool) | the process | polls the `Task::run` streams (channel receivers only, no blocking) |
| font prewarm | about 10–100 ms at startup | `font_system()` OnceLock init, which overlaps the Wayland connection |
| scan worker | one per navigation; the previous one is cancelled | `read_dir`, `lstat`/`stat`, `.hidden`, name→MIME (shared `Arc<MimeDb>`); sends `ScanEvent::{Batch(gen, Vec<Entry>), Done(gen, Result)}` over `futures::channel::mpsc::unbounded` |
| completion lister | per location edit, debounced 80 ms | names plus `d_type` of one directory, at most 2000 entries |
| icon worker | the process | theme detection (`gsettings`/kdeglobals, as `decor/icons.rs:145`), `freedesktop_icons::lookup` over the theme chain, cache; replies `IconResolved(IconKey, Option<IconHandle>)` |

**Cancellation:**

* Each scan has an `Arc<AtomicBool>` checked on every entry, and its `Task` is created with `.abortable()`; the
  model keeps the `task::Handle` and calls `abort()` on navigation.
* Every event carries a `generation` number, and the model drops stale ones. This is belt and braces, since an
  aborted stream can still have queued messages.
* A worker whose `unbounded_send` fails (the receiver dropped) exits.

**Why `std::thread` and not the executor:** the directory I/O blocks, possibly for seconds on an HDD
(`XDG_DOCUMENTS_DIR` and similar are on `/mnt/HDD` on this machine), so it must not occupy executor threads.

### 7.3 Messages (app.rs)

```rust
enum Message {
    Key(KeyEvent),                         // from event::listen_with(on_event); KeyEvent = iced key data + captured
    KeyWithFocus(KeyEvent, TextFocus),     // after the is_focused query (§10.2)
    Modifiers(keyboard::Modifiers),
    Scan(ScanEvent), Completions(u64, Vec<(OsString, bool)>), IconResolved(IconKey, Option<IconHandle>),
    RowPressed(EntryId), RowHovered(Option<EntryId>), HeaderClicked(SortColumn), ListScrolled(scrollable::Viewport),
    Place(usize), Crumb(usize), Back, Forward, Up,
    ToggleLocation, LocationEdited(String), LocationSubmitted, CompletionPicked(usize),
    NameEdited(String), NameSubmitted,
    FilterPicked(FilterItem), ChoicePicked(usize, ChoiceItem), ChoiceToggled(usize, bool),
    HiddenToggled(bool), ReadOnlyToggled(bool),
    NewFolder, NewFolderEdited(String), NewFolderSubmitted,
    Prompt(PromptAnswer), DismissBanner,
    Accept, Cancel, CloseRequested(window::Id), Resized(window::Id, Size),
}
```

**Subscriptions:**

```rust
Subscription::batch([
    event::listen_with(on_event),                          // fn(Event, Status, window::Id) -> Option<Message>
    window::close_requests().map(Message::CloseRequested),
    window::resize_events().map(|(id, s)| Message::Resized(id, s)),
])
```

`on_event` maps `KeyPressed` to `Message::Key(KeyEvent { key, modified_key, physical, modifiers, text, captured })`
and `ModifiersChanged` to `Message::Modifiers`. The modifiers matter for Ctrl/Shift-clicks, because `mouse_area`'s
`on_press` carries none.

### 7.4 State machine

```
Overlay (at most one): None | Location(LocationState) | NewFolder(String) | Prompt(Prompt) ; Banner is independent
Prompt = Overwrite { target: PathBuf } | SaveFilesConflict { dir, names: Vec<OsString>, conflicts: Vec<usize> }
Scan   = Loading { gen, since: Instant } | Ready | Failed(ScanError)

Browsing ──accept (save, target exists, is file)──────────────► Prompt(Overwrite)
Prompt(Overwrite) ──Replace/Enter──► Finish(0)     ──Cancel/Esc──► Browsing (name keeps focus)
Browsing ──accept (save_files, conflicts)──────────────────────► Prompt(SaveFilesConflict)
Prompt(SaveFilesConflict) ──Replace──► Finish(0, names as given)  ──Keep both──► Finish(0, unique names)  ──Cancel──► Browsing
Browsing ──Ctrl+L / '/' / '~' (not Save)────────────────────────► Location ──Esc──► Browsing
Browsing ──New folder───────────────────────────────────────────► NewFolder ──Enter (ok)──► Browsing + rescan + select
Any ──Esc (no overlay)──► Finish(1)      Any ──Cancel / CloseRequested──► Finish(1)
Finish(r) ──► app writes the line, persists memory, iced::exit()  (terminal; no further input handled)
```

---

## 8. User interface

### 8.1 Layout

The window defaults to 960×640 logical, with a minimum of 620×420. The remembered size is clamped to
[620×420, 4096×4096]. It is resizable; Wayland ignores position.

```
┌ Skarn titlebar (SSD): [icon] Open Images                                  [–][□][×] ┐
│ ◀  ▶  ▲   [⌂ Home] › [Pictures] › [2026]                          [+▭ New folder] │ header   44
│ ┌ Location: /mnt/HDD/Pictures/20|                                ┐               │ location 40 (Ctrl+L)
│ │  2026/   2025/   20th-anniversary.png                          │ completion popup (≤ 8 rows)
├──────────────┬──────────────────────────────────────────────────────────────────┤
│ PLACES       │ Name ▲                               Size        Modified      │ col header 28
│ ⌂ Home       │ ▭ Holidays                                       Yesterday 14:02 │ rows 28
│ ▭ Desktop    │ ▭ Screenshots                                    3 Sep          │
│ ▭ Documents  │ ▣ a b.png                            1.2 MB     09:15          │ (selected)
│ ⇩ Downloads  │ ▣ sunset.jpg                         4.7 MB     Wed 18:20      │
│ ▣ Pictures   │ ░ notes.txt   (filtered out: hidden, not dimmed)                │
│ ♫ Music      │ …  virtualised: only visible rows exist                          │
│ ▶ Videos     │                                                                  │
│ BOOKMARKS    │                                                                  │
│ ★ Projects   │                                                                  │
│ DEVICES      │                                                                  │
│ ⛁ HDD        │                                                                  │
│ ⛁ Computer   │  (error banner / "Loading…" row appear here)                      │
├──────────────┴──────────────────────────────────────────────────────────────────┤
│ Name: [ Untitled.txt                                        ]   (save only)      │ 40
│ Encoding [Unicode (UTF-8) ▾]  ☑ Reencode       [Images ▾]  ☐ Show hidden  ☐ Read-only │ 36
│                                                             [ Cancel ] [ Open ] │ 44
└──────────────────────────────────────────────────────────────────────────────────┘
```

Dimensions (logical px):

* padding 12, spacing 8
* sidebar 200 wide, place rows 32, section labels 24 (small caps, dim text)
* list header 28, rows 28 with a 20 px icon
* columns: name `Fill` (clipped, `Wrapping::None`), size 96 right-aligned, modified 150
* buttons 32 high
* the default button (Open/Save/Select) uses `button::primary`, and Cancel uses `button::secondary`

### 8.2 Components

**Header:**

* Back, forward and up buttons use the symbolic icons `go-previous`, `go-next` and `go-up`. They are disabled
  when unavailable.
* The breadcrumbs are a `scrollable(row![..]).horizontal().anchor_right()` with `Scrollbar::hidden()`, so the
  deepest crumbs stay visible.
* Each crumb is a `button::text`, and the current crumb is styled selected.
* The "New folder" button (`folder-new`) is hidden in `Open{directory: false}` when no filter applies. It is
  always shown in Save, SaveFiles and directory mode.

**Location entry:**

* A row under the header, shown by Ctrl+L or by typing `/` or `~` in the list. It does not exist in Save mode,
  where the name entry plays that role (§9.7).
* The completion popup is a `stack![body, pin(completions).x(..).y(HEADER+LOCATION)]` of at most 8 `button::text`
  rows. The highlighted row uses the primary weak colour.

**Sidebar:** a `scrollable(column)` in three sections: Places, Bookmarks and Devices (§11.6). An entry is
highlighted when `cwd == place.path`. Bookmarks whose target is missing are shown dimmed and disabled.

**List (virtualised):**

```rust
let total = model.view_len();
let first = (model.scroll_y / ROW_H).floor() as usize;
let rows_visible = (model.window_h / ROW_H).ceil() as usize + 2;    // from the WINDOW height, not the viewport (§2.1)
let start = first.saturating_sub(1).min(total);
let end = (start + rows_visible + 1).min(total);
let rows = keyed_column((start..end).map(|r| (model.entry_id(r), row_view(model, r))));
scrollable(column![Space::new().height(start as f32 * ROW_H), rows,
                   Space::new().height((total - end) as f32 * ROW_H)])
    .id(LIST).on_scroll(Message::ListScrolled).height(Fill)
```

* `keyed_column` keys each row by its `EntryId`, so a widget's hover and paragraph caches follow the file and
  are not reused for another one after scrolling. Text is not reshaped for rows that stay visible.
* A row is `mouse_area(container(row![icon, name, size, modified]).height(ROW_H).style(row_style(sel, hover, dim)))`
  with `.on_press(RowPressed(id))`, `.on_enter(RowHovered(Some(id)))`, `.on_exit(RowHovered(None))` and
  `.interaction(Pointer)`.
* The header row has three `button::text` cells with ▲/▼ on the sorted column.
* **Keeping the cursor visible:** when `row_y < scroll_y`, or `row_y + ROW_H > scroll_y + viewport_h`, the model
  emits `ScrollTo`. Here `viewport_h` is the last `Viewport::bounds().height`, and before any viewport has been
  seen it is `window_h - chrome`.
* **Loading:** a "Loading…" row appears when a scan has been running for more than 150 ms, which avoids flicker.
  Entries are shown as batches arrive.
* **Empty:** an empty folder shows "This folder is empty"; when everything is filtered out it shows
  "No files match the current filter".

**Footer:**

* The name entry (Save) is `text_input` id `NAME` with `on_submit(NameSubmitted)`.
* **Choices:** a boolean choice (empty options) is `checkbox(checked).label(label)`. Any other choice is
  `text(label)` followed by `pick_list(options, selected, ..)`, using a `ChoiceItem { id, label }` whose
  `Display` is the label.
* **Filter:** `pick_list(filters, active, FilterPicked)` with a `FilterItem { idx, name }`. It is shown iff there
  are filters.
* "Show hidden" and "Open read-only" are checkboxes. Read-only appears in Open mode only.
* Buttons: Cancel, then the default button with its label (§9.4) and an `on_press_maybe` (disabled when not
  applicable).

**Overlays:** `stack![body, opaque(center(card))]` for prompts, so input to the body is blocked. The error banner
is a dismissible `container` with `danger` colours above the list. The new-folder row is a `text_input` with id
`NEW_FOLDER` pinned as the first list row.

### 8.3 Theming (Skarn `[decorations]`, read leniently)

`theme.rs` reads `config_dir()/config.toml`, where `config_dir()` is `$XDG_CONFIG_HOME/skarn` if that is absolute,
else `~/.config/skarn`, the same rule as `src/config/mod.rs:427–439`.

* It parses the file as a `toml::Table` and reads **only** `decorations.*`.
* Any missing or invalid value falls back to the default below.
* Unknown keys are ignored. Skarn's own parser uses `deny_unknown_fields`, but the chooser must never refuse to
  start because of Skarn's config.
* Colours use the same syntax as `Rgba::parse` (`src/decor/image.rs:37`): `#rgb`, `#rgba`, `#rrggbb` or
  `#rrggbbaa`. The ≈25-line parser is duplicated rather than shared, because the root package is a binary.
* The defaults mirror `DecorationsConfig::default()` (`src/decor/mod.rs:134–152`). A unit test parses the repo's
  `config.example.toml` (`../config.example.toml` from `CARGO_MANIFEST_DIR`) and asserts that its
  `[decorations]` values equal the chooser's built-in defaults, so drift is caught.

| Skarn key (default) | Used for |
|---------------------|----------|
| `inactive_background` (#1e1e22) | `Palette.background`: window, list and footer background |
| `active_background` (#2b2b31) | sidebar, header, column header, cards (prompts), text-input background |
| `active_text` (#ececee) | `Palette.text` |
| `inactive_text` (#8c8c94) | dim text: sizes, dates, section labels, placeholders, filtered-out entries in directory mode |
| `active_border` (#4c5a78) | `Palette.primary`: selection, focus ring, default button |
| `inactive_border` (#26262c) | separators, input borders |
| `button_hover` (#ffffff28) | row and crumb hover overlay (alpha-blended over the background) |
| `close_hover` (#e0443e) | `Palette.danger`: error banner, "Replace" button |
| `font` ("" = cosmic-text sans-serif, i.e. "Open Sans" with fallback, the same as Skarn's titlebar) | `default_font`: `Font::with_name(Box::leak(name))` |
| `font_size` (13) | `default_text_size = clamp(font_size, 10, 24) + 1`, so the default is 14 |
| `icon_theme` ("" = detect) | the first theme in the icon chain (§11.7) |

`success` (#3fa35a) and `warning` (#d6a13a) are fixed. `Theme::custom_with_fn("skarn", palette, Extended::generate)`
decides dark or light from the background luminance, so a light Skarn palette gives a light dialog. The config is
not watched: the dialog lives for seconds.

### 8.4 Icons

| Use | Names tried, in order | Size |
|-----|-----------------------|------|
| Sidebar | `user-home`, `user-desktop`, `folder-documents`, `folder-download`, `folder-pictures`, `folder-music`, `folder-videos`, `user-bookmarks`, `drive-harddisk`, `drive-removable-media`, `folder-remote`, `drive-harddisk-system`/`computer`. Each tries its `-symbolic` variant first (recoloured with the text colour through `svg::Style { color }`), then the full-colour name | 18 |
| Toolbar | `go-previous-symbolic`, `go-next-symbolic`, `go-up-symbolic`, `folder-new-symbolic` | 16 |
| Folders | the xdg special-folder icon when the path equals a user dir, else `folder`; broken symlinks use `emblem-unreadable`, else the built-in `broken-link.svg` | 20 |
| Files | the MIME icon chain from `MimeDb::icon_names(mime)`: the `icons` file entry, then `media-subtype`, then `generic-icons`, then `media-x-generic`; then `text-x-generic`, then `unknown`, then the built-in `file.svg` | 20 |

Resolution happens on the icon worker, cached per `IconKey` (a name chain plus size).

* SVG results become `svg::Handle::from_path`, which tiny-skia rasterises per physical size so they stay crisp
  at fractional scales.
* PNG results become `image::Handle::from_path`. The lookup asks for `with_scale(ceil(scale))` so HiDPI themes
  get their @2x directories. The scale comes from `window::Event::Rescaled`, or from the first frame.
* Until an icon resolves, the row shows the built-in folder or file SVG (`svg::Handle::from_memory`), so there is
  never an empty gap.

---

## 9. Behaviour per mode

### 9.1 Initial folder, name and selection

**Initial folder**, first match wins:

1. The parent of `current_file` (SaveFile).
2. `current_folder` (if it is a directory).
3. The per-app memory `last_folder` (if it still is a directory).
4. `$HOME`.

The per-app key is `app_id` if non-empty, else `context.parent_app_id` if non-empty, else `""` (shared).

**Other initial state:**

* **SaveFile name:** the basename of `current_file` if given, else `current_name`, else `""` (GTK applies
  `current_file` last, so it wins). When `current_file` exists in the folder, it is selected and scrolled into view.
* **Save focus:** the name entry gets focus, and its stem (the text before the last `.`, or all of it when the
  name has no extension or starts with a single leading dot) is selected with `operation::select_range`, as GTK does.
* **Open/SaveFiles focus:** the list gets focus, with the cursor on the first row and nothing selected.

### 9.2 Filters

* `filters` non-empty: the pick list offers them. The initial filter is the one equal to `current_filter`,
  else the one with the same name, else the first.
* `filters` empty and `current_filter` given: that filter applies unconditionally and is shown as the only
  pick-list entry.
* Neither: no filter UI, and everything is shown.
* **Matching:** an entry matches if **any** pattern matches.
  * **Glob (type 0):** matched against the file name, case-sensitively as the spec says
    (`MatchOptions { case_sensitive: true, require_literal_separator: true, require_literal_leading_dot: false }`).
    Patterns of the form `*.<literal>` with no other metacharacter take an `ends_with` fast path.
  * **MIME (type 1):** `*`, `*/*` and `type/*` wildcards are allowed, and otherwise `MimeDb::is_a(entry_mime, pattern)`,
    which follows aliases and subclasses and includes the implicit `text/*` ⊂ `text/plain` and
    everything-but-`inode/*` ⊂ `application/octet-stream` rules.
  * Match results are memoised per `(filter, MimeId)`.
* **Directories are always shown,** and never filtered.
* **Hidden files:** in Open-files and Save modes, files that do not match are **hidden** (GTK behaviour). In
  directory mode and SaveFiles, files are shown dimmed and unselectable, for context, and filters do not apply.
* **Save mode extension swap:** when the user picks a different filter, the current name's extension is replaced
  with the new filter's first `*.<ext>` literal pattern, but only if the name's extension matched a glob of the
  previous filter. For example, `report.png` becomes `report.jpg` when switching from "PNG" to "JPEG". A name
  the user typed with another extension is left alone. Unit-tested.

### 9.3 Choices

The request's order is kept.

* **Boolean** (empty option list): the initial state is `"true"` → on, anything else → off. The result is
  `(id, "true"|"false")`.
* **List:** the initial option is the one whose id equals the 4th field, else the first. The result is
  `(id, option_id)`.

### 9.4 Accept rules and results

| Mode | Default button label (if no `accept_label`; mnemonic `_` removed, `__` → `_`) | Enabled when | On accept |
|------|------|------|------|
| Open, file | "Open" | at least one selected entry, or the cursor is on a directory | Only directories selected (or the cursor on a directory with nothing selected): navigate into the single directory; with several directories, into the cursor's. Otherwise return the selected **files** in list order and ignore directories. |
| Open, directory | "Select" | always | Return the selected directories (list order), else the cursor's directory if the user moved the cursor, else `cwd`. Enter or a double-click on a directory **navigates**, as in GTK. |
| Save | "Save" | name non-empty | Resolve the target (§9.5), check it, then `Finish` with a single URI. |
| SaveFiles | "Save" | always | The target directory is the single selected directory, else `cwd`. Check it is writable, check conflicts (§9.5), `Finish`. |

**Activation (Enter or double-click):**

| Target | Open mode | Save mode |
|--------|-----------|-----------|
| A directory | navigate into it | navigate into it |
| A file | accept | fill in the name, then accept (which may raise the overwrite prompt) |

**Results:**

* `choices` and `current_filter` as in §4.3.
* `writable = !read_only` (Open).
* The response is `0`.

### 9.5 Save target, overwrite and conflicts

**`save::resolve_target(cwd, name, home)`** is pure and unit-tested:

* A leading `~/` expands to home; an absolute name is used as is; anything else is relative to `cwd`.
* The path is normalised lexically, `..` included, without following symlinks (GTK behaviour).
* A trailing `/` means "a directory".

Then, through `FsProbe`:

| Target state | Result |
|--------------|--------|
| An existing directory | navigate into it and clear the name (GTK) |
| Parent missing | banner "The folder “…” does not exist" |
| Parent not writable (`rustix::fs::access(parent, W_OK)` fails) | banner "You cannot save here: permission denied" |
| An existing non-directory | `Prompt::Overwrite`: "A file named “x” already exists. Do you want to replace it?" with [Cancel] and a danger-styled [Replace]; **Enter = Replace** (the user has already pressed Save once; this is the one UX default the user may want changed, §18 questions); Esc = Cancel. If the file is not writable, the prompt says so and Replace is disabled. |
| Otherwise | `Finish` |

**SaveFiles:**

* `conflicts = files.filter(|n| exists(dir/n))`.
* If there are conflicts, `Prompt::SaveFilesConflict` lists up to 5 names ("and N more") and offers [Cancel],
  [Keep both] and [Replace].
* **Keep both** uses `save::unique_name(name, taken)`, which inserts ` (n)` before the extension:

  | Name | Becomes |
  |------|---------|
  | `a.txt` | `a (1).txt`, then `a (2).txt` |
  | `archive.tar.gz` (also `.tar.xz`, `.tar.bz2`, `.tar.zst`) | `archive (1).tar.gz` |
  | `.bashrc` | `.bashrc (1)` |
  | `noext` | `noext (1)` |

  "Taken" means existing on disk **or** already chosen for an earlier file in the same batch.
* The URIs come back in `files` order.

### 9.6 New folder

* The inline row starts with "New Folder", selected. Enter creates it.
* **Validation:** the name must be non-empty, contain no `/`, not be `.` or `..`, and not exist ("A folder with
  that name already exists").
* It is created with `FsProbe::mkdir` (`std::fs::create_dir`, never `create_dir_all`). An error goes to the banner.
* On success: rescan, then select the new folder and scroll to it, using `pending_select = Some(name)` which is
  applied when the scan reports it.

### 9.7 Location entry and completion

**`path::parse_location(input, cwd, home)`** handles:

* `~` and `~/…`;
* absolute paths;
* `file://` URIs (percent-decoded, so pasted URIs work);
* relative paths;
* lexical normalisation.

**On submit:**

| Input names | Result |
|-------------|--------|
| An existing directory | navigate |
| An existing file | Open: select and accept it. SaveFiles: navigate to its parent. |
| Missing | banner "No such file or folder" |
| Empty | hide the entry |

**Completion:**

* The input is split at the last `/` into `(dir, prefix)`. Once `dir` resolves, a `ListCompletions` runs, or the
  current listing is reused when `dir == cwd`.
* Candidates are names starting with `prefix`: case-sensitive matches first, then case-insensitive. Directories
  get a trailing `/`. Hidden names appear only when the prefix starts with `.` or "Show hidden" is on.
* They are sorted naturally, and at most 8 are shown.
* Keys:
  * **Tab** inserts the candidates' longest common prefix, or the single candidate.
  * **Up/Down** move the highlight.
  * **Enter** with a highlighted candidate inserts it; if it is a directory the entry stays open.
  * **Esc** closes the popup, and a second Esc hides the entry.

**In Save mode** the name entry offers the same completion when its text contains `/` or starts with `~`, and
Ctrl+L focuses it with everything selected.

### 9.8 Navigation, breadcrumbs and history

**Breadcrumbs** come from `path::crumbs(cwd, deepest, home, mounts)`:

* The root crumb is "⌂ Home" when the path is under `$HOME`, else the longest mount point's label (for example
  "HDD" for `/mnt/HDD`), else "Computer" (`/`).
* Components follow, up to `deepest`.
* `deepest` is kept while it still starts with `cwd`, so after going up the user can click back down (GTK).

**History:** back and forward stacks of `(dir, scroll_y, cursor name)`, capped at 64 each. Returning restores the
scroll position and cursor once the scan contains that name.

**Going up** (Backspace, Alt+Up or ▲) selects and reveals the child directory it came from.

---

## 10. Keyboard and focus

### 10.1 Key map

Shortcuts match `Key::to_latin(physical)`, so they work on any layout, like Skarn's bindings.

| Key | Condition | Action |
|-----|-----------|--------|
| Esc | always (also when captured by a text input) | close the prompt, else the completion popup, else the new-folder row, else hide the location entry, else **Cancel** |
| Enter | not captured | activate the cursor row (§9.4) |
| Enter | captured by name / location / new-folder input | handled by that input's `on_submit` message instead |
| Ctrl+L | always | show and focus the location entry with the path selected (Save: focus the name entry, select all) |
| Ctrl+H | always | toggle hidden files (persisted globally) |
| Alt+Up, Backspace (Backspace only when not captured) | list focus | parent directory |
| Alt+Left / Alt+Right | always | back / forward |
| Alt+Home | always | home |
| Up/Down, PageUp/PageDown, Home/End | TextFocus::None; Home/End only when not captured | move the cursor; Shift extends the range (`multiple`); in Save mode moving onto a file puts its name in the name entry (GTK) |
| Up/Down | TextFocus::Location, or Name with the completion open | move the completion highlight |
| Space | TextFocus::None, `multiple` | toggle the cursor row's selection |
| Ctrl+A | not captured, `multiple` | select all selectable rows |
| Ctrl+Shift+N | always (not in plain Open-files) | new folder |
| F5, Ctrl+R | always | rescan (keeps the selection by name) |
| Tab / Shift+Tab | TextFocus::Location or Name with candidates | complete |
| Tab / Shift+Tab | otherwise | cycle focus: Name (Save) ↔ list; Location ↔ list |
| `/` or `~` | list focus, not Save | open the location entry prefilled with that character |
| printable text | not captured, no Ctrl/Alt/Logo | **type-ahead** |

**Type-ahead:**

* The typed text builds a buffer; after 1 s idle it resets.
* It finds the first row at or after the cursor whose display name starts with the buffer (case-folded), wrapping
  around, and moves the cursor there.
* It does not select in `multiple` mode (GTK).

### 10.2 Knowing which input is focused

iced gives no focus events, so `app.rs` asks when it needs to:

* For every uncaptured `KeyPressed` whose action depends on focus (Up, Down, PageUp, PageDown, Space and Tab), it
  returns `operation::is_focused(NAME).then(move |n| operation::is_focused(LOCATION).map(move |l| KeyWithFocus(ev, focus(n, l))))`.
  Both operations run against the UI tree in the same loop turn.
* Every other key goes straight to `model.key(..)` with `TextFocus::None` or a focus inferred from `captured`.
* This avoids fragile bookkeeping: clicking into an input produces no message, and clicking a row or the sidebar
  unfocuses inputs automatically (`text_input.rs:725`).

---

## 11. Data sources

### 11.1 Directory scan (`scan.rs`)

```rust
pub struct Entry {
    pub id: EntryId,             // u32, unique per scan generation
    pub name: Box<OsStr>,        // raw bytes, used for URIs and fs calls
    pub display: Box<str>,       // to_string_lossy, bidi/control chars replaced
    pub sort_key: Box<str>,      // display lowercased (for natural compare and type-ahead)
    pub kind: Kind,              // Dir | File | Other (fifo/socket/device)
    pub size: u64, pub mtime: Option<SystemTime>,
    pub mime: MimeId,            // interned; inode/directory for Dir
    pub flags: EntryFlags,       // HIDDEN | SYMLINK | BROKEN | UNREADABLE
}
```

`scan::spawn(dir, show_hidden_irrelevant, mime: Arc<MimeDb>, gen, cancel) -> UnboundedReceiver<ScanEvent>`:

1. Read `dir/.hidden` (at most 64 KB, one name per line), the GTK/Nautilus convention.
2. `std::fs::read_dir(dir)`; on error send `Done(gen, Err(ScanError::from(io)))` with the variants
   `PermissionDenied | NotFound | NotADirectory | Other(String)`.
3. For each entry:
   * `file_type()` (`d_type`, usually no syscall), then `metadata()` (`fstatat` without following links) for
     size and mtime.
   * For symlinks, `fs::metadata(path)` (follows links) supplies the kind, size and mtime of the target.
     Failure means `BROKEN`; the entry is shown and can be selected in Open (the app gets ENOENT itself), but it
     cannot be navigated into.
   * An entry whose metadata fails is still shown with unknown size and mtime and `UNREADABLE` set.
4. `HIDDEN` is set for names starting with `.`, names ending with `~`, and names in `.hidden`. The model filters
   by `show_hidden`, so toggling needs no rescan.
5. Entries are batched: 256 entries, or 30 ms since the last send, whichever comes first. The final
   `Done(gen, Ok)` follows.
6. MIME for files is `mime.lookup(name)` (name only, no content sniffing, about 0.3 µs per name); directories get
   `inode/directory`.

**Model side:**

* Each batch is sorted on arrival, then **merged** into the sorted view in O(n), instead of re-sorting 100k
  entries per batch.
* The filter and hidden predicates are applied during the merge.
* The selection and cursor are stored by `EntryId` and re-mapped when the view changes.

### 11.2 Permissions and errors while browsing

| Situation | Behaviour |
|-----------|-----------|
| `read_dir` EACCES | Stays in that folder with its breadcrumbs, and the list shows "You don't have permission to view this folder". Back and up still work. |
| Folder vanished (ENOENT) | Same, with "This folder no longer exists". |
| The initial folder is unreadable | Falls back once to `$HOME`, with a banner. |
| Navigating into an unreadable subfolder | Not prevented: the user sees the message. |

### 11.3 Sorting (`sort.rs`)

* Directories always come first.
* **Name:** a natural compare. Digit runs compare by value (leading zeros ignored, with the one with more zeros
  sorting later on a tie). Everything else compares on `sort_key`, then `display`, then the raw bytes so the order
  is total.
* **Size** and **Modified** compare by value; ties fall back to name.
* The direction flips on a second header click.
* The sort column and direction are persisted globally.

### 11.4 Formatting (`format.rs`)

* **Sizes use SI units, as GLib's `g_format_size` does:** "1 byte", "999 bytes", "1.0 kB", "12.1 kB", "4.7 MB",
  "1.2 GB". Directories show nothing.
* **Dates** use local time via chrono:

  | When | Shown as |
  |------|----------|
  | today | "14:02" |
  | yesterday | "Yesterday 14:02" |
  | within 6 days | "Wed 18:20" |
  | this year | "3 Sep" |
  | older | "3 Sep 2024" |
  | future | the full date |

  The functions take `now` and a `FixedOffset` so they can be tested.
* Labels are English only for v1 (§18).

### 11.5 Hidden-file and read-only toggles

"Show hidden" is global memory, and Ctrl+H toggles it. "Open read-only" is per request and not remembered.

### 11.6 Places (`places.rs`)

**Places section:**

* Home (`dirs::home_dir`), then Desktop, Documents, Downloads, Pictures, Music and Videos from
  `dirs::{desktop,document,download,picture,audio,video}_dir()`.
* An entry is omitted when it is `None`, equal to home (`user-dirs.dirs` sets unconfigured dirs to `$HOME`), or
  not an existing directory.
* Labels are fixed English names.

**Bookmarks section:**

* Read from `$XDG_CONFIG_HOME/gtk-3.0/bookmarks`, else `~/.config/gtk-3.0/bookmarks`, else the legacy
  `~/.gtk-bookmarks`.
* The line format is `URI[ SPACE label]`. Only `file://` URIs are used, percent-decoded to bytes; other schemes
  (sftp, smb) are skipped with a debug log.
* The label defaults to the basename.
* Missing targets are shown dimmed and disabled; the existence checks run on the icon worker thread.

**Devices section:**

* Built by parsing `/proc/self/mountinfo`: the mount point is field 5 with octal escapes (`\040`) decoded; the
  fstype and source come after the ` - ` separator.
* A mount is included when either:
  * the mount point is under `/run/media/`, `/media/` or `/mnt/`; or
  * the source starts with `/dev/`, the mount point is not one of `/`, `/boot*`, `/efi`, `/home`, `/usr`, `/var`,
    `/opt`, `/srv`, `/tmp`, `/root`, `/nix` or `/snap`, and it is not under `/usr`, `/var`, `/proc`, `/sys`,
    `/dev` or `/run` (except `/run/media`).
* Excluded fstypes: proc, sysfs, devtmpfs, devpts, tmpfs, cgroup, cgroup2, securityfs, pstore, efivarfs, bpf,
  debugfs, tracefs, configfs, fusectl, mqueue, hugetlbfs, autofs, binfmt_misc, nsfs, ramfs, rpc_pipefs, squashfs,
  overlay, fuse.portal and fuse.gvfsd-fuse.
* The label is the mount point's basename. Icons: `drive-removable-media` under `/run/media` or `/media`,
  `folder-remote` for nfs, nfs4, cifs, smb3 and fuse.sshfs, else `drive-harddisk`.
* On this machine the list shows "HDD" (`/mnt/HDD`), which holds the user's Documents, Pictures and so on.

**Computer** (`/`) is always the last entry.

The places are computed once at startup, which takes under 1 ms. There is no hotplug watching while the short-lived
dialog is open.

### 11.7 Icon themes (`icons.rs`)

The theme chain is the same as Skarn's (`src/decor/icons.rs:30, 47–52, 119–139`):

1. `[decorations] icon_theme` if set;
2. else `gsettings get org.gnome.desktop.interface icon-theme`;
3. else `~/.config/kdeglobals` `[Icons] Theme=`;
4. then `hicolor`, `Adwaita` and `breeze` as fallbacks.

The detection logic (about 35 lines) is duplicated from `decor/icons.rs:145–181`, with a comment pointing there.
It runs on the icon worker, so the `gsettings` subprocess (10–30 ms) never delays the first frame.

The cache is `HashMap<IconKey, Option<IconHandle>>`, including misses, bounded at 1024 entries.

### 11.8 URIs (`uri.rs`)

* `file_uri(path: &Path) -> String` produces `file://` plus the absolute path's bytes.
  * Unreserved characters stay as they are: `A–Z a–z 0–9 - . _ ~`, the sub-delimiters `! $ & ' ( ) * + , ; =`,
    and `: @ /`.
  * Every other byte becomes `%XX` in uppercase hex. That includes spaces, `#`, `%`, `?`, `[`, `]`, non-ASCII
    UTF-8 bytes and invalid UTF-8.
  * This is compatible with GLib's `g_filename_to_uri`, and the frontend decodes it with `g_file_new_for_uri`.
* `decode_file_uri(&str) -> Option<PathBuf>` handles bookmarks and pasted URIs. It accepts `file:///…` and
  `file://localhost/…`, percent-decodes to bytes and rejects other hosts.

---

## 12. Persistence (`state_store.rs`)

The file is `$XDG_STATE_HOME/skarn/file-chooser.json`, falling back to `~/.local/state/skarn/`. That directory is
the one Skarn already uses for its logs.

```json
{ "version": 1,
  "global": { "show_hidden": false, "sort": { "column": "name", "descending": false }, "size": [960, 640] },
  "apps": { "org.mozilla.firefox": { "last_folder": "/home/u/Downloads", "size": [1100, 700], "last_used": 1789999999 },
            "": { "last_folder": "/mnt/HDD/Projects", "size": [960, 640], "last_used": 1789990000 } } }
```

Paths are `FsPath`, a string or an array of bytes.

**Reading** happens at startup. A missing, corrupt or version-mismatched file gives the defaults and a warning.

**Writing** happens in `finish()`, on both accept and cancel:

1. The file is merged under an `flock(LOCK_EX)` on `file-chooser.lock` (rustix, polled non-blocking for up to 200 ms).
2. What is written:
   * `last_folder`: the final `cwd` on accept only;
   * `size`: the last `Resized` size, always;
   * the global `show_hidden` and sort settings.
3. The file is rewritten as `file-chooser.json.tmp`, then `fsync`, then `rename`.
4. The LRU keeps at most 64 apps, evicting the smallest `last_used` first.

Nothing is written on SIGTERM (Request.Close), which is acceptable.

---

## 13. Error handling summary

| Failure | Handling |
|---------|----------|
| Invalid JSON, wrong version or wrong types | response 2 with `error`, exit 1 |
| No Wayland environment | response 2, exit 2 (checked before iced, which would panic) |
| `iced::Error` (window or renderer creation) | response 2, exit 2 |
| Panic | the hook writes response 2 (once), exit 101 |
| stdout EPIPE | exit 3; the portal is gone anyway |
| Directory unreadable, vanished or not a directory | a message in the list, navigation still works |
| Per-entry stat failure | the entry is shown with `UNREADABLE` |
| Save target problems (§9.5) | banner or prompt; never a response 2 |
| mkdir failure | banner with the OS error text |
| Icon theme missing or no icons | built-in SVG fallbacks |
| MIME database missing (no shared-mime-info) | everything is `application/octet-stream` with generic icons; MIME filters match nothing except `*`, `*/*` and `application/octet-stream` (logged once) |
| Config unreadable | default theme, logged at debug level |
| State file unwritable | logged at warn level; the result is still delivered |

---

## 14. Security

* **Trust:** the chooser runs unsandboxed with the user's rights and **is** the trusted UI of the file-chooser
  portal. Its input comes from the portal (trusted), but the *content* comes from the requesting app, which may be
  sandboxed and hostile: title, labels, filter names, choices, `current_name`, `current_folder`, `current_file`
  and `files`. All of that is sanitised (§4.2): length caps, control and bidi characters neutralised for display,
  and invalid names rejected.
* **Returned paths:** the chooser returns only paths the user confirmed. The confirmation is Enter or a click on
  the default button, a row activation, or an explicit prompt answer. The suggested `current_*` paths are never
  returned without that action.
* **Overwrites:** replacing an existing file always needs the explicit overwrite prompt.
* **Where the user may go:** anywhere their permissions allow, including `/`. The portal's document-portal
  export then scopes what a sandboxed app actually receives.
* **What the chooser never does:** open file contents, render thumbnails of untrusted images, follow URIs with
  non-`file` schemes, run shell commands or open other programs.
* **Subprocesses:** the only one is `gsettings` (fixed argv) on the icon worker, the same thing Skarn does.
* **Wayland:** the chooser holds an ordinary, unprivileged Wayland connection. `skarn_portal_v1` is not bindable
  from it (§5.3), so a compromised chooser cannot drive screencast pickers or shortcuts.
* **Integer and size safety:** the stdin cap is 4 MiB, `.hidden` is capped at 64 KB, and a completion listing is
  capped at 2000 names.
* **Denial of service:** one process per request, so a spamming app opens many dialogs. Rate-limiting belongs in
  the portal (noted for the portal designer).

---

## 15. Performance budget

| Metric | Target | Basis |
|--------|--------|-------|
| spawn → first frame | ≤ 60 ms (warm cache) | prototype 31–40 ms |
| Folder with ≤ 1,000 entries fully listed at the first frame | yes, on SSD | the scan starts before the window; about 2–5 ms on SSD |
| 100k-entry folder | first rows < 50 ms after the first batch; full listing streams | batches of 256; name→MIME about 0.3 µs; O(n) merge |
| Scrolling | display rate | measured (prototype) |
| Memory | < 60 MB RSS with 100k entries | about 150 B per entry + strings; fonts are shared |
| Binary size | ≈ 7–9 MB (release, stripped; debug=1 line tables add more) | prototype 7.1 MB |

WP FC-10 adds a `SKARN_FC_TRACE_STARTUP=1` switch that logs the time from process start to the first
`window::frames()` tick, and a script that runs it five times.

---

## 16. Test strategy

**Unit tests** (in each module, no window):

* **`ipc`:**
  * golden round trips of the §4 examples;
  * `FsPath` untagged string ⇄ bytes, and NUL stripping in `from_dbus`;
  * sanitising limits and bidi/control replacement;
  * an unknown field is ignored;
  * `version` 2 is rejected;
  * a filter equality round trip (the `current_filter` result is byte-identical to the input).
* **`uri`:** space, `#`, `%`, `?`, `[`, `]`, `é` (UTF-8), byte `0xFF`, and `/` kept; decode inverse; `localhost` host;
  a foreign host is rejected.
* **`mime`**, against the fixture DB in `tests/fixtures/mime`:
  * literal names (`Makefile`);
  * the longest suffix wins (`*.tar.gz` over `*.gz`);
  * case-insensitive by default, with the `cs` flag honoured;
  * a complex glob (`*.so.[0-9]*`) as the fallback;
  * weights;
  * `__NOGLOBS__` from a higher-priority directory;
  * aliases (`application/acrobat` → `application/pdf`);
  * the subclass chain;
  * the implicit `text/plain` and `application/octet-stream` rules;
  * the icon name chain.
* **`filter`:**
  * glob case sensitivity, and `*.[iI][cC][oO]`;
  * the `*.ext` fast path agreeing with `glob`;
  * `image/*`, `*/*`, and a subclass match (`text/x-csrc` vs `text/plain`);
  * initial-filter selection (exact, by name, else first);
  * the unconditional `current_filter`.
* **`sort`:**
  * natural order (`file2 < file10`, `a01 < a1` tie-break);
  * directories first;
  * size and mtime order, and descending order;
  * **a property test**, using a deterministic xorshift, that merging random sorted batches equals a full sort.
* **`selection`:**
  * single and multiple selection, Shift-range, Ctrl-toggle, Space, Ctrl+A;
  * page moves clamped;
  * type-ahead (wrap-around, 1 s reset with injected `now`, case-folding).
* **`path`:**
  * crumbs for home, mounts and root, and the deepest tail after going up;
  * `parse_location` with `~`, relative paths, `..`, `file://`;
  * completion: split, candidate ordering, longest common prefix.
* **`save`:**
  * `resolve_target` cases;
  * `unique_name` table (§9.5);
  * the extension swap;
  * the overwrite, not-writable and parent-missing branches with `FakeFs`.
* **`places`:**
  * bookmarks parsing (labels, percent-decoding, a skipped `sftp://`, missing file);
  * mountinfo parsing (the `\040` escape, the fstype filter, classification) from fixture text;
  * user dirs equal to home are dropped.
* **`format`:** size boundaries (0, 1, 999, 1000, 999_949, 1_000_000); all date branches with a fixed `now` and offset.
* **`theme`:** a missing file gives the defaults; an invalid colour gives the default; alpha is handled;
  **the defaults equal the `[decorations]` table of `../config.example.toml`**.
* **`state_store`:**
  * round trip;
  * LRU eviction at 64;
  * a corrupt file gives the defaults;
  * two threads writing concurrently under flock lose no update to a distinct app key;
  * `tempfile` directories with `XDG_STATE_HOME` overridden.

**Model sessions** (`tests/model_sessions.rs`) script inputs against `FakeFs` and synthetic scan batches, then
assert on `Effect`s:

1. Open with `multiple`: Down, Shift+Down, Enter → `Finish(0)` with two URIs in list order and `writable: true`.
2. Open, file mode, with the cursor on a directory: Enter → `StartScan(child)`, with no `Finish`.
3. Directory mode with nothing selected: accept → the `cwd` URI.
4. Save with an existing file: accept → `Prompt::Overwrite`; Esc → back; accept; Enter → `Finish`.
5. Save with the name `sub/new.txt` where `sub` exists → a URI inside `sub`.
6. SaveFiles with two conflicts: "Keep both" → unique names, in order.
7. Esc cascade: completion open → location open → cancel = `Finish(1)`.
8. Backspace from `/a/b` → `/a` with `b` selected once the scan contains it.
9. Ctrl+H toggles hidden, keeps the selection and emits no rescan.
10. A stale-generation batch is ignored.
11. Choices and filter end up in the results exactly as specified.

**View tests** (`tests/view.rs`, iced_test 0.14; the headless simulator was verified in the prototype):

* The Open button is disabled with no selection.
* Clicking "Cancel" gives `Message::Cancel`.
* Typing into `NAME` gives `NameEdited`.
* Clicking a filter entry gives `FilterPicked`.
* Choice widgets render labels.
* Overwrite prompt buttons exist and route correctly.

**CLI test** (`tests/ipc.rs`) spawns the built binary with `--check` and piped JSON, and asserts the stdout line
and exit codes 0 and 1. It runs in CI without a display.

**Manual and end-to-end** (under Skarn), from the WP C-2 and P-1 test plans:

```
gdbus call --session --dest org.freedesktop.portal.Desktop --object-path /org/freedesktop/portal/desktop \
  --method org.freedesktop.portal.FileChooser.OpenFile "" "Pick" "{'multiple': <true>, 'filters': <[('Images', [(uint32 1, 'image/*')])]>}"
gdbus monitor --session --dest org.freedesktop.portal.Desktop   # observe Response
```

Then Firefox "Save Page As" (`widget.use-xdg-desktop-portal.file-picker=1`), `GTK_USE_PORTAL=1 gtk4-demo`
(parent handle via xdg-foreign) and an X11 app through XWayland (`x11:` parent). Check each of these:

* the dialog is centred over its parent;
* it is modal;
* it appears above a fullscreen parent;
* the Skarn titlebar shows the right colours and icon.

---

## 17. Work packages (ordered)

Every package is sized for one engineer-agent. "Depends" lists hard prerequisites. The FC packages are this
subsystem's. C-1 and C-2 are compositor packages this subsystem needs; if the protocol designer's plan already
contains them, merge the two. P-1 belongs to the portal designer and is listed only for the dependency graph.

**W-0 (owned by the protocol/portal designer): workspace skeleton.**
The root `[workspace] members = ["protocols", "portal", "file-chooser"]`. FC-1 adds `file-chooser` to the list if
W-0 is not done yet.

**FC-1: Crate skeleton, IPC library, URIs, CLI plumbing.**
* Files: `file-chooser/Cargo.toml`, `src/lib.rs`, `src/ipc.rs`, `src/uri.rs`, `src/main.rs` (CLI, stdin read,
  sanitise, `--check`, panic hook, env check, exit codes; with `--check` only, no UI yet),
  `examples/requests/*.json`, `tests/ipc.rs`; root `Cargo.toml` (members, dev profile overrides).
* Test: unit tests for `ipc` and `uri` (§16); a CLI spawn test with `--check` (exit 0/1, one stdout line, and
  response 2 on garbage). `cargo build -p xdg-desktop-portal-skarn` with `default-features = false` must not
  compile iced; check with `cargo tree -p skarn-file-chooser --no-default-features`.

**FC-2: The shared-mime-info reader and filters.**
* Files: `src/mime.rs`, `src/model/filter.rs`, `tests/fixtures/mime/*`.
* Test: the mime and filter unit tests (§16), plus a micro-benchmark test (ignored by default) asserting under
  2 µs per lookup against the system DB.
* Depends: FC-1.

**FC-3: Entries, scanning, sorting, formatting.**
* Files: `src/model/entry.rs`, `src/scan.rs`, `src/model/sort.rs`, `src/model/format.rs`.
* Test: sort and format unit tests. Scan tests in a tempdir: files, directories, a symlink to a directory, a
  broken symlink, a `.hidden` file, a `chmod 000` subdirectory (skipped when running as root), cancellation
  (dropping the receiver stops the thread), batching (1000 files give several batches and a `Done`).
* Depends: FC-2.

**FC-4: Places and paths.**
* Files: `src/places.rs`, `src/model/path.rs`.
* Test: the places and path unit tests with fixture bookmarks and mountinfo text; crumbs with the real
  `$HOME`-independent inputs.
* Depends: FC-1.

**FC-5: Theme and persistence.**
* Files: `src/theme.rs`, `src/state_store.rs`.
* Test: the theme tests (including the `config.example.toml` parity test) and the state_store tests (§16).
* Depends: FC-1.

**FC-6: Model core** (modes, selection, keys, accept rules, save logic, results).
* Files: `src/model/mod.rs`, `src/model/selection.rs`, `src/model/save.rs`, `src/model/keys.rs`,
  `src/model/fsprobe.rs`, `tests/model_sessions.rs`.
* Test: the selection and save unit tests, and all the model sessions (§16).
* Depends: FC-2, FC-3, FC-4.

**FC-7: Icon resolver.**
* Files: `src/icons.rs`, `assets/*.svg`.
* Test: unit tests for the name chains (special folders, the MIME chain, symbolic-first for places), theme-chain
  ordering with an injected detector, cache bounds, the worker round trip on a fixture icon theme directory
  (`XDG_DATA_DIRS` set to a tempdir containing `icons/test/index.theme` and a few SVGs).
* Depends: FC-2, FC-5.

**FC-8: iced shell** (app glue, virtualised list, footer, finishing).
* Files: `src/app.rs`, `src/view/mod.rs`, `src/view/list.rs`, `src/view/footer.rs`, `src/view/style.rs`, `src/main.rs`
  (wiring `app::run`), `tests/view.rs`.
* Includes:
  * `Message` and the subscriptions (`listen_with`, `close_requests`, `resize_events`);
  * the `Effect`→`Task` mapping (scan workers with `Task::run(..).abortable()`, the icon worker channel,
    `scroll_to`, `focus`, `select_range`, the `is_focused` queries);
  * `finish()` (§4.5).
* Test: the iced_test view tests (§16). Manual: run on Skarn, KWin and any wlroots compositor with
  `examples/requests/*.json`; check Open, Save and SaveFiles results on stdout; window close = response 1;
  app_id visible (`WAYLAND_DEBUG=1` shows `xdg_toplevel.set_app_id("skarn-file-chooser")`).
* Depends: FC-5, FC-6, FC-7.

**FC-9: Header, breadcrumbs, location entry and completion, sidebar, overlays.**
* Files: `src/view/header.rs`, `src/view/sidebar.rs`, `src/view/overlays.rs`, `src/app.rs` (completion lister
  wiring), `tests/view.rs`.
* Test: view tests (crumb click gives `Crumb(i)`, the completion popup shows candidates, prompt buttons);
  model-session additions for completion. Manual: Ctrl+L with Tab completion, pasting a `file://` URI, `/` or
  `~` typed into the list, new folder, the overwrite prompt, the permission-denied folder message.
* Depends: FC-8, FC-4.

**FC-10: Startup, performance and packaging.**
* Files: `src/main.rs` (font prewarm, pre-started scan, `SKARN_FC_TRACE_STARTUP`),
  `data/skarn-file-chooser.desktop`, `file-chooser/bench-startup.sh`, `README.md` (a "File chooser" section),
  `docs/ARCHITECTURE.md` (portal / file-chooser section).
* Test: `bench-startup.sh` reports a median at or below 60 ms to the first frame on this machine (Skarn session);
  the release binary is at or below 10 MB stripped; a 100k-file tempdir (created by the script) scrolls smoothly
  and memory stays under 60 MB RSS (`/proc/<pid>/status`).
* Depends: FC-9.

**FC-11 (optional): Live folder updates.**
* Files: `src/watch.rs`, `src/app.rs`.
* An inotify watch on `cwd` (the `inotify` crate; Skarn already uses 0.11), debounced 300 ms, triggers a rescan
  that keeps the selection by name.
* Test: a model session with a synthetic "changed" event; manually, `touch` a file while the dialog is open.
* Depends: FC-8.

**C-1: xdg-foreign-v2 in Skarn (compositor).**
* Files: `src/foreign.rs` (new: a port of Smithay 0.7 `xdg_foreign/{mod,handlers}.rs` plus
  `pub fn lookup(&self, handle: &str) -> Option<WlSurface>`), `src/state.rs` (state field, globals in
  `Skarn::new`, the delegate/dispatch impls), `src/main.rs` (`mod foreign`).
* Test: a unit test of the handle table (insert, lookup, invalidate on export destroy). Manual:
  `GTK_USE_PORTAL=1 gtk4-demo` → File → Open. With `WAYLAND_DEBUG=1`, `zxdg_exporter_v2.export_toplevel` returns a
  handle, and the portal log shows `parent_window="wayland:<handle>"`, which `lookup` resolves.
* Depends: none.

**C-2: Dialog clients in Skarn (compositor + protocol).**
* Files: `protocols/skarn-portal-v1.xml` (the §5.2 additions), the protocol owner's `src/portal/` module
  (`dialog.rs`: request handling, the `dialogs` map, `resolve_parent_window`), `src/state.rs` (`Skarn::dialogs`
  field, cleanup), `src/shell.rs` (`WindowState.dialog_of`, `new_toplevel`, first-commit `centre_over`),
  `src/state.rs` `focus_window` (raise dialogs; modal redirect), `src/window.rs` (`x11_window_id`),
  `src/backend/render_elements.rs` (dialogs above a fullscreen parent, and in `pointer_target`).
* Test: pure unit tests for `centre_over` (a dialog larger than its parent, a parent near the edge of the output,
  clamping into the work area) and for `resolve_parent_window` parsing (`wayland:`, `x11:3a00004`, garbage).
  Manual with a tiny test client in `portal/examples/dialog_client.rs` that calls `create_dialog_client` and
  spawns `skarn-file-chooser`: check the parent event, centring over the parent, modal focus (clicking the parent
  keeps the keys in the dialog), a dialog over a fullscreen `mpv`, and that a dialog client cannot bind
  `skarn_portal_v1`.
* Depends: C-1, the protocol skeleton (the protocol designer's WP).

**P-1 (portal designer): the FileChooser impl in `portal/`.**
* Files: `portal/src/file_chooser.rs`.
* Contents: the D-Bus ↔ `skarn_file_chooser::ipc` mapping, spawning (§4.1), the stdout line reader, the
  `Request.Close` SIGTERM/SIGKILL, and the `create_dialog_client` roundtrip.
* Test: an integration test against the real binary with `--check`, and the `gdbus` end-to-end calls (§16).
* Depends: FC-1 (the types). C-2 is optional: without it the WAYLAND_DISPLAY fallback applies.

Suggested order: W-0 → FC-1 → (FC-2, FC-4, FC-5, C-1 in parallel) → FC-3 → FC-6 → FC-7 → FC-8 → (FC-9, C-2, P-1)
→ FC-10 → FC-11.

---

## 18. Risks and open points

* **R1: accessibility and i18n.** iced 0.14 has no AT-SPI accessibility, and the labels are English only. Users
  who need either can route FileChooser to GTK with
  `org.freedesktop.impl.portal.FileChooser=gtk` in their `portals.conf`; the README should say so.
* **R2: full-surface damage.** softbuffer's `present()` damages the whole surface, so Skarn uploads the full wl_shm
  buffer on every frame the chooser draws. That is about 4.8 MB at 1350×900 physical pixels, and only while
  something changes. Acceptable for a dialog. A possible upstream fix is iced_tiny_skia calling
  `present_with_damage`.
* **R3: parenting depends on C-1 and C-2.** Until they land, dialogs are centred on the pointer's output and are
  not modal. It degrades gracefully, but the user-visible quality depends on the compositor work.
* **R4: no text ellipsis in iced 0.14.** Long names are clipped at the column edge. A middle-ellipsis via a width
  estimate could come later.
* **R5: MIME by name only.** There is no magic sniffing (GIO's fast-content-type behaves the same way). Files
  without an extension show generic icons and do not match MIME filters other than `application/octet-stream`.
* **R6: iced and winit churn.** Pin the 0.14 series in `Cargo.lock`. Using `iced_test` and the `advanced` APIs
  (`font_system`) adds some upgrade friction.
* **R7: the font default.** cosmic-text maps sans-serif to "Open Sans", not fontconfig's alias. That matches
  Skarn's titlebar but may differ from GTK apps when Open Sans is not installed (the fallback picks another face).
* **R8: the Skarn theme duplication.** The colour parser, defaults and icon-theme detection are copied from
  Skarn's binary crate. The parity test covers the defaults; the detection logic can drift silently. A later
  shared `skarn-common` crate would fix that, but is out of scope because the crate set is fixed.
* **R9: cold caches on the HDD.** User dirs live on `/mnt/HDD`, so the first `stat` pass over a large folder can
  take seconds. Streaming batches and the "Loading…" row keep the UI responsive, but the sort order can still
  shift as batches merge (rows are inserted, never re-ordered, relative to each other).

### Questions for the user

1. **Theme:** reuse Skarn's `[decorations]` colours (proposed), or add a dedicated `[file_chooser]` table
   (accent colour, default hidden-files state, default size) to `config.toml`?
2. **KDE places:** this session is currently KDE, whose bookmarks live in `~/.local/share/user-places.xbel`, not
   in GTK's `bookmarks` file. Should the sidebar read the KDE file too?
3. **Read-only:** show the "Open read-only" checkbox (it maps to `writable`; the frontend defaults to writable),
   or always return `writable: true`?
4. **Overwrite prompt:** Enter = Replace (proposed) or Enter = Cancel?
5. **Scope of v1:** English-only labels, and no Recent place, search or thumbnails. OK for a first version?
6. **Modality:** keyboard-focus modality only (proposed), or should pointer clicks on a modal dialog's parent also
   be blocked?
