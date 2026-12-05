//! `skarn --ui-preview [out-dir]`: the widget kit rendered offscreen, without KMS.
//!
//! The screencast picker ([`ScreencastPicker`]) in three configurations — one, two and three
//! made-up monitors; with fourteen windows and with none open; one source and several; with and
//! without the Remember switch — and once for a screenshot, and the global shortcuts dialog
//! ([`ShortcutsDialog`]) with a row of every kind are shown by the modal manager ([`Ui`]) over a
//! stand-in desktop, as they
//! would be on a real output: the manager puts the card on its host output and the scrim over
//! it, and draws them with the real [`Painter`]. They are rendered through an
//! [`OutputDamageTracker`] into offscreen textures, at scales 1, 1.5 and 2, once into an sRGB
//! target and once into an FP16 PQ/BT.2020 one as on an HDR output. The picker's live
//! thumbnails are stand-ins: textures of one colour each, drawn through the same thumbnail path
//! as the real ones and keyed as the picker keys them; the one-monitor picker and one window
//! have none and show placeholders. The dialogs are brought into the state they are shown in
//! with the manager's input handling, which must reach the state the kit's own input handling
//! (and, for what the keys do to the shortcuts dialog, the dialog's own) does: the keyboard
//! focused the first tile, the wheel scrolled the picker's list so that the viewport cuts
//! through pictures, the pointer hovers a tile; the keyboard made the last row of the shortcuts
//! dialog wait for a shortcut and pressed a key that could type, the pointer hovers Cancel.
//!
//! Each render is checked, and written to `<out-dir>/<dialog>-<scale>x-<sdr|hdr>.png`:
//!
//! * **Pixels.** On a grid over the whole output, what was rendered matches a model of the
//!   frame computed on the CPU: the colours of every fill and picture under the point,
//!   blended back to front (in the PQ encoding for HDR, after converting each colour the way
//!   the shaders do). Points near an edge, in a rounded corner or on text, icons and glyphs,
//!   whose pixels depend on rounding and rasterisation, are left out. Pictures cut by the
//!   scroll viewport are checked right inside the viewport's edge (the picture) and right
//!   outside it (not the picture).
//! * **Damage.** Drawing the dialog again into the same texture damages nothing; moving the
//!   pointer to another widget damages only the two widgets.
//! * **Other outputs.** A second output next to the host shows the scrim over the desktop and
//!   nothing else.
//!
//! The sharing indicator ([`Indicator`]) is rendered for the same outputs as the overlays draw
//! it, over the stand-in desktop, once sharing has gone on for its delay, and written to
//! `<out-dir>/indicator-<scale>x-<sdr|hdr>.png`. Its pixels are checked against the model like
//! a dialog's, and the middle of its dot and of the pill beside it on their own (the grid seldom
//! lands there); it sits in the top-right corner, an idle second render damages nothing, the
//! output next to it shows it too, and when sharing ends it goes and leaves the desktop alone.
//!
//! The colour picker ([`ColorPicker`]) is shown by the modal manager too, with the pointer over
//! the stand-in desktop, and written to `<out-dir>/color-picker-<scale>x-<sdr|hdr>.png`. Its
//! pixels are checked against the model like a dialog's, without a scrim (the desktop stays as
//! it is), and the crosshair's lines, too thin for the grid, on their own: the line in its halo,
//! and the pixel under the pointer, which the crosshair leaves free. The pointer is a crosshair;
//! an idle second render damages nothing; moving the pointer damages only where the crosshair
//! was and is; and on the output next to it the manager draws nothing until the pointer goes
//! there, when the crosshair follows it and the card stays.
//!
//! The window picker ([`PickWindow`]) is shown the same way, the pointer over the stand-in
//! desktop's first window as the compositor reports it, and written to
//! `<out-dir>/pick-window-<scale>x-<sdr|hdr>.png`. Its pixels are checked against the model like
//! the colour picker's, and the ring's sides, too thin for the grid, on their own (the accent,
//! opaque). An idle second render damages nothing; a window across both outputs is outlined on
//! both, each drawing its part of the ring and only the picker's output the card; over the
//! desktop the ring goes and a click picks nothing, and a click on a window picks it at once.
//!
//! The window switcher ([`Switcher`](super::switcher::Switcher)) is shown for 2, 7, 30 and 60
//! made-up windows the same way, written to `<out-dir>/switcher-<windows>-<scale>x-<sdr|hdr>.png`
//! (`src/ui/preview/switcher.rs`): the pixels, that it draws nothing while it pends, and what Tab and
//! the pointer damage.
//!
//! The kit's paragraphs and secrets (02 §4.2, §4.5) are drawn on a card of their own in the panel
//! font: a notification body with a bold run, an italic one and a link, cut to three lines, the
//! same body in one centred line, and a password field's dots, written to
//! `<out-dir>/paragraphs-<scale>x-<sdr|hdr>.png`. The card is checked against the model around the
//! text, the link is looked for in its colour inside the box layout gave it, one more character
//! of the secret damages nothing but its dots, and an idle render damages nothing.
//!
//! The kit's shapes (02 §6.1) are drawn on a card of their own: a 240° speed dial with round caps,
//! its needle and hub, a ring at three quarters, a rounded outline and a gradient, written to
//! `<out-dir>/shapes-<scale>x-<sdr|hdr>.png`. Points on each stroke, in the dial's opening, past
//! the value's round cap, on the needle, inside the ring and the outline, and at both ends and the
//! middle of the gradient are checked against the colours the shapes were given; the card around
//! them against the model. An idle render and an easing step too small to see (under 1/64°)
//! damage nothing; a visible step damages the dial and nothing else.
//!
//! The panel's widgets (02 §12.1–§12.4) are drawn on a card of their own in the panel's
//! translucent theme: a strip of the bar with three buttons (one of them open), a segmented
//! control, a slider, a progress line, two list rows (one selected) and a count badge, written to
//! `<out-dir>/widgets-<scale>x-<sdr|hdr>.png`. The card is checked against the model over the
//! stand-in desktop; an idle render damages nothing, and hovering a bar button, moving the
//! slider, stepping the line a pixel and choosing the other tab each damage only that widget.
//!
//! The panel's host (02 §7, §17.3) is rendered for the same outputs by its own scenes
//! (`src/panel/host/preview.rs`): the bar, its damage, a popup with its shadow, a stack of toasts
//! and a fullscreen window, painted by the display's scene code from a stand-in source, written to
//! `<out-dir>/host-<scene>-<scale>x-<sdr|hdr>.png`.
//!
//! The PNGs are 8-bit sRGB, and for HDR 16-bit PQ/BT.2020 with a `cICP` chunk, which
//! HDR-capable viewers show as an HDR output would.

use std::{
    collections::HashMap,
    error::Error,
    fmt::Display,
    fs,
    io::BufWriter,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use skarn_protocols::portal::v1::server::{
    skarn_remote_desktop_manager_v1::Device as RemoteDevice,
    skarn_screencast_picker_v1::{PersistMode, SourceType},
    skarn_shortcut_v1::SkarnShortcutV1,
    skarn_shortcuts_dialog_v1::Mode as DialogMode,
};
use smithay::{
    backend::{
        allocator::Fourcc,
        input::ButtonState,
        renderer::{
            damage::OutputDamageTracker, Bind, Color32F, ExportMem, Frame as _, ImportMem, Offscreen, Renderer,
            Texture as _,
        },
    },
    input::{
        keyboard::{Keycode, Keysym, ModifiersState},
        pointer::CursorIcon,
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::wayland_server::backend::ObjectId,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use super::{
    card_origin,
    color_picker::{self, ColorPicker},
    consent::{ConsentDialog, ConsentSpec},
    indicator::{self, Indicator},
    kit::{
        grow,
        image::{ImageLimit, ImageSource},
        inset,
        measure::{MeasureCache, TextMeasure},
        nav,
        paint::{Painter, ThumbImage, ThumbSource},
        rect,
        shape::ShapeKey,
        text::ParagraphMetrics,
        widget_id,
        widgets::{
            dropdown,
            menu::{self, MenuItem, MenuKind, MenuModel},
            tooltip, Ctx,
        },
        Align, Caps, Fit, Font, FontFamily, Frame, ImageKey, ImageStyle, Paint, Prim, Rect, RichText,
        RoundClip, Shape, SmallStops, Span, Theme, ThumbKey, WidgetId, WidgetState,
    },
    output_logical,
    pick_window::{self, PickWindow},
    picker::{
        self, thumb_key, tile_id, AppInfo, OutputEntry, PickerPurpose, PickerSpec, ScreencastPicker, WindowEntry,
    },
    screenshot as ui_screenshot,
    shortcuts::{self, chip_id, RowSpec, ShortcutsDialog, ShortcutsSpec},
    strings, Activation, Dialog, IpcPick, Modal, ModalOwner, Outcome, PointerSpot, Reaction, RepeatInfo, SourceKey, Ui,
    UiCommand, UiKey, WindowOutcome, WindowUnder, BTN_LEFT,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    capture::{views::ViewTexture, CaptureState},
    color::{math, ImageDescription, OutputColorState, SdrTransfer},
    config::{self, parse_keybind, Action},
    decor::{physical_rect, Decorations, IconSource, Rgba},
    panel::host::place::SUBMENU_OVERLAP,
    ipc::{ConnId, JobId},
    portal::shortcuts::ShortcutGrabs,
    render::{VulkanRenderer, VulkanTexture},
    screenshot::{
        compose::GridOutput,
        config::ScreenshotConfig,
        freeze::{FrozenView, FrozenWindow},
        InteractiveStart, ScreenshotId,
    },
};

mod switcher;

/// The outputs the dialogs are rendered for: size in pixels and scale.
const OUTPUTS: [((i32, i32), f64); 3] = [((1920, 1080), 1.0), ((2560, 1440), 1.5), ((3840, 2160), 2.0)];

/// Where the output shows no element at all (nowhere: the stand-in desktop covers it).
const CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

/// Runs the preview, writing the PNGs into `out_dir` (default `ui-preview`); returns the
/// directory. Fails when a check fails.
pub fn run(out_dir: Option<&str>) -> Result<PathBuf, Box<dyn Error>> {
    let dir = PathBuf::from(out_dir.unwrap_or("ui-preview"));
    fs::create_dir_all(&dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    let mut renderer = VulkanRenderer::new_for_any_device()?;
    println!("ui preview on {}", renderer.device_name());

    // The user's `[decorations]`, so the preview shows the dialogs as they will look.
    let path = config::config_path();
    let decorations = match config::load(&path) {
        Ok(config) => {
            println!("theme from {} ([decorations])", path.display());
            config.decorations
        }
        Err(err) => {
            println!("theme: the defaults ({err})");
            Default::default()
        }
    };
    let mut deco = Decorations::new(&decorations);
    let theme = Theme::new(deco.config(), deco.generation());

    let mut report = Report::default();
    for sample in Sample::ALL {
        renderer.set_output_color(OutputColorState::SDR);
        let pictures = Rc::new(Pictures::new(&mut renderer, &sample.pictures())?);
        for (size, scale) in OUTPUTS {
            for hdr in [false, true] {
                let output = PreviewOutput::new(size.into(), scale, hdr);
                preview(
                    &mut renderer,
                    &mut deco,
                    &theme,
                    sample,
                    &output,
                    &pictures,
                    &dir,
                    &mut report,
                )?;
            }
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_indicator(&mut renderer, &mut deco, &output, &dir, &mut report)?;
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_color_picker(&mut renderer, &mut deco, &theme, &output, &dir, &mut report)?;
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_pick_window(&mut renderer, &mut deco, &theme, &output, &dir, &mut report)?;
        }
    }
    switcher::run(&mut renderer, &mut deco, &theme, &dir, &mut report)?;
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_images(&mut renderer, &decorations, &output, &dir, &mut report)?;
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_panel_images(&mut renderer, &decorations, &output, &mut report)?;
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_paragraphs(&mut renderer, &decorations, &output, &dir, &mut report)?;
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_shapes(&mut renderer, &mut deco, &output, &dir, &mut report)?;
        }
    }
    for (size, scale) in OUTPUTS {
        for hdr in [false, true] {
            let output = PreviewOutput::new(size.into(), scale, hdr);
            preview_widgets(&mut renderer, &decorations, &output, &dir, &mut report)?;
            preview_menus(&mut renderer, &decorations, &output, &dir, &mut report)?;
            crate::panel::host::preview::run(&mut renderer, &decorations, &output, &dir, &mut report)?;
        }
    }
    // The panel's scenes (CMP.1 and each component after it): a 1280 × 720 output.
    crate::panel::preview::run(&mut renderer, &decorations, &dir, &mut report)?;
    for shot in Shot::ALL {
        for (size, scale) in OUTPUTS {
            for hdr in [false, true] {
                let output = PreviewOutput::new(size.into(), scale, hdr);
                preview_screenshot(&mut renderer, &mut deco, &theme, shot, &output, &dir, &mut report)?;
            }
        }
    }
    renderer.set_output_color(OutputColorState::SDR);
    println!("{} checks passed, {} failed", report.passed, report.failed);
    if report.failed > 0 {
        return Err(format!("{} checks failed", report.failed).into());
    }
    Ok(dir)
}

/// Collects PASS/FAIL results.
#[derive(Default)]
pub(crate) struct Report {
    passed: usize,
    failed: usize,
}

impl Report {
    pub(crate) fn check(&mut self, name: &str, ok: bool, detail: impl Display) {
        if ok {
            self.passed += 1;
            println!("PASS  {name}: {detail}");
        } else {
            self.failed += 1;
            println!("FAIL  {name}: {detail}");
        }
    }
}

/// An output a dialog is rendered for.
pub(crate) struct PreviewOutput {
    pub(crate) size: Size<i32, Physical>,
    pub(crate) scale: f64,
    pub(crate) color: OutputColorState,
}

impl PreviewOutput {
    pub(crate) fn new(size: Size<i32, Physical>, scale: f64, hdr: bool) -> PreviewOutput {
        let color = if hdr {
            OutputColorState::hdr(
                None,
                None,
                None,
                OutputColorState::DEFAULT_SDR_WHITE,
                SdrTransfer::Gamma22,
            )
        } else {
            OutputColorState::SDR
        };
        PreviewOutput { size, scale, color }
    }

    /// The output's size in logical pixels, as the space lays it out.
    pub(crate) fn logical(&self) -> Size<i32, Logical> {
        self.size.to_f64().to_logical(self.scale).to_i32_ceil()
    }

    /// The output as the compositor would have it, named `name`, at `location` in the global
    /// space.
    pub(crate) fn output(&self, name: &str, location: Point<i32, Logical>) -> Output {
        let properties = PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "UI preview".into(),
            serial_number: String::new(),
        };
        let output = Output::new(name.to_owned(), properties);
        let mode = Mode {
            size: self.size,
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(smithay::output::Scale::Fractional(self.scale)),
            Some(location),
        );
        output
    }

    pub(crate) fn fourcc(&self) -> Fourcc {
        if self.color.is_hdr() {
            Fourcc::Abgr16161616f
        } else {
            Fourcc::Argb8888
        }
    }

    /// The name of the render of `what` (a sample dialog, the indicator) for this output.
    pub(crate) fn name(&self, what: &str) -> String {
        let mode = if self.color.is_hdr() { "hdr" } else { "sdr" };
        format!("{what}-{}x-{mode}", self.scale)
    }

    /// The colour of pixel (`x`, `y`) of a readback as floats (R, G, B, A), in the output's
    /// encoding.
    fn pixel(&self, data: &[u8], x: i32, y: i32) -> [f32; 4] {
        let index = (y * self.size.w + x) as usize;
        if self.color.is_hdr() {
            let px = &data[index * 8..index * 8 + 8];
            let half = |i: usize| f16_to_f32(u16::from_le_bytes([px[2 * i], px[2 * i + 1]]));
            [half(0), half(1), half(2), half(3)]
        } else {
            let px = &data[index * 4..index * 4 + 4];
            [px[2], px[1], px[0], px[3]].map(|c| f32::from(c) / 255.0)
        }
    }

    /// How far a rendered pixel may be from the model: two 8-bit steps in sRGB (every blend
    /// rounds to the target's precision), a little more in PQ (the shader's float maths).
    fn tolerance(&self) -> f32 {
        if self.color.is_hdr() {
            4e-3
        } else {
            2.5 / 255.0
        }
    }
}

// ---- the sample dialogs -------------------------------------------------------------------

/// How far the picker's list is scrolled.
const PICKER_SCROLL: f64 = 90.0;

/// A made-up monitor: connector, what its EDID says (vendor, and monitor name or product
/// code), mode, scale and the colour of its picture.
struct Monitor {
    name: &'static str,
    make: &'static str,
    model: &'static str,
    mode: (i32, i32),
    scale: f64,
    colour: Rgba,
}

impl Monitor {
    /// The picker's entry of the monitor, as it would make it of the output.
    fn entry(&self) -> OutputEntry {
        OutputEntry {
            name: self.name.into(),
            label: picker::monitor_label(self.make, self.model, self.name),
            detail: strings::output_detail(self.name, self.mode.0, self.mode.1, self.scale),
            size: self.mode.into(),
        }
    }

    /// The size of its stand-in picture: 448 pixels wide, in its shape.
    fn picture(&self) -> Size<i32, Physical> {
        (448, 448 * self.mode.1 / self.mode.0).into()
    }
}

/// A laptop's panel without a monitor name.
const LAPTOP: Monitor = Monitor {
    name: "eDP-1",
    make: "BOE",
    model: "0BCA",
    mode: (2880, 1800),
    scale: 1.75,
    colour: Rgba::rgb(0x3a, 0x6e, 0xa5),
};

const MONITORS: [Monitor; 3] = [
    Monitor {
        name: "DP-1",
        make: "Dell",
        model: "DELL U2723QE",
        mode: (3840, 2160),
        scale: 1.5,
        colour: Rgba::rgb(0x3a, 0x6e, 0xa5),
    },
    Monitor {
        name: "HDMI-A-1",
        make: "LG",
        model: "LG ULTRAGEAR",
        mode: (2560, 1440),
        scale: 1.0,
        colour: Rgba::rgb(0x5c, 0x8a, 0x4a),
    },
    Monitor {
        name: "DP-2",
        make: "Samsung",
        model: "0F2A",
        mode: (1920, 1080),
        scale: 1.0,
        colour: Rgba::rgb(0x9e, 0x7c, 0x3a),
    },
];

/// The colour of the "All monitors" picture.
const ALL_OUTPUTS_COLOUR: Rgba = Rgba::rgb(0x8a, 0x5c, 0x9e);

/// A made-up window: title, application name and id, the size of its picture (`None`: no
/// picture yet) and the picture's colour.
struct Window {
    title: &'static str,
    app: &'static str,
    app_id: &'static str,
    picture: Option<(i32, i32)>,
    colour: Rgba,
}

const fn window(
    title: &'static str,
    app: &'static str,
    app_id: &'static str,
    picture: Option<(i32, i32)>,
    colour: Rgba,
) -> Window {
    Window {
        title,
        app,
        app_id,
        picture,
        colour,
    }
}

const WINDOWS: [Window; 14] = [
    window(
        "Skarn — Mozilla Firefox",
        "Firefox",
        "firefox",
        Some((368, 230)),
        Rgba::rgb(0xc8, 0x6a, 0x2e),
    ),
    window(
        "~/src/skarn: cargo test",
        "Alacritty",
        "Alacritty",
        Some((348, 232)),
        Rgba::rgb(0x2f, 0x2f, 0x2f),
    ),
    window(
        "paint.rs — skarn — Visual Studio Code",
        "Visual Studio Code",
        "code",
        Some((368, 226)),
        Rgba::rgb(0x1f, 0x5f, 0x9f),
    ),
    window(
        "Downloads",
        "Files",
        "org.gnome.Nautilus",
        Some((206, 232)),
        Rgba::rgb(0xe5, 0xe5, 0xe5),
    ),
    window(
        "Inbox — Thunderbird",
        "Thunderbird",
        "thunderbird",
        None,
        Rgba::rgb(0, 0, 0),
    ),
    window("Steam", "Steam", "steam", Some((348, 232)), Rgba::rgb(0x17, 0x1d, 0x25)),
    window(
        "Picture-in-Picture",
        "Firefox",
        "firefox",
        Some((103, 232)),
        Rgba::rgb(0x9f, 0x2f, 0x5f),
    ),
    window(
        "Liked Songs",
        "Spotify",
        "spotify",
        Some((368, 230)),
        Rgba::rgb(0x1d, 0xb9, 0x54),
    ),
    window(
        "#general — Discord",
        "Discord",
        "discord",
        Some((368, 212)),
        Rgba::rgb(0x58, 0x65, 0xf2),
    ),
    window(
        "Untitled — GIMP",
        "GNU Image Manipulation Program",
        "gimp",
        Some((368, 240)),
        Rgba::rgb(0x6f, 0x6a, 0x5f),
    ),
    window("foot", "foot", "foot", Some((300, 232)), Rgba::rgb(0x10, 0x10, 0x10)),
    window(
        "Settings",
        "Settings",
        "org.gnome.Settings",
        Some((310, 232)),
        Rgba::rgb(0xf6, 0xf5, 0xf4),
    ),
    window(
        "Calculator",
        "Calculator",
        "org.gnome.Calculator",
        Some((180, 232)),
        Rgba::rgb(0x3d, 0x3d, 0x3d),
    ),
    window(
        "Timeline — Blender",
        "Blender",
        "blender",
        Some((368, 92)),
        Rgba::rgb(0xe8, 0x7d, 0x0d),
    ),
];

impl Window {
    /// The picker's entry of the window, the `index`th of [`WINDOWS`].
    fn entry(&self, index: usize) -> WindowEntry {
        WindowEntry {
            identifier: window_key(index),
            title: self.title.into(),
            app: self.app.into(),
            icon: IconSource {
                app_id: self.app_id.into(),
                ..IconSource::default()
            },
            size: self.picture.unwrap_or((800, 600)).into(),
        }
    }
}

/// A made-up global shortcut of OBS Studio's: its id, what it does, the trigger OBS suggests, the
/// one the user gave it before, and whether OBS asks for it for the first time.
struct Shortcut {
    id: &'static str,
    description: &'static str,
    preferred: Option<&'static str>,
    current: Option<&'static str>,
    new: bool,
}

impl Shortcut {
    /// The row as the portal adds it.
    fn row(&self) -> RowSpec {
        RowSpec {
            id: self.id.into(),
            description: self.description.into(),
            preferred: self.preferred.map(Into::into),
            current: self.current.map(Into::into),
            new: self.new,
        }
    }
}

/// The rows of the shortcuts dialog: one suggested and free, one without a trigger, one whose
/// trigger Skarn's `reload-config` binding has now ([`BINDS`]), and one the keyboard makes wait
/// ([`WAITING`]).
const SHORTCUTS: [Shortcut; 4] = [
    Shortcut {
        id: "toggle-recording",
        description: "Toggle recording",
        preferred: Some("CTRL+ALT+r"),
        current: None,
        new: true,
    },
    Shortcut {
        id: "push-to-talk",
        description: "Push to talk",
        preferred: None,
        current: None,
        new: false,
    },
    Shortcut {
        id: "toggle-stream",
        description: "Toggle stream",
        preferred: None,
        current: Some("Super+r"),
        new: false,
    },
    Shortcut {
        id: "mute-microphone",
        description: "Mute microphone",
        preferred: None,
        current: None,
        new: true,
    },
];

/// Skarn's key bindings in the shortcuts sample.
const BINDS: [(&str, Action); 2] = [
    ("Super+R", Action::ReloadConfig {}),
    ("Super+Shift+E", Action::Exit {}),
];

/// The row of the shortcuts dialog that waits for a shortcut, after a key that could type.
const WAITING: usize = 3;

/// How many of [`WINDOWS`] the screenshot picker offers.
const SCREENSHOT_WINDOWS: usize = 6;

/// The sample dialogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sample {
    /// The screencast picker as OBS Studio asks for it on a laptop: monitors only, one of them,
    /// selected (the portal preselected it); nothing to remember; OBS's icon not found. No live
    /// pictures yet, so the tile shows its placeholder.
    PickerOneMonitor,
    /// The picker as Firefox asks for it with two monitors: monitors, "All monitors" and
    /// fourteen windows (the list scrolls), several at once, remembered; HDMI-A-1 and a window
    /// selected. Stand-in pictures, one window without one.
    PickerTwoMonitors,
    /// The picker for an application that did not say who it is, with three monitors: "All
    /// monitors" selected, windows allowed but none open, the cursor hidden, remembered only
    /// while the application runs (off).
    PickerThreeMonitors,
    /// The picker for a screenshot as GIMP asks for it with two monitors and six windows: one
    /// source, the window GIMP preselected; no Remember switch, whatever GIMP asked.
    Screenshot,
    /// The global shortcuts dialog as OBS Studio asks for its shortcuts ([`SHORTCUTS`]): one
    /// row's trigger is Skarn's now, so Allow is disabled, and the last row waits for a shortcut
    /// after a key that could type.
    Shortcuts,
    /// The remote control dialog as a remote desktop server asks for the keyboard, the pointer
    /// and the touchscreen: up for longer than its guard, so Allow works.
    Consent,
}

impl Sample {
    const ALL: [Sample; 6] = [
        Sample::PickerOneMonitor,
        Sample::PickerTwoMonitors,
        Sample::PickerThreeMonitors,
        Sample::Screenshot,
        Sample::Shortcuts,
        Sample::Consent,
    ];

    fn name(self) -> &'static str {
        match self {
            Sample::PickerOneMonitor => "picker-1-monitor",
            Sample::PickerTwoMonitors => "picker-2-monitors",
            Sample::PickerThreeMonitors => "picker-3-monitors",
            Sample::Screenshot => "screenshot-picker",
            Sample::Shortcuts => "shortcuts",
            Sample::Consent => "remote-control",
        }
    }

    /// The real screencast picker of the sample, shown at 0 and up for longer than its guard,
    /// so Share works; `None` for the other dialogs.
    fn picker(self) -> Option<ScreencastPicker> {
        let (spec, app, outputs, windows) = match self {
            Sample::PickerOneMonitor => {
                let spec = PickerSpec {
                    app_id: "com.obsproject.Studio".into(),
                    types: SourceType::Monitor,
                    cursor_visible: true,
                    preselect: vec![SourceKey::Output(LAPTOP.name.into())],
                    ..PickerSpec::default()
                };
                // Without its icon, as when it is not installed: a generic picture.
                let obs = AppInfo {
                    name: Some("OBS Studio".into()),
                    icon: IconSource::default(),
                };
                (spec, obs, vec![LAPTOP.entry()], Vec::new())
            }
            Sample::PickerTwoMonitors => {
                let spec = PickerSpec {
                    app_id: "firefox".into(),
                    types: SourceType::all(),
                    multiple: true,
                    cursor_visible: true,
                    persist: PersistMode::Persistent,
                    remember: true,
                    preselect: vec![
                        SourceKey::Output(MONITORS[1].name.into()),
                        SourceKey::Toplevel(window_key(2)),
                    ],
                    ..PickerSpec::default()
                };
                let outputs = MONITORS[..2].iter().map(Monitor::entry).collect();
                let windows = WINDOWS
                    .iter()
                    .enumerate()
                    .map(|(index, window)| window.entry(index))
                    .collect();
                (spec, app("Firefox", "firefox"), outputs, windows)
            }
            Sample::PickerThreeMonitors => {
                let spec = PickerSpec {
                    types: SourceType::all(),
                    multiple: true,
                    persist: PersistMode::Transient,
                    preselect: vec![SourceKey::AllOutputs],
                    ..PickerSpec::default()
                };
                let outputs = MONITORS.iter().map(Monitor::entry).collect();
                (spec, AppInfo::default(), outputs, Vec::new())
            }
            Sample::Screenshot => {
                let spec = PickerSpec {
                    purpose: PickerPurpose::Screenshot,
                    app_id: "gimp".into(),
                    types: SourceType::all(),
                    // Asked for, and ignored: a screenshot is one source, never remembered.
                    multiple: true,
                    persist: PersistMode::Persistent,
                    remember: true,
                    preselect: vec![SourceKey::Toplevel(window_key(1))],
                    ..PickerSpec::default()
                };
                let outputs = MONITORS[..2].iter().map(Monitor::entry).collect();
                let windows = WINDOWS[..SCREENSHOT_WINDOWS]
                    .iter()
                    .enumerate()
                    .map(|(index, window)| window.entry(index))
                    .collect();
                // Without its icon, as Skarn shows it when GIMP's is not installed: a generic
                // picture.
                let gimp = AppInfo {
                    name: Some("GIMP".into()),
                    icon: IconSource::default(),
                };
                (spec, gimp, outputs, windows)
            }
            Sample::Shortcuts | Sample::Consent => return None,
        };
        let mut picker = ScreencastPicker::new(spec, app);
        picker.update(outputs, windows);
        picker.shown(&mut WidgetState::default(), Duration::ZERO);
        picker.tick(picker::GUARD);
        Some(picker)
    }

    /// The real global shortcuts dialog of the sample as it appears, shown at 0 and up for
    /// longer than its guard; `None` for the other dialogs.
    fn shortcuts(self) -> Option<ShortcutsDialog> {
        if self != Sample::Shortcuts {
            return None;
        }
        let spec = ShortcutsSpec {
            app_id: "com.obsproject.Studio".into(),
            mode: DialogMode::Bind,
            rows: SHORTCUTS.iter().map(Shortcut::row).collect(),
            ..ShortcutsSpec::default()
        };
        let binds: Vec<_> = BINDS
            .iter()
            .map(|(chord, action)| parse_keybind(chord, action.clone()).expect("a valid binding"))
            .collect();
        let grabs = ShortcutGrabs::<SkarnShortcutV1>::default();
        let taken = shortcuts::taken(&grabs, &binds, &spec.app_id, &[], |_| None);
        // Without its icon, as Skarn shows it when OBS's is not installed: a generic picture.
        let obs = AppInfo {
            name: Some("OBS Studio".into()),
            icon: IconSource::default(),
        };
        let mut dialog = ShortcutsDialog::new(spec, obs);
        dialog.update(taken);
        dialog.shown(&mut WidgetState::default(), Duration::ZERO);
        dialog.tick(picker::GUARD);
        Some(dialog)
    }

    /// The real remote control dialog of the sample, shown at 0 and up for longer than its
    /// guard; `None` for the other dialogs.
    fn consent(self) -> Option<ConsentDialog> {
        if self != Sample::Consent {
            return None;
        }
        let spec = ConsentSpec {
            app_id: "org.example.RemoteDesktop".into(),
            app_name: String::new(),
            parent_window: String::new(),
            devices: RemoteDevice::all(),
        };
        // Without its icon, as Skarn shows an application whose icon is not installed.
        let server = AppInfo {
            name: Some("Remote Desktop Server".into()),
            icon: IconSource::default(),
        };
        let mut dialog = ConsentDialog::new(&spec, server);
        dialog.shown(&mut WidgetState::default(), Duration::ZERO);
        dialog.tick(picker::GUARD);
        Some(dialog)
    }

    /// The real dialog of the sample, as it appears.
    fn dialog(self) -> Box<dyn Dialog> {
        if let Some(picker) = self.picker() {
            return Box::new(picker);
        }
        if let Some(consent) = self.consent() {
            return Box::new(consent);
        }
        Box::new(self.shortcuts().expect("the shortcuts sample"))
    }

    /// The dialog laid out for an output of logical size `host`, as it is rendered: the
    /// shortcuts dialog with the row [`WAITING`] waiting after a key that could type, as the
    /// keys of [`Sample::keys`] leave it.
    fn layout(self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        if let Some(picker) = self.picker() {
            return picker.layout(theme, state, host);
        }
        if let Some(consent) = self.consent() {
            return consent.layout(theme, state, host);
        }
        let mut dialog = self.shortcuts().expect("the shortcuts sample");
        dialog.activate(chip_id(WAITING), Activation::Enter, picker::GUARD);
        dialog.key(&press(Keysym::m), &mut WidgetState::default(), picker::GUARD);
        dialog.layout(theme, state, host)
    }

    /// The keys pressed in the dialog before it is rendered: Home, and for the shortcuts dialog
    /// Tab to the row [`WAITING`], Enter (the row waits) and a key that could type.
    fn keys(self) -> Vec<Keysym> {
        let mut keys = vec![Keysym::Home];
        if self == Sample::Shortcuts {
            keys.extend(std::iter::repeat(Keysym::Tab).take(WAITING));
            keys.extend([Keysym::Return, Keysym::m]);
        }
        keys
    }

    /// The stand-in pictures the dialog shows.
    fn pictures(self) -> Vec<(ThumbKey, Size<i32, Physical>, Rgba)> {
        let monitors = |monitors: &[Monitor], all_outputs: Size<i32, Physical>| {
            monitors
                .iter()
                .map(|monitor| {
                    let key = thumb_key(&SourceKey::Output(monitor.name.into()));
                    (key, monitor.picture(), monitor.colour)
                })
                .chain([(thumb_key(&SourceKey::AllOutputs), all_outputs, ALL_OUTPUTS_COLOUR)])
                .collect::<Vec<_>>()
        };
        match self {
            Sample::PickerOneMonitor | Sample::Shortcuts | Sample::Consent => Vec::new(),
            Sample::PickerTwoMonitors => {
                let mut pictures = monitors(&MONITORS[..2], (448, 126).into());
                for (index, window) in WINDOWS.iter().enumerate() {
                    if let Some(size) = window.picture {
                        let key = thumb_key(&SourceKey::Toplevel(window_key(index)));
                        pictures.push((key, size.into(), window.colour));
                    }
                }
                pictures
            }
            Sample::PickerThreeMonitors => monitors(&MONITORS, (448, 92).into()),
            Sample::Screenshot => {
                let mut pictures = monitors(&MONITORS[..2], (448, 126).into());
                for (index, window) in WINDOWS[..SCREENSHOT_WINDOWS].iter().enumerate() {
                    if let Some(size) = window.picture {
                        let key = thumb_key(&SourceKey::Toplevel(window_key(index)));
                        pictures.push((key, size.into(), window.colour));
                    }
                }
                pictures
            }
        }
    }

    /// The state the dialog is shown in, reached with the kit's input handling.
    fn interact(self, theme: &Theme, host: Size<i32, Logical>) -> WidgetState {
        let mut state = WidgetState::default();
        let frame = self.layout(theme, &state, host);
        // The keyboard was used: the first widget has the focus ring.
        nav::navigate(&frame, &mut state, nav::NavKey::First);
        if self.picker().is_some() {
            // The wheel over the list: the viewport now cuts through pictures.
            if let Some(area) = frame.scrolls.first() {
                nav::scroll(&frame, &mut state, middle(area.viewport), PICKER_SCROLL);
            }
        } else if self == Sample::Shortcuts {
            // Tab to the row that waits (Enter made it wait, which is the dialog's business).
            for _ in 0..WAITING {
                let frame = self.layout(theme, &state, host);
                nav::navigate(&frame, &mut state, nav::NavKey::Next);
            }
        }
        let frame = self.layout(theme, &state, host);
        point_at(&frame, &mut state, self.hover());
        state
    }

    /// The widget the pointer is over when the dialog is rendered.
    fn hover(self) -> WidgetId {
        match self {
            Sample::PickerOneMonitor => tile_id(&SourceKey::Output(LAPTOP.name.into())),
            Sample::PickerTwoMonitors | Sample::PickerThreeMonitors => tile_id(&SourceKey::AllOutputs),
            Sample::Screenshot => tile_id(&SourceKey::Output(MONITORS[1].name.into())),
            Sample::Shortcuts | Sample::Consent => widget_id("button/cancel"),
        }
    }

    /// The widget the pointer moves to for the damage check.
    fn next_hover(self) -> WidgetId {
        match self {
            Sample::PickerOneMonitor => widget_id("button/share"),
            Sample::PickerTwoMonitors => tile_id(&SourceKey::Toplevel(window_key(0))),
            Sample::PickerThreeMonitors => tile_id(&SourceKey::Output(MONITORS[0].name.into())),
            Sample::Screenshot => widget_id("button/share"),
            Sample::Shortcuts => chip_id(0),
            Sample::Consent => widget_id("button/allow"),
        }
    }
}

/// Who asks for a sample picker: `name`, with the icon of `app_id`.
fn app(name: &str, app_id: &str) -> AppInfo {
    AppInfo {
        name: Some(name.into()),
        icon: IconSource {
            app_id: app_id.into(),
            ..IconSource::default()
        },
    }
}

/// The toplevel identifier of the made-up window `index`: 32 alphanumerics, like the list's.
fn window_key(index: usize) -> String {
    format!("uipreview{index:023}")
}

/// The middle of `r`.
fn middle(r: Rect) -> Point<f64, Logical> {
    let r = r.to_f64();
    Point::from((r.loc.x + r.size.w / 2.0, r.loc.y + r.size.h / 2.0))
}

/// Moves the pointer to the middle of widget `id`.
fn point_at(frame: &Frame, state: &mut WidgetState, id: WidgetId) {
    if let Some(hit) = frame.hits.iter().find(|hit| hit.id == id) {
        nav::pointer_motion(frame, state, Some(middle(hit.rect)));
    }
}

/// The stand-in desktop under the dialog: a background and two windows.
pub(crate) fn backdrop(host: Size<i32, Logical>) -> Frame {
    let mut frame = Frame::new(host);
    let id = widget_id("backdrop");
    let (w, h) = (host.w, host.h);
    frame.fill((id, 0), frame.bounds(), Rgba::rgb(0x2e, 0x34, 0x40), [0.0; 4]);
    frame.fill(
        (id, 1),
        rect(w / 12, h / 10, w / 2, h / 2),
        Rgba::rgb(0xd8, 0xde, 0xe9),
        [10.0; 4],
    );
    frame.fill(
        (id, 2),
        rect(w * 5 / 12, h * 2 / 5, w / 2, h / 2),
        Rgba::rgb(0x88, 0xc0, 0xd0),
        [10.0; 4],
    );
    frame
}

/// The model of the scrim the modal manager draws over an output of logical size `host`.
fn scrim(theme: &Theme, host: Size<i32, Logical>) -> Frame {
    let mut frame = Frame::new(host);
    frame.fill((widget_id("scrim"), 0), frame.bounds(), theme.scrim, [0.0; 4]);
    frame
}

// ---- through the modal manager ------------------------------------------------------------

/// A sample dialog as the modal manager shows it: the real picker or shortcuts dialog, with
/// stand-in pictures. Nobody gets its answer.
struct PreviewDialog {
    dialog: Box<dyn Dialog>,
    pictures: Rc<Pictures>,
}

impl Dialog for PreviewDialog {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        self.dialog.layout(theme, state, host)
    }

    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.dialog.shown(state, now);
    }

    fn key(&mut self, key: &UiKey, state: &mut WidgetState, now: Duration) -> Reaction {
        self.dialog.key(key, state, now)
    }

    fn activate(&mut self, id: WidgetId, how: Activation, now: Duration) -> Reaction {
        self.dialog.activate(id, how, now)
    }

    fn tick(&mut self, now: Duration) -> bool {
        self.dialog.tick(now)
    }

    fn thumbnail<'a>(&'a self, key: ThumbKey, _capture: Option<&'a CaptureState>) -> Option<ThumbImage<'a>> {
        self.pictures.thumbnail(key)
    }
}

/// A modal manager showing `sample` on `host` (at the origin of the global space), without a
/// seat: nobody gets its answer, nothing is grabbed. It has been up for longer than the
/// picker's guard.
fn manager(sample: Sample, pictures: &Rc<Pictures>, theme: &Theme, host: &Output) -> Ui {
    let mut ui = Ui::default();
    let dialog = PreviewDialog {
        dialog: sample.dialog(),
        pictures: pictures.clone(),
    };
    ui.enqueue(Modal::new(dialog), ModalOwner::Picker(ObjectId::null()), None);
    let entry = ui.next_entry().expect("the dialog was queued");
    ui.begin(None);
    ui.show(entry, host, theme.clone(), Duration::ZERO);
    ui.tick(picker::GUARD);
    ui
}

/// A key press with no modifiers held.
fn press(keysym: Keysym) -> UiKey {
    UiKey {
        keycode: Keycode::new(0),
        modified: keysym,
        raw_latin: Some(keysym),
        text: None,
        mods: ModifiersState::default(),
    }
}

/// Moves the pointer over the middle of widget `id` of `frame`, the dialog on `host`.
fn point_ui_at(ui: &mut Ui, frame: &Frame, host: Size<i32, Logical>, id: WidgetId) {
    if let Some(hit) = frame.hits.iter().find(|hit| hit.id == id) {
        let origin = card_origin(host, frame.size).to_f64();
        ui.pointer_motion(origin + middle(hit.rect), Some(Rectangle::from_size(host)));
    }
}

/// Brings the dialog `ui` shows into the state [`Sample::interact`] reaches, through the modal
/// manager's input handling: the keys of [`Sample::keys`], for the picker the wheel over its
/// list, then the pointer over a widget.
fn interact_with(ui: &mut Ui, sample: Sample, theme: &Theme, host: Size<i32, Logical>) {
    let no_repeat = RepeatInfo::new(0, 0);
    for keysym in sample.keys() {
        ui.key(&press(keysym), Duration::ZERO, no_repeat);
    }
    if sample.picker().is_some() {
        let state = ui.widget_state().cloned().unwrap_or_default();
        let frame = sample.layout(theme, &state, host);
        if let Some(area) = frame.scrolls.first() {
            let origin = card_origin(host, frame.size).to_f64();
            ui.pointer_motion(origin + middle(area.viewport), Some(Rectangle::from_size(host)));
            ui.pointer_axis(PICKER_SCROLL);
        }
    }
    let state = ui.widget_state().cloned().unwrap_or_default();
    let frame = sample.layout(theme, &state, host);
    point_ui_at(ui, &frame, host, sample.hover());
}

// ---- stand-in pictures --------------------------------------------------------------------

/// A stand-in for a live thumbnail: a texture of one colour.
struct Picture {
    texture: ViewTexture,
    size: Size<i32, Physical>,
    colour: Rgba,
}

/// The stand-in pictures of a dialog, by key.
pub(crate) struct Pictures(HashMap<ThumbKey, Picture>);

impl Pictures {
    /// No pictures: for scenes without thumbnails (the panel's).
    pub(crate) fn none() -> Pictures {
        Pictures(HashMap::new())
    }

    /// Renders one texture per picture, in sRGB like the capture subsystem's thumbnails.
    pub(crate) fn new(
        renderer: &mut VulkanRenderer,
        pictures: &[(ThumbKey, Size<i32, Physical>, Rgba)],
    ) -> Result<Pictures, Box<dyn Error>> {
        let mut map = HashMap::new();
        for (key, size, colour) in pictures {
            let mut texture = renderer.create_buffer(Fourcc::Argb8888, (size.w, size.h).into())?;
            let sync = {
                let mut target = renderer.bind(&mut texture)?;
                let mut frame = renderer.render(&mut target, *size, Transform::Normal)?;
                frame.clear(colour.to_color32f(), &[Rectangle::from_size(*size)])?;
                frame.finish()?
            };
            sync.wait()
                .map_err(|err| format!("a stand-in picture did not finish: {err:?}"))?;
            map.insert(
                *key,
                Picture {
                    texture: ViewTexture::new(renderer, texture),
                    size: *size,
                    colour: *colour,
                },
            );
        }
        Ok(Pictures(map))
    }
}

impl ThumbSource for Pictures {
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>> {
        self.0.get(&key).map(|picture| ThumbImage {
            texture: &picture.texture,
            size: picture.size,
        })
    }
}

// ---- rendering ----------------------------------------------------------------------------

/// Renders `sample` for `output` through the modal manager, checks it and writes its PNG.
#[allow(clippy::too_many_arguments)]
fn preview(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    theme: &Theme,
    sample: Sample,
    output: &PreviewOutput,
    pictures: &Rc<Pictures>,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name(sample.name());
    let host = output.logical();
    let scale = Scale::from(output.scale);
    // The dialog's output, and another one right of it.
    let host_output = output.output("PREVIEW-1", (0, 0).into());
    let other_output = output.output("PREVIEW-2", (host.w, 0).into());
    let mut ui = manager(sample, pictures, theme, &host_output);
    interact_with(&mut ui, sample, theme, host);
    let state = sample.interact(theme, host);
    let reached = ui.widget_state().cloned().unwrap_or_default();
    report.check(
        &format!("{name}: input through the manager"),
        reached == state && output_logical(&host_output) == Some((host, output.scale)),
        format!(
            "focus {:?}, hover {:?}, scroll {:?}",
            reached.focused, reached.hover, reached.scroll
        ),
    );
    let frame = sample.layout(theme, &state, host);
    let origin = card_origin(host, frame.size);
    let behind = backdrop(host);
    let dimmed = scrim(theme, host);

    // What the manager draws on an output, over the desktop; and how many elements are its.
    let mut backdrop_painter = Painter::new();
    let mut paint = |ui: &mut Ui, renderer: &mut VulkanRenderer, deco: &mut Decorations, on: &Output| {
        let mut elements = ui.output_elements(on, renderer, deco, None, scale, &output.color);
        let dialog = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &**pictures,
            &output.color,
        ));
        (elements, dialog)
    };

    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);

    // The first render draws everything.
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: first render"),
        damage.is_some(),
        format!("{} elements", elements.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let under = [(&behind, (0, 0).into()), (&dimmed, (0, 0).into())];
    check_pixels(
        &name,
        output,
        &pixels,
        &[under[0], under[1], (&frame, origin)],
        pictures,
        report,
    );
    check_cuts(&name, output, &pixels, &frame, origin, &under, pictures, report);
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer moves to another widget: only the two widgets are damaged.
    let before = state.hover;
    point_ui_at(&mut ui, &frame, host, sample.next_hover());
    let after = ui.widget_state().and_then(|state| state.hover);
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let allowed: Vec<Rectangle<i32, Physical>> = [before, after]
        .into_iter()
        .flatten()
        .filter_map(|id| frame.hits.iter().find(|hit| hit.id == id))
        .map(|hit| physical_rect(origin, grow(hit.rect, 1), scale))
        .collect();
    // Widgets never overlap, so a rectangle is inside the two when the parts of it inside each
    // add up to all of it.
    let area = |r: Option<Rectangle<i32, Physical>>| r.map_or(0, |r| i64::from(r.size.w) * i64::from(r.size.h));
    let inside = |rect: &Rectangle<i32, Physical>| {
        allowed.iter().map(|a| area(rect.intersection(*a))).sum::<i64>() == area(Some(*rect))
    };
    report.check(
        &format!("{name}: hover moved"),
        after == Some(sample.next_hover()) && after != before && !damage.is_empty() && damage.iter().all(inside),
        format!("damage {damage:?} within {allowed:?}"),
    );

    // The other output: the scrim over the desktop, and nothing else.
    let mut other = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut other_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, dialog) = paint(&mut ui, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 0, &elements)?;
    report.check(
        &format!("{name}: other output"),
        dialog == 1,
        format!("{dialog} elements of the manager's (the scrim)"),
    );
    let pixels = read(renderer, &other, output.fourcc())?;
    check_pixels(
        &format!("{name} other output"),
        output,
        &pixels,
        &under,
        pictures,
        report,
    );
    Ok(())
}

// ---- the sharing indicator ----------------------------------------------------------------

/// Renders the sharing indicator for `output` as the overlays draw it on every output, over the
/// stand-in desktop, checks it and writes its PNG.
fn preview_indicator(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("indicator");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    // The output it is checked on, and another one right of it: it shows on both.
    let host_output = output.output("PREVIEW-1", (0, 0).into());
    let other_output = output.output("PREVIEW-2", (host.w, 0).into());

    // Sharing started at 0: the indicator waits for the delay, then shows.
    let mut sharing = Indicator::default();
    let waiting = sharing.update(1, true, Duration::ZERO);
    let shown = sharing.update(1, true, indicator::DELAY);
    report.check(
        &format!("{name}: shown after the delay"),
        !waiting.repaint && waiting.arm == Some(indicator::DELAY) && shown.repaint && sharing.visible(),
        format!("{waiting:?}, then {shown:?}"),
    );

    // What the indicator draws on an output, over the desktop; and how many elements are its.
    let behind = backdrop(host);
    let no_pictures = Pictures(HashMap::new());
    let mut backdrop_painter = Painter::new();
    let mut paint = |sharing: &mut Indicator, renderer: &mut VulkanRenderer, deco: &mut Decorations, on: &Output| {
        let mut elements = sharing.output_elements(on, renderer, deco, scale, &output.color);
        let pill = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, pill)
    };

    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, pill) = paint(&mut sharing, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: first render"),
        damage.is_some() && pill > 0,
        format!("{} elements, {pill} of them the indicator's", elements.len()),
    );
    let Some((frame, origin)) = sharing
        .drawn(&host_output)
        .map(|(frame, origin)| (frame.clone(), origin))
    else {
        report.check(&format!("{name}: laid out"), false, "nothing was drawn");
        return Ok(());
    };
    let corner = Point::from((host.w - indicator::MARGIN - frame.size.w, indicator::MARGIN));
    report.check(
        &format!("{name}: top-right corner"),
        origin == corner && frame.size.w > 2 * frame.size.h,
        format!("{:?} at {origin:?}", frame.size),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let drawn = [(&behind, (0, 0).into()), (&frame, origin)];
    check_pixels(&name, output, &pixels, &drawn, &no_pictures, report);
    check_pill(&name, output, &pixels, &frame, origin, report);
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(&mut sharing, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The other output shows it too, in its own top-right corner.
    let mut other = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut other_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, pill) = paint(&mut sharing, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 0, &elements)?;
    let same = sharing
        .drawn(&other_output)
        .is_some_and(|(other_frame, other_origin)| *other_frame == frame && other_origin == origin);
    report.check(
        &format!("{name}: other output"),
        pill > 0 && same,
        format!("{pill} elements of the indicator's"),
    );
    let pixels = read(renderer, &other, output.fourcc())?;
    let other_name = format!("{name} other output");
    check_pixels(&other_name, output, &pixels, &drawn, &no_pictures, report);
    check_pill(&other_name, output, &pixels, &frame, origin, report);

    // Sharing ends: the indicator goes. The output is drawn again (whatever is behind it moved
    // in the element list), and shows the desktop alone.
    let hidden = sharing.update(0, true, indicator::DELAY * 3);
    let (elements, pill) = paint(&mut sharing, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: hidden"),
        hidden.repaint && !sharing.visible() && pill == 0 && damage.is_some(),
        format!("{hidden:?}, {pill} elements of the indicator's"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let desktop = [(&behind, (0, 0).into())];
    let hidden_name = format!("{name} hidden");
    check_pixels(&hidden_name, output, &pixels, &desktop, &no_pictures, report);
    Ok(())
}

/// Checks the colours of the pill itself, which the grid over the output rarely lands on: the
/// middle of the dot, and the pill between the dot and the label.
fn check_pill(
    name: &str,
    output: &PreviewOutput,
    pixels: &[u8],
    frame: &Frame,
    origin: Point<i32, Logical>,
    report: &mut Report,
) {
    // The edge, the body and the dot, then the label.
    let fills: Vec<(Rect, Rgba)> = frame
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Fill { rect, color, .. } => Some((*rect, *color)),
            _ => None,
        })
        .collect();
    let label = frame.prims.iter().find_map(|prim| match prim {
        Prim::Text { rect, .. } => Some(*rect),
        _ => None,
    });
    let (Some((_, body)), Some((dot, danger)), Some(label)) = (fills.get(1), fills.get(2), label) else {
        report.check(&format!("{name}: the pill"), false, "no dot or no label");
        return;
    };
    let origin = origin.to_f64();
    let between = Point::from((f64::from(dot.loc.x + dot.size.w + label.loc.x) / 2.0, middle(*dot).y));
    let failures: Vec<String> = [(origin + middle(*dot), *danger), (origin + between, *body)]
        .into_iter()
        .filter_map(|(p, colour)| matches(output, pixels, p, &[colour]).err())
        .collect();
    for failure in &failures {
        println!("      {failure}");
    }
    report.check(
        &format!("{name}: the dot and the pill"),
        failures.is_empty(),
        format!("{} of 2 points wrong", failures.len()),
    );
}

// ---- the colour picker --------------------------------------------------------------------

/// Where the colour picker's pointer is, first and next, on the host output, as fractions of its
/// logical size: over the first window of the stand-in desktop, then a little further down and
/// right. On the other output it goes over the second window.
const PICK_AT: [(f64, f64); 2] = [(0.3, 0.45), (0.34, 0.5)];
const PICK_ELSEWHERE: (f64, f64) = (0.6, 0.7);

/// Renders the colour picker for `output` through the modal manager, over the stand-in desktop
/// with the pointer over it, checks it and writes its PNG.
fn preview_color_picker(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    theme: &Theme,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("color-picker");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    // The picker's output, and another one right of it.
    let host_output = output.output("PREVIEW-1", (0, 0).into());
    let other_output = output.output("PREVIEW-2", (host.w, 0).into());
    let host_area = Rectangle::from_size(host);
    let other_area = Rectangle::new((host.w, 0).into(), host);
    // A point of the output at `area` at `fraction` of its size, in the middle of a pixel.
    let at = |area: Rectangle<i32, Logical>, (x, y): (f64, f64)| {
        let size = area.size.to_f64();
        area.loc.to_f64() + Point::from(((size.w * x).floor() + 0.5, (size.h * y).floor() + 0.5))
    };
    // The pointer moves to `location` (global), as the dialogs' grab tells the manager.
    let point = |ui: &mut Ui, location: Point<f64, Logical>| {
        ui.pointer_motion(location, Some(host_area));
        let spot = [(&host_output, host_area), (&other_output, other_area)]
            .into_iter()
            .find_map(|(output, area)| PointerSpot::on(output, area, location));
        ui.pointer_spot(spot);
    };

    // Inkscape asks, and the picker has been up for longer than its guard.
    let app = || Some("Inkscape".to_owned());
    let mut ui = Ui::default();
    let owner = ModalOwner::ColorPicker(ObjectId::null());
    ui.enqueue(Modal::new(ColorPicker::new(app())), owner, None);
    let entry = ui.next_entry().expect("the colour picker was queued");
    ui.begin(None);
    ui.show(entry, &host_output, theme.clone(), Duration::ZERO);
    ui.tick(color_picker::GUARD);
    ui.take_commands();
    let first = at(host_area, PICK_AT[0]);
    point(&mut ui, first);
    let commands = ui.take_commands();
    let cursor = commands.iter().rev().find_map(|command| match command {
        UiCommand::Cursor(icon) => Some(*icon),
        _ => None,
    });
    let repaint: Vec<&str> = commands
        .iter()
        .filter_map(|command| match command {
            UiCommand::RepaintOutput(output) => Some(output.as_str()),
            _ => None,
        })
        .collect();
    report.check(
        &format!("{name}: the pointer"),
        cursor == Some(CursorIcon::Crosshair) && repaint == ["PREVIEW-1"],
        format!("{cursor:?}, drawn again: {repaint:?}"),
    );

    let model_picker = ColorPicker::new(app());
    let card = model_picker.layout(theme, &WidgetState::default(), host);
    let origin = model_picker.card_origin(host, card.size);
    let behind = backdrop(host);
    let cross = color_picker::crosshair(host, first);
    let no_pictures = Pictures(HashMap::new());

    // What the manager draws on an output, over the desktop; and how many elements are its.
    let mut backdrop_painter = Painter::new();
    let mut paint = |ui: &mut Ui, renderer: &mut VulkanRenderer, deco: &mut Decorations, on: &Output| {
        let mut elements = ui.output_elements(on, renderer, deco, None, scale, &output.color);
        let picker = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, picker)
    };

    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, picker) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: first render"),
        damage.is_some() && picker == cross.prims.len() + card_elements(&card),
        format!("{} elements, {picker} of them the picker's", elements.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    // Nothing dims the desktop: the crosshair and the card are over it as they are.
    let drawn = [(&behind, (0, 0).into()), (&cross, (0, 0).into()), (&card, origin)];
    check_pixels(&name, output, &pixels, &drawn, &no_pictures, report);
    check_crosshair(&name, output, &pixels, &behind, &cross, first, report);
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer moves: where the crosshair was and is now is damaged, and not much more (the
    // damage tracker damages in tiles, so a little more).
    let next = at(host_area, PICK_AT[1]);
    point(&mut ui, next);
    let moved = color_picker::crosshair(host, next);
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let area = |r: Option<Rectangle<i32, Physical>>| r.map_or(0, |r| i64::from(r.size.w) * i64::from(r.size.h));
    let covered = |rect: Rectangle<i32, Physical>| {
        damage.iter().map(|d| area(rect.intersection(*d))).sum::<i64>() >= area(Some(rect))
    };
    // On the output: the logical size rounded up may reach a pixel past it.
    let lines: Vec<Rectangle<i32, Physical>> = cross
        .prims
        .iter()
        .chain(&moved.prims)
        .filter_map(|prim| {
            physical_rect((0, 0).into(), prim.rect(), scale).intersection(Rectangle::from_size(output.size))
        })
        .collect();
    let damaged: i64 = damage.iter().map(|d| area(Some(*d))).sum();
    let whole = i64::from(output.size.w) * i64::from(output.size.h);
    let uncovered: Vec<_> = lines.iter().filter(|line| !covered(**line)).collect();
    report.check(
        &format!("{name}: pointer moved"),
        uncovered.is_empty() && damaged * 5 < whole,
        format!(
            "{} damage rectangles, {damaged} of {whole} pixels; not damaged: {uncovered:?} ({damage:?})",
            damage.len()
        ),
    );

    // The other output: nothing of the manager's while the pointer is elsewhere, and no scrim.
    let mut other = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut other_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, on_other) = paint(&mut ui, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 0, &elements)?;
    report.check(
        &format!("{name}: other output"),
        on_other == 0,
        format!("{on_other} elements of the manager's"),
    );
    // The pointer goes there: the crosshair follows it, the card stays where it is.
    let elsewhere = at(other_area, PICK_ELSEWHERE);
    point(&mut ui, elsewhere);
    let local = elsewhere - other_area.loc.to_f64();
    let followed = color_picker::crosshair(host, local);
    let (elements, on_other) = paint(&mut ui, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 1, &elements)?;
    let (_, on_host) = paint(&mut ui, renderer, deco, &host_output);
    report.check(
        &format!("{name}: the crosshair follows the pointer"),
        on_other == followed.prims.len() && on_host == card_elements(&card),
        format!("{on_other} elements on the other output, {on_host} on the picker's"),
    );
    let pixels = read(renderer, &other, output.fourcc())?;
    let other_name = format!("{name} other output");
    let drawn = [(&behind, (0, 0).into()), (&followed, (0, 0).into())];
    check_pixels(&other_name, output, &pixels, &drawn, &no_pictures, report);
    check_crosshair(&other_name, output, &pixels, &behind, &followed, local, report);

    // Enter picks: the answer goes, and the picker holds the seat for the portal's capture with
    // nothing of it drawn anywhere, the card and the crosshair gone from both outputs.
    let enter = UiKey {
        keycode: Keycode::new(36),
        modified: Keysym::Return,
        raw_latin: Some(Keysym::Return),
        text: None,
        mods: ModifiersState::default(),
    };
    ui.key(&enter, color_picker::GUARD * 2, RepeatInfo::new(600, 25));
    let answered = ui
        .take_commands()
        .iter()
        .any(|command| matches!(command, UiCommand::Answer(..)));
    let (elements, on_other) = paint(&mut ui, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 1, &elements)?;
    let (elements, on_host) = paint(&mut ui, renderer, deco, &host_output);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: held after the pick"),
        answered && ui.is_modal() && on_other == 0 && on_host == 0,
        format!(
            "answered {answered}, modal {}, {on_host} and {on_other} elements",
            ui.is_modal()
        ),
    );
    let desktop = [(&behind, (0, 0).into())];
    let pixels = read(renderer, &target, output.fourcc())?;
    check_pixels(&format!("{name} held"), output, &pixels, &desktop, &no_pictures, report);
    let pixels = read(renderer, &other, output.fourcc())?;
    check_pixels(
        &format!("{other_name} held"),
        output,
        &pixels,
        &desktop,
        &no_pictures,
        report,
    );
    Ok(())
}

// ---- the window picker --------------------------------------------------------------------

/// Renders the window picker for `output` through the modal manager, over the stand-in desktop
/// with the pointer over its first window, checks it and writes its PNG.
fn preview_pick_window(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    theme: &Theme,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("pick-window");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    // The picker's output, and another one right of it.
    let host_output = output.output("PREVIEW-1", (0, 0).into());
    let other_output = output.output("PREVIEW-2", (host.w, 0).into());
    let host_area = Rectangle::from_size(host);
    let other_area = Rectangle::new((host.w, 0).into(), host);
    let point = |ui: &mut Ui, location: Point<f64, Logical>| {
        ui.pointer_motion(location, Some(host_area));
        let spot = [(&host_output, host_area), (&other_output, other_area)]
            .into_iter()
            .find_map(|(output, area)| PointerSpot::on(output, area, location));
        ui.pointer_spot(spot);
    };
    // The stand-in desktop's first window (see `backdrop`), and a made-up one across both
    // outputs, as the compositor would report them under the pointer.
    let (w, h) = (host.w, host.h);
    let first = WindowUnder {
        id: window_key(0),
        frame: rect(w / 12, h / 10, w / 2, h / 2),
    };
    let across = WindowUnder {
        id: window_key(1),
        frame: rect(w * 3 / 4, h / 5, w / 2, h / 3),
    };

    // `qs` asks, and the picker has been up for longer than its guard.
    let mut ui = Ui::default();
    let owner = ModalOwner::Ipc {
        conn: ConnId(1),
        job: JobId(1),
        pick: IpcPick::Window,
    };
    let dialog = PickWindow::new(Some("qs".into()), theme.accent);
    ui.enqueue(Modal::new(dialog), owner, None);
    let entry = ui.next_entry().expect("the window picker was queued");
    ui.begin(None);
    ui.show(entry, &host_output, theme.clone(), Duration::ZERO);
    ui.tick(pick_window::GUARD);
    ui.take_commands();
    point(&mut ui, middle(first.frame));
    ui.window_under(Some(first.clone()));
    let commands = ui.take_commands();
    let cursor = commands.iter().rev().find_map(|command| match command {
        UiCommand::Cursor(icon) => Some(*icon),
        _ => None,
    });
    let repaint_all = commands.iter().any(|command| matches!(command, UiCommand::RepaintAll));
    report.check(
        &format!("{name}: the pointer"),
        cursor == Some(CursorIcon::Crosshair) && repaint_all,
        format!("{cursor:?}, every output drawn again: {repaint_all}"),
    );

    let model_picker = PickWindow::new(Some("qs".into()), theme.accent);
    let card = model_picker.layout(theme, &WidgetState::default(), host);
    let origin = model_picker.card_origin(host, card.size);
    let behind = backdrop(host);
    let ring = pick_window::ring(first.frame, host_area, theme.accent);
    let no_pictures = Pictures(HashMap::new());

    let mut backdrop_painter = Painter::new();
    let mut paint = |ui: &mut Ui, renderer: &mut VulkanRenderer, deco: &mut Decorations, on: &Output| {
        let mut elements = ui.output_elements(on, renderer, deco, None, scale, &output.color);
        let picker = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, picker)
    };

    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (elements, picker) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: first render"),
        damage.is_some() && picker == ring.prims.len() + card_elements(&card) && ring.prims.len() == 4,
        format!("{} elements, {picker} of them the picker's", elements.len()),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    // Nothing dims the desktop: the ring and the card are over it as they are.
    let drawn = [(&behind, (0, 0).into()), (&ring, (0, 0).into()), (&card, origin)];
    check_pixels(&name, output, &pixels, &drawn, &no_pictures, report);
    check_ring(&name, output, &pixels, &ring, theme.accent, report);
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(&mut ui, renderer, deco, &host_output);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer goes over a window across both outputs: the ring follows it onto both, cut
    // at the edge between them, and the card stays on the picker's output.
    point(&mut ui, middle(across.frame));
    ui.window_under(Some(across.clone()));
    let followed = ui
        .take_commands()
        .iter()
        .any(|command| matches!(command, UiCommand::RepaintAll));
    let here = pick_window::ring(across.frame, host_area, theme.accent);
    let there = pick_window::ring(across.frame, other_area, theme.accent);
    let (elements, on_host) = paint(&mut ui, renderer, deco, &host_output);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    let mut other = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut other_tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let (other_elements, on_other) = paint(&mut ui, renderer, deco, &other_output);
    render(renderer, &mut other_tracker, &mut other, 0, &other_elements)?;
    report.check(
        &format!("{name}: the ring follows the pointer"),
        followed
            && on_host == here.prims.len() + card_elements(&card)
            && on_other == there.prims.len()
            && here.prims.len() == 3
            && there.prims.len() == 3,
        format!("drawn again {followed}; {on_host} elements on the picker's output, {on_other} on the other"),
    );
    let pixels = read(renderer, &target, output.fourcc())?;
    let drawn = [(&behind, (0, 0).into()), (&here, (0, 0).into()), (&card, origin)];
    check_pixels(&format!("{name} across"), output, &pixels, &drawn, &no_pictures, report);
    check_ring(&format!("{name} across"), output, &pixels, &here, theme.accent, report);
    let pixels = read(renderer, &other, output.fourcc())?;
    let other_name = format!("{name} other output");
    let drawn = [(&behind, (0, 0).into()), (&there, (0, 0).into())];
    check_pixels(&other_name, output, &pixels, &drawn, &no_pictures, report);
    check_ring(&other_name, output, &pixels, &there, theme.accent, report);

    // Over the desktop the ring goes; a click there picks nothing, and on a window it picks it
    // and the picker closes at once, holding nothing.
    ui.window_under(None);
    ui.pointer_button(BTN_LEFT, ButtonState::Pressed, pick_window::GUARD * 2);
    ui.pointer_button(BTN_LEFT, ButtonState::Released, pick_window::GUARD * 2);
    let ignored = !ui
        .take_commands()
        .iter()
        .any(|command| matches!(command, UiCommand::Answer(..)));
    let (elements, on_host) = paint(&mut ui, renderer, deco, &host_output);
    render(renderer, &mut tracker, &mut target, 1, &elements)?;
    let pixels = read(renderer, &target, output.fourcc())?;
    let drawn = [(&behind, (0, 0).into()), (&card, origin)];
    let desktop_name = format!("{name} no window");
    check_pixels(&desktop_name, output, &pixels, &drawn, &no_pictures, report);
    ui.window_under(Some(first.clone()));
    ui.pointer_button(BTN_LEFT, ButtonState::Pressed, pick_window::GUARD * 2);
    ui.pointer_button(BTN_LEFT, ButtonState::Released, pick_window::GUARD * 2);
    let answer = ui.take_commands().into_iter().find_map(|command| match command {
        UiCommand::Answer(_, outcome) => Some(outcome),
        _ => None,
    });
    let picked = answer == Some(Outcome::PickWindow(WindowOutcome::Picked(first.id.clone())));
    report.check(
        &format!("{name}: a click picks the window under the pointer"),
        ignored && on_host == card_elements(&card) && picked && ui.active.is_none(),
        format!(
            "desktop ignored {ignored} ({on_host} elements), answer {answer:?}, closed {}",
            ui.active.is_none()
        ),
    );
    Ok(())
}

/// Checks the ring's sides in the middle of their width, which the grid, keeping away from
/// edges, never lands on: the accent, opaque, whatever is under it.
fn check_ring(name: &str, output: &PreviewOutput, pixels: &[u8], ring: &Frame, accent: Rgba, report: &mut Report) {
    let mut failures = Vec::new();
    let mut checked = 0;
    for prim in &ring.prims {
        // The middle of the band, halfway along the side.
        let p = middle(prim.rect());
        checked += 1;
        if let Err(err) = matches(output, pixels, p, &[accent]) {
            failures.push(err);
        }
    }
    for failure in &failures {
        println!("      {failure}");
    }
    report.check(
        &format!("{name}: the ring"),
        failures.is_empty() && checked == ring.prims.len() && checked > 0,
        format!("{} of {checked} sides wrong", failures.len()),
    );
}

/// How many elements the painter makes of `card`: one for each fill and each line of text.
fn card_elements(card: &Frame) -> usize {
    card.prims
        .iter()
        .filter(|prim| matches!(prim, Prim::Fill { .. } | Prim::Text { .. }))
        .count()
}

/// Checks the crosshair's line above the pointer at `at`, which the grid, keeping away from
/// edges, never lands on: the line in its halo, the halo beside it, and the pixel under the
/// pointer, which the crosshair leaves to the desktop `behind`.
fn check_crosshair(
    name: &str,
    output: &PreviewOutput,
    pixels: &[u8],
    behind: &Frame,
    cross: &Frame,
    at: Point<f64, Logical>,
    report: &mut Report,
) {
    // The halo above the pointer comes first, its line fifth.
    let fill = |part: u8| {
        cross.prims.iter().find_map(|prim| match prim {
            Prim::Fill { key, rect, color, .. } if key.1 == part => Some((*rect, *color)),
            _ => None,
        })
    };
    let (Some((_, halo)), Some((line, colour))) = (fill(0), fill(4)) else {
        report.check(&format!("{name}: the crosshair"), false, "no line above the pointer");
        return;
    };
    let x = f64::from(line.loc.x);
    let y = f64::from(line.loc.y + line.size.h) - 6.5;
    let points = [
        (Point::from((x + 0.5, y)), vec![halo, colour]),
        (Point::from((x - 0.5, y)), vec![halo]),
        (at, Vec::new()),
    ];
    let no_pictures = Pictures(HashMap::new());
    let mut failures = Vec::new();
    for (point, over) in points {
        let mut layers = Vec::new();
        if model(behind, (0, 0).into(), point, &no_pictures, &mut layers).is_none() {
            failures.push(format!("the model does not know {point:?}"));
            continue;
        }
        layers.extend(over);
        if let Err(err) = matches(output, pixels, point, &layers) {
            failures.push(err);
        }
    }
    for failure in &failures {
        println!("      {failure}");
    }
    report.check(
        &format!("{name}: the crosshair"),
        failures.is_empty(),
        format!("{} of 3 points wrong", failures.len()),
    );
}

/// What a render damaged.
pub(crate) type Damage = Vec<Rectangle<i32, Physical>>;

/// Renders `elements` into `texture` with `tracker` for a texture holding the frame from
/// `age` renders ago (0: unknown). Returns the damage, `None` when nothing was drawn.
pub(crate) fn render(
    renderer: &mut VulkanRenderer,
    tracker: &mut OutputDamageTracker,
    texture: &mut VulkanTexture,
    age: usize,
    elements: &[SkarnRenderElement],
) -> Result<Option<Damage>, Box<dyn Error>> {
    let mut target = renderer.bind(texture)?;
    let result = tracker
        .render_output(renderer, &mut target, age, elements, CLEAR)
        .map_err(|err| format!("rendering failed: {err:?}"))?;
    let damage = result.damage.cloned();
    if damage.is_some() {
        result
            .sync
            .wait()
            .map_err(|err| format!("the render did not finish: {err:?}"))?;
    }
    Ok(damage)
}

/// The whole texture's pixels in `fourcc`, rows top to bottom.
pub(crate) fn read(
    renderer: &mut VulkanRenderer,
    texture: &VulkanTexture,
    fourcc: Fourcc,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mapping = renderer.copy_texture(texture, Rectangle::from_size(texture.size()), fourcc)?;
    Ok(renderer.map_texture(&mapping)?.to_vec())
}

// ---- the image store ----------------------------------------------------------------------

/// The pictures of the image scene (02 §5, §17.3): two helper pictures defined from sealed
/// memfds as the panel helper sends them, a checkerboard drawn far below its size, a "blurred"
/// cover scaled up under a scrim and cut to a card, a bundled SVG and a wallpaper large enough to
/// be uploaded in bands.
const HALVES: ImageKey = ImageKey(0x4b49_5433_0001);
const COVER: ImageKey = ImageKey(0x4b49_5433_0002);
const CHECKER: ImageKey = ImageKey(0x4b49_5433_0003);
const WALLPAPER: ImageKey = ImageKey(0x4b49_5433_0004);
const NEXT_WALLPAPER: ImageKey = ImageKey(0x4b49_5433_0005);
const PREVIEW_SVG: &str = "preview/yellow";
static YELLOW_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#f0c020"/></svg>"##;

const RED: Rgba = Rgba::rgb(0xe0, 0x30, 0x30);
const BLUE: Rgba = Rgba::rgb(0x30, 0x60, 0xe0);
const GREEN: Rgba = Rgba::rgb(0x40, 0xb0, 0x60);
const YELLOW: Rgba = Rgba::rgb(0xf0, 0xc0, 0x20);
const PURPLE: Rgba = Rgba::rgb(0x70, 0x40, 0x90);
const MAGENTA: Rgba = Rgba::rgb(0xff, 0x00, 0xff);
const CARD: Rgba = Rgba::rgb(0x31, 0x36, 0x3b);
/// The album card's scrim: black at 45 %.
const SCRIM: Rgba = Rgba::rgba(0, 0, 0, 0x73);
/// Where the card is on the output.
const CARD_AT: (i32, i32) = (40, 40);

/// A sealed memfd of `w` x `h` premultiplied pixels (rows of exactly `w` pixels) coloured by
/// `pixel`, as the panel helper makes them (01 §5.6).
pub(crate) fn sealed_image(
    w: u32,
    h: u32,
    pixel: impl Fn(u32, u32) -> Rgba,
) -> Result<std::os::fd::OwnedFd, Box<dyn Error>> {
    use std::io::Write;

    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};

    let fd = memfd_create("skarn-preview-image", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    let mut bytes = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        for x in 0..w {
            bytes.extend_from_slice(&pixel(x, y).premultiplied_bytes());
        }
    }
    let mut file = fs::File::from(fd);
    file.write_all(&bytes)?;
    let fd = std::os::fd::OwnedFd::from(file);
    fcntl_add_seals(
        &fd,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(fd)
}

/// The card of the image scene.
fn image_card() -> Frame {
    let mut frame = Frame::new((760, 320).into());
    let id = widget_id("images");
    let style = ImageStyle::default();
    frame.fill((id, 0), frame.bounds(), CARD, [12.0; 4]);
    frame.image(
        (id, 1),
        rect(20, 20, 200, 200),
        HALVES,
        ImageStyle {
            fit: Fit::Cover,
            radii: [12.0; 4],
            ..style
        },
    );
    frame.image(
        (id, 2),
        rect(240, 20, 200, 200),
        HALVES,
        ImageStyle {
            fit: Fit::Contain,
            ..style
        },
    );
    frame.image(
        (id, 3),
        rect(460, 20, 120, 60),
        ImageKey::bundled(PREVIEW_SVG),
        ImageStyle {
            fit: Fit::Contain,
            ..style
        },
    );
    frame.image(
        (id, 4),
        rect(600, 20, 140, 60),
        CHECKER,
        ImageStyle {
            fit: Fit::Stretch,
            ..style
        },
    );
    // The album card's recipe: a small blurred cover scaled up, cut to the card, under a scrim.
    let card = rect(480, 100, 240, 180);
    frame.image(
        (id, 5),
        rect(460, 90, 280, 210),
        COVER,
        ImageStyle {
            fit: Fit::Stretch,
            round: Some(RoundClip {
                rect: card,
                radii: [16.0; 4],
            }),
            ..style
        },
    );
    frame.fill((id, 6), card, SCRIM, [16.0; 4]);
    frame.image(
        (id, 7),
        rect(20, 240, 420, 60),
        WALLPAPER,
        ImageStyle {
            fit: Fit::Stretch,
            radii: [8.0; 4],
            placeholder: Some(MAGENTA),
            ..style
        },
    );
    frame
}

/// The image scene: the kit's image store and `Prim::Image` on the real renderer, with the raster
/// thread doing the SVG and the downscale as in Skarn. Checks that the wallpaper is uploaded in
/// bands over several frames with its placeholder drawn meanwhile, the colours each fit puts
/// where (cover crops the middle, contain letterboxes, the round clip cuts the cover to its
/// card, the scrim darkens it), that a checkerboard drawn at a seventh of its size shows its
/// box-filtered mean rather than aliasing, and that an idle render damages nothing. Written to
/// `<out-dir>/images-<scale>x-<sdr|hdr>.png`.
fn preview_images(
    renderer: &mut VulkanRenderer,
    decorations: &crate::decor::DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use std::sync::mpsc;

    let name = output.name("images");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    // A theme is named, so nothing asks gsettings for one; the raster thread answers into a
    // channel this scene drains between frames, as Skarn's loop would.
    let mut deco = Decorations::new(&crate::decor::DecorationsConfig {
        icon_theme: "hicolor".into(),
        ..decorations.clone()
    });
    let (sender, answers) = mpsc::channel();
    deco.enable_raster(Box::new(move |done| {
        let _ = sender.send(done);
    }));

    let halves = sealed_image(256, 128, |x, _| if x < 128 { RED } else { BLUE })?;
    let checker = sealed_image(1024, 1024, |x, y| {
        if (x + y) % 2 == 0 {
            Rgba::rgb(0, 0, 0)
        } else {
            Rgba::rgb(255, 255, 255)
        }
    })?;
    let wallpaper = sealed_image(2048, 2048, |_, _| PURPLE)?;
    let images = deco.images_mut();
    let defined = [
        images.define(HALVES, halves, 256, 128, 256 * 4, ImageLimit::Picture),
        images.define(CHECKER, checker, 1024, 1024, 1024 * 4, ImageLimit::Picture),
        images.define(WALLPAPER, wallpaper, 2048, 2048, 2048 * 4, ImageLimit::Wallpaper),
    ];
    let mut cover = crate::decor::Image::new(64, 64);
    for pixel in cover.pixels.chunks_exact_mut(4) {
        pixel.copy_from_slice(&GREEN.premultiplied_bytes());
    }
    images.register(COVER, ImageSource::Memory(std::sync::Arc::new(cover)));
    images.register(
        ImageKey(0),
        ImageSource::BundledSvg {
            name: PREVIEW_SVG,
            bytes: YELLOW_SVG,
        },
    );
    report.check(
        &format!("{name}: defined"),
        defined.iter().all(Result::is_ok),
        format!("{defined:?}"),
    );

    let behind = backdrop(host);
    let card = image_card();
    let origin = Point::from(CARD_AT);
    let no_pictures = Pictures(HashMap::new());
    let mut backdrop_painter = Painter::new();
    let mut painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, painter: &mut Painter| {
        let mut elements = painter.elements(&card, origin, scale, renderer, deco, &no_pictures, &output.color);
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        elements
    };
    let at = |x: i32, y: i32| Point::from((f64::from(CARD_AT.0 + x) + 0.5, f64::from(CARD_AT.1 + y) + 0.5));

    // The first frame: the wallpaper is 16 MiB, four times a frame's budget, so it shows its
    // placeholder.
    let elements = paint(renderer, &mut deco, &mut painter);
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let pixels = read(renderer, &target, output.fourcc())?;
    let placeholder = matches(output, &pixels, at(230, 270), &[MAGENTA]);
    report.check(
        &format!("{name}: placeholder while uploading"),
        painter.pending() && placeholder.is_ok(),
        format!("pending {}, {placeholder:?}", painter.pending()),
    );

    // The next wallpaper, uploaded before it is drawn (as for a cross-fade), in the same frames'
    // budget.
    let next = sealed_image(2048, 2048, |_, _| GREEN)?;
    deco.images_mut()
        .define(NEXT_WALLPAPER, next, 2048, 2048, 2048 * 4, ImageLimit::Wallpaper)?;
    deco.images_mut().prefetch(NEXT_WALLPAPER);

    // Frames until nothing is on its way: the answers of the raster thread arrive between them.
    let mut frames = 1;
    let mut prefetching = true;
    while (painter.pending() || prefetching) && frames < 64 {
        if let Ok(done) = answers.recv_timeout(Duration::from_millis(20)) {
            deco.on_raster_done(done);
        }
        while let Ok(done) = answers.try_recv() {
            deco.on_raster_done(done);
        }
        // As the host does for each frame: a frame without damage submitted nothing.
        deco.images_mut().begin_frame(renderer);
        // What is drawn uploads first; the prefetch takes what is left of the frame's budget.
        let elements = paint(renderer, &mut deco, &mut painter);
        prefetching = deco.images_mut().upload_wanted(renderer);
        render(renderer, &mut tracker, &mut target, 1, &elements)?;
        frames += 1;
    }
    let uploaded = |key| deco.images().get(key).is_some_and(|info| info.uploaded);
    report.check(
        &format!("{name}: uploaded in bands"),
        !painter.pending() && frames >= 8 && uploaded(WALLPAPER) && uploaded(NEXT_WALLPAPER),
        format!("{frames} frames, {:?}", deco.images().stats()),
    );
    // Forgotten by its owner, it is gone without a release (the owner tells the helper).
    deco.images_mut().forget(NEXT_WALLPAPER);
    let releases = deco.images_mut().take_releases();
    report.check(
        &format!("{name}: forgotten"),
        deco.images().get(NEXT_WALLPAPER).is_none() && releases.is_empty(),
        format!("releases {releases:?}"),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let checks: [(&str, Point<f64, Logical>, Vec<Rgba>); 10] = [
        ("cover, left of the middle", at(70, 120), vec![RED]),
        ("cover, right of the middle", at(170, 120), vec![BLUE]),
        ("contain, left", at(290, 120), vec![RED]),
        ("contain, right", at(390, 120), vec![BLUE]),
        ("contain, above the picture", at(340, 40), vec![CARD]),
        ("SVG", at(520, 50), vec![YELLOW]),
        ("cover under the scrim", at(600, 200), vec![GREEN, SCRIM]),
        ("cover cut to its card", at(470, 200), vec![CARD]),
        ("cover cut above its card", at(600, 95), vec![CARD]),
        ("wallpaper", at(230, 270), vec![PURPLE]),
    ];
    for (what, p, layers) in checks {
        let result = matches(output, &pixels, p, &layers);
        report.check(&format!("{name}: {what}"), result.is_ok(), format!("{result:?}"));
    }
    // The checkerboard at a seventh of its size: its mean grey, not aliased black and white.
    let (x, y) = pixel_at(output, at(670, 50));
    let grey = near(
        output,
        &pixels,
        x,
        y,
        expected(output, &[Rgba::rgb(128, 128, 128)]),
        0.03,
    );
    report.check(&format!("{name}: downscaled"), grey.is_ok(), format!("{grey:?}"));
    // The rest of the card and the desktop, where the model knows them.
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (&card, origin)],
        &no_pictures,
        report,
    );

    // Drawn again, nothing changed: nothing is damaged.
    let elements = paint(renderer, &mut deco, &mut painter);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );
    Ok(())
}

/// The panel core's image glue (CORE.3, 01 §13.5): a picture defined from a sealed memfd as the
/// helper sends it in `ToSkarn::Image` (its use's limit, its id as the store's key), drawn on the
/// real renderer; an unsealed memfd is refused. Checks only (no PNG): the image scene shows the
/// pictures themselves.
fn preview_panel_images(
    renderer: &mut VulkanRenderer,
    decorations: &crate::decor::DecorationsConfig,
    output: &PreviewOutput,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    use skarn_panel_proto::panel::{ImageDef, ImageId, ImageUse};

    use crate::panel::core::images;

    let name = output.name("panel-images");
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    let def = ImageDef {
        id: ImageId([0x5c; 16]),
        usage: ImageUse::Art,
        width: 128,
        height: 64,
        stride: 128 * 4,
    };
    let fd = sealed_image(128, 64, |x, _| if x < 64 { RED } else { BLUE })?;
    let key = images::define(deco.images_mut(), &def, fd);
    report.check(
        &format!("{name}: defined"),
        key == Ok(images::key(def.id)),
        format!("{key:?}"),
    );
    let unsealed = rustix::fs::memfd_create("skarn-preview-image", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&unsealed, 128 * 64 * 4)?;
    let other = ImageDef {
        id: ImageId([0x5d; 16]),
        ..def.clone()
    };
    let refused = images::define(deco.images_mut(), &other, unsealed);
    report.check(
        &format!("{name}: unsealed refused"),
        refused == Err(crate::ui::kit::image::ImageError::NotSealed),
        format!("{refused:?}"),
    );

    let mut card = Frame::new((300, 180).into());
    let id = widget_id("panel-images");
    card.fill((id, 0), card.bounds(), CARD, [12.0; 4]);
    card.image(
        (id, 1),
        rect(20, 20, 256, 128),
        images::key(def.id),
        ImageStyle {
            fit: Fit::Stretch,
            placeholder: Some(MAGENTA),
            ..ImageStyle::default()
        },
    );
    let origin = Point::from(CARD_AT);
    let no_pictures = Pictures(HashMap::new());
    let mut painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut frames = 0;
    loop {
        deco.images_mut().begin_frame(renderer);
        let elements = painter.elements(&card, origin, scale, renderer, &mut deco, &no_pictures, &output.color);
        render(renderer, &mut tracker, &mut target, usize::from(frames > 0), &elements)?;
        frames += 1;
        if !painter.pending() || frames >= 16 {
            break;
        }
    }
    let pixels = read(renderer, &target, output.fourcc())?;
    let at = |x: i32, y: i32| Point::from((f64::from(CARD_AT.0 + x) + 0.5, f64::from(CARD_AT.1 + y) + 0.5));
    let checks: [(&str, Point<f64, Logical>, Vec<Rgba>); 3] = [
        ("left half", at(60, 80), vec![RED]),
        ("right half", at(220, 80), vec![BLUE]),
        ("card", at(150, 165), vec![CARD]),
    ];
    for (what, p, layers) in checks {
        let result = matches(output, &pixels, p, &layers);
        report.check(&format!("{name}: {what}"), result.is_ok(), format!("{result:?}"));
    }
    let elements = painter.elements(&card, origin, scale, renderer, &mut deco, &no_pictures, &output.color);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );
    Ok(())
}

// ---- paragraphs and secrets ---------------------------------------------------------------

/// The paragraph scene's text colour and link colour.
const BODY_TEXT: Rgba = Rgba::rgb(0xfc, 0xfc, 0xfc);
const LINK: Rgba = Rgba::rgb(0x3d, 0xae, 0xe9);
/// Where the paragraph card is on the output, and its width.
const PARAGRAPH_AT: (i32, i32) = (60, 60);
const PARAGRAPH_CARD_W: i32 = 420;

/// A notification body as the helper would send it (contract A9): a bold run, an italic one, a
/// link, and more than three lines of it at the card's width.
fn notification_body() -> RichText {
    let span = |text: &str| Span {
        text: text.into(),
        ..Span::default()
    };
    RichText {
        spans: vec![
            Span {
                bold: true,
                ..span("Backup finished. ")
            },
            span("412 files were copied to the external disk; "),
            Span {
                italic: true,
                ..span("three were skipped")
            },
            span(" because they changed while being read. "),
            Span {
                link: Some(0),
                ..span("Open the report")
            },
            span(" to see which ones, or run the backup again later tonight when nothing is open."),
        ],
    }
}

/// The paragraph card laid out with `measure`: a notification body of at most three lines, the
/// same text centred in one line, and a password field showing `secret_len` dots. Returns the
/// frame, the body's metrics and the body's and the field's rectangles.
fn paragraph_card(
    measure: &mut TextMeasure<'_>,
    font: Font,
    body: &Arc<RichText>,
    secret_len: usize,
) -> (Frame, ParagraphMetrics, Rect, Rect) {
    let id = widget_id("paragraphs");
    let width = PARAGRAPH_CARD_W - 40;
    let metrics = measure.paragraph(body, font, width, 3);
    let body_rect = rect(20, 20, width, metrics.height);
    let line = measure.paragraph(body, font, width, 1);
    let line_rect = rect(20, body_rect.loc.y + body_rect.size.h + 16, width, line.height);
    let field = rect(20, line_rect.loc.y + line_rect.size.h + 16, width, 32);
    let mut frame = Frame::new((PARAGRAPH_CARD_W, field.loc.y + field.size.h + 20).into());
    frame.fill((id, 0), frame.bounds(), CARD, [12.0; 4]);
    frame.paragraph((id, 1), body_rect, body, font, BODY_TEXT, LINK, 3, Align::Start);
    frame.paragraph((id, 2), line_rect, body, font, BODY_TEXT, LINK, 1, Align::Centre);
    frame.fill((id, 3), field, Rgba::rgb(0x20, 0x23, 0x26), [4.0; 4]);
    let dots = inset(field, 8);
    frame.dots((id, 4), dots, secret_len, font, BODY_TEXT, Align::Start);
    (frame, metrics, body_rect, dots)
}

/// The paragraph scene (02 §4.2, §4.5, §17.3): a wrapped notification body with a bold run, an
/// italic one and a link, cut to three lines and ellipsised, the same body in one centred line,
/// and a secret drawn as dots, all in the panel font on the real renderer. Checks that the body
/// needs more than three lines and is drawn in three, that the link is drawn in the link colour
/// inside the box layout reported, that nothing but the card is drawn outside the text (the
/// model), that the secret's dots are one element, that one more character damages nothing but
/// them, and that an idle render damages nothing. Written to
/// `<out-dir>/paragraphs-<scale>x-<sdr|hdr>.png`.
fn preview_paragraphs(
    renderer: &mut VulkanRenderer,
    decorations: &crate::decor::DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("paragraphs");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(&crate::decor::DecorationsConfig {
        icon_theme: "hicolor".into(),
        ..decorations.clone()
    });
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    let font = Font {
        size: 13.0,
        bold: false,
        family: FontFamily::Panel,
    };
    let body = Arc::new(notification_body());
    let started = std::time::Instant::now();
    let mut cache = MeasureCache::new();
    let secret = "correct horse";
    let (card, metrics, body_rect, dots_rect) = {
        let mut measure = TextMeasure::new(&mut deco, &mut cache);
        let laid_out = paragraph_card(&mut measure, font, &body, secret.chars().count());
        let ready = measure.ready() && !measure.provisional();
        report.check(&format!("{name}: fonts"), ready, format!("{measure:?}"));
        laid_out
    };
    let layout_time = started.elapsed();
    report.check(
        &format!("{name}: three lines of more"),
        metrics.lines == 3 && metrics.truncated,
        format!("{metrics:?}"),
    );

    let behind = backdrop(host);
    let origin = Point::from(PARAGRAPH_AT);
    let no_pictures = Pictures(HashMap::new());
    let mut backdrop_painter = Painter::new();
    let mut painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, painter: &mut Painter, card: &Frame| {
        let mut elements = painter.elements(card, origin, scale, renderer, deco, &no_pictures, &output.color);
        let own = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own)
    };

    let started = std::time::Instant::now();
    let (elements, own) = paint(renderer, &mut deco, &mut painter, &card);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    // The card, its field, two paragraphs and the row of dots.
    let expected_elements = 2 + 2 + 1;
    report.check(
        &format!("{name}: elements"),
        own == expected_elements && !painter.provisional(),
        format!("{own} elements, {expected_elements} expected"),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (&card, origin)],
        &no_pictures,
        report,
    );

    // The link, in the link colour (its underline is solid), inside the box layout gave.
    let want = expected(output, &[LINK]);
    let link_boxes: Vec<Rect> = metrics.links.iter().map(|hit| hit.rect).collect();
    let found = link_boxes.iter().any(|link| {
        let r = physical_rect(origin + body_rect.loc, *link, scale);
        (r.loc.y..r.loc.y + r.size.h).any(|y| {
            (r.loc.x..r.loc.x + r.size.w).any(|x| {
                let got = output.pixel(&pixels, x, y);
                got.iter().zip(want).all(|(g, w)| (g - w).abs() <= output.tolerance())
            })
        })
    });
    report.check(
        &format!("{name}: the link in its colour"),
        !link_boxes.is_empty() && found,
        format!("boxes {link_boxes:?}"),
    );

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &card);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // One more character: only the row of dots is damaged, not the rest of the card.
    let (card, ..) = {
        let mut measure = TextMeasure::new(&mut deco, &mut cache);
        paragraph_card(&mut measure, font, &body, secret.chars().count() + 1)
    };
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &card);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    // The row is a line tall, centred on the dots' rectangle: inside the field around it.
    let field = physical_rect(origin, grow(dots_rect, 8), scale);
    report.check(
        &format!("{name}: a character damages the dots only"),
        !damage.is_empty() && damage.iter().all(|r| field.contains_rect(*r)),
        format!("damage {damage:?} within {field:?}"),
    );
    Ok(())
}

// ---- the panel's widgets ------------------------------------------------------------------

/// Where the widget card is on the output, and its size.
const WIDGETS_AT: (i32, i32) = (60, 60);
const WIDGETS_CARD: (i32, i32) = (440, 290);

/// What the widget card shows: the slider's value, the progress line's fraction, the current
/// tab and the widget under the pointer.
#[derive(Clone, Copy)]
struct WidgetSample {
    slider: f32,
    line: f32,
    tab: usize,
    hover: Option<WidgetId>,
}

/// The rectangles of the widget card's parts: the bell button, the tabs, the slider and the line.
struct WidgetRects {
    bell: Rect,
    tabs: Rect,
    slider: Rect,
    line: Rect,
}

/// The widget card (02 §12.1–§12.4) in the panel's theme: a strip of the bar with three buttons
/// (a glyph, a glyph with a count, the clock with its popup open), a segmented control, a slider,
/// a progress line, a row with a subtitle and a percentage, a selected row and a count badge.
fn widget_card(panel: &crate::panel::theme::PanelTheme, sample: WidgetSample) -> (Frame, WidgetRects) {
    use super::kit::widgets::{
        progress::progress,
        row::{
            badge_count, badge_count_size, list_row, panel_button, ButtonContent, Label, PanelButton, RowContent,
            RowIcon,
        },
        slider::{slider, SliderSpec},
        tabs::{tabs, TAB_HEIGHT},
        Ctx,
    };
    use crate::panel::theme::PanelText;

    let theme = panel.kit();
    let state = WidgetState {
        hover: sample.hover,
        ..WidgetState::default()
    };
    let ctx = Ctx {
        theme: &theme,
        state: &state,
    };
    let id = widget_id("widgets");
    let (w, h) = WIDGETS_CARD;
    let bar_h = panel.bar_height;
    let mut frame = Frame::new((w, h).into());
    frame.fill((id, 0), rect(0, 0, w, bar_h), panel.bar, [6.0, 6.0, 0.0, 0.0]);
    frame.fill((id, 1), rect(0, bar_h, w, h - bar_h), panel.popup, [0.0, 0.0, 6.0, 6.0]);

    let glyph = panel.font(PanelText::Glyph);
    let plain = PanelButton::default();
    let launcher = rect(4, 0, bar_h, bar_h);
    let content = ButtonContent::Glyph(Label::new("\u{f303}", glyph));
    panel_button(
        &mut frame,
        &ctx,
        widget_id("widgets/launcher"),
        launcher,
        &content,
        &plain,
    );
    let bell = rect(58, 0, 12 + 16 + 4 + 10 + 12, bar_h);
    let content = ButtonContent::GlyphCaption {
        glyph: Label::new("\u{f0f3}", glyph),
        caption: Label::new("3", panel.font(PanelText::Caption)),
    };
    panel_button(&mut frame, &ctx, widget_id("widgets/bell"), bell, &content, &plain);
    let clock = rect(120, 0, 70, bar_h);
    let content = ButtonContent::Text(Label::new("12:34", panel.font(PanelText::Strong)));
    let open = PanelButton { open: true, ..plain };
    panel_button(&mut frame, &ctx, widget_id("widgets/clock"), clock, &content, &open);

    let tabs_rect = rect(16, bar_h + 16, w - 32, TAB_HEIGHT);
    let labels = ["Mixer", "Devices"];
    tabs(
        &mut frame,
        &ctx,
        widget_id("widgets/tabs"),
        tabs_rect,
        &labels,
        sample.tab,
    );
    let slider_rect = rect(16, tabs_rect.loc.y + TAB_HEIGHT + 16, w - 32, 20);
    let spec = SliderSpec::new(sample.slider);
    slider(&mut frame, &ctx, widget_id("widgets/slider"), slider_rect, &spec);
    let line = rect(16, slider_rect.loc.y + 20 + 16, w - 32, 2);
    progress(
        &mut frame,
        &ctx,
        widget_id("widgets/line"),
        line,
        sample.line,
        theme.accent,
    );

    let row = rect(16, line.loc.y + 2 + 14, w - 32, 44);
    let content = RowContent {
        icon: Some(RowIcon::Glyph(Label::new(
            "\u{f028}",
            panel.font(PanelText::GlyphSmall),
        ))),
        icon_size: 28,
        title: "Firefox",
        subtitle: Some("Speakers"),
        trailing: Some("45%"),
        trailing_width: 36,
        ..RowContent::default()
    };
    list_row(&mut frame, &ctx, widget_id("widgets/row"), row, &content);
    let selected = rect(16, row.loc.y + 44 + 4, w - 32, 30);
    let content = RowContent {
        title: "Headphones",
        selected: true,
        ..RowContent::default()
    };
    list_row(&mut frame, &ctx, widget_id("widgets/selected"), selected, &content);
    let (bw, bh) = badge_count_size(&theme, 3);
    let badge = rect(16, selected.loc.y + 30 + 10, bw, bh);
    badge_count(&mut frame, &ctx, widget_id("widgets/badge"), badge, 3, theme.accent);
    let rects = WidgetRects {
        bell,
        tabs: tabs_rect,
        slider: slider_rect,
        line,
    };
    (frame, rects)
}

/// The widget scene (02 §12.1–§12.4, §17.3): the panel's buttons, tabs, slider, progress line,
/// rows and badge on the real renderer in the panel's translucent theme. Checks the card against
/// the model (the translucent fills blended over the stand-in desktop), that every primitive is
/// one element, that an idle render damages nothing, and that hovering a bar button, moving the
/// slider, stepping the line a pixel and choosing the other tab each damage only that widget.
/// Written to `<out-dir>/widgets-<scale>x-<sdr|hdr>.png`.
fn preview_widgets(
    renderer: &mut VulkanRenderer,
    decorations: &crate::decor::DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("widgets");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    let panel = crate::panel::theme::PanelTheme::from_config(decorations, &Default::default(), 1);
    let sample = WidgetSample {
        slider: 0.4,
        line: 0.5,
        tab: 0,
        hover: None,
    };
    let started = std::time::Instant::now();
    let (card, rects) = widget_card(&panel, sample);
    let layout_time = started.elapsed();

    let behind = backdrop(host);
    let origin = Point::from(WIDGETS_AT);
    let no_pictures = Pictures(HashMap::new());
    let mut backdrop_painter = Painter::new();
    let mut painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, painter: &mut Painter, card: &Frame| {
        let mut elements = painter.elements(card, origin, scale, renderer, deco, &no_pictures, &output.color);
        let own = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own)
    };

    let started = std::time::Instant::now();
    let (elements, own) = paint(renderer, &mut deco, &mut painter, &card);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        own == card.prims.len() && !painter.provisional(),
        format!("{own} elements for {} primitives", card.prims.len()),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (&card, origin)],
        &no_pictures,
        report,
    );

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(renderer, &mut deco, &mut painter, &card);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // One change at a time, each on top of the ones before, each damaging its widget only.
    let hovered = WidgetSample {
        hover: Some(widget_id("widgets/bell")),
        ..sample
    };
    let moved = WidgetSample { slider: 0.6, ..hovered };
    let stepped = WidgetSample {
        line: 0.5 + 1.0 / rects.line.size.w as f32,
        ..moved
    };
    let other_tab = WidgetSample { tab: 1, ..stepped };
    let changes = [
        ("hovering a bar button", hovered, rects.bell),
        ("moving the slider", moved, rects.slider),
        ("stepping the line a pixel", stepped, rects.line),
        ("choosing the other tab", other_tab, rects.tabs),
    ];
    for (what, sample, within) in changes {
        let (card, _) = widget_card(&panel, sample);
        let (elements, _) = paint(renderer, &mut deco, &mut painter, &card);
        let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
        // No focus ring shows, so nothing reaches outside the widget; a pixel for the rounding.
        let within = physical_rect(origin, grow(within, 1), scale);
        report.check(
            &format!("{name}: {what} damages it only"),
            !damage.is_empty() && damage.iter().all(|r| within.contains_rect(*r)),
            format!("damage {damage:?} within {within:?}"),
        );
    }
    Ok(())
}

// ---- shapes -------------------------------------------------------------------------------

/// The shape scene's colours: a dial's and a ring's track, their value, the needle and hub, and
/// the outline.
const TRACK: Rgba = Rgba::rgb(0x55, 0x5a, 0x60);
const ACCENT: Rgba = Rgba::rgb(0x3d, 0xae, 0xe9);
const NEEDLE: Rgba = Rgba::rgb(0xfc, 0xfc, 0xfc);
const OUTLINE: Rgba = Rgba::rgb(0xf6, 0x74, 0x00);
/// Where the shape card is on the output.
const SHAPES_AT: (i32, i32) = (60, 60);
/// The dial's and the ring's squares on the card (136 px, as the control centre's), their
/// strokes, and how far the needle reaches from the dial's middle.
const DIAL: (i32, i32) = (20, 20);
const RING: (i32, i32) = (176, 20);
const DIAL_SIDE: i32 = 136;
const DIAL_STROKE: f32 = 8.0;
const RING_STROKE: f32 = 12.0;
const NEEDLE_LENGTH: f32 = 46.0;

/// The shape card with the dial showing `value` (degrees of its 240°): the dial's track and value
/// (round caps) with its needle and hub, a ring at three quarters (butt caps), an outline and a
/// red-to-blue gradient.
fn shape_card(value: f32) -> Frame {
    let id = widget_id("shapes");
    let mut frame = Frame::new((520, 176).into());
    frame.fill((id, 0), frame.bounds(), CARD, [12.0; 4]);
    let dial = rect(DIAL.0, DIAL.1, DIAL_SIDE, DIAL_SIDE);
    let arc = |start: f32, sweep: f32, width: f32, caps: Caps, colour: Rgba| Shape::Arc {
        start,
        sweep,
        width,
        caps,
        paint: Paint::Solid(colour),
    };
    frame.shape((id, 1), dial, arc(240.0, 240.0, DIAL_STROKE, Caps::Round, TRACK));
    frame.shape((id, 2), dial, arc(240.0, value, DIAL_STROKE, Caps::Round, ACCENT));
    let middle = DIAL_SIDE as f32 / 2.0;
    let (sin, cos) = (240.0 + value).to_radians().sin_cos();
    frame.shape(
        (id, 3),
        dial,
        Shape::Line {
            a: (middle, middle),
            b: (middle + NEEDLE_LENGTH * sin, middle - NEEDLE_LENGTH * cos),
            width: 4.0,
            paint: Paint::Solid(NEEDLE),
        },
    );
    let hub = super::kit::centred(dial, (10, 10).into());
    frame.shape(
        (id, 4),
        hub,
        Shape::Disc {
            paint: Paint::Solid(NEEDLE),
        },
    );
    let ring = rect(RING.0, RING.1, DIAL_SIDE, DIAL_SIDE);
    frame.shape((id, 5), ring, arc(0.0, 360.0, RING_STROKE, Caps::Butt, TRACK));
    frame.shape((id, 6), ring, arc(0.0, 270.0, RING_STROKE, Caps::Butt, ACCENT));
    frame.shape(
        (id, 7),
        rect(332, 20, 168, 60),
        Shape::Stroke {
            radii: [8.0; 4],
            width: 2.0,
            paint: Paint::Solid(OUTLINE),
        },
    );
    frame.shape(
        (id, 8),
        rect(332, 96, 168, 60),
        Shape::Gradient {
            radii: [8.0; 4],
            paint: Paint::Linear {
                from: (20.0, 0.0),
                to: (148.0, 0.0),
                stops: SmallStops::new(&[(0.0, RED), (1.0, BLUE)]),
            },
        },
    );
    frame
}

/// The shape scene (02 §6.1, §17.3): the kit's shapes rasterised by tiny-skia at each scale and
/// drawn on the real renderer. Checks the colours on each stroke, in the dial's opening, past the
/// value's round cap, on the needle and its hub, inside the ring and the outline, and along the
/// gradient; the card around them against the model; that each shape is one element; that an
/// idle render and a step under 1/64° damage nothing; and that a visible step of the dial damages
/// only the dial. Written to `<out-dir>/shapes-<scale>x-<sdr|hdr>.png`.
fn preview_shapes(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("shapes");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    let value = 150.0;
    let card = shape_card(value);
    let behind = backdrop(host);
    let origin = Point::from(SHAPES_AT);
    let no_pictures = Pictures(HashMap::new());
    let mut backdrop_painter = Painter::new();
    let mut painter = Painter::new();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    let mut paint = |renderer: &mut VulkanRenderer, deco: &mut Decorations, painter: &mut Painter, card: &Frame| {
        let mut elements = painter.elements(card, origin, scale, renderer, deco, &no_pictures, &output.color);
        let own = elements.len();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own)
    };

    let started = std::time::Instant::now();
    let (elements, own) = paint(renderer, deco, &mut painter, &card);
    let paint_time = started.elapsed();
    println!("  {name}: paint with rasterisation {paint_time:?}");
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    report.check(
        &format!("{name}: elements"),
        own == card.prims.len(),
        format!("{own} elements for {} primitives", card.prims.len()),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    check_pixels(
        &name,
        output,
        &pixels,
        &[(&behind, (0, 0).into()), (&card, origin)],
        &no_pictures,
        report,
    );

    // Card-local logical points.
    let at = |x: f32, y: f32| {
        Point::from((
            f64::from(SHAPES_AT.0) + f64::from(x),
            f64::from(SHAPES_AT.1) + f64::from(y),
        ))
    };
    // On the circle of `radius` in the dial's or the ring's square, `degrees` clockwise from 12
    // o'clock.
    let on = |square: (i32, i32), radius: f32, degrees: f32| {
        let middle = DIAL_SIDE as f32 / 2.0;
        let (sin, cos) = degrees.to_radians().sin_cos();
        at(
            square.0 as f32 + middle + radius * sin,
            square.1 as f32 + middle - radius * cos,
        )
    };
    let dial_r = (DIAL_SIDE as f32 - DIAL_STROKE) / 2.0;
    let ring_r = (DIAL_SIDE as f32 - RING_STROKE) / 2.0;
    // Two logical pixels past the value's end along the circle: inside its round cap only.
    let past = (2.0 / dial_r).to_degrees();
    let end = 240.0 + value;
    let beyond = end + 4.0 * past;
    let lit = vec![CARD, TRACK, ACCENT];
    let checks: [(&str, Point<f64, Logical>, Vec<Rgba>); 16] = [
        ("dial value at 12 o'clock", on(DIAL, dial_r, 0.0), lit.clone()),
        ("dial value past its start", on(DIAL, dial_r, 250.0), lit.clone()),
        ("dial track past the value", on(DIAL, dial_r, 90.0), vec![CARD, TRACK]),
        ("dial open at the bottom", on(DIAL, dial_r, 180.0), vec![CARD]),
        ("dial value's round cap", on(DIAL, dial_r, end + past), lit.clone()),
        ("dial track after it", on(DIAL, dial_r, beyond), vec![CARD, TRACK]),
        ("needle", on(DIAL, NEEDLE_LENGTH / 2.0, end), vec![CARD, NEEDLE]),
        ("hub", on(DIAL, 0.0, 0.0), vec![CARD, NEEDLE]),
        ("ring value at 3/4", on(RING, ring_r, 225.0), vec![CARD, TRACK, ACCENT]),
        ("ring track after 3/4", on(RING, ring_r, 315.0), vec![CARD, TRACK]),
        ("inside the ring", on(RING, 0.0, 0.0), vec![CARD]),
        ("outline", at(416.0, 20.5), vec![CARD, OUTLINE]),
        ("inside the outline", at(416.0, 50.0), vec![CARD]),
        ("gradient before its start", at(340.0, 126.0), vec![CARD, RED]),
        ("gradient after its end", at(492.0, 126.0), vec![CARD, BLUE]),
        ("gradient's rounded corner", at(332.5, 96.5), vec![]),
    ];
    for (what, p, layers) in checks {
        if layers.is_empty() {
            // Only that it is not the gradient's end colour: the corner blends with the card.
            let result = matches(output, &pixels, p, &[CARD, RED]);
            report.check(&format!("{name}: {what}"), result.is_err(), format!("{result:?}"));
            continue;
        }
        let result = matches(output, &pixels, p, &layers);
        report.check(&format!("{name}: {what}"), result.is_ok(), format!("{result:?}"));
    }
    // Halfway along the gradient: halfway between its colours, as encoded.
    let p = at(416.0, 126.0);
    let (x, y) = pixel_at(output, p);
    let t = ((f64::from(x) + 0.5) / output.scale - f64::from(SHAPES_AT.0) - 352.0) / 128.0;
    let lerp = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t.clamp(0.0, 1.0)).round() as u8;
    let middle = Rgba::rgb(lerp(RED.r, BLUE.r), lerp(RED.g, BLUE.g), lerp(RED.b, BLUE.b));
    let halfway = near(output, &pixels, x, y, expected(output, &[middle]), 0.03);
    report.check(
        &format!("{name}: gradient halfway"),
        halfway.is_ok(),
        format!("{halfway:?}"),
    );

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(renderer, deco, &mut painter, &card);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );
    // An easing step under 1/64° (one that moves no quantised number of the arc or of the needle's
    // end, which the step's trigonometry may push across a rounding boundary): the same textures,
    // nothing damaged.
    let keys = |card: &Frame| -> Vec<ShapeKey> {
        card.prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Shape { rect, shape, .. } => {
                    let px = (
                        (f64::from(rect.size.w) * output.scale).round() as i32,
                        (f64::from(rect.size.h) * output.scale).round() as i32,
                    );
                    Some(ShapeKey::new(shape, rect.size, px.into()))
                }
                _ => None,
            })
            .collect()
    };
    let unchanged = keys(&card);
    let step = [0.005, 0.003, 0.002, 0.001, 0.0005]
        .into_iter()
        .find(|step| keys(&shape_card(value + step)) == unchanged)
        .unwrap_or(0.0);
    let (elements, _) = paint(renderer, deco, &mut painter, &shape_card(value + step));
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: a step too small to see"),
        step > 0.0 && damage.is_none(),
        format!("a step of {step}°, damage {damage:?}"),
    );
    // A visible step: the dial's value and needle, inside the dial's square only.
    let (elements, _) = paint(renderer, deco, &mut painter, &shape_card(value + 20.0));
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let dial = physical_rect(origin, grow(rect(DIAL.0, DIAL.1, DIAL_SIDE, DIAL_SIDE), 1), scale);
    report.check(
        &format!("{name}: a visible step damages the dial only"),
        !damage.is_empty() && damage.iter().all(|r| dial.contains_rect(*r)),
        format!("damage {damage:?} within {dial:?}"),
    );
    Ok(())
}

// ---- menus --------------------------------------------------------------------------------

/// Where the menu scene's root menu is on the output.
const MENU_AT: (i32, i32) = (60, 60);

/// The menu scene's menu: a shortcut, a submenu (a plain row, a ticked check, a chosen radio
/// item), a separator, a dangerous action and a disabled row.
fn menu_scene_model() -> MenuModel {
    let more = MenuModel::new(
        vec![
            MenuItem::new(21, "Alpha"),
            MenuItem {
                kind: MenuKind::Check(true),
                ..MenuItem::new(22, "Show hidden")
            },
            MenuItem {
                kind: MenuKind::Radio(true),
                ..MenuItem::new(23, "Speakers")
            },
            MenuItem {
                kind: MenuKind::Radio(false),
                ..MenuItem::new(24, "Headphones")
            },
        ],
        0,
    );
    MenuModel::new(
        vec![
            MenuItem {
                shortcut: Some("Ctrl+N".into()),
                ..MenuItem::new(1, "New window")
            },
            MenuItem::submenu(2, "More", Some(more)),
            MenuItem::separator(3),
            MenuItem {
                danger: true,
                ..MenuItem::new(4, "Close")
            },
            MenuItem {
                enabled: false,
                ..MenuItem::new(5, "Unpin")
            },
        ],
        240,
    )
}

/// The menu scene's cards and where they are: the menu with its submenu open and the pointer on
/// row `hover`, the submenu beside it with the keyboard on its second row, a tooltip under the
/// menu and a dropdown on a card right of the submenu.
fn menu_scene(theme: &Theme, measure: &mut TextMeasure<'_>, hover: u32) -> Vec<(Frame, Point<i32, Logical>)> {
    let model = menu_scene_model();
    let root_state = WidgetState {
        hover: Some(menu::row_id(hover)),
        ..WidgetState::default()
    };
    let mut root = Frame::new(menu::menu_size(&model, theme, measure));
    let ctx = Ctx {
        theme,
        state: &root_state,
    };
    menu::menu(&mut root, &ctx, measure, &model, Some(2));
    let more = model.at(&[2]).expect("the submenu");
    let sub_state = WidgetState {
        focused: Some(menu::row_id(22)),
        focus_visible: true,
        ..WidgetState::default()
    };
    let mut sub = Frame::new(menu::menu_size(more, theme, measure));
    let ctx = Ctx {
        theme,
        state: &sub_state,
    };
    menu::menu(&mut sub, &ctx, measure, more, None);
    // Beside "More" (the second row), overlapping the menu, its first row level with it.
    let sub_at = Point::from((
        MENU_AT.0 + root.size.w - SUBMENU_OVERLAP,
        MENU_AT.1 + menu::ROW_HEIGHT,
    ));
    let text = Arc::new(RichText::plain("Volume 40 % on Speakers"));
    let mut tip = Frame::new(tooltip::tooltip_size(&text, theme, measure, 0));
    let idle = WidgetState::default();
    tooltip::tooltip(&mut tip, &Ctx { theme, state: &idle }, &text);
    let tip_at = Point::from((MENU_AT.0, MENU_AT.1 + root.size.h + 40));
    let mut choice = Frame::new((240, 52).into());
    choice.fill((widget_id("dropdown-card"), 0), choice.bounds(), CARD, [8.0; 4]);
    let id = widget_id("dropdown");
    let button = rect(10, 10, 220, dropdown::DROPDOWN_HEIGHT);
    dropdown::dropdown(&mut choice, &Ctx { theme, state: &idle }, id, button, "Speakers", false, true);
    let choice_at = Point::from((sub_at.x + sub.size.w + 40, MENU_AT.1));
    vec![
        (root, Point::from(MENU_AT)),
        (sub, sub_at),
        (tip, tip_at),
        (choice, choice_at),
    ]
}

/// The menu scene (02 §7.5, §7.6, §12.5–§12.7, §17.3): a menu with a shortcut, a submenu, a
/// separator, a dangerous and a disabled row, its submenu open beside it with checks and radio
/// items and the keyboard's ring, a tooltip and a dropdown, in the panel's palette and font on
/// the real renderer. Checks that each card's primitives are its elements, the fills against the
/// model (the translucent popup colour over the desktop), that an idle render damages nothing, and
/// that the pointer moving from one row to another damages those rows only. Written to
/// `<out-dir>/menus-<scale>x-<sdr|hdr>.png`.
fn preview_menus(
    renderer: &mut VulkanRenderer,
    decorations: &crate::decor::DecorationsConfig,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name("menus");
    let host = output.logical();
    let scale = Scale::from(output.scale);
    let mut deco = Decorations::new(decorations);
    // The preview may wait for the fonts; the panel never does.
    deco.text_renderer();
    let panel = crate::panel::theme::PanelTheme::from_config(
        decorations,
        &crate::panel::config::PanelConfig::default(),
        1,
    );
    let theme = Theme::panel(&panel, deco.generation());
    let mut cache = MeasureCache::new();
    let started = std::time::Instant::now();
    let cards = menu_scene(&theme, &mut TextMeasure::new(&mut deco, &mut cache), 1);
    let layout_time = started.elapsed();

    let behind = backdrop(host);
    let no_pictures = Pictures(HashMap::new());
    let mut backdrop_painter = Painter::new();
    let mut painters: Vec<Painter> = cards.iter().map(|_| Painter::new()).collect();
    renderer.set_output_color(output.color);
    let mut target = renderer.create_buffer(output.fourcc(), (output.size.w, output.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(output.size, scale, Transform::Normal);
    // Front to back: the dropdown, the tooltip, the submenu over the menu, the desktop.
    let mut paint = |renderer: &mut VulkanRenderer,
                     deco: &mut Decorations,
                     painters: &mut [Painter],
                     cards: &[(Frame, Point<i32, Logical>)]| {
        let mut elements = Vec::new();
        let mut own = Vec::new();
        for (painter, (card, origin)) in painters.iter_mut().zip(cards).rev() {
            let before = elements.len();
            elements.extend(painter.elements(card, *origin, scale, renderer, deco, &no_pictures, &output.color));
            own.push(elements.len() - before);
        }
        own.reverse();
        elements.extend(backdrop_painter.elements(
            &behind,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &no_pictures,
            &output.color,
        ));
        (elements, own)
    };

    let started = std::time::Instant::now();
    let (elements, own) = paint(renderer, &mut deco, &mut painters, &cards);
    let paint_time = started.elapsed();
    println!("  {name}: layout {layout_time:?}, paint {paint_time:?}");
    render(renderer, &mut tracker, &mut target, 0, &elements)?;
    let prims: Vec<usize> = cards.iter().map(|(card, _)| card.prims.len()).collect();
    report.check(
        &format!("{name}: elements"),
        own == prims,
        format!("{own:?} elements for {prims:?} primitives"),
    );

    let pixels = read(renderer, &target, output.fourcc())?;
    let path = dir.join(format!("{name}.png"));
    write_png(&path, output, &pixels)?;
    println!("wrote {}", path.display());
    let mut layers: Vec<(&Frame, Point<i32, Logical>)> = vec![(&behind, (0, 0).into())];
    layers.extend(cards.iter().map(|(card, origin)| (card, *origin)));
    check_pixels(&name, output, &pixels, &layers, &no_pictures, report);

    // Drawn again, nothing changed: nothing is damaged.
    let (elements, _) = paint(renderer, &mut deco, &mut painters, &cards);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?;
    report.check(
        &format!("{name}: idle second render"),
        damage.is_none(),
        format!("damage {damage:?}"),
    );

    // The pointer moves from the first row to "Close": those two rows change, nothing else.
    let moved = menu_scene(&theme, &mut TextMeasure::new(&mut deco, &mut cache), 4);
    let (elements, _) = paint(renderer, &mut deco, &mut painters, &moved);
    let damage = render(renderer, &mut tracker, &mut target, 1, &elements)?.unwrap_or_default();
    let rows = |frame: &Frame, id: u32| frame.stop_of(menu::row_id(id)).map(|stop| stop.rect);
    let (root, origin) = &cards[0];
    let lit = [rows(root, 1), rows(root, 4)];
    let allowed: Vec<Rectangle<i32, Physical>> = lit
        .iter()
        .flatten()
        .map(|row| physical_rect(*origin, grow(*row, 1), scale))
        .collect();
    let span = allowed
        .iter()
        .copied()
        .reduce(|a, b| a.merge(b))
        .unwrap_or_default();
    let separator = physical_rect(*origin, rect(8, menu::MENU_PADDING + 2 * menu::ROW_HEIGHT + 4, 8, 1), scale);
    report.check(
        &format!("{name}: a hover damages two rows only"),
        !damage.is_empty()
            && damage.iter().all(|r| span.contains_rect(*r))
            && damage.iter().any(|r| r.overlaps(allowed[0]))
            && damage.iter().any(|r| r.overlaps(allowed[1]))
            && !damage.iter().any(|r| r.overlaps(separator)),
        format!("damage {damage:?} within {allowed:?}"),
    );
    Ok(())
}

// ---- the screenshot editor ----------------------------------------------------------------

/// The screenshot editor's samples (03 §16.4), each reached through the modal manager's input
/// handling as the user would reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shot {
    /// Nothing selected: every output dimmed.
    Idle,
    /// A selection with room below it: the toolbar below.
    Selected,
    /// A selection down to the bottom edge: the toolbar above.
    Bottom,
    /// The whole output (F): the toolbar inside.
    Full,
    /// One of each shape in the palette's colours, and a text box being typed into.
    Annotated,
    /// A selection over the host and the 1.0 output right of it, its bottom centre on the latter.
    TwoOutputs,
    /// Window snap (W) over a stand-in window.
    WindowSnap,
}

impl Shot {
    const ALL: [Shot; 7] = [
        Shot::Idle,
        Shot::Selected,
        Shot::Bottom,
        Shot::Full,
        Shot::Annotated,
        Shot::TwoOutputs,
        Shot::WindowSnap,
    ];

    fn name(self) -> &'static str {
        match self {
            Shot::Idle => "screenshot-idle",
            Shot::Selected => "screenshot-selected",
            Shot::Bottom => "screenshot-bottom",
            Shot::Full => "screenshot-full",
            Shot::Annotated => "screenshot-annotated",
            Shot::TwoOutputs => "screenshot-two-outputs",
            Shot::WindowSnap => "screenshot-window-snap",
        }
    }
}

/// The screenshot samples' second output, right of the host: 1920×1080 at 1.0.
const SHOT_OTHER: (i32, i32) = (1920, 1080);

/// The stand-in window of the window-snap sample, as fractions of the host: its frame.
const SNAP_WINDOW: (f64, f64, f64, f64) = (0.2, 0.25, 0.35, 0.4);

/// The shapes of the annotated sample, as fractions of the host: the tool's key and the drag.
/// A point of the host as fractions of its logical size.
type Fraction = (f64, f64);

const SHOT_SHAPES: [(Keysym, Fraction, Fraction); 4] = [
    (Keysym::_2, (0.15, 0.2), (0.3, 0.2)),
    (Keysym::_3, (0.15, 0.3), (0.3, 0.3)),
    (Keysym::_4, (0.35, 0.2), (0.5, 0.35)),
    (Keysym::_6, (0.35, 0.4), (0.5, 0.55)),
];

/// Where the annotated sample's text box is, and what is typed into it.
const SHOT_TEXT_AT: (f64, f64) = (0.15, 0.45);
const SHOT_TEXT: &str = "Skarn åäö";

/// The colour of a stand-in frozen picture at pixel (`x`, `y`) of one `w` × `h`: a gradient
/// with dark stripes, like lines of text, as sRGB-encoded values.
fn stand_in_colour(x: usize, y: usize, w: usize, h: usize) -> [f32; 3] {
    let stripe = (y / 6) % 4 == 0 && (x / 5) % 3 != 0;
    let base = [x as f32 / w as f32, y as f32 / h as f32, 0.5];
    if stripe {
        base.map(|c| c / 3.0)
    } else {
        base
    }
}

/// Whether pixel (`x`, `y`) of the HDR stand-in is in its bright patch.
fn stand_in_patch(x: usize, y: usize, w: usize, h: usize) -> bool {
    (w * 6 / 10..w * 3 / 4).contains(&x) && (h * 15 / 100..h * 3 / 10).contains(&y)
}

/// Encodes `value` (normal, or small enough to be 0) as IEEE 754 binary16 bits, rounding to
/// nearest.
fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let abs = bits & 0x7fff_ffff;
    if abs < 0x3880_0000 {
        return sign;
    }
    let v = abs - 0x3800_0000;
    let half = (v >> 13) + u32::from(v & 0x1fff >= 0x1000);
    sign | half.min(0x7bff) as u16
}

/// A stand-in frozen picture of `size` pixels as the screenshot tool would have drawn it for an
/// output in `color`: `Abgr8888` sRGB for SDR, `Abgr16161616f` PQ for HDR with a patch at
/// 1000 cd/m². Returns the texture and its bytes as uploaded.
fn stand_in_view(
    renderer: &mut VulkanRenderer,
    size: Size<i32, Physical>,
    color: &OutputColorState,
) -> Result<(VulkanTexture, Vec<u8>), Box<dyn Error>> {
    let (w, h) = (size.w as usize, size.h as usize);
    let hdr = color.is_hdr();
    let mut data = Vec::with_capacity(w * h * if hdr { 8 } else { 4 });
    for y in 0..h {
        for x in 0..w {
            let rgb = stand_in_colour(x, y, w, h);
            if hdr {
                let nits = if stand_in_patch(x, y, w, h) {
                    [1000.0; 3]
                } else {
                    rgb.map(|c| math::eotf(crate::color::TransferFunction::Srgb, c) * 203.0 + 0.1)
                };
                for value in nits.map(|n| math::inverse_eotf(crate::color::TransferFunction::Pq, n / 10_000.0)) {
                    data.extend_from_slice(&f32_to_f16(value).to_le_bytes());
                }
                data.extend_from_slice(&f32_to_f16(1.0).to_le_bytes());
            } else {
                data.extend(rgb.map(|c| (c * 255.0).round() as u8));
                data.push(0xff);
            }
        }
    }
    let fourcc = if hdr { Fourcc::Abgr16161616f } else { Fourcc::Abgr8888 };
    let texture = renderer.import_memory(&data, fourcc, (size.w, size.h).into(), false)?;
    Ok((texture, data))
}

/// The stand-in picture's pixel (`x`, `y`) as the output encodes it (R, G, B, A).
fn view_pixel(data: &[u8], size: Size<i32, Physical>, hdr: bool, x: i32, y: i32) -> [f32; 4] {
    let index = (y * size.w + x) as usize;
    if hdr {
        let px = &data[index * 8..index * 8 + 8];
        let half = |i: usize| f16_to_f32(u16::from_le_bytes([px[2 * i], px[2 * i + 1]]));
        [half(0), half(1), half(2), half(3)]
    } else {
        let px = &data[index * 4..index * 4 + 4];
        [px[0], px[1], px[2], px[3]].map(|c| f32::from(c) / 255.0)
    }
}

/// Whether a render's pixel (`x`, `y`) holds exactly the stand-in's bytes: the frozen picture
/// is drawn 1:1, a passthrough.
fn exact_view(output: &PreviewOutput, pixels: &[u8], data: &[u8], x: i32, y: i32) -> bool {
    let index = (y * output.size.w + x) as usize;
    if output.color.is_hdr() {
        pixels[index * 8..index * 8 + 6] == data[index * 8..index * 8 + 6]
    } else {
        let got = &pixels[index * 4..index * 4 + 3];
        let want = &data[index * 4..index * 4 + 3];
        // The target is Argb8888 (B, G, R in memory), the picture Abgr8888 (R, G, B).
        got[0] == want[2] && got[1] == want[1] && got[2] == want[0]
    }
}

/// `layers` blended back to front over `below` (already in the output's encoding), as
/// [`expected`] blends over the clear colour.
fn over(output: &PreviewOutput, below: [f32; 4], layers: &[Rgba]) -> [f32; 4] {
    let conversion = math::conversion(&ImageDescription::SDR_SRGB, &output.color);
    layers.iter().fold(below, |below, layer| {
        let above = math::convert_pixel(&conversion, layer.to_color32f().components());
        let mut out = above;
        for (o, b) in out.iter_mut().zip(below) {
            *o += b * (1.0 - above[3]);
        }
        out
    })
}

/// Whether the render's pixel (`x`, `y`) is `want` within the output's tolerance.
fn near(output: &PreviewOutput, pixels: &[u8], x: i32, y: i32, want: [f32; 4], tolerance: f32) -> Result<(), String> {
    let got = output.pixel(pixels, x, y);
    if got.iter().zip(want).take(3).all(|(g, w)| (g - w).abs() <= tolerance) {
        Ok(())
    } else {
        Err(format!("pixel ({x}, {y}) is {got:.4?}, expected {want:.4?}"))
    }
}

/// One output of a screenshot sample: its name, area, scale, the preview output it renders as
/// and its stand-in picture.
struct ShotOutput {
    output: Output,
    area: Rectangle<i32, Logical>,
    preview: PreviewOutput,
    view: VulkanTexture,
    data: Vec<u8>,
}

/// The modal manager showing the screenshot editor over two outputs, driven as the grabs drive
/// it: the pointer's motion and buttons, keys, and the card moving to the output it asks for.
struct ShotDriver<'a> {
    ui: Ui,
    outputs: &'a [ShotOutput],
    /// The output the card is on.
    host: usize,
    now: Duration,
}

impl ShotDriver<'_> {
    /// Carries out what the manager asks of the compositor that matters here: moving the card.
    fn apply(&mut self) {
        for command in self.ui.take_commands() {
            if let UiCommand::Host(name) = command {
                if let Some(index) = self.outputs.iter().position(|output| output.output.name() == name) {
                    self.ui.rehost(&self.outputs[index].output);
                    self.host = index;
                }
            }
        }
    }

    fn point(&mut self, p: Point<f64, Logical>) {
        self.ui.pointer_motion(p, Some(self.outputs[self.host].area));
        let spot = self
            .outputs
            .iter()
            .find_map(|output| PointerSpot::on(&output.output, output.area, p));
        self.ui.pointer_spot(spot);
        self.apply();
    }

    fn button(&mut self, state: ButtonState) {
        self.now += Duration::from_millis(50);
        self.ui.pointer_button(0x110, state, self.now);
        self.apply();
    }

    fn drag(&mut self, from: Point<f64, Logical>, to: Point<f64, Logical>) {
        self.point(from);
        self.button(ButtonState::Pressed);
        self.point(Point::from(((from.x + to.x) / 2.0, (from.y + to.y) / 2.0)));
        self.point(to);
        self.button(ButtonState::Released);
    }

    fn key(&mut self, keysym: Keysym, text: Option<char>) {
        self.now += Duration::from_millis(50);
        let key = UiKey {
            keycode: Keycode::new(30),
            modified: keysym,
            raw_latin: Some(keysym),
            text,
            mods: ModifiersState::default(),
        };
        self.ui.key(&key, self.now, RepeatInfo::new(600, 0));
        self.apply();
    }

    /// The card as laid out, and where it is on its host (output-local).
    fn card(&mut self) -> Option<(Frame, Point<i32, Logical>)> {
        let theme = self.ui.theme.clone()?;
        let active = self.ui.active.as_mut()?;
        // Laid out for the model as it is now, as the next paint would.
        active.ensure_layout(&theme);
        let layout = active.layout.as_ref()?;
        let origin = active.entry.dialog.card_origin(layout.key.host, layout.frame.size);
        Some((layout.frame.clone(), origin))
    }

    /// Clicks widget `id` of the card.
    fn click_widget(&mut self, id: WidgetId) {
        let Some((frame, origin)) = self.card() else {
            return;
        };
        let Some(hit) = frame.hits.iter().find(|hit| hit.id == id) else {
            return;
        };
        let area = self.outputs[self.host].area;
        let p = area.loc.to_f64() + origin.to_f64() + middle(hit.rect);
        self.point(p);
        self.button(ButtonState::Pressed);
        self.button(ButtonState::Released);
    }
}

/// What a sample selected, for the checks: the snapped selection (global) and the annotations'
/// bounds (global), which the checks keep away from.
struct ShotModel {
    selection: Option<Rectangle<f64, Logical>>,
    annotations: Vec<Rectangle<f64, Logical>>,
    /// The centre points of the strokes and their colours.
    strokes: Vec<(Point<f64, Logical>, Rgba)>,
    highlight: Option<Rectangle<i32, Logical>>,
}

/// Brings the editor into `shot`'s state through the manager; returns what the checks need.
fn drive_shot(driver: &mut ShotDriver<'_>, shot: Shot, grid: &[GridOutput]) -> ShotModel {
    let host = driver.outputs[0].area;
    let at = |(x, y): (f64, f64)| {
        let size = host.size.to_f64();
        Point::from(((size.w * x).floor() + 0.5, (size.h * y).floor() + 0.5))
    };
    let snapped = |a: Point<f64, Logical>, b: Point<f64, Logical>| {
        ui_screenshot::select::snap(ui_screenshot::select::span(a, b), grid, 16384)
    };
    let mut model = ShotModel {
        selection: None,
        annotations: Vec::new(),
        strokes: Vec::new(),
        highlight: None,
    };
    match shot {
        Shot::Idle => driver.point(at((0.5, 0.5))),
        Shot::Selected => {
            let (a, b) = (at((0.15, 0.15)), at((0.45, 0.45)));
            driver.drag(a, b);
            model.selection = snapped(a, b);
        }
        Shot::Bottom => {
            let (a, b) = (
                at((0.3, 0.7)),
                Point::from((at((0.6, 0.0)).x, f64::from(host.size.h) - 0.5)),
            );
            driver.drag(a, b);
            model.selection = snapped(a, b);
        }
        Shot::Full => {
            driver.point(at((0.5, 0.5)));
            driver.key(Keysym::f, None);
            model.selection = Some(host.to_f64());
        }
        Shot::Annotated => {
            let (a, b) = (at((0.1, 0.1)), at((0.7, 0.7)));
            driver.drag(a, b);
            model.selection = snapped(a, b);
            let config = ScreenshotConfig::default();
            for (index, (tool, from, to)) in SHOT_SHAPES.into_iter().enumerate() {
                driver.click_widget(ui_screenshot::toolbar::color_id(index));
                driver.key(tool, None);
                let (from, to) = (at(from), at(to));
                driver.drag(from, to);
                let colour = config.colors[index];
                let bounds = ui_screenshot::select::span(from, to);
                let grown = Rectangle::new(
                    (bounds.loc.x - 20.0, bounds.loc.y - 20.0).into(),
                    (bounds.size.w + 40.0, bounds.size.h + 40.0).into(),
                );
                model.annotations.push(grown);
                // A stroke's middle; a rectangle's and an ellipse's top edge in the middle.
                let centre = Point::from(((from.x + to.x) / 2.0, from.y));
                model.strokes.push((centre, colour));
            }
            driver.click_widget(ui_screenshot::toolbar::color_id(6));
            driver.key(Keysym::_5, None);
            let text_at = at(SHOT_TEXT_AT);
            driver.point(text_at);
            driver.button(ButtonState::Pressed);
            driver.button(ButtonState::Released);
            for c in SHOT_TEXT.chars() {
                driver.key(Keysym::from_char(c), Some(c));
            }
            model.annotations.push(Rectangle::new(
                (text_at.x - 10.0, text_at.y - 10.0).into(),
                (600.0, 120.0).into(),
            ));
            // The pointer off the shapes.
            driver.point(at((0.9, 0.9)));
        }
        Shot::TwoOutputs => {
            let (a, b) = (
                Point::from((f64::from(host.size.w) - 300.5, 300.5)),
                Point::from((f64::from(host.size.w) + 500.5, 700.5)),
            );
            driver.drag(a, b);
            model.selection = snapped(a, b);
        }
        Shot::WindowSnap => {
            driver.key(Keysym::w, None);
            let (x, y, w, h) = SNAP_WINDOW;
            driver.point(at((x + w / 2.0, y + h / 2.0)));
            model.highlight = Some(snap_window(host.size));
        }
    }
    model
}

/// The stand-in window of the window-snap sample on a host of `size`.
fn snap_window(size: Size<i32, Logical>) -> Rectangle<i32, Logical> {
    let (x, y, w, h) = SNAP_WINDOW;
    let (sw, sh) = (f64::from(size.w), f64::from(size.h));
    Rectangle::new(
        ((sw * x) as i32, (sh * y) as i32).into(),
        ((sw * w) as i32, (sh * h) as i32).into(),
    )
}

/// The rectangle `r` (global logical) on `output`, in its pixels, grown by `by` pixels.
fn shot_pixels(output: &ShotOutput, r: Rectangle<f64, Logical>, by: i32) -> Rectangle<i32, Physical> {
    let p = ui_screenshot::canvas::physical_selection(r, output.area.loc, output.preview.scale);
    Rectangle::new(
        (p.loc.x - by, p.loc.y - by).into(),
        (p.size.w + 2 * by, p.size.h + 2 * by).into(),
    )
}

/// Checks a render of `output`: its frozen picture exactly inside the selection, dimmed outside
/// it, on a grid kept away from what the editor draws over it (`avoid`, physical).
fn check_shot_pixels(
    name: &str,
    output: &ShotOutput,
    pixels: &[u8],
    selection: Option<Rectangle<f64, Logical>>,
    avoid: &[Rectangle<i32, Physical>],
    report: &mut Report,
) {
    let preview = &output.preview;
    let scale = preview.scale;
    let hdr = preview.color.is_hdr();
    let dim = Rgba::rgba(0, 0, 0, (ScreenshotConfig::default().dim * 255.0).round() as u8);
    // The handles reach 5 logical pixels into the selection, the border 2 out of it.
    let inner = (6.0 * scale).ceil() as i32 + 2;
    let outer = (3.0 * scale).ceil() as i32 + 2;
    let (inside, around) = match selection {
        Some(selection) => (
            Some(shot_pixels(output, selection, -inner)),
            Some(shot_pixels(output, selection, outer)),
        ),
        None => (None, None),
    };
    let (mut exact, mut dimmed, mut failures) = (0usize, 0usize, Vec::new());
    for y in (5..preview.size.h).step_by(29) {
        for x in (5..preview.size.w).step_by(31) {
            let p = Point::<i32, Physical>::from((x, y));
            if avoid.iter().any(|r| r.contains(p)) {
                continue;
            }
            if inside.is_some_and(|r| r.contains(p)) {
                exact += 1;
                if !exact_view(preview, pixels, &output.data, x, y) {
                    failures.push(format!(
                        "pixel ({x}, {y}) is {:?}, the frozen picture's {:?}",
                        preview.pixel(pixels, x, y),
                        view_pixel(&output.data, preview.size, hdr, x, y)
                    ));
                }
            } else if !around.is_some_and(|r| r.contains(p)) {
                dimmed += 1;
                let want = over(preview, view_pixel(&output.data, preview.size, hdr, x, y), &[dim]);
                if let Err(err) = near(preview, pixels, x, y, want, preview.tolerance()) {
                    failures.push(err);
                }
            }
        }
    }
    for failure in failures.iter().take(8) {
        println!("      {failure}");
    }
    // Where the selection is on this output at all, some of it is checked.
    let shown = inside.and_then(|r| r.intersection(Rectangle::from_size(preview.size)));
    let enough = exact + dimmed >= 200 && (shown.map_or(true, |r| r.is_empty()) || exact > 0);
    report.check(
        &format!("{name}: pixels"),
        failures.is_empty() && enough,
        format!(
            "{exact} are the frozen picture, {dimmed} dimmed, {} wrong",
            failures.len()
        ),
    );
}

/// Renders the screenshot editor's `shot` for `output` (the host) and the 1.0 output right of
/// it, checks them and writes their PNGs.
#[allow(clippy::too_many_arguments)]
fn preview_screenshot(
    renderer: &mut VulkanRenderer,
    deco: &mut Decorations,
    theme: &Theme,
    shot: Shot,
    output: &PreviewOutput,
    dir: &Path,
    report: &mut Report,
) -> Result<(), Box<dyn Error>> {
    let name = output.name(shot.name());
    let host = output.logical();
    let other_preview = PreviewOutput {
        size: SHOT_OTHER.into(),
        scale: 1.0,
        color: output.color,
    };
    renderer.set_output_color(OutputColorState::SDR);
    let mut outputs = Vec::new();
    for (index, preview) in [output, &other_preview].into_iter().enumerate() {
        let location: Point<i32, Logical> = if index == 0 { (0, 0).into() } else { (host.w, 0).into() };
        let (view, data) = stand_in_view(renderer, preview.size, &output.color)?;
        outputs.push(ShotOutput {
            output: preview.output(&format!("PREVIEW-{}", index + 1), location),
            area: Rectangle::new(location, preview.logical()),
            preview: PreviewOutput {
                size: preview.size,
                scale: preview.scale,
                color: preview.color,
            },
            view,
            data,
        });
    }
    let grid: Vec<GridOutput> = outputs
        .iter()
        .map(|output| GridOutput {
            area: output.area,
            scale: output.preview.scale,
        })
        .collect();
    let prepared = ui_screenshot::Prepared {
        outputs: outputs
            .iter()
            .filter_map(|output| ui_screenshot::OutputInfo::of(&output.output, output.area))
            .collect(),
        views: outputs
            .iter()
            .map(|output| FrozenView {
                name: output.output.name(),
                area: output.area,
                texture: output.view.clone(),
                description: output.color_description(),
                id: smithay::backend::renderer::element::Id::new(),
            })
            .collect(),
        windows: vec![FrozenWindow {
            identifier: None,
            frame: snap_window(host),
            client: snap_window(host),
        }],
        focused_output: None,
        focused_window: None,
        max_side: 16384,
        clipboard: true,
    };
    let config = ui_screenshot::UiConfig::new(&ScreenshotConfig::default(), &deco.config().font);
    let dialog =
        ui_screenshot::ScreenshotUi::with_views(ScreenshotId(1), InteractiveStart::Region, None, config, prepared);
    let mut ui = Ui::default();
    ui.enqueue(Modal::new(dialog), ModalOwner::Screenshot(ScreenshotId(1)), None);
    let entry = ui.next_entry().expect("the editor was queued");
    ui.begin(None);
    ui.show(entry, &outputs[0].output, theme.clone(), Duration::ZERO);
    let mut driver = ShotDriver {
        ui,
        outputs: &outputs,
        host: 0,
        now: Duration::ZERO,
    };
    driver.apply();
    let model = drive_shot(&mut driver, shot, &grid);
    let expected_host = match shot {
        Shot::TwoOutputs => "PREVIEW-2",
        _ => "PREVIEW-1",
    };
    let host_name = driver.ui.host().map(|host| host.name());
    report.check(
        &format!("{name}: the toolbar's output"),
        host_name.as_deref() == Some(expected_host),
        format!("{host_name:?}"),
    );
    let card = driver.card().filter(|(frame, _)| !frame.size.is_empty());
    let card_host = driver.host;

    let mut renders = Vec::new();
    for (index, shot_output) in outputs.iter().enumerate() {
        let preview = &shot_output.preview;
        let scale = Scale::from(preview.scale);
        renderer.set_output_color(preview.color);
        let mut target = renderer.create_buffer(preview.fourcc(), (preview.size.w, preview.size.h).into())?;
        let mut tracker = OutputDamageTracker::new(preview.size, scale, Transform::Normal);
        let elements = driver
            .ui
            .output_elements(&shot_output.output, renderer, deco, None, scale, &preview.color);
        render(renderer, &mut tracker, &mut target, 0, &elements)?;
        let pixels = read(renderer, &target, preview.fourcc())?;
        let render_name = if index == 0 {
            name.clone()
        } else {
            format!("{name} other output")
        };
        // What the editor draws over the picture, which the grid keeps away from: the card, the
        // size label, the annotations, the highlight.
        let mut avoid = Vec::new();
        if let (Some((frame, origin)), true) = (&card, card_host == index) {
            let r = physical_rect(*origin, frame.bounds(), scale);
            avoid.push(Rectangle::new(
                (r.loc.x - 4, r.loc.y - 4).into(),
                (r.size.w + 8, r.size.h + 8).into(),
            ));
        }
        if let Some(selection) = model.selection {
            // The label above the selection's corner, or inside it at the top.
            let corner = shot_pixels(shot_output, selection, 0).loc;
            let (w, h) = ((260.0 * preview.scale) as i32, (60.0 * preview.scale) as i32);
            avoid.push(Rectangle::new((corner.x - 8, corner.y - h).into(), (w, 2 * h).into()));
        }
        for bounds in &model.annotations {
            avoid.push(shot_pixels(shot_output, *bounds, 4));
        }
        if let Some(window) = model.highlight {
            let r = shot_pixels(shot_output, window.to_f64(), 6);
            let inner = shot_pixels(shot_output, window.to_f64(), -6);
            // Only the frame the lines are on.
            for side in [
                Rectangle::new(r.loc, (r.size.w, inner.loc.y - r.loc.y).into()),
                Rectangle::new(
                    (r.loc.x, inner.loc.y + inner.size.h).into(),
                    (r.size.w, r.loc.y + r.size.h - inner.loc.y - inner.size.h).into(),
                ),
                Rectangle::new(r.loc, (inner.loc.x - r.loc.x, r.size.h).into()),
                Rectangle::new(
                    (inner.loc.x + inner.size.w, r.loc.y).into(),
                    (r.loc.x + r.size.w - inner.loc.x - inner.size.w, r.size.h).into(),
                ),
            ] {
                avoid.push(side);
            }
        }
        check_shot_pixels(&render_name, shot_output, &pixels, model.selection, &avoid, report);
        if index == 0 || shot == Shot::TwoOutputs {
            let path = dir.join(format!(
                "{}.png",
                if index == 0 {
                    name.clone()
                } else {
                    output.name(&format!("{}-other", shot.name()))
                }
            ));
            write_png(&path, preview, &pixels)?;
            println!("wrote {}", path.display());
        }
        renders.push((target, tracker, pixels));
    }
    let (host_output, host_preview) = (&outputs[0], &outputs[0].preview);
    let host_pixels = &renders[0].2;
    let scale = host_preview.scale;

    // The toolbar, where it is, per the kit's model: its card is opaque, so what is under it
    // does not show.
    if let (Some((frame, origin)), 0) = (&card, card_host) {
        let mut failures = Vec::new();
        let mut checked = 0;
        let no_pictures = Pictures(HashMap::new());
        let bounds = frame.bounds();
        for y in bounds.loc.y + 3..bounds.loc.y + bounds.size.h - 3 {
            for x in bounds.loc.x + 3..bounds.loc.x + bounds.size.w - 3 {
                let p = origin.to_f64() + Point::from((f64::from(x) + 0.5, f64::from(y) + 0.5));
                let mut layers = Vec::new();
                if model_opaque(frame, *origin, p, &no_pictures, &mut layers).is_none() {
                    continue;
                }
                checked += 1;
                if let Err(err) = matches(host_preview, host_pixels, p, &layers) {
                    failures.push(err);
                }
            }
        }
        for failure in failures.iter().take(8) {
            println!("      {failure}");
        }
        report.check(
            &format!("{name}: the toolbar"),
            failures.is_empty() && checked >= 50,
            format!("{checked} match the model, {} do not", failures.len()),
        );
    } else if shot != Shot::Idle && shot != Shot::WindowSnap && shot != Shot::TwoOutputs {
        report.check(&format!("{name}: the toolbar"), false, "no toolbar on the host");
    }

    // The border's two lines and the handles' centres (the selection tool).
    if let (Some(selection), false) = (model.selection, shot == Shot::Annotated) {
        let sel = ui_screenshot::canvas::physical_selection(selection, host_output.area.loc, scale);
        let t = (scale.round() as i32).max(1);
        let y = sel.loc.y + sel.size.h / 4;
        let hdr = host_preview.color.is_hdr();
        let dim = Rgba::rgba(0, 0, 0, (ScreenshotConfig::default().dim * 255.0).round() as u8);
        let mut failures = Vec::new();
        if sel.loc.x - 2 * t >= 0 {
            // The outer line's sides reach under the inner line.
            let (inner, outer) = (ui_screenshot::canvas::BORDER_INNER, ui_screenshot::canvas::BORDER_OUTER);
            for (x, colours) in [(sel.loc.x - 1, vec![outer, inner]), (sel.loc.x - t - 1, vec![outer])] {
                let below = over(
                    host_preview,
                    view_pixel(&host_output.data, host_preview.size, hdr, x, y),
                    &[dim],
                );
                let want = over(host_preview, below, &colours);
                if let Err(err) = near(host_preview, host_pixels, x, y, want, host_preview.tolerance()) {
                    failures.push(err);
                }
            }
        }
        // The top-left handle, white through and through at its centre.
        let corner = Point::<f64, Logical>::from((selection.loc.x.round(), selection.loc.y.round()));
        let (hx, hy) = pixel_at(host_preview, corner);
        if hx > 0 && hy > 0 {
            let want = over(host_preview, [0.0; 4], &[ui_screenshot::canvas::HANDLE_FILL]);
            if let Err(err) = near(host_preview, host_pixels, hx, hy, want, host_preview.tolerance()) {
                failures.push(format!("the handle: {err}"));
            }
        }
        for failure in &failures {
            println!("      {failure}");
        }
        report.check(
            &format!("{name}: the border and the handles"),
            failures.is_empty(),
            format!("{} wrong", failures.len()),
        );
    }

    // The strokes' middles in their colours.
    if !model.strokes.is_empty() {
        let mut failures = Vec::new();
        for (p, colour) in &model.strokes {
            let (x, y) = pixel_at(host_preview, *p);
            let want = over(host_preview, [0.0; 4], &[*colour]);
            let tolerance = if host_preview.color.is_hdr() {
                host_preview.tolerance()
            } else {
                2.0 / 255.0 + 1e-4
            };
            if let Err(err) = near(host_preview, host_pixels, x, y, want, tolerance) {
                failures.push(err);
            }
        }
        for failure in &failures {
            println!("      {failure}");
        }
        report.check(
            &format!("{name}: the strokes"),
            failures.is_empty(),
            format!("{} of {} wrong", failures.len(), model.strokes.len()),
        );
    }

    // The window-snap highlight's top line, in the accent colour.
    if let Some(window) = model.highlight {
        let p = Point::from((
            f64::from(window.loc.x) + f64::from(window.size.w) / 3.0,
            f64::from(window.loc.y) + 1.0,
        ));
        let (x, y) = pixel_at(host_preview, p);
        let want = over(host_preview, [0.0; 4], &[theme.accent]);
        let result = near(host_preview, host_pixels, x, y, want, host_preview.tolerance());
        report.check(
            &format!("{name}: the window-snap highlight"),
            result.is_ok(),
            result.err().unwrap_or_else(|| "in the accent colour".into()),
        );
    }

    // Drawn again, nothing changed: nothing is damaged, on either output.
    let mut idle = Vec::new();
    for (shot_output, (target, tracker, _)) in outputs.iter().zip(&mut renders) {
        let preview = &shot_output.preview;
        renderer.set_output_color(preview.color);
        let elements = driver.ui.output_elements(
            &shot_output.output,
            renderer,
            deco,
            None,
            Scale::from(preview.scale),
            &preview.color,
        );
        idle.push(render(renderer, tracker, target, 1, &elements)?);
    }
    report.check(
        &format!("{name}: idle second render"),
        idle.iter().all(Option::is_none),
        format!("damage {idle:?}"),
    );

    // Edits damage what they change: a pen segment its bounds; a moved selection its border,
    // its dim, its label and the toolbar, not the picture inside it.
    let (edit, untouched): (_, Option<(&str, Damage)>) = match shot {
        Shot::Annotated => {
            let at = |fx: f64, fy: f64| {
                let size = host_output.area.size.to_f64();
                Point::<f64, Logical>::from(((size.w * fx).floor() + 0.5, (size.h * fy).floor() + 0.5))
            };
            // The text box committed and the pen chosen, drawn first.
            driver.key(Keysym::Escape, None);
            driver.key(Keysym::_2, None);
            renderer.set_output_color(host_preview.color);
            let elements = driver.ui.output_elements(
                &host_output.output,
                renderer,
                deco,
                None,
                Scale::from(scale),
                &host_preview.color,
            );
            let (target, tracker, _) = &mut renders[0];
            render(renderer, tracker, target, 1, &elements)?;
            let (from, to) = (at(0.55, 0.6), at(0.6, 0.62));
            driver.point(from);
            driver.button(ButtonState::Pressed);
            driver.point(to);
            let segment = ui_screenshot::select::span(from, to);
            let grown = Rectangle::new(
                (segment.loc.x - 16.0, segment.loc.y - 16.0).into(),
                (segment.size.w + 32.0, segment.size.h + 32.0).into(),
            );
            (Some(("a pen segment", shot_pixels(host_output, grown, 64))), None)
        }
        Shot::Selected => {
            let selection = model.selection.expect("a selection");
            let middle = Point::from((
                selection.loc.x + selection.size.w / 2.0,
                selection.loc.y + selection.size.h / 2.0,
            ));
            driver.point(middle);
            driver.button(ButtonState::Pressed);
            let moved = Point::from((middle.x + 12.0, middle.y + 8.0));
            driver.point(moved);
            driver.button(ButtonState::Released);
            let moved_by = Rectangle::new((selection.loc.x + 12.0, selection.loc.y + 8.0).into(), selection.size);
            let lines = [selection, moved_by]
                .into_iter()
                .flat_map(|r| {
                    let r = shot_pixels(host_output, r, 2);
                    [
                        Rectangle::new(r.loc, (r.size.w, 2).into()),
                        Rectangle::new(r.loc, (2, r.size.h).into()),
                    ]
                })
                .collect::<Vec<_>>();
            (None, Some(("the moved selection", lines)))
        }
        _ => (None, None),
    };
    if edit.is_some() || untouched.is_some() {
        renderer.set_output_color(host_preview.color);
        let elements = driver.ui.output_elements(
            &host_output.output,
            renderer,
            deco,
            None,
            Scale::from(scale),
            &host_preview.color,
        );
        let (target, tracker, _) = &mut renders[0];
        let damage = render(renderer, tracker, target, 1, &elements)?.unwrap_or_default();
        if let Some((what, within)) = edit {
            let outside: Vec<_> = damage.iter().filter(|d| !within.contains_rect(**d)).collect();
            report.check(
                &format!("{name}: {what} damages its bounds"),
                !damage.is_empty() && outside.is_empty(),
                format!("{} damage rectangles, outside {within:?}: {outside:?}", damage.len()),
            );
        }
        if let Some((what, lines)) = untouched {
            let area = |r: Option<Rectangle<i32, Physical>>| r.map_or(0, |r| i64::from(r.size.w) * i64::from(r.size.h));
            let whole = Rectangle::from_size(host_preview.size);
            let uncovered: Vec<_> = lines
                .iter()
                .filter_map(|line| line.intersection(whole))
                .filter(|line| damage.iter().map(|d| area(line.intersection(*d))).sum::<i64>() < area(Some(*line)))
                .collect();
            report.check(
                &format!("{name}: {what} draws its old and new border again"),
                uncovered.is_empty(),
                format!("{} damage rectangles; not damaged: {uncovered:?}", damage.len()),
            );
        }
    }
    renderer.set_output_color(OutputColorState::SDR);
    Ok(())
}

impl ShotOutput {
    /// The description the stand-in picture was drawn in: the output's own, a passthrough.
    fn color_description(&self) -> ImageDescription {
        self.preview.color.description
    }
}

/// [`model`] for a card that is opaque: `None` also where the first colour under `point` is not
/// opaque (the card's edge, whose outline blends with what is under the card).
fn model_opaque(
    frame: &Frame,
    origin: Point<i32, Logical>,
    point: Point<f64, Logical>,
    pictures: &Pictures,
    layers: &mut Vec<Rgba>,
) -> Option<()> {
    model(frame, origin, point, pictures, layers)?;
    (layers.first()?.a == 255).then_some(())
}

// ---- the model ----------------------------------------------------------------------------

/// How far from an edge a point must be for the model to know its colour (logical pixels):
/// rectangles are rounded to physical pixels, pictures fitted to sizes elements can have.
const EDGE: f64 = 2.5;
const PICTURE_EDGE: f64 = 3.5;

/// Where a point is relative to a rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Inside,
    Outside,
    /// Within `margin` of an edge, or in a rounded corner.
    Edge,
}

/// Where `p` is relative to the rectangle `r` with corner `radii`.
fn side(r: Rectangle<f64, Logical>, radii: [f32; 4], p: Point<f64, Logical>, margin: f64) -> Side {
    let (x0, y0, x1, y1) = (r.loc.x, r.loc.y, r.loc.x + r.size.w, r.loc.y + r.size.h);
    if p.x < x0 - margin || p.x > x1 + margin || p.y < y0 - margin || p.y > y1 + margin {
        return Side::Outside;
    }
    if p.x <= x0 + margin || p.x >= x1 - margin || p.y <= y0 + margin || p.y >= y1 - margin {
        return Side::Edge;
    }
    let [tl, tr, br, bl] = radii.map(f64::from);
    let corner = |radius: f64, cx: bool, cy: bool| radius > 0.0 && cx && cy;
    let near = |radius: f64| radius + margin;
    if corner(tl, p.x < x0 + near(tl), p.y < y0 + near(tl))
        || corner(tr, p.x > x1 - near(tr), p.y < y0 + near(tr))
        || corner(br, p.x > x1 - near(br), p.y > y1 - near(br))
        || corner(bl, p.x < x0 + near(bl), p.y > y1 - near(bl))
    {
        return Side::Edge;
    }
    Side::Inside
}

/// The colours `frame`, drawn with its card at `origin`, puts at `point` (output-local),
/// appended back to front to `layers`; `None` where the model cannot tell (see [`EDGE`]).
pub(crate) fn model(
    frame: &Frame,
    origin: Point<i32, Logical>,
    point: Point<f64, Logical>,
    pictures: &Pictures,
    layers: &mut Vec<Rgba>,
) -> Option<()> {
    let p = point - origin.to_f64();
    for prim in &frame.prims {
        if let Some(clip) = prim.clip() {
            match side(clip.to_f64(), [0.0; 4], p, EDGE) {
                Side::Outside => continue,
                Side::Edge => return None,
                Side::Inside => {}
            }
        }
        let r = prim.rect().to_f64();
        match prim {
            // A state that is off: nothing to see.
            Prim::Fill { color, .. } if color.a == 0 => {}
            Prim::Fill { color, radii, .. } => match side(r, *radii, p, EDGE) {
                Side::Inside => layers.push(*color),
                Side::Outside => {}
                Side::Edge => return None,
            },
            // Pictures are checked by the scenes that draw them (`preview_images`).
            Prim::Text { .. }
            | Prim::Icon { .. }
            | Prim::Glyph { .. }
            | Prim::Image { .. }
            | Prim::Paragraph { .. }
            | Prim::Dots { .. }
            | Prim::Shape { .. } => {
                if side(r, [0.0; 4], p, 3.0) != Side::Outside {
                    return None;
                }
            }
            // A shadow darkens up to 3σ past its box, wherever that is moved to.
            Prim::Shadow {
                blur, spread, offset, ..
            } => {
                let reach = 3.0 * f64::from(blur.max(0.0))
                    + f64::from((*spread).max(0))
                    + f64::from(offset.0.abs().max(offset.1.abs()));
                if side(r, [0.0; 4], p, reach + EDGE) != Side::Outside {
                    return None;
                }
            }
            Prim::Thumb { source, radii, .. } => {
                let Some(picture) = pictures.0.get(source) else {
                    // The placeholder glyph is somewhere in the slot.
                    if side(r, [0.0; 4], p, EDGE) != Side::Outside {
                        return None;
                    }
                    continue;
                };
                let (w, h) = (f64::from(picture.size.w), f64::from(picture.size.h));
                let fit = (r.size.w / w).min(r.size.h / h);
                let size = Size::from((w * fit, h * fit));
                let fitted = Rectangle::new(
                    (r.loc.x + (r.size.w - size.w) / 2.0, r.loc.y + (r.size.h - size.h) / 2.0).into(),
                    size,
                );
                match side(fitted, *radii, p, PICTURE_EDGE) {
                    Side::Inside => layers.push(picture.colour),
                    Side::Outside => {}
                    Side::Edge => return None,
                }
            }
        }
    }
    Some(())
}

/// The colour the model expects for `layers` blended back to front on `output`, in the
/// output's encoding (R, G, B, A).
fn expected(output: &PreviewOutput, layers: &[Rgba]) -> [f32; 4] {
    let conversion = math::conversion(&ImageDescription::SDR_SRGB, &output.color);
    let convert = |colour: [f32; 4]| math::convert_pixel(&conversion, colour);
    layers.iter().fold(convert(CLEAR.components()), |below, layer| {
        let above = convert(layer.to_color32f().components());
        let mut out = above;
        for (o, b) in out.iter_mut().zip(below) {
            *o += b * (1.0 - above[3]);
        }
        out
    })
}

/// The physical pixel under logical point `p`.
fn pixel_at(output: &PreviewOutput, p: Point<f64, Logical>) -> (i32, i32) {
    let x = (p.x * output.scale).floor() as i32;
    let y = (p.y * output.scale).floor() as i32;
    (x.clamp(0, output.size.w - 1), y.clamp(0, output.size.h - 1))
}

/// Whether the rendered pixel at `p` matches the model for `layers`; the difference if not.
pub(crate) fn matches(
    output: &PreviewOutput,
    pixels: &[u8],
    p: Point<f64, Logical>,
    layers: &[Rgba],
) -> Result<(), String> {
    matches_pixel(output, pixels, pixel_at(output, p), layers)
}

/// Whether the rendered physical pixel (`x`, `y`) matches the model for `layers`; the difference
/// if not.
pub(crate) fn matches_pixel(
    output: &PreviewOutput,
    pixels: &[u8],
    (x, y): (i32, i32),
    layers: &[Rgba],
) -> Result<(), String> {
    let got = output.pixel(pixels, x, y);
    let want = expected(output, layers);
    let ok = got.iter().zip(want).all(|(g, w)| (g - w).abs() <= output.tolerance());
    if ok {
        Ok(())
    } else {
        Err(format!(
            "pixel ({x}, {y}) is {got:.4?}, the model says {want:.4?} ({layers:?})"
        ))
    }
}

/// Compares the render with the model on a grid over the whole output.
pub(crate) fn check_pixels(
    name: &str,
    output: &PreviewOutput,
    pixels: &[u8],
    frames: &[(&Frame, Point<i32, Logical>)],
    pictures: &Pictures,
    report: &mut Report,
) {
    let host = output.logical();
    let (mut checked, mut skipped, mut failures) = (0usize, 0usize, Vec::new());
    let mut layers = Vec::new();
    for y in (3..host.h).step_by(6) {
        for x in (3..host.w).step_by(6) {
            let p = Point::from((f64::from(x) + 0.5, f64::from(y) + 0.5));
            layers.clear();
            let known = frames
                .iter()
                .try_for_each(|(frame, origin)| model(frame, *origin, p, pictures, &mut layers));
            if known.is_none() {
                skipped += 1;
                continue;
            }
            checked += 1;
            if let Err(err) = matches(output, pixels, p, &layers) {
                failures.push(err);
            }
        }
    }
    for failure in failures.iter().take(8) {
        println!("      {failure}");
    }
    report.check(
        &format!("{name}: pixels"),
        failures.is_empty() && checked >= 1000,
        format!(
            "{checked} match the model, {} do not, {skipped} not modelled",
            failures.len()
        ),
    );
}

/// Checks the pictures the scroll viewport cuts: the picture right inside the viewport's edge,
/// something else right outside it. `behind` is what is drawn under the dialog.
#[allow(clippy::too_many_arguments)]
fn check_cuts(
    name: &str,
    output: &PreviewOutput,
    pixels: &[u8],
    frame: &Frame,
    origin: Point<i32, Logical>,
    behind: &[(&Frame, Point<i32, Logical>)],
    pictures: &Pictures,
    report: &mut Report,
) {
    let mut cuts = 0;
    let mut failures = Vec::new();
    for prim in &frame.prims {
        let Prim::Thumb {
            rect: r,
            source,
            clip: Some(clip),
            ..
        } = prim
        else {
            continue;
        };
        let Some(picture) = pictures.0.get(source) else {
            continue;
        };
        let x = f64::from(r.loc.x) + f64::from(r.size.w) / 2.0;
        // The edges of the viewport that cut the picture (fitted into its slot, as the model
        // fits it) by at least 12 px either way.
        let top = f64::from(clip.loc.y);
        let bottom = top + f64::from(clip.size.h);
        let (w, h) = (f64::from(picture.size.w), f64::from(picture.size.h));
        let height = h * (f64::from(r.size.w) / w).min(f64::from(r.size.h) / h);
        let y0 = f64::from(r.loc.y) + (f64::from(r.size.h) - height) / 2.0;
        let y1 = y0 + height;
        let mut edges = Vec::new();
        if y0 + 12.0 <= top && top + 12.0 <= y1 {
            edges.push((top + 4.5, top - 4.5));
        }
        if y0 + 12.0 <= bottom && bottom + 12.0 <= y1 {
            edges.push((bottom - 4.5, bottom + 4.5));
        }
        for (inside, outside) in edges {
            cuts += 1;
            for (y, is_picture) in [(inside, true), (outside, false)] {
                let p = origin.to_f64() + Point::from((x, y));
                let mut layers = Vec::new();
                let known = behind
                    .iter()
                    .chain([&(frame, origin)])
                    .try_for_each(|(frame, origin)| model(frame, *origin, p, pictures, &mut layers));
                let result = match known {
                    None => Err(format!("the model does not know ({x}, {y})")),
                    Some(()) if layers.contains(&picture.colour) != is_picture => {
                        Err(format!("({x}, {y}): the model's colours are {layers:?}"))
                    }
                    Some(()) => matches(output, pixels, p, &layers),
                };
                if let Err(err) = result {
                    failures.push(err);
                }
            }
        }
    }
    if frame.scrolls.iter().all(|area| area.max_offset() == 0) {
        return;
    }
    for failure in failures.iter().take(8) {
        println!("      {failure}");
    }
    report.check(
        &format!("{name}: pictures cut by the scroll view"),
        cuts > 0 && failures.is_empty(),
        format!("{cuts} cut edges, {} wrong pixels", failures.len()),
    );
}

// ---- PNG ----------------------------------------------------------------------------------

/// Writes a readback as a PNG: 8-bit sRGB, or 16-bit PQ/BT.2020 tagged with `cICP`.
pub(crate) fn write_png(path: &Path, output: &PreviewOutput, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
    let file = fs::File::create(path).map_err(|err| format!("cannot create {}: {err}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), output.size.w as u32, output.size.h as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    if output.color.is_hdr() {
        encoder.set_depth(png::BitDepth::Sixteen);
        let mut writer = encoder.write_header()?;
        // Colour primaries BT.2020 (9), transfer SMPTE ST 2084 (16), RGB (0), full range.
        writer.write_chunk(png::chunk::cICP, &[9, 16, 0, 1])?;
        let data: Vec<u8> = pixels
            .chunks_exact(2)
            .flat_map(|half| {
                let value = f16_to_f32(u16::from_le_bytes([half[0], half[1]]));
                ((value.clamp(0.0, 1.0) * 65535.0).round() as u16).to_be_bytes()
            })
            .collect();
        writer.write_image_data(&data)?;
    } else {
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
        let mut writer = encoder.write_header()?;
        let data: Vec<u8> = pixels
            .chunks_exact(4)
            .flat_map(|px| [px[2], px[1], px[0], px[3]])
            .collect();
        writer.write_image_data(&data)?;
    }
    Ok(())
}

/// Converts IEEE 754 binary16 bits to an `f32` (exact).
fn f16_to_f32(half: u16) -> f32 {
    let sign = u32::from(half & 0x8000) << 16;
    let exp = u32::from((half >> 10) & 0x1f);
    let mant = u32::from(half & 0x3ff);
    let bits = match exp {
        0 if mant == 0 => sign,
        // Subnormal: mant * 2^-24, exactly representable in f32.
        0 => (mant as f32 * (1.0 / 16_777_216.0)).to_bits() | sign,
        0x1f => sign | 0x7f80_0000 | (mant << 13),
        _ => sign | ((exp + 112) << 23) | (mant << 13),
    };
    f32::from_bits(bits)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{decor::DecorationsConfig, ui::kit::widgets::RING_REACH};

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    /// Output sizes from a large monitor down to a 1280x720 laptop at scale 2.
    const HOSTS: [(i32, i32); 5] = [(1920, 1080), (1707, 960), (2560, 1440), (1280, 720), (640, 360)];

    #[test]
    fn sample_dialogs_are_laid_out_inside_their_cards() {
        let theme = theme();
        for sample in Sample::ALL {
            for host in HOSTS {
                let host = Size::from(host);
                let state = sample.interact(&theme, host);
                let frame = sample.layout(&theme, &state, host);
                let what = format!("{sample:?} on {host:?}");
                let bounds = frame.bounds();
                assert!(
                    frame.size.w <= host.w && frame.size.h <= host.h,
                    "{what}: card {:?}",
                    frame.size
                );
                // Everything is in the card (rings reach a little past their widget, but still
                // not past the card); what scrolls is shown only through its viewport.
                for prim in &frame.prims {
                    match prim.clip() {
                        Some(clip) => assert!(bounds.contains_rect(clip), "{what}: clip {clip:?}"),
                        None => assert!(bounds.contains_rect(prim.rect()), "{what}: {prim:?} leaves the card"),
                    }
                }
                // The pointer never has two widgets under it, and every widget it can click is
                // reachable with the keyboard.
                for (i, a) in frame.hits.iter().enumerate() {
                    assert!(bounds.contains_rect(a.rect), "{what}: {a:?}");
                    for b in &frame.hits[i + 1..] {
                        assert!(!a.rect.overlaps(b.rect), "{what}: {a:?} and {b:?} overlap");
                    }
                    assert!(frame.stop_of(a.id).is_some(), "{what}: {a:?} has no focus stop");
                }
                // No two widgets are so close that a focus ring would cover the other (a list
                // scrolls under the footer, where its clip hides it).
                for (i, a) in frame.stops.iter().enumerate() {
                    for b in frame.stops[i + 1..].iter().filter(|b| b.scroll == a.scroll) {
                        assert!(
                            !grow(a.rect, RING_REACH).overlaps(b.rect),
                            "{what}: the ring of {a:?} covers {b:?}"
                        );
                    }
                }
                // Every fill has its own key, so every element keeps its identity.
                let mut keys = HashSet::new();
                for prim in frame.prims.iter().filter(|prim| matches!(prim, Prim::Fill { .. })) {
                    assert!(keys.insert(prim.key()), "{what}: {prim:?} shares its key");
                }
                // Layout is a pure function of the model, the state and the host.
                assert_eq!(frame, sample.layout(&theme, &state, host), "{what}");
            }
        }
    }

    #[test]
    fn the_picker_samples_are_interacted_with() {
        let theme = theme();
        let host = Size::from((1707, 960));
        let sample = Sample::PickerTwoMonitors;
        let state = sample.interact(&theme, host);
        let frame = sample.layout(&theme, &state, host);
        let area = &frame.scrolls[0];
        assert!(area.max_offset() > 0, "the list does not fit");
        assert_eq!(area.offset, PICKER_SCROLL as i32);
        assert_eq!(state.focused, Some(tile_id(&SourceKey::Output("DP-1".into()))));
        assert!(state.focus_visible);
        assert_eq!(state.hover, Some(tile_id(&SourceKey::AllOutputs)));
        // The viewport cuts through pictures.
        let cut = frame.prims.iter().filter(|prim| {
            matches!(prim, Prim::Thumb { rect, clip: Some(clip), .. }
                if rect.intersection(*clip).is_some_and(|visible| visible != *rect))
        });
        assert!(cut.count() > 0);
        // Every window has a tile, one of them without a picture; every picture has a tile.
        let pictures = sample.pictures();
        assert_eq!(pictures.len(), 2 + 1 + WINDOWS.len() - 1);
        let last = tile_id(&SourceKey::Toplevel(window_key(WINDOWS.len() - 1)));
        assert!(frame.stops.iter().any(|stop| stop.id == last));
        for (key, _, _) in &pictures {
            let slot = |prim: &Prim| matches!(prim, Prim::Thumb { source, .. } if source == key);
            assert!(frame.prims.iter().any(slot), "{key:?} has no slot");
        }

        // One monitor, preselected: Share works, and the pointer goes there next.
        let sample = Sample::PickerOneMonitor;
        let frame = sample.layout(&theme, &sample.interact(&theme, host), host);
        assert!(frame.stop_of(sample.next_hover()).is_some());
        assert!(sample.pictures().is_empty(), "the placeholder only");
        // Three monitors and All monitors, and no windows.
        let sample = Sample::PickerThreeMonitors;
        let frame = sample.layout(&theme, &sample.interact(&theme, host), host);
        assert_eq!(frame.stops.iter().filter(|stop| stop.scroll.is_some()).count(), 4);
        assert_eq!(frame.scrolls[0].max_offset(), 0);
    }

    #[test]
    fn the_model_blends_fills_and_leaves_edges_out() {
        let theme = theme();
        let host = Size::from((800, 600));
        let behind = backdrop(host);
        let dimmed = scrim(&theme, host);
        let pictures = Pictures(HashMap::new());
        let mut layers = Vec::new();
        // In the middle of the background: the background under the scrim.
        assert!(model(&behind, (0, 0).into(), (20.5, 580.5).into(), &pictures, &mut layers).is_some());
        assert!(model(&dimmed, (0, 0).into(), (20.5, 580.5).into(), &pictures, &mut layers).is_some());
        assert_eq!(layers, vec![Rgba::rgb(0x2e, 0x34, 0x40), theme.scrim]);
        // On the first window's edge, or in its rounded corner: unknown.
        layers.clear();
        assert!(model(&behind, (0, 0).into(), (66.5, 100.0).into(), &pictures, &mut layers).is_none());
        layers.clear();
        assert!(model(&behind, (0, 0).into(), (68.0, 62.0).into(), &pictures, &mut layers).is_none());

        let sdr = PreviewOutput::new((800, 600).into(), 1.0, false);
        let want = expected(&sdr, &[Rgba::rgb(200, 100, 50), Rgba::rgba(0, 0, 0, 0x80)]);
        let half = 1.0 - 128.0 / 255.0;
        for (got, channel) in want.iter().zip([200.0, 100.0, 50.0]) {
            assert!((got - channel / 255.0 * half).abs() < 1e-6, "{want:?}");
        }
        assert!((want[3] - 1.0).abs() < 1e-6);
        // HDR: SDR white lands at the reference white, not at the PQ peak.
        let hdr = PreviewOutput::new((800, 600).into(), 1.0, true);
        let white = expected(&hdr, &[Rgba::rgb(255, 255, 255)]);
        assert!(white[0] > 0.5 && white[0] < 0.6, "{white:?}");
    }

    #[test]
    fn half_floats_decode() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x0001), 5.960_464_5e-8);
        assert_eq!(f16_to_f32(0x7c00), f32::INFINITY);
    }

    /// The whole preview on the GPU: every check passes and every PNG is written.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_preview_passes_on_the_gpu() {
        let dir = std::env::temp_dir().join(format!("skarn-ui-preview-{}", std::process::id()));
        let result = run(dir.to_str());
        let written = fs::read_dir(&dir).map(|entries| entries.count()).unwrap_or(0);
        let _ = fs::remove_dir_all(&dir);
        result.expect("the preview passes");
        // Every dialog, the indicator, the colour picker and the screenshot editor's samples (the
        // two-output one for both outputs), at every scale, SDR and HDR. The run writes the panel's
        // and the effects' scenes into the same directory too, so these are the least it holds.
        assert!(
            written >= (Sample::ALL.len() + 2 + Shot::ALL.len() + 1) * OUTPUTS.len() * 2,
            "only {written} PNGs"
        );
    }
}
