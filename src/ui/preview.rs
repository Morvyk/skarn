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
    time::Duration,
};

use skarn_protocols::portal::v1::server::{
    skarn_screencast_picker_v1::{PersistMode, SourceType},
    skarn_shortcut_v1::SkarnShortcutV1,
    skarn_shortcuts_dialog_v1::Mode as DialogMode,
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::OutputDamageTracker, Bind, Color32F, ExportMem, Frame as _, Offscreen, Renderer, Texture as _,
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
    indicator::{self, Indicator},
    kit::{
        grow, nav,
        paint::{Painter, ThumbImage, ThumbSource},
        rect, widget_id, Frame, Prim, Rect, Theme, ThumbKey, WidgetId, WidgetState,
    },
    output_logical,
    picker::{
        self, thumb_key, tile_id, AppInfo, OutputEntry, PickerPurpose, PickerSpec, ScreencastPicker, WindowEntry,
    },
    shortcuts::{self, chip_id, RowSpec, ShortcutsDialog, ShortcutsSpec},
    strings, Activation, Dialog, Modal, ModalOwner, PointerSpot, Reaction, RepeatInfo, SourceKey, Ui, UiCommand, UiKey,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    capture::{views::ViewTexture, CaptureState},
    color::{math, ImageDescription, OutputColorState, SdrTransfer},
    config::{self, parse_keybind, Action},
    decor::{physical_rect, Decorations, IconSource, Rgba},
    portal::shortcuts::ShortcutGrabs,
    render::{VulkanRenderer, VulkanTexture},
};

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
    renderer.set_output_color(OutputColorState::SDR);
    println!("{} checks passed, {} failed", report.passed, report.failed);
    if report.failed > 0 {
        return Err(format!("{} checks failed", report.failed).into());
    }
    Ok(dir)
}

/// Collects PASS/FAIL results.
#[derive(Default)]
struct Report {
    passed: usize,
    failed: usize,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl Display) {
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
struct PreviewOutput {
    size: Size<i32, Physical>,
    scale: f64,
    color: OutputColorState,
}

impl PreviewOutput {
    fn new(size: Size<i32, Physical>, scale: f64, hdr: bool) -> PreviewOutput {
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
    fn logical(&self) -> Size<i32, Logical> {
        self.size.to_f64().to_logical(self.scale).to_i32_ceil()
    }

    /// The output as the compositor would have it, named `name`, at `location` in the global
    /// space.
    fn output(&self, name: &str, location: Point<i32, Logical>) -> Output {
        let properties = PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "UI preview".into(),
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

    fn fourcc(&self) -> Fourcc {
        if self.color.is_hdr() {
            Fourcc::Abgr16161616f
        } else {
            Fourcc::Argb8888
        }
    }

    /// The name of the render of `what` (a sample dialog, the indicator) for this output.
    fn name(&self, what: &str) -> String {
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
}

impl Sample {
    const ALL: [Sample; 5] = [
        Sample::PickerOneMonitor,
        Sample::PickerTwoMonitors,
        Sample::PickerThreeMonitors,
        Sample::Screenshot,
        Sample::Shortcuts,
    ];

    fn name(self) -> &'static str {
        match self {
            Sample::PickerOneMonitor => "picker-1-monitor",
            Sample::PickerTwoMonitors => "picker-2-monitors",
            Sample::PickerThreeMonitors => "picker-3-monitors",
            Sample::Screenshot => "screenshot-picker",
            Sample::Shortcuts => "shortcuts",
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
            Sample::Shortcuts => return None,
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

    /// The real dialog of the sample, as it appears.
    fn dialog(self) -> Box<dyn Dialog> {
        match self.picker() {
            Some(picker) => Box::new(picker),
            None => Box::new(self.shortcuts().expect("the shortcuts sample")),
        }
    }

    /// The dialog laid out for an output of logical size `host`, as it is rendered: the
    /// shortcuts dialog with the row [`WAITING`] waiting after a key that could type, as the
    /// keys of [`Sample::keys`] leave it.
    fn layout(self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        if let Some(picker) = self.picker() {
            return picker.layout(theme, state, host);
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
            Sample::PickerOneMonitor | Sample::Shortcuts => Vec::new(),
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
        } else {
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
            Sample::Shortcuts => widget_id("button/cancel"),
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
fn backdrop(host: Size<i32, Logical>) -> Frame {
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
struct Pictures(HashMap<ThumbKey, Picture>);

impl Pictures {
    /// Renders one texture per picture, in sRGB like the capture subsystem's thumbnails.
    fn new(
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
type Damage = Vec<Rectangle<i32, Physical>>;

/// Renders `elements` into `texture` with `tracker` for a texture holding the frame from
/// `age` renders ago (0: unknown). Returns the damage, `None` when nothing was drawn.
fn render(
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
fn read(renderer: &mut VulkanRenderer, texture: &VulkanTexture, fourcc: Fourcc) -> Result<Vec<u8>, Box<dyn Error>> {
    let mapping = renderer.copy_texture(texture, Rectangle::from_size(texture.size()), fourcc)?;
    Ok(renderer.map_texture(&mapping)?.to_vec())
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
fn model(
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
            Prim::Text { .. } | Prim::Icon { .. } | Prim::Glyph { .. } => {
                if side(r, [0.0; 4], p, 3.0) != Side::Outside {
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
fn matches(output: &PreviewOutput, pixels: &[u8], p: Point<f64, Logical>, layers: &[Rgba]) -> Result<(), String> {
    let (x, y) = pixel_at(output, p);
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
fn check_pixels(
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
fn write_png(path: &Path, output: &PreviewOutput, pixels: &[u8]) -> Result<(), Box<dyn Error>> {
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
        // Every dialog, the indicator and the colour picker, at every scale, SDR and HDR.
        assert_eq!(written, (Sample::ALL.len() + 2) * OUTPUTS.len() * 2);
    }
}
