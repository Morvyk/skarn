//! `e2e-solid-window`: an xdg toplevel painting one colour through wl_shm, for the end-to-end
//! tests (04 §4.5).
//!
//! ```text
//! e2e-solid-window [--app-id ID] [--title TITLE] [--size WxH] [--colour RRGGBB]
//!                  [--icon-colour RRGGBB] [--fullscreen] [--maximized]
//!                  [--request-activation] [--request-activation-after MS]
//!                  [--change-colour-after MS] [--then-colour RRGGBB] [--inhibit-idle]
//!                  [--text TEXT] [--alpha A] [--bg-effect X,Y,W,H[;…] | --bg-effect-null]
//!                  [--kde-blur [X,Y,W,H[;…]]] [--click-colour RRGGBB [--click-via-frame]]
//!                  [--commit-timing] [--lock-pointer]
//! ```
//!
//! The buffer is Xrgb8888 at scale 1, so an opaque colour passes through Skarn bit-exact. With
//! `--alpha A` (0 to 1) it is Argb8888 of the colour at that uniform alpha, premultiplied (the
//! byte is `round(A * 255)`: 0.5 is 128). It follows the size the compositor configures (the
//! given size while that is 0×0).
//! `--icon-colour` sets an xdg_toplevel_icon_v1 of that colour (64×64); `--request-activation`
//! asks xdg-activation to activate it with a token it asked for itself without an input serial,
//! as a program in the background does, which a compositor answers by
//! marking it urgent; `--change-colour-after` repaints it in `--then-colour` (blue by default);
//! `--inhibit-idle` holds a zwp_idle_inhibitor_v1 on its surface, as a video player does;
//! `--text` writes TEXT in black over the colour, 48 px high from (24, 24), for the OCR scenario
//! (only the letters of `SKARN`, the digits 1 to 3 and spaces: [`GLYPHS`]).
//!
//! `--click-colour` repaints the window in that colour when a pointer button is pressed on it (and
//! prints `click-painted`); `--cursor COLOUR,SIZE,SCALE` sets a solid square cursor (SIZE pixels at
//! buffer scale SCALE, hotspot in its middle) when the pointer enters (`cursor-set`); with `--click-via-frame` the click only asks for a frame callback and the
//! repaint is committed when it fires, as a toolkit's frame clock does.
//!
//! `--lock-pointer` locks the pointer to the window (zwp_pointer_constraints_v1, persistent) as
//! soon as it enters, as a game does; `pointer-locked` and `pointer-unlocked` report the compositor
//! activating and ending it.
//!
//! `--commit-timing` sets a `wp_commit_timer_v1` timestamp (a past one) on every commit that paints,
//! as Mesa's EGL does for the windows of toolkits such as Slint and winit: the compositor holds the
//! commit behind a barrier that only a render releases.
//!
//! The blur flags ask the compositor for the effect behind the window, before its first commit:
//! `--bg-effect` makes an `ext_background_effect_surface_v1` with that blur region (surface-local
//! rectangles, `;` between them), `--bg-effect-null` one with the null region, `--kde-blur` an
//! `org_kde_kwin_blur` (no region: the null region, KDE's whole surface). A compositor without
//! the global is not an error: the probe prints `{"event":"bg-effect","status":"unsupported"}` (or
//! `kde-blur`) and carries on. `bg-effect-capabilities` reports the manager's capabilities event.
//!
//! It reports on stdout, one JSON object a line: `configure` (size and states), `pointer-enter`,
//! `pointer-leave`, `button`, `keyboard-enter`, `keyboard-leave`, `key`, `closed`. Lines on stdin
//! change it: `colour RRGGBB`, `title TEXT`, `size WxH` (a new preferred size), `quit`, and
//! `patch X Y WxH RRGGBB`, which paints that rectangle of the window in a new buffer and damages
//! only it (a client that changes a little, as a text cursor or a progress bar does), and
//! `popup X Y WxH RRGGBB`, which opens an xdg_popup of that size and colour (a context menu, no
//! grab) below and to the right of the point (X, Y) of the window, with the default constraint
//! adjustments (flip and slide), and reports where the compositor put it (`popup-configure`, its
//! position relative to the window), and `alpha A` (repaints at that alpha: `{"event":"alpha",
//! "alpha":A,"byte":N}`), `bg-effect X,Y,W,H[;…]|null|destroy` and `kde-blur [X,Y,W,H[;…]|off]`
//! (each sends its request, commits, and prints its `bg-effect` or `kde-blur` line:
//! `set` with the `regions`, `removed`, `destroyed`, `unset` or `unsupported`).

use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::json;
use skarn_e2e::wl::{self, ShmBuffer, StdinLines, arg_value, emit, has_flag};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard, wl_pointer,
    wl_pointer::WlPointer, wl_callback::{self, WlCallback}, wl_region::WlRegion, wl_registry::WlRegistry, wl_seat, wl_seat::WlSeat, wl_shm,
    wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::WpPresentation,
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::commit_timing::v1::client::{
    wp_commit_timer_v1::WpCommitTimerV1, wp_commit_timing_manager_v1::WpCommitTimingManagerV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::{self, XdgPositioner},
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, xdg_toplevel_icon_v1::XdgToplevelIconV1,
};
use wayland_protocols_plasma::blur::client::{
    org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
};

/// The size of the icon buffer.
const ICON_SIZE: u32 = 64;

struct State {
    shm: WlShm,
    /// `--bg-effect`, `--kde-blur` and their commands.
    effects: wl::EffectClient,
    /// `--alpha` (the byte of the uniform premultiplied alpha); `None`: an opaque Xrgb8888 buffer.
    alpha: Option<u8>,
    surface: WlSurface,
    colour: [u8; 3],
    default_size: (u32, u32),
    /// The size of the last toplevel configure (0 = the client's choice).
    configured_size: (u32, u32),
    states: Vec<&'static str>,
    buffer: Option<ShmBuffer>,
    mapped: bool,
    closed: bool,
    popup: Option<Popup>,
    /// The activation token the compositor made for `--request-activation`, until it is used.
    token: Option<String>,
    /// `--text`.
    text: Option<String>,
    /// What the buffer holds, for `patch`.
    canvas: Vec<u8>,
    /// `--click-colour`: the colour the window repaints in when a pointer button is pressed on it.
    click_colour: Option<[u8; 3]>,
    /// `--click-via-frame`: the repaint waits for a frame callback requested by the click (what a
    /// toolkit's frame clock does) instead of being committed at once.
    click_via_frame: bool,
    /// A frame callback is outstanding, and the colour to paint when it fires.
    awaiting_frame: Option<[u8; 3]>,
    compositor: WlCompositor,
    /// `--cursor COLOUR,SIZE,SCALE`: the cursor the window sets when the pointer enters it, a
    /// solid square of SIZE pixels at buffer scale SCALE whose hotspot is its middle.
    cursor: Option<([u8; 3], u32, i32)>,
    cursor_surface: Option<(WlSurface, ShmBuffer)>,
    presentation: Option<WpPresentation>,
    /// `--commit-timing`: the surface's commit timer, which every painting commit sets.
    commit_timer: Option<WpCommitTimerV1>,
    /// `--lock-pointer`: the constraints global, and the lock once the pointer entered.
    constraints: Option<ZwpPointerConstraintsV1>,
    locked_pointer: Option<ZwpLockedPointerV1>,
}

/// The popup of the `popup` command.
struct Popup {
    surface: WlSurface,
    colour: [u8; 3],
    /// The last `xdg_popup.configure`: position relative to the window, and size.
    placed: (i32, i32, u32, u32),
    buffer: Option<ShmBuffer>,
}

/// The user data of the popup's xdg_surface, which the toplevel's (`()`) must not be mistaken for.
struct PopupRole;

impl State {
    fn size(&self) -> (u32, u32) {
        let (w, h) = self.configured_size;
        (
            if w == 0 { self.default_size.0 } else { w },
            if h == 0 { self.default_size.1 } else { h },
        )
    }

    /// `--commit-timing`: the next commit applies at a time long past (second 1 of the monotonic
    /// clock), that is, as soon as the compositor looks at it.
    fn set_timestamp(&self) {
        if let Some(timer) = &self.commit_timer {
            timer.set_timestamp(0, 1, 0);
        }
    }

    /// Attaches a buffer of the current size and colour and commits.
    fn paint(&mut self, qh: &QueueHandle<State>) {
        let (width, height) = self.size();
        let mut pixels = wl::tinted(width, height, self.colour, None, self.alpha);
        if let Some(text) = &self.text {
            draw_text(&mut pixels, width, height, text);
        }
        let buffer = ShmBuffer::new(&self.shm, qh, width, height, wl::tinted_format(self.alpha), &pixels)
            .expect("cannot make a buffer");
        self.surface.attach(Some(&buffer.buffer), 0, 0);
        self.surface.damage_buffer(0, 0, width as i32, height as i32);
        self.set_timestamp();
        self.surface.commit();
        if let Some(old) = self.buffer.replace(buffer) {
            old.buffer.destroy();
        }
        self.canvas = pixels;
        self.mapped = true;
    }

    /// Paints `rect` (x, y, width, height, in buffer pixels) with `colour` in a new buffer and
    /// commits with that rectangle as the only damage.
    fn patch(&mut self, qh: &QueueHandle<State>, rect: (u32, u32, u32, u32), colour: [u8; 3]) {
        let (width, height) = self.size();
        if self.canvas.len() != width as usize * height as usize * 4 {
            self.paint(qh);
        }
        let (x, y, w, h) = rect;
        let (x1, y1) = ((x + w).min(width), (y + h).min(height));
        let pixel = wl::argb_pixel(colour, self.alpha.unwrap_or(0xff));
        for row in y..y1 {
            for column in x..x1 {
                let at = (row as usize * width as usize + column as usize) * 4;
                self.canvas[at..at + 4].copy_from_slice(&pixel);
            }
        }
        let buffer = ShmBuffer::new(&self.shm, qh, width, height, wl::tinted_format(self.alpha), &self.canvas)
            .expect("cannot make a buffer");
        self.surface.attach(Some(&buffer.buffer), 0, 0);
        self.surface
            .damage_buffer(x as i32, y as i32, x1.saturating_sub(x) as i32, y1.saturating_sub(y) as i32);
        self.set_timestamp();
        self.surface.commit();
        if let Some(old) = self.buffer.replace(buffer) {
            old.buffer.destroy();
        }
    }
}

/// `COLOUR,SIZE,SCALE` of `--cursor`.
fn parse_cursor(text: &str) -> Result<([u8; 3], u32, i32), String> {
    let mut parts = text.split(',');
    let colour = wl::parse_colour(parts.next().unwrap_or(""))?;
    let size = parts.next().and_then(|part| part.parse().ok()).ok_or("--cursor: bad size")?;
    let scale = parts.next().and_then(|part| part.parse().ok()).ok_or("--cursor: bad scale")?;
    Ok((colour, size, scale))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("e2e-solid-window: {err}");
            emit(json!({ "error": err }));
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let app_id = arg_value(args, "--app-id").unwrap_or("e2e-solid-window");
    let title = arg_value(args, "--title").unwrap_or(app_id);
    let colour = wl::parse_colour(arg_value(args, "--colour").unwrap_or("ff0000"))?;
    let then_colour = wl::parse_colour(arg_value(args, "--then-colour").unwrap_or("0000ff"))?;
    let default_size = wl::parse_size(arg_value(args, "--size").unwrap_or("640x480"))?;
    let millis = |name: &str| -> Result<Option<Duration>, String> {
        arg_value(args, name)
            .map(|text| {
                text.parse::<u64>()
                    .map(Duration::from_millis)
                    .map_err(|_| format!("bad {name} {text:?}"))
            })
            .transpose()
    };
    let mut change_at = millis("--change-colour-after")?.map(|delay| Instant::now() + delay);
    let activation_delay = millis("--request-activation-after")?
        .or_else(|| has_flag(args, "--request-activation").then_some(Duration::ZERO));

    let conn = Connection::connect_to_env().map_err(|err| format!("cannot connect: {err}"))?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|err| err.to_string())?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).map_err(|err| err.to_string())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(|err| err.to_string())?;
    let wm_base: XdgWmBase = globals.bind(&qh, 1..=6, ()).map_err(|err| err.to_string())?;
    let _seat: Option<WlSeat> = globals.bind(&qh, 1..=7, ()).ok();

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_app_id(app_id.into());
    toplevel.set_title(title.into());
    if has_flag(args, "--fullscreen") {
        toplevel.set_fullscreen(None);
    }
    if has_flag(args, "--maximized") {
        toplevel.set_maximized();
    }

    let mut state = State {
        shm,
        effects: wl::EffectClient::bind(&globals, &qh),
        alpha: arg_value(args, "--alpha").map(wl::parse_alpha).transpose()?,
        surface: surface.clone(),
        colour,
        default_size,
        configured_size: (0, 0),
        states: Vec::new(),
        buffer: None,
        mapped: false,
        closed: false,
        popup: None,
        token: None,
        text: arg_value(args, "--text").map(str::to_owned),
        canvas: Vec::new(),
        click_colour: arg_value(args, "--click-colour").map(wl::parse_colour).transpose()?,
        click_via_frame: has_flag(args, "--click-via-frame"),
        awaiting_frame: None,
        compositor: compositor.clone(),
        cursor: arg_value(args, "--cursor").map(parse_cursor).transpose()?,
        cursor_surface: None,
        presentation: globals.bind(&qh, 1..=2, ()).ok(),
        commit_timer: None,
        constraints: if has_flag(args, "--lock-pointer") {
            Some(
                globals
                    .bind(&qh, 1..=1, ())
                    .map_err(|err| format!("no zwp_pointer_constraints_v1: {err}"))?,
            )
        } else {
            None
        },
        locked_pointer: None,
    };
    if has_flag(args, "--commit-timing") {
        let manager: WpCommitTimingManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(|err| format!("no wp_commit_timing_manager_v1: {err}"))?;
        state.commit_timer = Some(manager.get_timer(&surface, &qh, ()));
    }

    // The icon is set before the first commit, so the window has it when it is listed.
    let _icon = match arg_value(args, "--icon-colour") {
        Some(text) => {
            let rgb = wl::parse_colour(text)?;
            let manager: XdgToplevelIconManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .map_err(|err| format!("no xdg_toplevel_icon_manager_v1: {err}"))?;
            let pixels = wl::solid(wl_shm::Format::Argb8888, ICON_SIZE, ICON_SIZE, rgb.map(u16::from));
            let buffer = ShmBuffer::new(&state.shm, &qh, ICON_SIZE, ICON_SIZE, wl_shm::Format::Argb8888, &pixels)
                .map_err(|err| err.to_string())?;
            let icon = manager.create_icon(&qh, ());
            icon.add_buffer(&buffer.buffer, 1);
            manager.set_icon(&toplevel, Some(&icon));
            Some((manager, icon, buffer))
        }
        None => None,
    };
    let activation: Option<XdgActivationV1> = globals.bind(&qh, 1..=1, ()).ok();
    let _inhibitor = if has_flag(args, "--inhibit-idle") {
        let manager: ZwpIdleInhibitManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(|err| format!("no zwp_idle_inhibit_manager_v1: {err}"))?;
        Some(manager.create_inhibitor(&surface, &qh, ()))
    } else {
        None
    };
    // Before the first commit, so the requests are part of the state the first buffer applies.
    let mut requests = Vec::new();
    if let Some(text) = arg_value(args, "--bg-effect") {
        let request = wl::BgEffect::parse(text)?;
        requests.push(state.effects.bg_effect(&compositor, &surface, &qh, &request));
    }
    if has_flag(args, "--bg-effect-null") {
        requests.push(state.effects.bg_effect(&compositor, &surface, &qh, &wl::BgEffect::Null));
    }
    if let Some(text) = wl::optional_value(args, "--kde-blur") {
        let request = wl::KdeBlur::parse(text)?;
        requests.push(state.effects.kde_blur(&compositor, &surface, &qh, &request));
    }
    requests.into_iter().for_each(emit);
    surface.commit();

    let mut stdin = StdinLines::default();
    let mut activate_at: Option<Instant> = None;
    while !state.closed {
        let now = Instant::now();
        let next = [change_at, activate_at].into_iter().flatten().min();
        let timeout = next.map(|at| at.saturating_duration_since(now));
        let lines = wl::dispatch_with_stdin(&conn, &mut queue, &mut state, &mut stdin, timeout)?;
        for line in lines {
            let (command, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            match command {
                "colour" => {
                    state.colour = wl::parse_colour(rest)?;
                    state.paint(&qh);
                }
                "title" => toplevel.set_title(rest.into()),
                "size" => {
                    state.default_size = wl::parse_size(rest)?;
                    state.paint(&qh);
                }
                "patch" => {
                    let mut words = rest.split_whitespace();
                    let mut number = |what: &str| -> Result<u32, String> {
                        words
                            .next()
                            .and_then(|word| word.parse().ok())
                            .ok_or_else(|| format!("patch: bad {what}"))
                    };
                    let (x, y) = (number("X")?, number("Y")?);
                    let (w, h) = wl::parse_size(words.next().ok_or("patch: no size")?)?;
                    let colour = wl::parse_colour(words.next().ok_or("patch: no colour")?)?;
                    state.patch(&qh, (x, y, w, h), colour);
                }
                "repaint-offset" => {
                    // `wl_surface.offset` with the given amount (0 0 by default), then a repaint:
                    // what Qt sends with every frame of some windows.
                    let mut words = rest.split_whitespace().map(|word| word.parse::<i32>().unwrap_or(0));
                    surface.offset(words.next().unwrap_or(0), words.next().unwrap_or(0));
                    state.paint(&qh);
                }
                "alpha" => {
                    let byte = wl::parse_alpha(rest)?;
                    state.alpha = Some(byte);
                    state.paint(&qh);
                    emit(json!({ "event": "alpha", "alpha": rest.parse::<f64>().ok(), "byte": byte }));
                }
                "bg-effect" => {
                    let line = state.effects.bg_effect(&compositor, &surface, &qh, &wl::BgEffect::parse(rest)?);
                    surface.commit();
                    emit(line);
                }
                "kde-blur" => {
                    let line = state.effects.kde_blur(&compositor, &surface, &qh, &wl::KdeBlur::parse(rest)?);
                    surface.commit();
                    emit(line);
                }
                "feedback" => {
                    // A commit with no change that asks for presentation feedback and a frame
                    // callback, as a client pacing itself on them does: the report says how each
                    // ended (`feedback`: `presented` or `discarded`; `frame-done`).
                    if let Some(presentation) = &state.presentation {
                        presentation.feedback(&surface, &qh, ());
                    }
                    surface.frame(&qh, ());
                    surface.commit();
                }
                "popup" => open_popup(&mut state, &compositor, &wm_base, &xdg_surface, rest, &qh)?,
                "quit" => state.closed = true,
                "" => {}
                other => eprintln!("e2e-solid-window: unknown command {other:?}"),
            }
        }
        if state.mapped && activate_at.is_none() {
            if let Some(delay) = activation_delay {
                activate_at = Some(Instant::now() + delay);
            }
        }
        let now = Instant::now();
        if change_at.is_some_and(|at| at <= now) && state.mapped {
            change_at = None;
            state.colour = then_colour;
            state.paint(&qh);
            emit(json!({ "event": "colour-changed" }));
        }
        if let (Some(token), Some(activation)) = (state.token.take(), &activation) {
            activation.activate(token, &surface);
            emit(json!({ "event": "activation-requested" }));
        }
        if activate_at.is_some_and(|at| at <= now) {
            activate_at = Some(Instant::now() + Duration::from_secs(1 << 20));
            match &activation {
                // A made-up token would be dropped unseen (a compositor only acts on tokens it
                // made), so the window asks for one of its own: with no input serial, it grants
                // nothing, as a background program's.
                Some(activation) => {
                    let token = activation.get_activation_token(&qh, ());
                    token.set_app_id(app_id.into());
                    token.commit();
                }
                None => return Err("no xdg_activation_v1".into()),
            }
        }
    }
    emit(json!({ "event": "closed" }));
    conn.flush().ok();
    Ok(())
}

/// A polyline of a glyph, in glyph units.
type Stroke = &'static [(f32, f32)];

/// A stroke font for `--text`: each glyph a list of polylines in a box 4 units wide and 6 high
/// (x right, y down). Drawn with round, anti-aliased strokes it reads as ordinary sans-serif
/// capitals, which Tesseract recognises reliably where a blocky bitmap font's K and N are not.
const GLYPHS: &[(char, &[Stroke])] = &[
    (
        'S',
        &[&[
            (4.0, 0.8),
            (3.0, 0.0),
            (1.0, 0.0),
            (0.0, 0.8),
            (0.0, 2.2),
            (1.0, 3.0),
            (3.0, 3.0),
            (4.0, 3.8),
            (4.0, 5.2),
            (3.0, 6.0),
            (1.0, 6.0),
            (0.0, 5.2),
        ]],
    ),
    (
        'K',
        &[
            &[(0.0, 0.0), (0.0, 6.0)],
            &[(4.0, 0.0), (0.0, 3.6)],
            &[(1.3, 2.6), (4.0, 6.0)],
        ],
    ),
    ('A', &[&[(0.0, 6.0), (2.0, 0.0), (4.0, 6.0)], &[(0.8, 3.8), (3.2, 3.8)]]),
    (
        'R',
        &[
            &[
                (0.0, 6.0),
                (0.0, 0.0),
                (3.0, 0.0),
                (4.0, 0.8),
                (4.0, 2.2),
                (3.0, 3.0),
                (0.0, 3.0),
            ],
            &[(2.0, 3.0), (4.0, 6.0)],
        ],
    ),
    ('N', &[&[(0.0, 6.0), (0.0, 0.0), (4.0, 6.0), (4.0, 0.0)]]),
    ('1', &[&[(0.8, 1.2), (2.0, 0.0), (2.0, 6.0)], &[(0.8, 6.0), (3.2, 6.0)]]),
    (
        '2',
        &[&[
            (0.0, 1.0),
            (1.0, 0.0),
            (3.0, 0.0),
            (4.0, 1.0),
            (4.0, 2.2),
            (0.0, 6.0),
            (4.0, 6.0),
        ]],
    ),
    (
        '3',
        &[
            &[
                (0.0, 0.8),
                (1.0, 0.0),
                (3.0, 0.0),
                (4.0, 0.8),
                (4.0, 2.2),
                (3.0, 3.0),
                (1.6, 3.0),
            ],
            &[(3.0, 3.0), (4.0, 3.8), (4.0, 5.2), (3.0, 6.0), (1.0, 6.0), (0.0, 5.2)],
        ],
    ),
];

/// Pixels per glyph unit: glyphs are 48 px high.
const TEXT_SCALE: f32 = 8.0;
/// Half a stroke's width, in glyph units.
const STROKE: f32 = 0.4;
/// Where the text starts, in pixels from the top-left corner.
const TEXT_ORIGIN: (f32, f32) = (24.0, 24.0);
/// The advance from one glyph to the next, in glyph units.
const ADVANCE: f32 = 6.5;

/// The distance from (`x`, `y`) to the segment from `a` to `b`.
fn distance(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (x - (a.0 + t * dx)).hypot(y - (a.1 + t * dy))
}

/// Writes `text` in black over `pixels` (Xrgb8888, `width` × `height`), blending the strokes'
/// anti-aliased edges into the colour under them.
fn draw_text(pixels: &mut [u8], width: u32, height: u32, text: &str) {
    for (index, ch) in text.chars().enumerate() {
        let Some((_, strokes)) = GLYPHS.iter().find(|(glyph, _)| *glyph == ch) else {
            continue;
        };
        let left = TEXT_ORIGIN.0 + index as f32 * ADVANCE * TEXT_SCALE;
        let (x0, x1) = ((left - TEXT_SCALE) as u32, (left + 5.0 * TEXT_SCALE) as u32);
        let (y0, y1) = (
            (TEXT_ORIGIN.1 - TEXT_SCALE) as u32,
            (TEXT_ORIGIN.1 + 7.0 * TEXT_SCALE) as u32,
        );
        for y in y0..y1.min(height) {
            for x in x0..x1.min(width) {
                let ux = (x as f32 + 0.5 - left) / TEXT_SCALE;
                let uy = (y as f32 + 0.5 - TEXT_ORIGIN.1) / TEXT_SCALE;
                let d = strokes
                    .iter()
                    .flat_map(|stroke| stroke.windows(2))
                    .map(|pair| distance(ux, uy, pair[0], pair[1]))
                    .fold(f32::INFINITY, f32::min);
                let coverage = ((STROKE - d) * TEXT_SCALE + 0.5).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    let at = (y as usize * width as usize + x as usize) * 4;
                    for channel in &mut pixels[at..at + 3] {
                        *channel = (f32::from(*channel) * (1.0 - coverage)).round() as u8;
                    }
                }
            }
        }
    }
}

/// `popup X Y WxH RRGGBB`: an xdg_popup of the window, anchored at the point (X, Y) of it and
/// growing down and to the right, which the compositor may flip or slide to keep it visible.
fn open_popup(
    state: &mut State,
    compositor: &WlCompositor,
    wm_base: &XdgWmBase,
    parent: &XdgSurface,
    args: &str,
    qh: &QueueHandle<State>,
) -> Result<(), String> {
    let usage = || format!("popup takes X Y WxH RRGGBB, not {args:?}");
    let parts: Vec<&str> = args.split_whitespace().collect();
    let [x, y, size, colour] = parts[..] else {
        return Err(usage());
    };
    let (x, y): (i32, i32) = (x.parse().map_err(|_| usage())?, y.parse().map_err(|_| usage())?);
    let (width, height) = wl::parse_size(size)?;
    let positioner = wm_base.create_positioner(qh, ());
    positioner.set_size(width as i32, height as i32);
    positioner.set_anchor_rect(x, y, 1, 1);
    positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    positioner.set_constraint_adjustment(
        xdg_positioner::ConstraintAdjustment::FlipY
            | xdg_positioner::ConstraintAdjustment::SlideX
            | xdg_positioner::ConstraintAdjustment::SlideY,
    );
    let surface = compositor.create_surface(qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, qh, PopupRole);
    xdg_surface.get_popup(Some(parent), &positioner, qh, ());
    positioner.destroy();
    surface.commit();
    state.popup = Some(Popup {
        surface,
        colour: wl::parse_colour(colour)?,
        placed: (x, y, width, height),
        buffer: None,
    });
    Ok(())
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities { flags } = event {
            emit(wl::capabilities_json(flags.into()));
        }
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            let (width, height) = state.size();
            emit(json!({ "event": "configure", "width": width, "height": height, "states": state.states }));
            let current = state.buffer.as_ref().map(|b| (b.width, b.height));
            if current != Some((width, height)) {
                state.paint(qh);
            } else {
                state.surface.commit();
            }
        }
    }
}

impl Dispatch<XdgSurface, PopupRole> for State {
    fn event(
        state: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &PopupRole,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        xdg_surface.ack_configure(serial);
        let shm = state.shm.clone();
        let Some(popup) = state.popup.as_mut() else { return };
        let (x, y, width, height) = popup.placed;
        let (width, height) = (width.max(1), height.max(1));
        let pixels = wl::solid(wl_shm::Format::Xrgb8888, width, height, popup.colour.map(u16::from));
        let buffer =
            ShmBuffer::new(&shm, qh, width, height, wl_shm::Format::Xrgb8888, &pixels).expect("cannot make a buffer");
        popup.surface.attach(Some(&buffer.buffer), 0, 0);
        popup.surface.damage_buffer(0, 0, width as i32, height as i32);
        popup.surface.commit();
        if let Some(old) = popup.buffer.replace(buffer) {
            old.buffer.destroy();
        }
        emit(json!({ "event": "popup-configure", "x": x, "y": y, "width": width, "height": height }));
    }
}

impl Dispatch<XdgPopup, ()> for State {
    fn event(state: &mut Self, _: &XdgPopup, event: xdg_popup::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            xdg_popup::Event::Configure { x, y, width, height } => {
                if let Some(popup) = state.popup.as_mut() {
                    popup.placed = (x, y, width.max(0) as u32, height.max(0) as u32);
                }
            }
            xdg_popup::Event::PopupDone => emit(json!({ "event": "popup-done" })),
            _ => {}
        }
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        token: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token: text } = event {
            token.destroy();
            state.token = Some(text);
        }
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, states } => {
                state.configured_size = (width.max(0) as u32, height.max(0) as u32);
                state.states = states
                    .chunks_exact(4)
                    .filter_map(|b| match u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) {
                        1 => Some("maximized"),
                        2 => Some("fullscreen"),
                        3 => Some("resizing"),
                        4 => Some("activated"),
                        _ => None,
                    })
                    .collect();
            }
            xdg_toplevel::Event::Close => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(_: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Pointer) {
                seat.get_pointer(qh, ());
            }
            if capabilities.contains(wl_seat::Capability::Keyboard) {
                seat.get_keyboard(qh, ());
            }
        }
    }
}

impl Dispatch<WpPresentationFeedback, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented { .. } => emit(json!({ "event": "feedback", "kind": "presented" })),
            wp_presentation_feedback::Event::Discarded => emit(json!({ "event": "feedback", "kind": "discarded" })),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WpPresentation);
delegate_noop!(State: ignore WpCommitTimingManagerV1);
delegate_noop!(State: ignore WpCommitTimerV1);

impl Dispatch<WlCallback, ()> for State {
    fn event(state: &mut Self, _: &WlCallback, event: wl_callback::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            emit(json!({ "event": "frame-done" }));
            if let Some(colour) = state.awaiting_frame.take() {
                state.colour = colour;
                state.paint(qh);
                emit(json!({ "event": "click-painted" }));
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(this: &mut Self, pointer: &WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                emit(json!({ "event": "pointer-enter", "x": surface_x, "y": surface_y }));
                if let (Some(constraints), None) = (&this.constraints, &this.locked_pointer) {
                    this.locked_pointer =
                        Some(constraints.lock_pointer(&this.surface, pointer, None, Lifetime::Persistent, qh, ()));
                }
                if let Some((colour, size, scale)) = this.cursor {
                    if this.cursor_surface.is_none() {
                        let surface = this.compositor.create_surface(qh, ());
                        let pixels = wl::tinted(size, size, colour, None, Some(0xff));
                        let buffer = ShmBuffer::new(&this.shm, qh, size, size, wl_shm::Format::Argb8888, &pixels)
                            .expect("cannot make a cursor buffer");
                        surface.set_buffer_scale(scale);
                        surface.attach(Some(&buffer.buffer), 0, 0);
                        surface.damage_buffer(0, 0, size as i32, size as i32);
                        surface.commit();
                        this.cursor_surface = Some((surface, buffer));
                    }
                    if let Some((surface, _)) = &this.cursor_surface {
                        let hotspot = (size as i32 / scale) / 2;
                        pointer.set_cursor(serial, Some(surface), hotspot, hotspot);
                        emit(json!({ "event": "cursor-set" }));
                    }
                }
            }
            wl_pointer::Event::Leave { .. } => emit(json!({ "event": "pointer-leave" })),
            wl_pointer::Event::Button { button, state, .. } => {
                let state = match state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => "pressed",
                    _ => "released",
                };
                emit(json!({ "event": "button", "button": button, "state": state }));
                if let (Some(colour), "pressed") = (this.click_colour, state) {
                    if this.click_via_frame {
                        // Ask for a frame callback with an empty commit and paint when it is due.
                        this.awaiting_frame = Some(colour);
                        this.surface.frame(qh, ());
                        this.surface.commit();
                    } else {
                        this.colour = colour;
                        this.paint(qh);
                        emit(json!({ "event": "click-painted" }));
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(_: &mut Self, _: &WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Enter { .. } => emit(json!({ "event": "keyboard-enter" })),
            wl_keyboard::Event::Leave { .. } => emit(json!({ "event": "keyboard-leave" })),
            wl_keyboard::Event::Key { key, state, .. } => {
                let state = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => "pressed",
                    _ => "released",
                };
                emit(json!({ "event": "key", "key": key, "state": state }));
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore ZwpPointerConstraintsV1);

impl Dispatch<ZwpLockedPointerV1, ()> for State {
    fn event(_: &mut Self, _: &ZwpLockedPointerV1, event: zwp_locked_pointer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => emit(json!({ "event": "pointer-locked" })),
            zwp_locked_pointer_v1::Event::Unlocked => emit(json!({ "event": "pointer-unlocked" })),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ExtBackgroundEffectSurfaceV1);
delegate_noop!(State: ignore OrgKdeKwinBlurManager);
delegate_noop!(State: ignore OrgKdeKwinBlur);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore XdgActivationV1);
delegate_noop!(State: ignore XdgPositioner);
delegate_noop!(State: ignore XdgToplevelIconManagerV1);
delegate_noop!(State: ignore XdgToplevelIconV1);
delegate_noop!(State: ignore ZwpIdleInhibitManagerV1);
delegate_noop!(State: ignore ZwpIdleInhibitorV1);
