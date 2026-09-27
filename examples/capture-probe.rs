//! `capture-probe`: captures an output, a window, all outputs at once or the pointer through
//! ext-image-copy-capture-v1 and reports what the compositor does, frame by frame.
//!
//! ```text
//! capture-probe                                         list what can be captured
//! capture-probe --output DP-1                           one frame into shm, written to DP-1-0000.png
//! capture-probe --output DP-1 --dmabuf --frames 600     a GBM dma-buf stream, as the portal captures
//! capture-probe --toplevel ID --frames 10 --save all    a window, by its identifier from the list
//! capture-probe --all-outputs                           every output at once, into all-outputs-0000.png
//! capture-probe --output DP-1 --cursor --frames 20      the pointer's images and positions
//! ```
//!
//! (`cargo run --example capture-probe -- …`, or `target/debug/examples/capture-probe` after
//! `cargo build --examples`, from a terminal inside the Skarn session.)
//!
//! All outputs, the portal's "All monitors", have no source manager of their own: their source
//! comes from `skarn_portal_manager_v1.create_all_outputs_source`, which Skarn shows only to the
//! portal it started, and to other clients too when it was started with
//! `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` (a development switch; Skarn logs an error for every such
//! bind). `--all-outputs` binds that manager for the one request and prints the capabilities it
//! reports. `--workspace`, its name before "workspace" came to mean a virtual desktop, is kept
//! as an alias.
//!
//! The probe is a plain Wayland client, like grim or a screen recorder. It opens one capture
//! session on the chosen source and captures `--frames` frames one after the other, asking for
//! the next one as soon as the last is ready, so it runs at the rate the compositor delivers: the
//! display rate while the source changes, and nothing at all while it is idle (the protocol lets
//! the compositor hold a capture until the source changes, and Skarn does). A note is printed
//! every few seconds without a frame; Ctrl-C ends the run with its summary.
//!
//! It prints every batch of buffer constraints (buffer size, shm formats, dma-buf device and the
//! fourcc/modifier pairs), a line per frame (the time from `capture` to `ready`, the presentation
//! time and its distance to the previous one, the latency, i.e. how long after the presentation
//! time `ready` arrived, and the damage) and a summary. What the protocol promises is checked on
//! the way, and anything else is printed as a warning: full damage on a session's first frame,
//! damage inside the buffer, the frame metadata before `ready`, presentation times that move
//! forward, a complete constraints batch, and never `DRM_FORMAT_MOD_INVALID` among the modifiers.
//!
//! # Buffers
//!
//! shm buffers are memfds of `width × 4` byte rows. `--dmabuf` allocates as the portal does: with
//! GBM on the render node behind the session's `dmabuf_device` (the protocol leaves open whether
//! that is a primary or a render node, so a primary node is mapped to its render node through
//! sysfs), in an advertised fourcc with the advertised modifiers, never `DRM_FORMAT_MOD_INVALID`
//! and never through the implicit-modifier API, whose layouts no list names. The usage flags go
//! down a ladder ([`allocation_ladder`]), since NVIDIA's GBM refuses LINEAR with any usage flag,
//! and older NVIDIA drivers report `INVALID` for a buffer allocated as LINEAR, which the probe
//! then imports as LINEAR.
//! Buffers are made with `zwp_linux_buffer_params_v1.create` rather than `create_immed`, so a
//! dma-buf Skarn cannot import is a message rather than a disconnect.
//!
//! The probe rotates through `--buffers` buffers (two by default). Each is damaged in full the
//! first time it is captured into and never again (the probe never writes to them), so the
//! compositor has to bring an older buffer up to date by itself, as it does for the portal's
//! PipeWire buffers.
//!
//! # PNGs
//!
//! The last frame is written as `<source>-<frame>.png` into `--out` (every frame with `--save
//! all`, which slows the stream down; none with `--save none`): RGB, or RGBA for the formats with
//! alpha, exactly the bytes the compositor wrote. A dma-buf is read through a mapping: a LINEAR
//! one directly (`mmap`, bracketed by `DMA_BUF_IOCTL_SYNC`), any other through `gbm_bo_map`,
//! which detiles it where the driver can. NVIDIA's GBM maps LINEAR buffers only, so there a PNG
//! of a dma-buf capture takes `--linear`; the probe says so when it allocates buffers it cannot
//! read, and streams on without PNGs.

use std::{
    fmt,
    fs::{File, OpenOptions},
    io::{self, BufWriter},
    mem,
    ops::RangeInclusive,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    path::{Path, PathBuf},
    process::ExitCode,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use gbm::{BufferObject, BufferObjectFlags, Format as Fourcc, Modifier};
use rustix::{
    event::{PollFd, PollFlags, Timespec},
    fs::{Dev, MemfdFlags, SeekFrom},
    io::Errno,
};
use skarn_protocols::portal::v1::client::skarn_portal_manager_v1::{self, Capability, SkarnPortalManagerV1};
use wayland_client::{
    backend::WaylandError,
    globals::{registry_queue_init, BindError, GlobalList, GlobalListContents},
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, WlOutput},
        wl_pointer::WlPointer,
        wl_registry::{self, WlRegistry},
        wl_seat::{self, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
            ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
};

const USAGE: &str = "\
usage: capture-probe [--output NAME | --toplevel ID | --all-outputs] [options]

Without a source the probe lists the outputs and windows it can capture.

sources:
  --output NAME      an output, by its wl_output name (DP-1, HDMI-A-1, ...)
  --toplevel ID      a window, by its identifier in the toplevel list, or by its app id when
                     exactly one listed window has that app id
  --all-outputs      every output at once, in the global layout (the portal's \"All monitors\");
                     needs Skarn started with SKARN_ALLOW_UNPRIVILEGED_PORTAL=1 (--workspace is
                     an older name of it)

options:
  --shm              capture into shm buffers (the default)
  --dmabuf           capture into GBM dma-bufs on the session's dmabuf_device
  --linear           with --dmabuf: allocate LINEAR buffers (LINEAR must be advertised)
  --format FOURCC    XR24, AR24, XB24 or AB24 (default: the first one offered)
  --paint-cursors    ask for the pointer to be drawn into the frames
  --cursor           capture the pointer's own images through a cursor session instead
  --frames N         frames to capture (default 1)
  --buffers N        buffers to rotate through, 1 to 8 (default 2)
  --save WHICH       frames written as PNGs: last (default), all or none
  --out DIR          directory for the PNGs (default: the current directory)
  --quiet            no line per frame: constraints, problems and the summary only
  --help             this text
";

/// The capture globals, as the listing reports them.
const CAPTURE_GLOBALS: [&str; 3] = [
    "ext_image_copy_capture_manager_v1",
    "ext_output_image_capture_source_manager_v1",
    "ext_foreign_toplevel_image_capture_source_manager_v1",
];

/// Why Skarn hides a capture global, appended to the message when one is missing.
const CAPTURE_HINT: &str = ". Skarn shows the capture globals to the portal, and to other unsandboxed clients only \
while `[capture] clients = \"unsandboxed\"` (the default); sandboxed (Flatpak) clients never see them";

/// The portal's manager, which makes the all-outputs source.
const PORTAL_MANAGER: &str = "skarn_portal_manager_v1";

/// Why Skarn hides the portal's manager, appended to the message when it is missing.
const PORTAL_HINT: &str = ". Skarn shows it to the portal it started, and to other unsandboxed clients only when it \
was started with SKARN_ALLOW_UNPRIVILEGED_PORTAL=1 in its environment";

/// How long the probe waits on the connection before it looks at Ctrl-C and the idle note again.
const POLL_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 250_000_000,
};

/// How often a note says that no frame came.
const IDLE_NOTE: Duration = Duration::from_secs(5);

/// Frames failing with `unknown` in a row before the probe gives up.
const MAX_UNKNOWN: u32 = 3;

/// The most buffers `--buffers` rotates through.
const MAX_BUFFERS: u64 = 8;

/// `DMA_BUF_IOCTL_SYNC`: `_IOW('b', 0, struct dma_buf_sync)`, whose one field is a `u64` of flags.
const DMA_BUF_IOCTL_SYNC: u64 = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 4;

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Command::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Run(args)) => args,
        Err(err) => {
            eprintln!("capture-probe: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match &args.target {
        None => list(),
        Some(target) => capture(&args, target),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Stop::Interrupted) => {
            eprintln!("capture-probe: interrupted");
            ExitCode::from(130)
        }
        Err(Stop::Error(err)) => {
            eprintln!("capture-probe: {err}");
            ExitCode::FAILURE
        }
    }
}

/*
 * The command line
 */

/// What to capture.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// An output, by its `wl_output` name.
    Output(String),
    /// A window of the toplevel list, by its identifier or by an app id only it has.
    Toplevel(String),
    /// Every output at once, through the portal's manager.
    AllOutputs,
}

/// Which delivered frames are written as PNGs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Save {
    Last,
    All,
    None,
}

/// The command line of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Args {
    /// The source; `None` lists the sources instead.
    target: Option<Target>,
    /// dma-bufs rather than shm buffers.
    dmabuf: bool,
    /// LINEAR dma-bufs only.
    linear: bool,
    /// The layout asked for; the first one offered otherwise.
    format: Option<Layout>,
    /// The `paint_cursors` option of the session.
    paint_cursors: bool,
    /// A cursor session's capture session instead of an image session.
    cursor: bool,
    /// Frames to capture.
    frames: u64,
    /// Buffers to rotate through.
    buffers: u64,
    save: Save,
    /// Where the PNGs go.
    out: PathBuf,
    /// No line per frame.
    quiet: bool,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            target: None,
            dmabuf: false,
            linear: false,
            format: None,
            paint_cursors: false,
            cursor: false,
            frames: 1,
            buffers: 2,
            save: Save::Last,
            out: PathBuf::from("."),
            quiet: false,
        }
    }
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Run(Args),
}

/// Parses the arguments after the program name; `--name value` and `--name=value` alike.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut parsed = Args::default();
    // The first option given that only means something for a capture.
    let mut capture_option = None;
    let mut shm = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name.to_owned(), Some(value.to_owned())),
            _ => (arg.clone(), None),
        };
        let mut value = |what: &str| {
            let value = inline.clone().or_else(|| args.next());
            value.ok_or_else(|| format!("{name} needs {what}"))
        };
        match name.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--output" | "--toplevel" | "--all-outputs" | "--workspace" => {
                let target = match name.as_str() {
                    "--output" => Target::Output(value("a name")?),
                    "--toplevel" => Target::Toplevel(value("a name")?),
                    _ if inline.is_some() => return Err(format!("{name} takes no value")),
                    _ => Target::AllOutputs,
                };
                if parsed.target.is_some() {
                    return Err("give one source: --output, --toplevel or --all-outputs, once".to_owned());
                }
                parsed.target = Some(target);
                continue;
            }
            "--format" => {
                let value = value("a fourcc such as XR24")?;
                let layout = Layout::parse(&value)
                    .ok_or_else(|| format!("--format {value}: not one of XR24, AR24, XB24 and AB24"))?;
                parsed.format = Some(layout);
            }
            "--frames" => parsed.frames = parse_count(&name, &value("a number")?, 1..=u64::MAX)?,
            "--buffers" => parsed.buffers = parse_count(&name, &value("a number")?, 1..=MAX_BUFFERS)?,
            "--save" => {
                parsed.save = match value("last, all or none")?.as_str() {
                    "last" => Save::Last,
                    "all" => Save::All,
                    "none" => Save::None,
                    other => return Err(format!("--save {other}: not one of last, all and none")),
                }
            }
            "--out" => parsed.out = PathBuf::from(value("a directory")?),
            flag @ ("--shm" | "--dmabuf" | "--linear" | "--paint-cursors" | "--cursor" | "--quiet") => {
                if inline.is_some() {
                    return Err(format!("{flag} takes no value"));
                }
                match flag {
                    "--shm" => shm = true,
                    "--dmabuf" => parsed.dmabuf = true,
                    "--linear" => parsed.linear = true,
                    "--paint-cursors" => parsed.paint_cursors = true,
                    "--cursor" => parsed.cursor = true,
                    _ => parsed.quiet = true,
                }
            }
            _ => return Err(format!("unknown argument {arg:?}")),
        }
        capture_option.get_or_insert(name);
    }

    if let (None, Some(option)) = (&parsed.target, capture_option) {
        return Err(format!(
            "{option} needs a source, --output NAME, --toplevel ID or --all-outputs (without one the probe lists the \
             sources)"
        ));
    }
    if shm && parsed.dmabuf {
        return Err("--shm and --dmabuf name different buffers: give one".to_owned());
    }
    if parsed.linear && !parsed.dmabuf {
        return Err("--linear needs --dmabuf".to_owned());
    }
    if parsed.cursor && parsed.paint_cursors {
        return Err(
            "--paint-cursors draws the pointer into the images, --cursor captures the pointer by itself: give one"
                .to_owned(),
        );
    }
    Ok(Command::Run(parsed))
}

/// The number `value` of the option `name`, which must lie in `range`.
fn parse_count(name: &str, value: &str, range: RangeInclusive<u64>) -> Result<u64, String> {
    let bounds = match *range.end() {
        u64::MAX => format!("at least {}", range.start()),
        end => format!("from {} to {end}", range.start()),
    };
    value
        .parse()
        .ok()
        .filter(|count| range.contains(count))
        .ok_or_else(|| format!("{name} {value}: expected a whole number {bounds}"))
}

/*
 * Formats, modifiers and constraints
 */

/// The four 8-bit RGB layouts Skarn captures into, named by their DRM fourccs. The fourccs name
/// 32-bit little-endian words, so XRGB8888 is B, G, R, X in memory; `wl_shm` names the same
/// layouts with the same codes, except for ARGB8888 and XRGB8888, which have codes of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Xrgb8888,
    Argb8888,
    Xbgr8888,
    Abgr8888,
}

impl Layout {
    const ALL: [Layout; 4] = [Layout::Xrgb8888, Layout::Argb8888, Layout::Xbgr8888, Layout::Abgr8888];

    /// The DRM fourcc.
    fn fourcc(self) -> Fourcc {
        match self {
            Layout::Xrgb8888 => Fourcc::Xrgb8888,
            Layout::Argb8888 => Fourcc::Argb8888,
            Layout::Xbgr8888 => Fourcc::Xbgr8888,
            Layout::Abgr8888 => Fourcc::Abgr8888,
        }
    }

    /// The `wl_shm` format.
    fn shm(self) -> wl_shm::Format {
        match self {
            Layout::Xrgb8888 => wl_shm::Format::Xrgb8888,
            Layout::Argb8888 => wl_shm::Format::Argb8888,
            Layout::Xbgr8888 => wl_shm::Format::Xbgr8888,
            Layout::Abgr8888 => wl_shm::Format::Abgr8888,
        }
    }

    /// The layout of the DRM fourcc `code`.
    fn from_fourcc(code: u32) -> Option<Layout> {
        Layout::ALL.into_iter().find(|layout| layout.fourcc() as u32 == code)
    }

    /// The layout of the `wl_shm` format `code`.
    fn from_shm(code: u32) -> Option<Layout> {
        Layout::ALL.into_iter().find(|layout| u32::from(layout.shm()) == code)
    }

    /// `XR24` or `xrgb8888` and the like, in any case.
    fn parse(name: &str) -> Option<Layout> {
        let name = name.to_ascii_lowercase();
        Layout::ALL.into_iter().find(|layout| {
            name == layout.name().to_ascii_lowercase() || name == format!("{:?}", layout).to_ascii_lowercase()
        })
    }

    /// The fourcc's four characters.
    fn name(self) -> &'static str {
        match self {
            Layout::Xrgb8888 => "XR24",
            Layout::Argb8888 => "AR24",
            Layout::Xbgr8888 => "XB24",
            Layout::Abgr8888 => "AB24",
        }
    }

    /// Whether the fourth byte is alpha rather than padding.
    fn has_alpha(self) -> bool {
        matches!(self, Layout::Argb8888 | Layout::Abgr8888)
    }

    /// Where red, green, blue and alpha (or the padding) sit in a pixel's four bytes.
    fn channels(self) -> [usize; 4] {
        match self {
            Layout::Xrgb8888 | Layout::Argb8888 => [2, 1, 0, 3],
            Layout::Xbgr8888 | Layout::Abgr8888 => [0, 1, 2, 3],
        }
    }
}

/// A DRM fourcc as its four characters (`XR24`), or in hex when they are not printable.
fn fourcc_name(code: u32) -> String {
    let bytes = code.to_le_bytes();
    if bytes.iter().all(|byte| byte.is_ascii_graphic() || *byte == b' ') {
        bytes.iter().map(|byte| char::from(*byte)).collect::<String>().trim_end().to_owned()
    } else {
        format!("{code:#010x}")
    }
}

/// A `wl_shm` format code, named by the fourcc of its layout.
fn shm_name(code: u32) -> String {
    match Layout::from_shm(code) {
        Some(layout) => layout.name().to_owned(),
        None => fourcc_name(code),
    }
}

/// A modifier: LINEAR and INVALID by name, the others in hex with their vendor.
fn modifier_name(modifier: u64) -> String {
    const VENDORS: [&str; 11] = [
        "", "Intel", "AMD", "NVIDIA", "Samsung", "Qualcomm", "Vivante", "Broadcom", "ARM", "Allwinner", "Amlogic",
    ];
    match modifier {
        0 => "LINEAR".to_owned(),
        0x00ff_ffff_ffff_ffff => "INVALID".to_owned(),
        _ => match VENDORS.get((modifier >> 56) as usize) {
            Some(vendor) if !vendor.is_empty() => format!("{modifier:#018x} ({vendor})"),
            _ => format!("{modifier:#018x}"),
        },
    }
}

/// A `dev_t` as `major:minor`.
fn device_name(device: Dev) -> String {
    format!("{}:{}", rustix::fs::major(device), rustix::fs::minor(device))
}

/// A `wl_output` transform as `wl_output` names it.
fn transform_name(transform: WEnum<wl_output::Transform>) -> String {
    use wl_output::Transform as T;
    let name = match transform {
        WEnum::Value(T::Normal) => "normal",
        WEnum::Value(T::_90) => "90",
        WEnum::Value(T::_180) => "180",
        WEnum::Value(T::_270) => "270",
        WEnum::Value(T::Flipped) => "flipped",
        WEnum::Value(T::Flipped90) => "flipped-90",
        WEnum::Value(T::Flipped180) => "flipped-180",
        WEnum::Value(T::Flipped270) => "flipped-270",
        WEnum::Value(other) => return format!("{other:?}"),
        WEnum::Unknown(code) => return format!("unknown ({code})"),
    };
    name.to_owned()
}

/// The `dev_t` of a `dmabuf_device` event.
fn parse_device(bytes: &[u8]) -> Result<Dev, String> {
    const LEN: usize = mem::size_of::<Dev>();
    let bytes: [u8; LEN] = bytes
        .try_into()
        .map_err(|_| format!("dmabuf_device carries {} bytes, not a {LEN}-byte dev_t", bytes.len()))?;
    Ok(Dev::from_ne_bytes(bytes))
}

/// The modifiers of a `dmabuf_format` event: native-endian 64-bit integers.
fn parse_modifiers(bytes: &[u8]) -> Result<Vec<u64>, String> {
    if bytes.len() % 8 != 0 {
        return Err(format!("dmabuf_format carries {} bytes of modifiers, not a multiple of 8", bytes.len()));
    }
    Ok(bytes
        .chunks_exact(8)
        .map(|chunk| u64::from_ne_bytes(chunk.try_into().expect("8-byte chunks")))
        .collect())
}

/// One batch of buffer constraints, from the first event to `done`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Constraints {
    /// `buffer_size`.
    size: Option<(u32, u32)>,
    /// `shm_format`s, as `wl_shm` codes in the order they came.
    shm: Vec<u32>,
    /// `dmabuf_device`.
    device: Option<Dev>,
    /// `dmabuf_format`s: the fourcc and its modifiers, in the order they came.
    dmabuf: Vec<(u32, Vec<u64>)>,
}

impl Constraints {
    /// The batch as the probe prints it, one line each.
    fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(match self.size {
            Some((width, height)) => format!("buffer size {width}x{height}"),
            None => "no buffer size".to_owned(),
        });
        let shm: Vec<String> = self.shm.iter().map(|code| shm_name(*code)).collect();
        lines.push(if shm.is_empty() { "shm: none".to_owned() } else { format!("shm: {}", shm.join(" ")) });
        match (self.device, self.dmabuf.is_empty()) {
            (None, true) => lines.push("dma-buf: none".to_owned()),
            (device, _) => {
                let device = device.map_or_else(|| "none".to_owned(), device_name);
                lines.push(format!("dma-buf device {device}"));
                for (fourcc, modifiers) in &self.dmabuf {
                    let modifiers: Vec<String> = modifiers.iter().map(|modifier| modifier_name(*modifier)).collect();
                    lines.push(format!("  {}: {}", fourcc_name(*fourcc), modifiers.join(", ")));
                }
            }
        }
        lines
    }

    /// What is wrong with the batch, by the protocol or by what Skarn promises.
    fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        match self.size {
            None => problems.push("the constraints have no buffer_size".to_owned()),
            Some((width, height)) if width == 0 || height == 0 => {
                problems.push(format!("the constraints give buffer_size {width}x{height}"))
            }
            Some(_) => {}
        }
        if self.shm.is_empty() && self.dmabuf.is_empty() {
            problems.push("the constraints offer neither shm nor dma-buf formats".to_owned());
        }
        if !self.dmabuf.is_empty() && self.device.is_none() {
            problems.push("the constraints have dmabuf_format events but no dmabuf_device".to_owned());
        }
        for (fourcc, modifiers) in &self.dmabuf {
            if modifiers.is_empty() {
                problems.push(format!("{} is offered for dma-bufs without a modifier", fourcc_name(*fourcc)));
            }
            if modifiers.contains(&u64::from(Modifier::Invalid)) {
                problems.push(format!(
                    "DRM_FORMAT_MOD_INVALID is advertised for {} (the probe never allocates with it)",
                    fourcc_name(*fourcc)
                ));
            }
        }
        problems
    }
}

/// The shm layout to capture into: `wanted` if it is offered, else the first offered layout the
/// probe can write as a PNG.
fn choose_shm(offered: &[u32], wanted: Option<Layout>) -> Result<Layout, String> {
    let known: Vec<Layout> = offered.iter().filter_map(|code| Layout::from_shm(*code)).collect();
    match wanted {
        Some(layout) if known.contains(&layout) => Ok(layout),
        Some(layout) => Err(format!(
            "{} is not offered for shm buffers (offered: {})",
            layout.name(),
            names(offered, shm_name)
        )),
        None if offered.is_empty() => Err("the session offers no shm formats; try --dmabuf".to_owned()),
        None => known.first().copied().ok_or_else(|| {
            format!("none of the offered shm formats ({}) is one the probe knows", names(offered, shm_name))
        }),
    }
}

/// The dma-buf layout to capture into and the modifiers to allocate it with: `wanted` (else the
/// first offered layout the probe knows) with every advertised modifier but INVALID, or LINEAR
/// alone for `linear`.
fn choose_dmabuf(
    offered: &[(u32, Vec<u64>)],
    wanted: Option<Layout>,
    linear: bool,
) -> Result<(Layout, Vec<Modifier>), String> {
    if offered.is_empty() {
        return Err("the session offers no dma-buf formats; capture into shm instead (without --dmabuf)".to_owned());
    }
    let usable = |modifiers: &[u64]| -> Vec<Modifier> {
        modifiers
            .iter()
            .map(|modifier| Modifier::from(*modifier))
            .filter(|modifier| *modifier != Modifier::Invalid)
            .filter(|modifier| !linear || *modifier == Modifier::Linear)
            .collect()
    };
    let what = if linear { "LINEAR" } else { "a modifier other than INVALID" };
    let fourccs: Vec<u32> = offered.iter().map(|(fourcc, _)| *fourcc).collect();
    match wanted {
        Some(layout) => {
            let Some((_, modifiers)) = offered.iter().find(|(fourcc, _)| *fourcc == layout.fourcc() as u32) else {
                return Err(format!(
                    "{} is not offered for dma-bufs (offered: {})",
                    layout.name(),
                    names(&fourccs, fourcc_name)
                ));
            };
            let usable = usable(modifiers);
            if usable.is_empty() {
                return Err(format!(
                    "{} is offered for dma-bufs without {what} (offered: {})",
                    layout.name(),
                    names(modifiers, modifier_name)
                ));
            }
            Ok((layout, usable))
        }
        None => offered
            .iter()
            .filter_map(|(fourcc, modifiers)| Some((Layout::from_fourcc(*fourcc)?, usable(modifiers))))
            .find(|(_, modifiers)| !modifiers.is_empty())
            .ok_or_else(|| {
                let offered = names(&fourccs, fourcc_name);
                format!("no offered dma-buf format ({offered}) the probe knows comes with {what}")
            }),
    }
}

/// `values` as `name` names them, separated by commas.
fn names<T: Copy>(values: &[T], name: impl Fn(T) -> String) -> String {
    values.iter().map(|value| name(*value)).collect::<Vec<_>>().join(", ")
}

/*
 * GBM
 */

/// The render node to allocate on for the `dmabuf_device` `device`. The protocol leaves open
/// whether that is a primary or a render node: a primary node is mapped to the render node of
/// the same GPU through sysfs.
fn render_node(device: Dev) -> Result<PathBuf, String> {
    let (major, minor) = (rustix::fs::major(device), rustix::fs::minor(device));
    if minor >= 128 {
        return Ok(PathBuf::from(format!("/dev/dri/renderD{minor}")));
    }
    let dir = format!("/sys/dev/char/{major}:{minor}/device/drm");
    let entries = std::fs::read_dir(&dir).map_err(|err| {
        format!("dmabuf_device {major}:{minor} is not a render node, and {dir} cannot be read to find one: {err}")
    })?;
    let names = entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    let name = pick_render_node(names)
        .ok_or_else(|| format!("dmabuf_device {major}:{minor} is not a render node, and {dir} lists none"))?;
    Ok(Path::new("/dev/dri").join(name))
}

/// The render node among the entries of a GPU's `drm` directory in sysfs.
fn pick_render_node(names: impl IntoIterator<Item = String>) -> Option<String> {
    names
        .into_iter()
        .filter(|name| {
            name.strip_prefix("renderD")
                .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .min()
}

/// The allocations to try for `candidates`, in order: the modifiers and the usage flags of each.
///
/// NVIDIA's GBM (610.57) refuses LINEAR together with any usage flag (EINVAL), allocates its
/// block-linear modifiers with RENDERING, and picks block-linear whenever a list mixes the two.
/// So LINEAR alone goes without flags, and a list with both first tries without LINEAR (with
/// RENDERING), then the whole list with and without RENDERING, and last LINEAR alone without
/// flags. The portal allocates its PipeWire buffers the same way.
fn allocation_ladder(candidates: &[Modifier]) -> Vec<(Vec<Modifier>, BufferObjectFlags)> {
    if candidates == [Modifier::Linear] {
        return vec![(vec![Modifier::Linear], BufferObjectFlags::empty())];
    }
    let linear = candidates.contains(&Modifier::Linear);
    let tiled: Vec<Modifier> = candidates.iter().copied().filter(|modifier| *modifier != Modifier::Linear).collect();
    let mut ladder = Vec::new();
    if linear && !tiled.is_empty() {
        ladder.push((tiled, BufferObjectFlags::RENDERING));
    }
    ladder.push((candidates.to_vec(), BufferObjectFlags::RENDERING));
    ladder.push((candidates.to_vec(), BufferObjectFlags::empty()));
    if linear {
        ladder.push((vec![Modifier::Linear], BufferObjectFlags::empty()));
    }
    ladder
}

/// The modifier of a buffer GBM allocated from `candidates` and reports as `reported`, which is
/// what the buffer is imported with.
///
/// Older NVIDIA drivers report INVALID for a buffer GBM was asked to allocate as LINEAR only; that
/// buffer is linear. Any other modifier outside the list, INVALID included, is a layout the
/// compositor did not offer.
fn resolve_modifier(reported: Modifier, candidates: &[Modifier]) -> Result<Modifier, String> {
    if reported == Modifier::Invalid && candidates == [Modifier::Linear] {
        return Ok(Modifier::Linear);
    }
    if !candidates.contains(&reported) {
        return Err(format!(
            "GBM allocated modifier {} when asked for {}",
            modifier_name(reported.into()),
            names(candidates, |modifier| modifier_name(modifier.into()))
        ));
    }
    Ok(reported)
}

/// GBM usage flags as the probe reports them.
fn flags_name(flags: BufferObjectFlags) -> String {
    if flags.is_empty() {
        "no usage flags".to_owned()
    } else {
        format!("{flags:?}")
    }
}

/// GBM on the render node of a session's `dmabuf_device`.
struct Gbm {
    device: gbm::Device<File>,
    /// The render node.
    path: PathBuf,
    /// The `dmabuf_device` it was opened for.
    dev: Dev,
}

impl Gbm {
    /// Opens the render node of the `dmabuf_device` `dev`.
    fn open(dev: Dev) -> Result<Gbm, String> {
        let path = render_node(dev)?;
        let file = OpenOptions::new().read(true).write(true).open(&path).map_err(|err| {
            format!("cannot open {} (the render node of dmabuf_device {}): {err}", path.display(), device_name(dev))
        })?;
        let device = gbm::Device::new(file)
            .map_err(|err| format!("cannot create a GBM device on {}: {err}", path.display()))?;
        Ok(Gbm { device, path, dev })
    }

    /// Allocates a `width` × `height` buffer of `layout` with one of `candidates`: the buffer
    /// object, the modifier to import it with and the usage flags that worked.
    fn allocate(
        &self,
        width: u32,
        height: u32,
        layout: Layout,
        candidates: &[Modifier],
    ) -> Result<(BufferObject<()>, Modifier, BufferObjectFlags), String> {
        let fourcc = layout.fourcc();
        // Skarn renders into single-plane dma-bufs only: modifiers with auxiliary planes (Intel
        // and AMD compression) are left out. GBM does not know the plane count of some modifiers;
        // those are tried.
        let single_plane = |modifier: &Modifier| {
            let planes = self.device.format_modifier_plane_count(fourcc, *modifier);
            planes.map_or(true, |planes| planes == 1)
        };
        let candidates: Vec<Modifier> = candidates.iter().copied().filter(single_plane).collect();
        if candidates.is_empty() {
            return Err(format!(
                "every offered modifier of {} needs more than one plane on {}, and Skarn renders into single-plane \
                 dma-bufs only",
                layout.name(),
                self.path.display()
            ));
        }
        let mut failures = Vec::new();
        for (modifiers, flags) in allocation_ladder(&candidates) {
            let attempt = format!("[{}] with {}", names(&modifiers, |m| modifier_name(m.into())), flags_name(flags));
            let listed = modifiers.iter().copied();
            match self.device.create_buffer_object_with_modifiers2::<()>(width, height, fourcc, listed, flags) {
                Ok(bo) => {
                    let modifier =
                        resolve_modifier(bo.modifier(), &modifiers).map_err(|err| format!("{err} ({attempt})"))?;
                    if bo.plane_count() != 1 {
                        return Err(format!(
                            "GBM allocated {} planes for {} modifier {} ({attempt}); Skarn renders into single-plane \
                             dma-bufs only",
                            bo.plane_count(),
                            layout.name(),
                            modifier_name(modifier.into())
                        ));
                    }
                    return Ok((bo, modifier, flags));
                }
                Err(err) => failures.push(format!("{attempt}: {err}")),
            }
        }
        Err(format!(
            "GBM ({}) on {} cannot allocate a {width}x{height} {} buffer:\n  {}",
            self.device.backend_name(),
            self.path.display(),
            layout.name(),
            failures.join("\n  ")
        ))
    }
}

/*
 * Buffers and PNGs
 */

/// A read-only shared mapping of a file.
struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    /// Maps the first `len` bytes of `fd`.
    fn new(fd: BorrowedFd<'_>, len: usize) -> io::Result<Mapping> {
        // SAFETY: a new shared read-only mapping; the kernel checks the file and the length.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0)
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(ptr.cast()).ok_or_else(|| io::Error::other("mmap returned null"))?;
        Ok(Mapping { ptr, len })
    }

    /// The mapped bytes. The compositor writes them while it captures into the buffer; the probe
    /// reads them only once the frame is ready.
    fn bytes(&self) -> &[u8] {
        // SAFETY: `len` bytes are mapped at `ptr` for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly what `new` mapped; nothing borrows it any more.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

/// `DMA_BUF_IOCTL_SYNC` with `flags`: brackets CPU access to a dma-buf so caches are coherent.
fn dma_buf_sync(fd: BorrowedFd<'_>, flags: u64) -> io::Result<()> {
    // SAFETY: the argument is the `struct dma_buf_sync` (one u64) the ioctl reads.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC as _, &flags) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Copies `height` rows of `width` 4-byte pixels out of `src`, whose rows are `stride` bytes apart.
fn pack_rows(src: &[u8], stride: usize, width: u32, height: u32) -> Result<Vec<u8>, String> {
    let row = width as usize * 4;
    if height == 0 {
        return Ok(Vec::new());
    }
    if stride < row {
        return Err(format!("stride {stride} is shorter than a row of {width} pixels"));
    }
    let needed = stride * (height as usize - 1) + row;
    if src.len() < needed {
        return Err(format!("{} bytes mapped, {height} rows of stride {stride} need {needed}", src.len()));
    }
    let mut pixels = Vec::with_capacity(row * height as usize);
    for line in src.chunks(stride).take(height as usize) {
        pixels.extend_from_slice(&line[..row]);
    }
    Ok(pixels)
}

/// Where a buffer's pixels live.
enum Memory {
    /// A memfd shared with the compositor, mapped for reading.
    Shm(Mapping),
    /// A GBM buffer object and its dma-buf.
    Dmabuf {
        bo: BufferObject<()>,
        fd: OwnedFd,
        modifier: Modifier,
        offset: u32,
        stride: u32,
        flags: BufferObjectFlags,
    },
}

impl Memory {
    /// Reads `height` rows of `width` pixels back, packed.
    fn read(&self, width: u32, height: u32) -> Result<Vec<u8>, String> {
        match self {
            Memory::Shm(mapping) => pack_rows(mapping.bytes(), width as usize * 4, width, height),
            Memory::Dmabuf {
                bo,
                fd,
                modifier,
                offset,
                stride,
                ..
            } => {
                let linear = *modifier == Modifier::Linear;
                let mut failures = Vec::new();
                if linear {
                    match read_linear(fd.as_fd(), *offset as usize, *stride as usize, width, height) {
                        Ok(pixels) => return Ok(pixels),
                        Err(err) => failures.push(format!("mmap: {err}")),
                    }
                }
                let mapped = bo.map(0, 0, width, height, |mapped| {
                    pack_rows(mapped.buffer(), mapped.stride() as usize, width, height)
                });
                match mapped {
                    Ok(Ok(pixels)) => return Ok(pixels),
                    Ok(Err(err)) => failures.push(format!("gbm_bo_map: {err}")),
                    // NVIDIA's GBM maps LINEAR buffers only, and fails without an errno otherwise.
                    Err(err) if err.raw_os_error() == Some(0) => {
                        failures.push("gbm_bo_map cannot map this layout".to_owned())
                    }
                    Err(err) => failures.push(format!("gbm_bo_map: {err}")),
                }
                let hint = if linear {
                    ""
                } else {
                    "; with --linear the probe captures into LINEAR dma-bufs, which it reads directly"
                };
                Err(format!(
                    "cannot read a dma-buf with modifier {} back ({}){hint}",
                    modifier_name((*modifier).into()),
                    failures.join("; ")
                ))
            }
        }
    }
}

/// Reads a LINEAR dma-buf back through `mmap`.
fn read_linear(fd: BorrowedFd<'_>, offset: usize, stride: usize, width: u32, height: u32) -> Result<Vec<u8>, String> {
    let len = rustix::fs::seek(fd, SeekFrom::End(0)).map_err(|err| format!("cannot find the dma-buf's size: {err}"))?;
    let mapping = Mapping::new(fd, len as usize).map_err(|err| err.to_string())?;
    let bytes = mapping
        .bytes()
        .get(offset..)
        .ok_or_else(|| format!("offset {offset} lies past the dma-buf's {len} bytes"))?;
    // The ioctl only keeps CPU caches coherent: a buffer whose exporter refuses it is read all
    // the same.
    let _ = dma_buf_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
    let pixels = pack_rows(bytes, stride, width, height);
    let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    pixels
}

/// A buffer frames are captured into.
struct Buffer {
    wl: WlBuffer,
    width: u32,
    height: u32,
    layout: Layout,
    memory: Memory,
    /// A frame was captured into it. It holds that frame, and since the probe never writes to
    /// it, it needs no more damage from the probe.
    captured: bool,
}

impl Buffer {
    /// The buffer as the probe reports it.
    fn describe(&self) -> String {
        let (name, width, height) = (self.layout.name(), self.width, self.height);
        match &self.memory {
            Memory::Shm(_) => format!("shm {name} {width}x{height}, stride {}", width * 4),
            Memory::Dmabuf {
                modifier,
                offset,
                stride,
                flags,
                ..
            } => format!(
                "dma-buf {name} {width}x{height}, modifier {}, stride {stride}, offset {offset}, allocated with {}",
                modifier_name((*modifier).into()),
                flags_name(*flags)
            ),
        }
    }
}

/// The PNG pixels of `pixels` in `layout`: RGB, or RGBA for the layouts with alpha.
fn png_pixels(pixels: &[u8], layout: Layout) -> Vec<u8> {
    let [red, green, blue, alpha] = layout.channels();
    let has_alpha = layout.has_alpha();
    let mut png = Vec::with_capacity(pixels.len() / 4 * if has_alpha { 4 } else { 3 });
    for pixel in pixels.chunks_exact(4) {
        png.extend_from_slice(&[pixel[red], pixel[green], pixel[blue]]);
        if has_alpha {
            png.push(pixel[alpha]);
        }
    }
    png
}

/// Writes `pixels` (packed rows in `layout`) as a PNG.
fn write_png(path: &Path, width: u32, height: u32, layout: Layout, pixels: &[u8]) -> Result<(), String> {
    let error = |err: &dyn fmt::Display| format!("cannot write {}: {err}", path.display());
    let file = File::create(path).map_err(|err| error(&err))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(if layout.has_alpha() { png::ColorType::Rgba } else { png::ColorType::Rgb });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    // Captures are sRGB: Skarn captures HDR outputs as SDR.
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = encoder.write_header().map_err(|err| error(&err))?;
    writer.write_image_data(&png_pixels(pixels, layout)).map_err(|err| error(&err))?;
    writer.finish().map_err(|err| error(&err))
}

/// The file name of frame `index` of the source `label`, with anything but letters, digits,
/// `-`, `_` and `.` replaced.
fn png_name(label: &str, index: u64) -> String {
    let label: String = label
        .chars()
        .map(|char| if char.is_ascii_alphanumeric() || "-_.".contains(char) { char } else { '_' })
        .collect();
    format!("{label}-{index:04}.png")
}

/*
 * Frames: damage, times, statistics
 */

/// A damage rectangle in buffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Rect {
    /// The part of the rectangle inside a `width` × `height` buffer, if any.
    fn clip(self, width: u32, height: u32) -> Option<Rect> {
        let left = i64::from(self.x).max(0);
        let top = i64::from(self.y).max(0);
        let right = (i64::from(self.x) + i64::from(self.width)).min(i64::from(width));
        let bottom = (i64::from(self.y) + i64::from(self.height)).min(i64::from(height));
        (right > left && bottom > top).then(|| Rect {
            x: left as i32,
            y: top as i32,
            width: (right - left) as i32,
            height: (bottom - top) as i32,
        })
    }

    /// Whether the rectangle is non-empty and lies inside a `width` × `height` buffer.
    fn inside(self, width: u32, height: u32) -> bool {
        self.width > 0
            && self.height > 0
            && self.x >= 0
            && self.y >= 0
            && i64::from(self.x) + i64::from(self.width) <= i64::from(width)
            && i64::from(self.y) + i64::from(self.height) <= i64::from(height)
    }

    /// The smallest rectangle holding both.
    fn bounding(self, other: Rect) -> Rect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

/// The area the union of `rects` covers (non-empty rectangles; Skarn sends at most a few).
fn union_area(rects: &[Rect]) -> u64 {
    let span = |start: i32, length: i32| (i64::from(start), i64::from(start) + i64::from(length));
    let mut edges: Vec<i64> = rects
        .iter()
        .flat_map(|rect| {
            let (left, right) = span(rect.x, rect.width);
            [left, right]
        })
        .collect();
    edges.sort_unstable();
    edges.dedup();
    let mut area = 0;
    for column in edges.windows(2) {
        let (left, right) = (column[0], column[1]);
        let mut rows: Vec<(i64, i64)> = rects
            .iter()
            .filter(|rect| {
                let (x0, x1) = span(rect.x, rect.width);
                x0 <= left && x1 >= right
            })
            .map(|rect| span(rect.y, rect.height))
            .collect();
        rows.sort_unstable();
        let (mut covered, mut end) = (0, i64::MIN);
        for (top, bottom) in rows {
            let top = top.max(end);
            if bottom > top {
                covered += bottom - top;
            }
            end = end.max(bottom);
        }
        area += (right - left) * covered;
    }
    area as u64
}

/// What a frame's damage amounts to.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Damage {
    /// The rectangles sent.
    rects: usize,
    /// The share of the buffer they cover, 0 to 1.
    coverage: f64,
    /// They cover all of it.
    full: bool,
    /// Their bounding box inside the buffer.
    bbox: Option<Rect>,
    /// A rectangle is empty or reaches outside the buffer.
    outside: bool,
}

impl Damage {
    /// The damage `rects` of a `width` × `height` frame.
    fn new(rects: &[Rect], (width, height): (u32, u32)) -> Damage {
        let clipped: Vec<Rect> = rects.iter().filter_map(|rect| rect.clip(width, height)).collect();
        let area = union_area(&clipped);
        let total = u64::from(width) * u64::from(height);
        Damage {
            rects: rects.len(),
            coverage: if total == 0 { 0.0 } else { area as f64 / total as f64 },
            full: total > 0 && area == total,
            bbox: clipped.into_iter().reduce(Rect::bounding),
            outside: rects.iter().any(|rect| !rect.inside(width, height)),
        }
    }
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plural = if self.rects == 1 { "" } else { "s" };
        match self.bbox {
            _ if self.rects == 0 => f.write_str("none"),
            _ if self.full => write!(f, "full ({} rect{plural})", self.rects),
            Some(bbox) => write!(
                f,
                "{} rect{plural}, {:.1}% within {},{} {}x{}",
                self.rects,
                self.coverage * 100.0,
                bbox.x,
                bbox.y,
                bbox.width,
                bbox.height
            ),
            None => write!(f, "{} rect{plural}, none inside the buffer", self.rects),
        }
    }
}

/// CLOCK_MONOTONIC, the clock of `presentation_time`.
fn monotonic_now() -> Duration {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `now` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// The timestamp of a `presentation_time` event.
fn presentation_time(sec_hi: u32, sec_lo: u32, nsec: u32) -> Result<Duration, String> {
    if nsec > 999_999_999 {
        return Err(format!("presentation_time has tv_nsec {nsec}"));
    }
    Ok(Duration::new((u64::from(sec_hi) << 32) | u64::from(sec_lo), nsec))
}

/// `to` − `from` in milliseconds, negative when `to` is earlier.
fn millis(from: Duration, to: Duration) -> f64 {
    (to.as_nanos() as i128 - from.as_nanos() as i128) as f64 / 1e6
}

/// Minimum, mean and maximum of a series.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Stats {
    count: u64,
    min: f64,
    max: f64,
    sum: f64,
}

impl Stats {
    fn add(&mut self, value: f64) {
        if self.count == 0 {
            (self.min, self.max) = (value, value);
        }
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.sum += value;
        self.count += 1;
    }

    fn mean(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum / self.count as f64)
    }

    /// `min …, mean …, max …` in `unit`, with a sign for values that may be negative.
    fn describe(&self, unit: &str, signed: bool) -> String {
        let Some(mean) = self.mean() else {
            return "no samples".to_owned();
        };
        let value = |value: f64| if signed { format!("{value:+.2}{unit}") } else { format!("{value:.2}{unit}") };
        format!("min {}, mean {}, max {}", value(self.min), value(mean), value(self.max))
    }
}

/*
 * The Wayland side
 */

/// A `wl_output` and what it said about itself.
struct Output {
    wl: WlOutput,
    name: String,
    description: String,
    /// The current mode: width, height and refresh in mHz.
    mode: Option<(i32, i32, i32)>,
    /// Where it is in the global layout (logical pixels).
    position: (i32, i32),
    /// The scale rounded up to a whole number (`wl_output` has no other).
    scale: i32,
    transform: WEnum<wl_output::Transform>,
}

impl Output {
    fn describe(&self) -> String {
        let mode = match self.mode {
            Some((width, height, refresh)) => format!("{width}x{height} @ {:.3} Hz", f64::from(refresh) / 1000.0),
            None => "no mode".to_owned(),
        };
        let (x, y) = self.position;
        format!(
            "{:<10} {mode}, at {x},{y}, scale {}, transform {}  {:?}",
            self.name,
            self.scale,
            transform_name(self.transform),
            self.description
        )
    }
}

/// A window of the toplevel list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Window {
    identifier: String,
    app_id: String,
    title: String,
    /// The list closed its handle.
    closed: bool,
}

/// The window `query` names among `windows`: the one with that identifier, else the only one
/// with that app id.
fn find_toplevel(windows: &[Window], query: &str) -> Result<usize, String> {
    let open = || windows.iter().enumerate().filter(|(_, window)| !window.closed);
    if let Some((index, _)) = open().find(|(_, window)| window.identifier == query) {
        return Ok(index);
    }
    let matching: Vec<(usize, &Window)> = open().filter(|(_, window)| window.app_id == query).collect();
    match matching.as_slice() {
        [(index, _)] => Ok(*index),
        [] => Err(format!(
            "no listed window has the identifier or app id {query:?} (without --toplevel the probe lists them)"
        )),
        several => {
            let choices: Vec<String> = several
                .iter()
                .map(|(_, window)| format!("{} {:?}", window.identifier, window.title))
                .collect();
            Err(format!(
                "{} windows have the app id {query:?}; name one by its identifier:\n  {}",
                several.len(),
                choices.join("\n  ")
            ))
        }
    }
}

/// How a frame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// `ready`, received at this CLOCK_MONOTONIC time.
    Ready { at: Duration },
    Failed(WEnum<FailureReason>),
}

/// The events of the frame being captured.
#[derive(Default)]
struct FrameEvents {
    transform: Option<WEnum<wl_output::Transform>>,
    damage: Vec<Rect>,
    presented: Option<Duration>,
    outcome: Option<Outcome>,
}

/// The session's constraints and whether it stopped.
#[derive(Default)]
struct SessionEvents {
    /// The batch being received.
    batch: Constraints,
    /// The last complete batch.
    constraints: Option<Constraints>,
    /// Complete batches so far.
    batches: u32,
    stopped: bool,
}

/// What the event handlers record.
struct State {
    /// When the probe started, for the times of cursor events.
    start: Instant,
    quiet: bool,
    outputs: Vec<Output>,
    windows: Vec<(ExtForeignToplevelHandleV1, Window)>,
    /// Whether the seat has a pointer, once it said.
    pointer: Option<bool>,
    session: SessionEvents,
    frame: FrameEvents,
    /// The answer to the last `zwp_linux_buffer_params_v1.create`: the buffer, or `None` for
    /// `failed`.
    created: Option<Option<WlBuffer>>,
    /// Cursor session events so far.
    cursor_events: u64,
    /// What the portal's manager said Skarn implements, once it said.
    capabilities: Option<WEnum<Capability>>,
    /// Something the compositor sent that breaks the protocol; it ends the run.
    problem: Option<String>,
}

impl State {
    fn new(quiet: bool) -> State {
        State {
            start: Instant::now(),
            quiet,
            outputs: Vec::new(),
            windows: Vec::new(),
            pointer: None,
            session: SessionEvents::default(),
            frame: FrameEvents::default(),
            created: None,
            cursor_events: 0,
            capabilities: None,
            problem: None,
        }
    }
}

/// Only the capabilities matter; the output identities and the session environment Skarn sends
/// every manager are the portal's business.
impl Dispatch<SkarnPortalManagerV1, ()> for State {
    fn event(
        state: &mut State,
        _manager: &SkarnPortalManagerV1,
        event: skarn_portal_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        if let skarn_portal_manager_v1::Event::Capabilities { flags } = event {
            state.capabilities = Some(flags);
        }
    }
}

/// Outputs that appear later are not needed: the probe looks at the outputs once.
impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _state: &mut State,
        _registry: &WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
    }
}

/// The user data is the output's index in [`State::outputs`].
impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut State,
        _output: &WlOutput,
        event: wl_output::Event,
        index: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, transform, .. } => {
                output.position = (x, y);
                output.transform = transform;
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => output.mode = Some((width, height, refresh)),
            wl_output::Event::Scale { factor } => output.scale = factor,
            wl_output::Event::Name { name } => output.name = name,
            wl_output::Event::Description { description } => output.description = description,
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut State,
        _list: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.windows.push((toplevel, Window::default()));
        }
    }

    wayland_client::event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut State,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        let Some((_, window)) = state.windows.iter_mut().find(|(known, _)| known == handle) else {
            return;
        };
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => window.identifier = identifier,
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => window.app_id = app_id,
            ext_foreign_toplevel_handle_v1::Event::Title { title } => window.title = title,
            ext_foreign_toplevel_handle_v1::Event::Closed => window.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut State,
        _seat: &WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            state.pointer = Some(capabilities.contains(wl_seat::Capability::Pointer));
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut State,
        _session: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let batch = &mut state.session.batch;
        match event {
            Event::BufferSize { width, height } => batch.size = Some((width, height)),
            Event::ShmFormat { format } => batch.shm.push(match format {
                WEnum::Value(format) => format.into(),
                WEnum::Unknown(code) => code,
            }),
            Event::DmabufDevice { device } => match parse_device(&device) {
                Ok(device) => batch.device = Some(device),
                Err(err) => state.problem = Some(err),
            },
            Event::DmabufFormat { format, modifiers } => match parse_modifiers(&modifiers) {
                Ok(modifiers) => batch.dmabuf.push((format, modifiers)),
                Err(err) => state.problem = Some(err),
            },
            Event::Done => {
                state.session.constraints = Some(mem::take(batch));
                state.session.batches += 1;
            }
            Event::Stopped => state.session.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut State,
        _frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let frame = &mut state.frame;
        match event {
            Event::Transform { transform } => frame.transform = Some(transform),
            Event::Damage { x, y, width, height } => frame.damage.push(Rect { x, y, width, height }),
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => match presentation_time(tv_sec_hi, tv_sec_lo, tv_nsec) {
                Ok(presented) => frame.presented = Some(presented),
                Err(err) => state.problem = Some(err),
            },
            Event::Ready => frame.outcome = Some(Outcome::Ready { at: monotonic_now() }),
            Event::Failed { reason } => frame.outcome = Some(Outcome::Failed(reason)),
            _ => {}
        }
    }
}

/// Cursor events are printed as they come: they are what `--cursor` is for.
impl Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for State {
    fn event(
        state: &mut State,
        _cursor: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        let event = match event {
            Event::Enter => "enter".to_owned(),
            Event::Leave => "leave".to_owned(),
            Event::Position { x, y } => format!("position {x},{y}"),
            Event::Hotspot { x, y } => format!("hotspot {x},{y}"),
            _ => return,
        };
        state.cursor_events += 1;
        if !state.quiet {
            println!("cursor {:>10.3} s  {event}", state.start.elapsed().as_secs_f64());
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        state: &mut State,
        _params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<State>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => state.created = Some(Some(buffer)),
            zwp_linux_buffer_params_v1::Event::Failed => state.created = Some(None),
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

wayland_client::delegate_noop!(State: ignore WlShm);
wayland_client::delegate_noop!(State: WlShmPool);
wayland_client::delegate_noop!(State: ignore WlBuffer);
wayland_client::delegate_noop!(State: ignore WlPointer);
wayland_client::delegate_noop!(State: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ExtForeignToplevelImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(State: ExtImageCopyCaptureManagerV1);

/// Set by the SIGINT handler: the run ends with its summary.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupted(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Lets Ctrl-C end a run with its summary; a second Ctrl-C kills the probe as usual.
fn catch_interrupt() {
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe, and the action is
    // initialised (zeroed, with an empty mask) before it is installed. Without SA_RESTART the
    // probe's poll returns at once.
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        action.sa_sigaction = interrupted as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESETHAND;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

/// Why a run ended before it was done.
#[derive(Debug)]
enum Stop {
    /// Ctrl-C.
    Interrupted,
    /// Anything else, as a message for the user.
    Error(String),
}

impl From<String> for Stop {
    fn from(message: String) -> Stop {
        Stop::Error(message)
    }
}

/// The connection to the compositor and what the probe learnt from it.
struct Probe {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    globals: GlobalList,
    state: State,
    shm: Option<WlShm>,
    linux_dmabuf: Option<ZwpLinuxDmabufV1>,
}

impl Probe {
    /// Connects to `WAYLAND_DISPLAY` and reads the globals.
    fn connect(quiet: bool) -> Result<Probe, String> {
        let conn = Connection::connect_to_env().map_err(|err| {
            let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
            format!(
                "cannot connect to the Wayland display {display:?}: {err} (run the probe from a terminal inside the \
                 Skarn session)"
            )
        })?;
        let (globals, queue) =
            registry_queue_init::<State>(&conn).map_err(|err| format!("cannot read the Wayland globals: {err}"))?;
        let qh = queue.handle();
        Ok(Probe {
            conn,
            queue,
            qh,
            globals,
            state: State::new(quiet),
            shm: None,
            linux_dmabuf: None,
        })
    }

    /// The version of the global `interface` the compositor offers this client, if it does.
    fn offers(&self, interface: &str) -> Option<u32> {
        self.globals.contents().with_list(|list| {
            let offered = list.iter().filter(|global| global.interface == interface);
            offered.map(|global| global.version).max()
        })
    }

    /// Binds the global `I` in a version out of `versions`; `hint` says why it may be missing.
    fn bind<I>(&self, versions: RangeInclusive<u32>, hint: &str) -> Result<I, String>
    where
        I: Proxy + 'static,
        State: Dispatch<I, ()>,
    {
        let name = I::interface().name;
        self.globals.bind(&self.qh, versions.clone(), ()).map_err(|err| match err {
            BindError::NotPresent => format!("Skarn does not offer {name} to this client{hint}"),
            BindError::UnsupportedVersion => format!(
                "Skarn offers {name} in version {}, the probe needs {}",
                self.offers(name).unwrap_or(0),
                versions.start()
            ),
        })
    }

    /// The message for a broken connection: the protocol error Skarn raised, or what happened.
    fn connection_error(&self, err: impl fmt::Display) -> Stop {
        match self.conn.protocol_error() {
            Some(error) => Stop::Error(format!(
                "Skarn raised protocol error {} on {}#{}: {}",
                error.code, error.object_interface, error.object_id, error.message
            )),
            None => Stop::Error(format!("lost the connection to Skarn: {err}")),
        }
    }

    /// Sends what is queued and waits until the compositor answered all of it.
    fn roundtrip(&mut self) -> Result<(), Stop> {
        self.queue.roundtrip(&mut self.state).map_err(|err| self.connection_error(err))?;
        match self.state.problem.take() {
            Some(problem) => Err(Stop::Error(format!("Skarn broke the protocol: {problem}"))),
            None => Ok(()),
        }
    }

    /// Dispatches events until `done` holds for what they recorded, or Ctrl-C. `idle` names what
    /// is awaited when a note is due every few seconds without it (the frames of a source that
    /// may be idle).
    fn wait(&mut self, idle: Option<&str>, done: impl Fn(&State) -> bool) -> Result<(), Stop> {
        let started = Instant::now();
        let mut notes = 0;
        loop {
            self.queue.dispatch_pending(&mut self.state).map_err(|err| self.connection_error(err))?;
            if let Some(problem) = self.state.problem.take() {
                return Err(Stop::Error(format!("Skarn broke the protocol: {problem}")));
            }
            if done(&self.state) {
                return Ok(());
            }
            if INTERRUPTED.load(Ordering::Relaxed) {
                return Err(Stop::Interrupted);
            }
            match self.conn.flush() {
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(self.connection_error(err)),
                Ok(()) => {}
            }
            if let Some(guard) = self.queue.prepare_read() {
                let mut fds = [PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN)];
                match rustix::event::poll(&mut fds, Some(&POLL_TIMEOUT)) {
                    Ok(0) | Err(Errno::INTR) => {}
                    Ok(_) => match guard.read() {
                        Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                        Err(err) => return Err(self.connection_error(err)),
                        Ok(_) => {}
                    },
                    Err(err) => return Err(Stop::Error(format!("cannot wait on the Wayland connection: {err}"))),
                }
            }
            let waited = started.elapsed();
            if let Some(what) = idle.filter(|_| waited >= IDLE_NOTE * (notes + 1)) {
                notes += 1;
                println!(
                    "  … no {what} for {} s: nothing changed on the source (Skarn captures only what changed)",
                    waited.as_secs()
                );
            }
        }
    }

    /// Binds every `wl_output` and reads their names, modes and descriptions.
    fn load_outputs(&mut self) -> Result<(), Stop> {
        let outputs: Vec<(u32, u32)> = self.globals.contents().with_list(|list| {
            list.iter()
                .filter(|global| global.interface == WlOutput::interface().name)
                .map(|global| (global.name, global.version))
                .collect()
        });
        for (name, version) in outputs {
            if version < 4 {
                return Err(format!("wl_output version {version} names no outputs; the probe needs version 4").into());
            }
            let index = self.state.outputs.len();
            let wl = self.globals.registry().bind::<WlOutput, _, _>(name, 4, &self.qh, index);
            self.state.outputs.push(Output {
                wl,
                name: String::new(),
                description: String::new(),
                mode: None,
                position: (0, 0),
                scale: 1,
                transform: WEnum::Value(wl_output::Transform::Normal),
            });
        }
        self.roundtrip()
    }

    /// Binds the toplevel list and reads its windows; `false` when this client is not offered it.
    fn load_windows(&mut self) -> Result<bool, Stop> {
        if self.offers(ExtForeignToplevelListV1::interface().name).is_none() {
            return Ok(false);
        }
        let _list: ExtForeignToplevelListV1 = self.bind(1..=1, "")?;
        // The handles come with the list, their identifiers, app ids and titles right after.
        self.roundtrip()?;
        self.roundtrip()?;
        Ok(true)
    }

    /// Creates the capture source for `target`, with a label for the files. Also returns the
    /// index of a window source in [`State::windows`].
    fn create_source(&mut self, target: &Target) -> Result<(ExtImageCaptureSourceV1, String, Option<usize>), Stop> {
        match target {
            Target::Output(name) => {
                let manager: ExtOutputImageCaptureSourceManagerV1 = self.bind(1..=1, CAPTURE_HINT)?;
                self.load_outputs()?;
                let Some(output) = self.state.outputs.iter().find(|output| output.name == *name) else {
                    let names: Vec<&str> = self.state.outputs.iter().map(|output| output.name.as_str()).collect();
                    return Err(format!("no output is named {name:?}; the outputs are {}", names.join(", ")).into());
                };
                println!("source: output {}", output.describe());
                let source = manager.create_source(&output.wl, &self.qh, ());
                // Sources outlive their manager.
                manager.destroy();
                Ok((source, name.clone(), None))
            }
            Target::Toplevel(query) => {
                let manager: ExtForeignToplevelImageCaptureSourceManagerV1 = self.bind(1..=1, CAPTURE_HINT)?;
                if !self.load_windows()? {
                    return Err("Skarn does not offer ext_foreign_toplevel_list_v1 to this client, so no window can be \
                                named"
                        .to_owned()
                        .into());
                }
                let windows: Vec<Window> = self.state.windows.iter().map(|(_, window)| window.clone()).collect();
                let index = find_toplevel(&windows, query)?;
                let (handle, window) = &self.state.windows[index];
                println!("source: window {} {} {:?}", window.identifier, window.app_id, window.title);
                let source = manager.create_source(handle, &self.qh, ());
                manager.destroy();
                let label = if window.app_id.is_empty() {
                    format!("window-{}", window.identifier.chars().take(8).collect::<String>())
                } else {
                    format!("window-{}", window.app_id)
                };
                Ok((source, label, Some(index)))
            }
            Target::AllOutputs => {
                let manager: SkarnPortalManagerV1 = self.bind(1..=1, PORTAL_HINT)?;
                // The capabilities come first on a bind; this roundtrip brings them too.
                self.load_outputs()?;
                println!("source: all outputs, every output in the global layout:");
                for output in &self.state.outputs {
                    println!("  {}", output.describe());
                }
                match self.state.capabilities {
                    Some(WEnum::Value(flags)) if flags.contains(Capability::AllOutputsSource) => {}
                    capabilities => println!(
                        "note: Skarn does not report the all_outputs_source capability ({capabilities:?}): its \
                         all-outputs sources capture nothing, and the session will stop at once"
                    ),
                }
                let source = manager.create_all_outputs_source(&self.qh, ());
                // Sources outlive their manager.
                manager.destroy();
                Ok((source, "all-outputs".to_owned(), None))
            }
        }
    }

    /// Opens the capture session on `source`: an image session, or with `--cursor` the capture
    /// session of a cursor session for the seat's pointer.
    fn open_session(
        &mut self,
        manager: &ExtImageCopyCaptureManagerV1,
        source: &ExtImageCaptureSourceV1,
        args: &Args,
    ) -> Result<Session, Stop> {
        if !args.cursor {
            let options = if args.paint_cursors { Options::PaintCursors } else { Options::empty() };
            println!("session: image session, paint_cursors {}", args.paint_cursors);
            let session = manager.create_session(source, options, &self.qh, ());
            return Ok(Session {
                session,
                cursor: None,
                pointer: None,
            });
        }
        let seat: WlSeat = self.bind(1..=7, "")?;
        self.roundtrip()?;
        if self.state.pointer != Some(true) {
            return Err("the seat has no pointer, so there is no cursor to capture".to_owned().into());
        }
        let pointer = seat.get_pointer(&self.qh, ());
        let cursor = manager.create_pointer_cursor_session(source, &pointer, &self.qh, ());
        let session = cursor.get_capture_session(&self.qh, ());
        println!("session: cursor session of the seat's pointer");
        Ok(Session {
            session,
            cursor: Some(cursor),
            pointer: Some(pointer),
        })
    }

    /// An shm buffer of `width` × `height` pixels in `layout`.
    fn shm_buffer(&mut self, width: u32, height: u32, layout: Layout) -> Result<Buffer, Stop> {
        let shm = match &self.shm {
            Some(shm) => shm.clone(),
            None => self.shm.insert(self.bind::<WlShm>(1..=1, "")?).clone(),
        };
        let stride = width as usize * 4;
        let len = stride * height as usize;
        let pool_size = i32::try_from(len).map_err(|_| format!("a {width}x{height} buffer is too large for wl_shm"))?;
        let fd = rustix::fs::memfd_create("capture-probe", MemfdFlags::CLOEXEC)
            .map_err(|err| format!("cannot create an shm buffer: {err}"))?;
        rustix::fs::ftruncate(&fd, len as u64)
            .map_err(|err| format!("cannot size an shm buffer to {len} bytes: {err}"))?;
        let mapping = Mapping::new(fd.as_fd(), len).map_err(|err| format!("cannot map an shm buffer: {err}"))?;
        let pool = shm.create_pool(fd.as_fd(), pool_size, &self.qh, ());
        let wl = pool.create_buffer(0, width as i32, height as i32, stride as i32, layout.shm(), &self.qh, ());
        // The buffer keeps the pool's memory.
        pool.destroy();
        Ok(Buffer {
            wl,
            width,
            height,
            layout,
            memory: Memory::Shm(mapping),
            captured: false,
        })
    }

    /// A dma-buf of `width` × `height` pixels in `layout`, allocated by `gbm` with one of
    /// `modifiers` and imported by the compositor.
    fn dmabuf_buffer(
        &mut self,
        gbm: &Gbm,
        width: u32,
        height: u32,
        layout: Layout,
        modifiers: &[Modifier],
    ) -> Result<Buffer, Stop> {
        let linux_dmabuf = match &self.linux_dmabuf {
            Some(linux_dmabuf) => linux_dmabuf.clone(),
            // Version 3 carries modifiers; 4 no longer sends the format list the probe ignores.
            None => self.linux_dmabuf.insert(self.bind::<ZwpLinuxDmabufV1>(3..=4, "")?).clone(),
        };
        let (bo, modifier, flags) = gbm.allocate(width, height, layout, modifiers)?;
        let fd = bo.fd_for_plane(0).map_err(|err| format!("GBM cannot export the buffer as a dma-buf: {err}"))?;
        let (offset, stride) = (bo.offset(0), bo.stride_for_plane(0));
        let raw_modifier = u64::from(modifier);
        let params = linux_dmabuf.create_params(&self.qh, ());
        params.add(fd.as_fd(), 0, offset, stride, (raw_modifier >> 32) as u32, raw_modifier as u32);
        self.state.created = None;
        params.create(
            width as i32,
            height as i32,
            layout.fourcc() as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        self.wait(None, |state| state.created.is_some())?;
        params.destroy();
        let Some(Some(wl)) = self.state.created.take() else {
            return Err(format!(
                "Skarn cannot import the dma-buf (zwp_linux_buffer_params_v1.failed): {} {width}x{height}, \
                 modifier {}, stride {stride}, offset {offset}, allocated by GBM ({}) on {} with {}",
                layout.name(),
                modifier_name(raw_modifier),
                gbm.device.backend_name(),
                gbm.path.display(),
                flags_name(flags)
            )
            .into());
        };
        Ok(Buffer {
            wl,
            width,
            height,
            layout,
            memory: Memory::Dmabuf {
                bo,
                fd,
                modifier,
                offset,
                stride,
                flags,
            },
            captured: false,
        })
    }
}

/// The session a run captures with.
struct Session {
    session: ExtImageCopyCaptureSessionV1,
    /// The cursor session it belongs to, with `--cursor`.
    cursor: Option<ExtImageCopyCaptureCursorSessionV1>,
    pointer: Option<WlPointer>,
}

/// Lists the capture globals, the outputs and the windows this client may capture.
fn list() -> Result<(), Stop> {
    let mut probe = Probe::connect(false)?;
    probe.load_outputs()?;
    let has_list = probe.load_windows()?;

    println!("capture globals offered to this client:");
    for interface in CAPTURE_GLOBALS {
        match probe.offers(interface) {
            Some(version) => println!("  {interface} (version {version})"),
            None => println!("  {interface}: not offered"),
        }
    }
    if CAPTURE_GLOBALS.iter().all(|interface| probe.offers(interface).is_none()) {
        println!("  (this client cannot capture{CAPTURE_HINT})");
    }

    println!("\noutputs (--output NAME):");
    for output in &probe.state.outputs {
        println!("  {}", output.describe());
    }
    if probe.state.outputs.is_empty() {
        println!("  none");
    }

    println!("\nall outputs (--all-outputs):");
    match probe.offers(PORTAL_MANAGER) {
        Some(_) => println!("  every output at once, through {PORTAL_MANAGER}"),
        None => println!("  {PORTAL_MANAGER} is not offered to this client{PORTAL_HINT}"),
    }

    println!("\nwindows (--toplevel IDENTIFIER, or APP_ID when only one window has it):");
    let windows = probe.state.windows.iter().map(|(_, window)| window);
    let open: Vec<&Window> = windows.filter(|window| !window.closed).collect();
    match (has_list, open.is_empty()) {
        (false, _) => println!("  ext_foreign_toplevel_list_v1 is not offered to this client"),
        (true, true) => println!("  none"),
        (true, false) => {
            for window in open {
                println!("  {}  {:<28}  {:?}", window.identifier, window.app_id, window.title);
            }
        }
    }
    Ok(())
}

/// Captures `target` as `args` say.
fn capture(args: &Args, target: &Target) -> Result<(), Stop> {
    let mut probe = Probe::connect(args.quiet)?;
    let manager: ExtImageCopyCaptureManagerV1 = probe.bind(1..=1, CAPTURE_HINT)?;
    let (source, label, window) = probe.create_source(target)?;
    let session = probe.open_session(&manager, &source, args)?;
    catch_interrupt();

    let mut run = Run::new(args, if args.cursor { format!("cursor-{label}") } else { label }, window);
    let result = probe
        .wait(None, |state| state.session.constraints.is_some() || state.session.stopped)
        .and_then(|()| run.stream(&mut probe, &session.session));
    run.finish(&probe);

    for buffer in run.buffers.drain(..) {
        buffer.wl.destroy();
    }
    session.session.destroy();
    if let Some(cursor) = session.cursor {
        cursor.destroy();
    }
    // wl_pointer.release exists from version 3 on.
    if let Some(pointer) = session.pointer.filter(|pointer| pointer.version() >= 3) {
        pointer.release();
    }
    source.destroy();
    manager.destroy();
    let _ = probe.conn.flush();
    result
}

/// A capture run: its buffers, what happened so far and what the summary reports.
struct Run<'a> {
    args: &'a Args,
    /// Names the source in the PNG files.
    label: String,
    /// The captured window's index in [`State::windows`].
    window: Option<usize>,
    buffers: Vec<Buffer>,
    /// The constraints batch the buffers were made for.
    buffers_for: u32,
    /// Skarn refused the buffers: new ones before the next frame.
    reallocate: bool,
    /// The constraints batch printed last.
    printed: u32,
    gbm: Option<Gbm>,
    /// The buffers cannot be read back, so no PNG is written (said once).
    unreadable: bool,
    started: Instant,
    /// Captures sent so far, delivered or not: picks the next buffer.
    attempts: u64,
    delivered: u64,
    failed: u64,
    unknown_in_a_row: u32,
    mismatches_in_a_row: u32,
    warnings: u64,
    /// `capture` to `ready`, ms.
    waits: Stats,
    /// Presentation time to `ready`, ms.
    latencies: Stats,
    /// Between successive presentation times, ms.
    intervals: Stats,
    /// Damage of the frames after the first, % of the buffer.
    coverage: Stats,
    /// Frames after the first without damage.
    undamaged: u64,
    last_presented: Option<Duration>,
    /// The buffer holding the last delivered frame, as long as nothing is captured into it again.
    last_frame: Option<usize>,
}

impl<'a> Run<'a> {
    fn new(args: &'a Args, label: String, window: Option<usize>) -> Run<'a> {
        Run {
            args,
            label,
            window,
            buffers: Vec::new(),
            buffers_for: 0,
            reallocate: false,
            printed: 0,
            gbm: None,
            unreadable: false,
            started: Instant::now(),
            attempts: 0,
            delivered: 0,
            failed: 0,
            unknown_in_a_row: 0,
            mismatches_in_a_row: 0,
            warnings: 0,
            waits: Stats::default(),
            latencies: Stats::default(),
            intervals: Stats::default(),
            coverage: Stats::default(),
            undamaged: 0,
            last_presented: None,
            last_frame: None,
        }
    }

    fn warn(&mut self, message: impl fmt::Display) {
        self.warnings += 1;
        println!("warning: {message}");
    }

    /// Captures frames one after the other until `--frames` were delivered.
    fn stream(&mut self, probe: &mut Probe, session: &ExtImageCopyCaptureSessionV1) -> Result<(), Stop> {
        while self.delivered < self.args.frames {
            self.print_constraints(probe);
            if probe.state.session.stopped {
                return Err(self.stopped(probe).into());
            }
            if self.buffers.is_empty() || self.reallocate || self.buffers_for != probe.state.session.batches {
                self.allocate(probe)?;
            }

            let slot = (self.attempts % self.buffers.len() as u64) as usize;
            self.attempts += 1;
            if self.last_frame == Some(slot) {
                self.last_frame = None;
            }
            let buffer = &self.buffers[slot];
            probe.state.frame = FrameEvents::default();
            let frame = session.create_frame(&probe.qh, ());
            frame.attach_buffer(&buffer.wl);
            if !buffer.captured {
                frame.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
            }
            frame.capture();
            let requested = monotonic_now();
            let waited = probe.wait(Some("frame"), |state| state.frame.outcome.is_some() || state.session.stopped);
            frame.destroy();
            waited?;

            match probe.state.frame.outcome {
                Some(Outcome::Ready { at }) => self.ready(probe, slot, requested, at),
                Some(Outcome::Failed(reason)) => self.failed(probe, reason)?,
                None => return Err(self.stopped(probe).into()),
            }
        }
        Ok(())
    }

    /// Prints the constraints when a batch came that was not printed yet.
    fn print_constraints(&mut self, probe: &Probe) {
        let batches = probe.state.session.batches;
        let Some(constraints) = probe.state.session.constraints.as_ref().filter(|_| batches != self.printed) else {
            return;
        };
        self.printed = batches;
        match batches {
            1 => println!("constraints:"),
            _ => println!("constraints changed (batch {batches}):"),
        }
        for line in constraints.describe() {
            println!("  {line}");
        }
        for problem in constraints.problems() {
            self.warn(problem);
        }
    }

    /// Makes new buffers for the current constraints.
    fn allocate(&mut self, probe: &mut Probe) -> Result<(), Stop> {
        let constraints = probe.state.session.constraints.clone().unwrap_or_default();
        let (width, height) = match constraints.size {
            Some((width, height)) if width > 0 && height > 0 => (width, height),
            _ => return Err("cannot allocate buffers: the constraints give no usable buffer_size".to_owned().into()),
        };
        for buffer in self.buffers.drain(..) {
            buffer.wl.destroy();
        }
        self.last_frame = None;
        let count = self.args.buffers.min(self.args.frames);
        if self.args.dmabuf {
            let (layout, modifiers) = choose_dmabuf(&constraints.dmabuf, self.args.format, self.args.linear)?;
            let device = constraints
                .device
                .ok_or_else(|| "the constraints offer dma-buf formats but no dmabuf_device".to_owned())?;
            if self.gbm.as_ref().map_or(true, |gbm| gbm.dev != device) {
                let gbm = Gbm::open(device)?;
                println!(
                    "GBM ({}) on {} for dmabuf_device {}",
                    gbm.device.backend_name(),
                    gbm.path.display(),
                    device_name(device)
                );
                self.gbm = Some(gbm);
            }
            let gbm = self.gbm.as_ref().expect("opened above");
            for _ in 0..count {
                let buffer = probe.dmabuf_buffer(gbm, width, height, layout, &modifiers)?;
                self.buffers.push(buffer);
            }
        } else {
            let layout = choose_shm(&constraints.shm, self.args.format)?;
            for _ in 0..count {
                let buffer = probe.shm_buffer(width, height, layout)?;
                self.buffers.push(buffer);
            }
        }
        self.buffers_for = probe.state.session.batches;
        self.reallocate = false;
        println!("buffers: {count} × {}", self.buffers[0].describe());

        // Whether a dma-buf can be read back depends on its layout and the driver: better known
        // before the stream than after it. One pixel tells, and reading a whole one can take a
        // second (NVIDIA maps dma-bufs uncached).
        if self.args.dmabuf && self.args.save != Save::None {
            let readable = self.buffers[0].memory.read(1, 1);
            match &readable {
                Err(err) if !self.unreadable => self.warn(format_args!("no PNG will be written: {err}")),
                _ => {}
            }
            self.unreadable = readable.is_err();
        }
        Ok(())
    }

    /// Reports the frame just delivered into the buffer `slot`: captured at `requested`, `ready`
    /// at `at`.
    fn ready(&mut self, probe: &mut Probe, slot: usize, requested: Duration, at: Duration) {
        let index = self.delivered;
        self.delivered += 1;
        self.unknown_in_a_row = 0;
        self.mismatches_in_a_row = 0;
        self.last_frame = Some(slot);
        let buffer = &mut self.buffers[slot];
        buffer.captured = true;
        let frame = mem::take(&mut probe.state.frame);
        let damage = Damage::new(&frame.damage, (buffer.width, buffer.height));
        let wait = millis(requested, at);
        self.waits.add(wait);

        let mut warnings = Vec::new();
        match frame.transform {
            None => warnings.push("no transform event before ready".to_owned()),
            Some(WEnum::Value(wl_output::Transform::Normal)) => {}
            Some(transform) => warnings.push(format!(
                "transform {} (the PNG shows the buffer as it is)",
                transform_name(transform)
            )),
        }
        if index == 0 && !damage.full {
            warnings.push(format!("the first frame of the session has damage {damage}, not full damage"));
        }
        if damage.outside {
            warnings.push("a damage rectangle is empty or reaches outside the buffer".to_owned());
        }
        if index > 0 {
            self.coverage.add(damage.coverage * 100.0);
            if damage.rects == 0 {
                self.undamaged += 1;
            }
        }

        let mut timing = String::new();
        match frame.presented {
            None => warnings.push("no presentation_time event before ready".to_owned()),
            Some(presented) => {
                let latency = millis(presented, at);
                self.latencies.add(latency);
                timing = format!("presented {:.6}", presented.as_secs_f64());
                if let Some(previous) = self.last_presented {
                    let interval = millis(previous, presented);
                    if interval <= 0.0 {
                        warnings.push(format!("presentation time {interval:+.3} ms after the previous frame's"));
                    }
                    self.intervals.add(interval);
                    timing += &format!(" ({interval:+.2} ms)");
                }
                timing += &format!("  latency {latency:+.2} ms");
                self.last_presented = Some(presented);
            }
        }

        let mut saved = String::new();
        if self.args.save == Save::All && !self.unreadable {
            match self.save(slot, index) {
                Ok(path) => saved = format!("  → {}", path.display()),
                Err(err) => {
                    warnings.push(format!("no more PNGs are written: {err}"));
                    self.unreadable = true;
                }
            }
        }
        if !self.args.quiet {
            println!("frame {index:>5}  wait {wait:>8.2} ms  {timing}  damage {damage}{saved}");
        }
        for warning in warnings {
            self.warn(format_args!("frame {index}: {warning}"));
        }
    }

    /// Handles a frame that failed with `reason`: new buffers after `buffer_constraints`, another
    /// try after `unknown`, the end after `stopped`, each within limits.
    fn failed(&mut self, probe: &Probe, reason: WEnum<FailureReason>) -> Result<(), Stop> {
        self.failed += 1;
        let index = self.delivered;
        match reason {
            WEnum::Value(FailureReason::Stopped) => Err(self.stopped(probe).into()),
            WEnum::Value(FailureReason::BufferConstraints) => {
                let described = self.buffers.first().map(Buffer::describe).unwrap_or_default();
                self.reallocate = true;
                if self.buffers_for != probe.state.session.batches {
                    // Made for older constraints: Skarn sent new ones meanwhile, as it may.
                    if !self.args.quiet {
                        println!("frame {index:>5}  failed: buffer_constraints, after new constraints");
                    }
                    return Ok(());
                }
                self.mismatches_in_a_row += 1;
                let hint = match (self.args.dmabuf, self.args.linear) {
                    (true, false) => "perhaps a layout Skarn cannot render into: try --linear, or shm without --dmabuf",
                    (true, true) => "perhaps a dma-buf Skarn cannot render into: try shm without --dmabuf",
                    (false, _) => "Skarn's log says why",
                };
                if self.mismatches_in_a_row >= 2 {
                    return Err(format!(
                        "Skarn refused new buffers too with buffer_constraints, although they match its constraints \
                         ({described}); {hint}"
                    )
                    .into());
                }
                self.warn(format_args!(
                    "frame {index} failed with buffer_constraints, although the buffer matches the constraints \
                     ({described}); allocating new buffers"
                ));
                Ok(())
            }
            WEnum::Value(FailureReason::Unknown) => {
                self.unknown_in_a_row += 1;
                if self.unknown_in_a_row >= MAX_UNKNOWN {
                    return Err(format!(
                        "Skarn failed {MAX_UNKNOWN} frames in a row with reason unknown: it could not produce the \
                         capture (Skarn's log says why)"
                    )
                    .into());
                }
                self.warn(format_args!("frame {index} failed with reason unknown (a runtime error); trying again"));
                Ok(())
            }
            other => Err(format!("frame {index} failed with a reason the probe does not know: {other:?}").into()),
        }
    }

    /// Why the session stopped, as far as the probe can tell.
    fn stopped(&self, probe: &Probe) -> String {
        let window_closed = self
            .window
            .and_then(|index| probe.state.windows.get(index))
            .is_some_and(|(_, window)| window.closed);
        if window_closed {
            "the window was closed, and Skarn stopped the session".to_owned()
        } else if self.args.cursor && self.delivered == 0 {
            "Skarn stopped the cursor's capture session without a frame (a compositor without cursor capture stops \
             it at once)"
                .to_owned()
        } else if self.args.target == Some(Target::AllOutputs) && probe.state.session.batches == 0 {
            "Skarn stopped the all-outputs session at once: a Skarn without the all_outputs_source capability \
             captures nothing through all-outputs sources, and there is nothing to capture without an output"
                .to_owned()
        } else if probe.state.session.batches == 0 {
            "Skarn stopped the session at once: the source is gone, or this client may not capture (`[capture] clients \
             = \"portal\"`)"
                .to_owned()
        } else {
            "Skarn stopped the session: its source went away (an output unplugged or turned off, a window closed or \
             unmapped), capturing was restricted to the portal (`[capture] clients = \"portal\"`), or all screen \
             sharing was stopped"
                .to_owned()
        }
    }

    /// Writes the frame `index`, which the buffer `slot` holds, as a PNG.
    fn save(&self, slot: usize, index: u64) -> Result<PathBuf, String> {
        let buffer = &self.buffers[slot];
        let pixels = buffer.memory.read(buffer.width, buffer.height)?;
        let path = self.args.out.join(png_name(&self.label, index));
        write_png(&path, buffer.width, buffer.height, buffer.layout, &pixels)?;
        Ok(path)
    }

    /// Writes the last frame if asked to and prints the summary.
    fn finish(&mut self, probe: &Probe) {
        let elapsed = self.started.elapsed().as_secs_f64();
        if self.args.save == Save::Last && self.delivered > 0 && !self.unreadable {
            match self.last_frame {
                Some(slot) => match self.save(slot, self.delivered - 1) {
                    Ok(path) => println!("wrote {}", path.display()),
                    Err(err) => self.warn(err),
                },
                None => self.warn(
                    "the last frame was not written: its buffer went back to Skarn for the next frame or was \
                     replaced (with --buffers 2 or more a stream's last frame stays readable)",
                ),
            }
        }

        println!(
            "\nsummary: {} of {} frames in {elapsed:.2} s, {} failed, {} warnings",
            self.delivered, self.args.frames, self.failed, self.warnings
        );
        if self.args.cursor {
            println!("  cursor events: {}", probe.state.cursor_events);
        }
        if self.delivered == 0 {
            return;
        }
        println!("  wait (capture → ready):          {}", self.waits.describe(" ms", false));
        println!("  latency (ready − presentation):  {}", self.latencies.describe(" ms", true));
        if let Some(interval) = self.intervals.mean() {
            println!(
                "  presentation interval:           {} ({:.2} fps)",
                self.intervals.describe(" ms", false),
                1000.0 / interval
            );
            if self.latencies.count > 0 && interval > 0.0 {
                println!("  worst latency:                   {:.2} frame intervals", self.latencies.max / interval);
            }
        }
        if self.delivered > 1 {
            println!(
                "  damage after the first frame:    {}; {} frames without damage",
                self.coverage.describe("%", false),
                self.undamaged
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Args, String> {
        match parse_args(args.iter().map(|arg| arg.to_string()))? {
            Command::Run(args) => Ok(args),
            Command::Help => Err("help".to_owned()),
        }
    }

    #[test]
    fn arguments_parse_with_defaults_and_both_value_forms() {
        assert_eq!(run(&[]), Ok(Args::default()));
        assert_eq!(parse_args(["--help".to_owned()]), Ok(Command::Help));
        let args = run(&["--output", "DP-1", "--dmabuf", "--frames=600", "--buffers", "3", "--save", "none", "--quiet"])
            .unwrap();
        assert_eq!(args.target, Some(Target::Output("DP-1".to_owned())));
        assert!(args.dmabuf && args.quiet && !args.linear);
        assert_eq!((args.frames, args.buffers, args.save), (600, 3, Save::None));
        let args = run(&["--toplevel=org.gnome.Nautilus", "--format", "ab24", "--out", "/tmp/shots"]).unwrap();
        assert_eq!(args.target, Some(Target::Toplevel("org.gnome.Nautilus".to_owned())));
        assert_eq!(args.format, Some(Layout::Abgr8888));
        assert_eq!(args.out, PathBuf::from("/tmp/shots"));
        let args = run(&["--dmabuf", "--all-outputs", "--paint-cursors"]).unwrap();
        assert_eq!(args.target, Some(Target::AllOutputs));
        let alias = run(&["--workspace"]).unwrap();
        assert_eq!(alias.target, Some(Target::AllOutputs), "the old name is an alias");
        assert!(args.dmabuf && args.paint_cursors);
    }

    #[test]
    fn arguments_that_contradict_each_other_are_refused() {
        let refused = |args: &[&str], needle: &str| {
            let err = run(args).expect_err("refused");
            assert!(err.contains(needle), "{args:?}: {err}");
        };
        refused(&["--output", "DP-1", "--toplevel", "abc"], "one source");
        refused(&["--all-outputs", "--output", "DP-1"], "one source");
        refused(&["--all-outputs", "--workspace"], "one source");
        refused(&["--all-outputs=all"], "--all-outputs takes no value");
        refused(&["--workspace=all"], "--workspace takes no value");
        refused(&["--output"], "--output needs a name");
        refused(&["--frames", "2"], "needs a source");
        refused(&["--output", "DP-1", "--linear"], "--linear needs --dmabuf");
        refused(&["--output", "DP-1", "--shm", "--dmabuf"], "give one");
        refused(&["--output", "DP-1", "--cursor", "--paint-cursors"], "give one");
        refused(&["--output", "DP-1", "--frames", "0"], "at least 1");
        refused(&["--output", "DP-1", "--buffers", "9"], "from 1 to 8");
        refused(&["--output", "DP-1", "--format", "NV12"], "not one of");
        refused(&["--output", "DP-1", "--save", "some"], "not one of");
        refused(&["--output", "DP-1", "--dmabuf=yes"], "takes no value");
        refused(&["--output", "DP-1", "--bogus"], "unknown argument");
    }

    #[test]
    fn layouts_match_their_fourccs_and_shm_codes() {
        for layout in Layout::ALL {
            assert_eq!(Layout::from_fourcc(layout.fourcc() as u32), Some(layout));
            assert_eq!(Layout::from_shm(layout.shm().into()), Some(layout));
            assert_eq!(fourcc_name(layout.fourcc() as u32), layout.name());
            assert_eq!(Layout::parse(layout.name()), Some(layout));
        }
        // wl_shm's own codes for the two oldest formats.
        assert_eq!(Layout::from_shm(0), Some(Layout::Argb8888));
        assert_eq!(Layout::from_shm(1), Some(Layout::Xrgb8888));
        assert_eq!(Layout::parse("xrgb8888"), Some(Layout::Xrgb8888));
        assert_eq!(shm_name(1), "XR24");
        assert_eq!(fourcc_name(u32::from_le_bytes(*b"NV12")), "NV12");
        assert_eq!(fourcc_name(7), "0x00000007");
    }

    #[test]
    fn png_pixels_put_the_channels_in_rgb_order() {
        // One pixel whose bytes are 1, 2, 3, 4 in memory.
        let pixel = [1, 2, 3, 4];
        assert_eq!(png_pixels(&pixel, Layout::Xrgb8888), [3, 2, 1]);
        assert_eq!(png_pixels(&pixel, Layout::Argb8888), [3, 2, 1, 4]);
        assert_eq!(png_pixels(&pixel, Layout::Xbgr8888), [1, 2, 3]);
        assert_eq!(png_pixels(&pixel, Layout::Abgr8888), [1, 2, 3, 4]);
    }

    #[test]
    fn modifiers_and_devices_are_named() {
        assert_eq!(modifier_name(0), "LINEAR");
        assert_eq!(modifier_name(0x00ff_ffff_ffff_ffff), "INVALID");
        assert_eq!(modifier_name(0x0300_0000_0060_6014), "0x0300000000606014 (NVIDIA)");
        assert_eq!(modifier_name(0x7f00_0000_0000_0001), "0x7f00000000000001");
        assert_eq!(device_name(rustix::fs::makedev(226, 128)), "226:128");
    }

    #[test]
    fn event_arrays_are_parsed_or_refused() {
        let device = rustix::fs::makedev(226, 128);
        assert_eq!(parse_device(&device.to_ne_bytes()), Ok(device));
        assert!(parse_device(&[0; 4]).is_err());
        let modifiers = [0u64, 0x0300_0000_0060_6014];
        let bytes: Vec<u8> = modifiers.iter().flat_map(|modifier| modifier.to_ne_bytes()).collect();
        assert_eq!(parse_modifiers(&bytes), Ok(modifiers.to_vec()));
        assert_eq!(parse_modifiers(&[]), Ok(Vec::new()));
        assert!(parse_modifiers(&bytes[..12]).is_err());
    }

    #[test]
    fn constraint_problems_are_found() {
        let good = Constraints {
            size: Some((1920, 1080)),
            shm: vec![1, 0],
            device: Some(rustix::fs::makedev(226, 128)),
            dmabuf: vec![(Fourcc::Xrgb8888 as u32, vec![0, 0x0300_0000_0060_6014])],
        };
        assert!(good.problems().is_empty());
        assert_eq!(good.describe()[1], "shm: XR24 AR24");
        assert_eq!(good.describe()[3], "  XR24: LINEAR, 0x0300000000606014 (NVIDIA)");

        let invalid = Constraints {
            dmabuf: vec![(Fourcc::Xrgb8888 as u32, vec![u64::from(Modifier::Invalid)])],
            ..good.clone()
        };
        assert!(invalid.problems()[0].contains("DRM_FORMAT_MOD_INVALID"));
        let no_device = Constraints {
            device: None,
            ..good.clone()
        };
        assert!(no_device.problems()[0].contains("no dmabuf_device"));
        let empty = Constraints::default();
        assert_eq!(empty.problems().len(), 2);
    }

    #[test]
    fn shm_formats_are_chosen_from_the_offered_ones() {
        let xbgr = u32::from(wl_shm::Format::Xbgr8888);
        let rgb565 = u32::from(wl_shm::Format::Rgb565);
        assert_eq!(choose_shm(&[rgb565, xbgr, 1], None), Ok(Layout::Xbgr8888));
        assert_eq!(choose_shm(&[xbgr, 1], Some(Layout::Xrgb8888)), Ok(Layout::Xrgb8888));
        assert!(choose_shm(&[xbgr], Some(Layout::Argb8888)).unwrap_err().contains("not offered"));
        assert!(choose_shm(&[rgb565], None).is_err());
        assert!(choose_shm(&[], None).unwrap_err().contains("--dmabuf"));
    }

    #[test]
    fn dmabuf_formats_never_use_invalid() {
        const NV: u64 = 0x0300_0000_0060_6014;
        const INVALID: u64 = 0x00ff_ffff_ffff_ffff;
        let xr24 = Fourcc::Xrgb8888 as u32;
        let ar24 = Fourcc::Argb8888 as u32;
        let nv12 = Fourcc::Nv12 as u32;
        let offered = vec![(nv12, vec![0]), (xr24, vec![INVALID]), (ar24, vec![INVALID, NV, 0])];

        // XR24 has nothing but INVALID: the first usable layout is AR24.
        let (layout, modifiers) = choose_dmabuf(&offered, None, false).unwrap();
        assert_eq!(layout, Layout::Argb8888);
        assert_eq!(modifiers, [Modifier::from(NV), Modifier::Linear]);
        assert_eq!(choose_dmabuf(&offered, None, true).unwrap().1, [Modifier::Linear]);
        assert!(choose_dmabuf(&offered, Some(Layout::Xrgb8888), false).unwrap_err().contains("without a modifier"));
        assert!(choose_dmabuf(&offered, Some(Layout::Abgr8888), false).unwrap_err().contains("not offered"));
        let tiled_only = vec![(xr24, vec![NV])];
        assert!(choose_dmabuf(&tiled_only, None, true).unwrap_err().contains("LINEAR"));
        assert!(choose_dmabuf(&[], None, false).unwrap_err().contains("shm"));
    }

    #[test]
    fn render_nodes_are_picked_from_sysfs_entries() {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_render_node(names(&["card1", "renderD129", "controlD65"])), Some("renderD129".to_owned()));
        assert_eq!(pick_render_node(names(&["card0", "renderD", "renderDx"])), None);
        assert_eq!(
            render_node(rustix::fs::makedev(226, 128)),
            Ok(PathBuf::from("/dev/dri/renderD128"))
        );
    }

    #[test]
    fn the_allocation_ladder_keeps_linear_without_flags() {
        let nv = Modifier::from(0x0300_0000_0060_6014);
        let empty = BufferObjectFlags::empty();
        let rendering = BufferObjectFlags::RENDERING;
        assert_eq!(allocation_ladder(&[Modifier::Linear]), [(vec![Modifier::Linear], empty)]);
        assert_eq!(allocation_ladder(&[nv]), [(vec![nv], rendering), (vec![nv], empty)]);
        assert_eq!(
            allocation_ladder(&[nv, Modifier::Linear]),
            [
                (vec![nv], rendering),
                (vec![nv, Modifier::Linear], rendering),
                (vec![nv, Modifier::Linear], empty),
                (vec![Modifier::Linear], empty),
            ]
        );
    }

    #[test]
    fn invalid_means_linear_only_for_a_linear_allocation() {
        let nv = Modifier::from(0x0300_0000_0060_6014);
        assert_eq!(resolve_modifier(Modifier::Invalid, &[Modifier::Linear]), Ok(Modifier::Linear));
        assert_eq!(resolve_modifier(Modifier::Linear, &[Modifier::Linear]), Ok(Modifier::Linear));
        assert_eq!(resolve_modifier(nv, &[nv, Modifier::Linear]), Ok(nv));
        assert!(resolve_modifier(Modifier::Invalid, &[nv, Modifier::Linear]).is_err());
        assert!(resolve_modifier(Modifier::from(0x0300_0000_00e0_8014), &[nv]).is_err());
    }

    #[test]
    fn rows_are_packed_from_their_stride() {
        let src: Vec<u8> = (0..24).collect();
        // Two rows of one pixel, 12 bytes apart.
        assert_eq!(pack_rows(&src, 12, 1, 2), Ok(vec![0, 1, 2, 3, 12, 13, 14, 15]));
        assert_eq!(pack_rows(&src, 8, 2, 3), Ok(src.clone()));
        assert!(pack_rows(&src, 4, 2, 1).unwrap_err().contains("shorter"));
        assert!(pack_rows(&src, 12, 2, 3).unwrap_err().contains("need"));
        assert_eq!(pack_rows(&[], 4, 1, 0), Ok(Vec::new()));
    }

    #[test]
    fn damage_is_measured_as_a_union_inside_the_buffer() {
        let rect = |x, y, width, height| Rect { x, y, width, height };
        let size = (100, 100);

        let full = Damage::new(&[rect(0, 0, 100, 100)], size);
        assert!(full.full && !full.outside);
        assert_eq!(full.to_string(), "full (1 rect)");
        // Two halves are full damage too.
        assert!(Damage::new(&[rect(0, 0, 100, 50), rect(0, 50, 100, 50)], size).full);

        // Overlapping rectangles count once.
        let overlap = Damage::new(&[rect(0, 0, 10, 10), rect(5, 5, 10, 10)], size);
        assert_eq!(union_area(&[rect(0, 0, 10, 10), rect(5, 5, 10, 10)]), 175);
        assert!((overlap.coverage - 0.0175).abs() < 1e-9);
        assert_eq!(overlap.bbox, Some(rect(0, 0, 15, 15)));
        assert_eq!(overlap.to_string(), "2 rects, 1.8% within 0,0 15x15");

        let outside = Damage::new(&[rect(90, 90, 20, 20)], size);
        assert!(outside.outside);
        assert_eq!(outside.bbox, Some(rect(90, 90, 10, 10)));
        assert!(Damage::new(&[rect(0, 0, 0, 5)], size).outside);
        assert_eq!(Damage::new(&[], size).to_string(), "none");
    }

    #[test]
    fn presentation_times_join_their_halves() {
        assert_eq!(presentation_time(0, 5, 250), Ok(Duration::new(5, 250)));
        assert_eq!(presentation_time(1, 0, 0), Ok(Duration::from_secs(1 << 32)));
        assert!(presentation_time(0, 0, 1_000_000_000).is_err());
        assert_eq!(millis(Duration::from_millis(20), Duration::from_millis(5)), -15.0);
    }

    #[test]
    fn stats_track_minimum_mean_and_maximum() {
        let mut stats = Stats::default();
        assert_eq!(stats.describe(" ms", false), "no samples");
        for value in [2.0, -1.0, 5.0] {
            stats.add(value);
        }
        assert_eq!(stats.mean(), Some(2.0));
        assert_eq!(stats.describe(" ms", true), "min -1.00 ms, mean +2.00 ms, max +5.00 ms");
    }

    #[test]
    fn windows_are_found_by_identifier_or_a_unique_app_id() {
        let window = |identifier: &str, app_id: &str, closed| Window {
            identifier: identifier.to_owned(),
            app_id: app_id.to_owned(),
            title: format!("{app_id} window"),
            closed,
        };
        let windows = [
            window("aaaa", "foot", false),
            window("bbbb", "foot", false),
            window("cccc", "firefox", false),
            window("dddd", "gone", true),
        ];
        assert_eq!(find_toplevel(&windows, "bbbb"), Ok(1));
        assert_eq!(find_toplevel(&windows, "firefox"), Ok(2));
        let ambiguous = find_toplevel(&windows, "foot").unwrap_err();
        assert!(ambiguous.contains("2 windows") && ambiguous.contains("aaaa") && ambiguous.contains("bbbb"));
        assert!(find_toplevel(&windows, "dddd").is_err());
        assert!(find_toplevel(&windows, "gone").is_err());
    }

    #[test]
    fn png_names_are_safe_file_names() {
        assert_eq!(png_name("DP-1", 3), "DP-1-0003.png");
        assert_eq!(png_name("window-org.gnome/Files app", 12345), "window-org.gnome_Files_app-12345.png");
    }

    /// Allocates and reads back what `--dmabuf` would on this machine's first render node: LINEAR
    /// alone and, on NVIDIA, its block-linear modifiers. It needs a GPU, so it runs only on
    /// request: `cargo test --example capture-probe -- --ignored`.
    #[test]
    #[ignore = "needs a GPU render node"]
    fn gbm_allocates_and_reads_back_on_the_first_render_node() {
        let path = (128..192)
            .map(|minor| PathBuf::from(format!("/dev/dri/renderD{minor}")))
            .find(|path| path.exists())
            .expect("a render node");
        let gbm = Gbm::open(rustix::fs::stat(&path).unwrap().st_rdev).unwrap();
        let mut lists = vec![vec![Modifier::Linear]];
        if gbm.device.backend_name() == "nvidia" {
            let block_linear = (0x10..=0x15).map(|log2| Modifier::from(0x0300_0000_0060_6000 | log2));
            lists.push(block_linear.chain([Modifier::Linear]).collect());
        }
        for modifiers in lists {
            let (width, height) = (64, 32);
            let (mut bo, modifier, flags) = gbm.allocate(width, height, Layout::Xrgb8888, &modifiers).unwrap();
            println!("{:?} -> {} with {}", modifiers, modifier_name(modifier.into()), flags_name(flags));
            let linear = modifier == Modifier::Linear;
            if linear {
                // A pattern written through GBM must come back through mmap, row by row.
                bo.map_mut(0, 0, width, height, |mapped| {
                    let stride = mapped.stride() as usize;
                    for (y, row) in mapped.buffer_mut().chunks_mut(stride).enumerate() {
                        for (x, byte) in row[..width as usize * 4].iter_mut().enumerate() {
                            *byte = (x + y) as u8;
                        }
                    }
                })
                .unwrap();
            }
            let memory = Memory::Dmabuf {
                fd: bo.fd_for_plane(0).unwrap(),
                offset: bo.offset(0),
                stride: bo.stride_for_plane(0),
                bo,
                modifier,
                flags,
            };
            match memory.read(width, height) {
                Ok(pixels) => {
                    assert_eq!(pixels.len(), (width * height * 4) as usize);
                    if linear {
                        assert_eq!(pixels[width as usize * 4 + 5], 6, "row 1, byte 5");
                    }
                }
                // NVIDIA's GBM maps nothing but LINEAR.
                Err(err) => {
                    println!("{err}");
                    assert!(!linear && err.contains("--linear"), "{err}");
                }
            }
        }
    }
}
