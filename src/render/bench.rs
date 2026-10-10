//! `skarn --bench-renderer`: the compositor's cost per frame, measured on the real renderer and
//! the real GPU with no display.
//!
//! ```text
//! skarn --bench-renderer [scenario ...|all] [--frames N] [--warmup N] [--scale S[,S..]]
//!                        [--format hdr|sdr|both] [--passes] [--cpu-only] [--json out.json]
//!                        [--check tests/perf/budgets.toml] [--node /dev/dri/renderD128] [--list]
//! skarn --bench-renderer --hog SECONDS [--node ...]
//! ```
//!
//! `--hog` is the other process of a shared GPU: it keeps the device busy with 4K blur chains for
//! SECONDS, never waiting for one, as a game does with its frames. Run it beside a benchmark to see
//! what the compositor's frames cost when the GPU is not theirs (`docs/PERFORMANCE.md`,
//! "Sharing the GPU with a game").
//!
//! Each scenario is a scene of the kind a session draws (a windowed game and the bar, a desktop of
//! six windows with blur, shadows and rounded corners, a cursor-only frame, ...), built from the
//! compositor's own render elements (`ColorManaged`, `PhysicalTexture`, `ShadowElement`,
//! `BackdropElement`) and drawn by Smithay's `OutputDamageTracker` into a 3840x2160 target, the
//! very path a headless output takes: the damage tracker decides what is redrawn, the renderer
//! records and submits it. The target is FP16 PQ (`hdr`) or 8-bit sRGB (`sdr`).
//!
//! Frames run one after the other, each waited for, so a frame's figures are its own:
//!
//! * **GPU**: the sum of the timestamp spans (`gputime.rs`) of everything the compositor submitted
//!   for the frame (the frame itself, the scene pass of every blur and its chain), in ms;
//! * **CPU**: `build` (the element list, and the blur jobs' CPU side), `render` (damage tracking,
//!   recording, `vkQueueSubmit`, fence export), and `wait` (until the GPU is done);
//! * **latency**: `build + render + wait`, from the start of the frame's list to its completion.
//!
//! What the clients themselves cost (painting a game's frame into its dma-buf, filling a shm
//! pool) is outside the figures: it happens before the clock starts. An shm client's upload into
//! the renderer is counted apart (`upload`), as the compositor does it when the surface commits.
//!
//! `--check` compares the 95th percentiles with the budgets of a file and exits non-zero when one
//! is over (see `docs/PERFORMANCE.md`).

use std::cell::RefCell;
use std::error::Error;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use smithay::backend::allocator::{
    dmabuf::Dmabuf,
    gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
    Allocator, Fourcc, Modifier,
};
use smithay::backend::drm::DrmDeviceFd;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::{solid::SolidColorRenderElement, Id, Kind};
use smithay::backend::renderer::utils::{CommitCounter, DamageBag};
use smithay::backend::renderer::{Bind, Color32F, Frame, ImportDma, ImportMem, Offscreen, Renderer};
use smithay::utils::{Buffer as BufferCoord, DeviceFd, Physical, Rectangle, Scale, Size, Transform};

use super::blur::{self, BlurImages, BlurPlan};
use super::Xf;
use crate::anim::AnimatedElement;
use super::gputime::{quantile, GpuTiming};
use super::selftest::{create_renderer, default_render_node};
use super::{CornerClip, ShadowParams, VulkanRenderer, VulkanTexture};
use crate::backend::render_elements::{ColorManaged, PhysicalTexture, ShadowElement, SkarnRenderElement};
use crate::color::{ImageDescription, OutputColorState, SdrTransfer};
use crate::effects::backdrop::{BackdropElement, BackdropRequest, BackdropState};
use crate::effects::rules::BlurParams;

/// The output every scenario draws: 4K.
const OUTPUT: (i32, i32) = (3840, 2160);

/// Frames of a scenario, after the warm-up.
const DEFAULT_FRAMES: usize = 1000;
const DEFAULT_WARMUP: usize = 60;

/// Every scenario, in the order `all` runs them.
pub const SCENARIOS: &[(&str, &str)] = &[
    (
        "a-game-windowed",
        "a fullscreen-size opaque dma-buf window changing every frame + the floating bar",
    ),
    (
        "b-desktop",
        "6 overlapping windows (2 blurred kitty, browser with video, dolphin, editor), bar, cursor: typical frame",
    ),
    (
        "b-desktop-full",
        "the same desktop with every pixel redrawn (workspace switch, first frame)",
    ),
    ("c-cursor", "the desktop, only the composited cursor moves"),
    ("d-idle", "the desktop, nothing changes"),
    (
        "e-blur-video",
        "a blurred window and the bar over a fullscreen video: a blur chain every frame",
    ),
    (
        "f-hdr-mix",
        "a PQ client, an scRGB client and SDR clients on one output",
    ),
    (
        "g-popup",
        "the desktop with a panel popup (shadow, rounded) animating over the windows",
    ),
    ("h-worst", "8 overlapping windows, each changing fully every frame"),
    (
        "i-switcher",
        "the Alt+Tab switcher: 20 thumbnails over the dimmed desktop, selection moving",
    ),
    (
        "l-animated",
        "4 windows with shadows opening, closing, sliding and growing at once (every element through an animation's map)",
    ),
    (
        "k-browser-shm",
        "a 2400x1522 shm window (a browser that paints in software) changing every frame + the floating bar",
    ),
    (
        "j-capture-a",
        "scenario a with a screen capture session copying every composited frame",
    ),
    (
        "j-capture-b",
        "scenario b with a screen capture session copying every composited frame",
    ),
];

/// What `--bench-renderer` was asked for.
#[derive(Debug)]
struct Options {
    scenarios: Vec<&'static str>,
    frames: usize,
    warmup: usize,
    scales: Vec<f64>,
    formats: Vec<bool>,
    passes: bool,
    /// No timestamps: the CPU figures without their cost.
    cpu_only: bool,
    json: Option<PathBuf>,
    check: Option<PathBuf>,
    node: Option<String>,
    /// `--hog`: not a benchmark, a load for one: seconds of GPU work.
    hog: Option<f64>,
}

fn parse(args: &[String]) -> Result<Option<Options>, String> {
    let mut options = Options {
        scenarios: Vec::new(),
        frames: DEFAULT_FRAMES,
        warmup: DEFAULT_WARMUP,
        scales: vec![1.5],
        formats: vec![true, false],
        passes: false,
        cpu_only: false,
        json: None,
        check: None,
        node: None,
        hog: None,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = |what: &str| args.next().cloned().ok_or(format!("{arg} needs {what}"));
        match arg.as_str() {
            "--frames" => options.frames = value("a count")?.parse().map_err(|_| "bad --frames")?,
            "--warmup" => options.warmup = value("a count")?.parse().map_err(|_| "bad --warmup")?,
            "--scale" => {
                options.scales = value("scales")?
                    .split(',')
                    .map(|s| s.parse::<f64>().map_err(|_| format!("bad scale {s}")))
                    .collect::<Result<_, _>>()?
            }
            "--format" => {
                options.formats = match value("hdr, sdr or both")?.as_str() {
                    "hdr" => vec![true],
                    "sdr" => vec![false],
                    "both" => vec![true, false],
                    other => return Err(format!("unknown format {other}")),
                }
            }
            "--passes" => options.passes = true,
            "--cpu-only" => options.cpu_only = true,
            "--json" => options.json = Some(value("a path")?.into()),
            "--check" => options.check = Some(value("a path")?.into()),
            "--node" => options.node = Some(value("a render node")?),
            "--hog" => options.hog = Some(value("seconds")?.parse().map_err(|_| "bad --hog")?),
            "--list" => {
                for (name, what) in SCENARIOS {
                    println!("{name:18} {what}");
                }
                return Ok(None);
            }
            "all" => options.scenarios = SCENARIOS.iter().map(|(name, _)| *name).collect(),
            name => {
                let matching: Vec<&'static str> = SCENARIOS
                    .iter()
                    .map(|(known, _)| *known)
                    .filter(|known| *known == name || known.starts_with(&format!("{name}-")))
                    .collect();
                if matching.is_empty() {
                    return Err(format!("unknown scenario or option {name} (see --list)"));
                }
                options.scenarios.extend(matching);
            }
        }
    }
    if options.scenarios.is_empty() {
        options.scenarios = SCENARIOS.iter().map(|(name, _)| *name).collect();
    }
    Ok(Some(options))
}

// ---- measurements -------------------------------------------------------------------------

/// One scenario at one output configuration, after its frames.
#[derive(Debug, Default)]
pub struct Measured {
    pub scenario: String,
    pub hdr: bool,
    pub scale: f64,
    pub frames: usize,
    /// Frames that drew something (the rest were empty: nothing damaged).
    pub drawn: usize,
    pub gpu_ns: Vec<u64>,
    pub build_ns: Vec<u64>,
    pub render_ns: Vec<u64>,
    pub wait_ns: Vec<u64>,
    pub latency_ns: Vec<u64>,
    pub upload_ns: Vec<u64>,
    /// Per-frame mean of what the passes drew (draws and Mpixels of scissor area).
    pub draws: f64,
    pub megapixels: f64,
    /// Mean GPU ns per pass when timing them, `[setup, clear, solid, texture, shadow, backdrop]`.
    pub pass_ns: Option<[u64; 6]>,
    pub chains: f64,
    /// The first frame (the very first of the process also builds the pipelines of the format), ns.
    pub first_ns: u64,
    /// The capture pass's GPU time per frame, when a session captures.
    pub capture_ns: Vec<u64>,
    /// Queue submits the compositor made for the measured frames (uploads, scene passes, chains,
    /// the frame itself).
    pub submits: u64,
    /// Vulkan objects created while the measured frames were built and drawn.
    pub created: u64,
    /// The longest element list.
    pub elements_max: usize,
    /// Heap allocations of the damage tracker and the renderer for the measured frames (counted in
    /// the tests, which have a counting allocator; 0 in the program).
    pub allocations: u64,
}

#[derive(Clone, Copy, Debug)]
struct Quantiles {
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

fn quantiles(values: &[u64]) -> Quantiles {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let ms = |ns: u64| ns as f64 / 1e6;
    Quantiles {
        p50: ms(quantile(&sorted, 0.5)),
        p95: ms(quantile(&sorted, 0.95)),
        p99: ms(quantile(&sorted, 0.99)),
        max: ms(sorted.last().copied().unwrap_or(0)),
    }
}

impl Measured {
    pub fn key(&self) -> String {
        format!(
            "{}/{}/{}",
            self.scenario,
            if self.hdr { "hdr" } else { "sdr" },
            self.scale
        )
    }

    fn cpu_ns(&self) -> Vec<u64> {
        self.build_ns.iter().zip(&self.render_ns).map(|(a, b)| a + b).collect()
    }

    fn json(&self) -> serde_json::Value {
        let q = |values: &[u64]| {
            let q = quantiles(values);
            serde_json::json!({"p50": q.p50, "p95": q.p95, "p99": q.p99, "max": q.max})
        };
        serde_json::json!({
            "scenario": self.scenario,
            "format": if self.hdr { "fp16-pq" } else { "8bit-srgb" },
            "scale": self.scale,
            "frames": self.frames,
            "drawn": self.drawn,
            "gpu_ms": q(&self.gpu_ns),
            "cpu_ms": q(&self.cpu_ns()),
            "build_ms": q(&self.build_ns),
            "render_ms": q(&self.render_ns),
            "wait_ms": q(&self.wait_ns),
            "latency_ms": q(&self.latency_ns),
            "upload_ms": q(&self.upload_ns),
            "draws": self.draws,
            "megapixels": self.megapixels,
            "chains": self.chains,
            "first_frame_ms": self.first_ns as f64 / 1e6,
            "submits": self.submits,
            "objects_created": self.created,
            "elements_max": self.elements_max,
            "allocations": self.allocations,
            "pass_ms": self.pass_ns.map(|p| p.map(|ns| ns as f64 / 1e6)),
        })
    }
}

fn print_header() {
    println!(
        "{:<17} {:<4} {:>5} | {:>6} {:>6} {:>6} {:>6} | {:>6} {:>6} {:>6} | {:>6} {:>6} | {:>6} | {:>5} {:>6} {:>4} {:>5}",
        "scenario", "fmt", "scale", "gpu50", "gpu95", "gpu99", "gpuMx", "cpu50", "cpu95", "cpuMx", "lat50", "lat95",
        "upl50", "draws", "Mpx", "chn", "drawn"
    );
}

fn print_row(r: &Measured) {
    let (gpu, cpu, lat) = (quantiles(&r.gpu_ns), quantiles(&r.cpu_ns()), quantiles(&r.latency_ns));
    println!(
        "{:<17} {:<4} {:>5} | {:>6.3} {:>6.3} {:>6.3} {:>6.3} | {:>6.3} {:>6.3} {:>6.3} | {:>6.3} {:>6.3} | {:>6.3} | {:>5.1} {:>6.2} {:>4.1} {:>5}",
        r.scenario,
        if r.hdr { "hdr" } else { "sdr" },
        r.scale,
        gpu.p50,
        gpu.p95,
        gpu.p99,
        gpu.max,
        cpu.p50,
        cpu.p95,
        cpu.max,
        lat.p50,
        lat.p95,
        quantiles(&r.upload_ns).p50,
        r.draws,
        r.megapixels,
        r.chains,
        r.drawn
    );
    if r.first_ns > 500_000 {
        println!(
            "{:<28}   first frame {:.2} ms (pipelines of the format, first uploads)",
            "",
            r.first_ns as f64 / 1e6
        );
    }
    if let Some(p) = r.pass_ns {
        println!(
            "{:<28}   passes mean ms: setup {:.3} clear {:.3} solid {:.3} texture {:.3} shadow {:.3} backdrop {:.3}",
            "",
            p[0] as f64 / 1e6,
            p[1] as f64 / 1e6,
            p[2] as f64 / 1e6,
            p[3] as f64 / 1e6,
            p[4] as f64 / 1e6,
            p[5] as f64 / 1e6
        );
    }
}

/// The heap allocations the calling thread has made (counted by the tests' allocator only).
fn allocations() -> u64 {
    #[cfg(test)]
    {
        tests::allocations_made()
    }
    #[cfg(not(test))]
    {
        0
    }
}

/// A point of the output.
fn pt(x: i32, y: i32) -> smithay::utils::Point<i32, Physical> {
    (x, y).into()
}

// ---- the environment ----------------------------------------------------------------------

/// The renderer and the output a scenario draws on.
struct Env {
    renderer: VulkanRenderer,
    gbm: GbmDevice<DrmDeviceFd>,
    size: Size<i32, Physical>,
    scale: f64,
    hdr: bool,
    /// The output's colour state.
    color: OutputColorState,
}

impl Env {
    /// The renderer on `node` (the first render node by default) and an output of 4K.
    fn open(node: Option<&str>) -> Result<(Env, PathBuf), Box<dyn Error>> {
        let path = match node {
            Some(node) => PathBuf::from(node),
            None => default_render_node().ok_or("no /dev/dri/renderD* node found")?,
        };
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&path)?;
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
        let gbm = GbmDevice::new(drm_fd)?;
        let renderer = create_renderer(&path)?;
        let env = Env {
            renderer,
            gbm,
            size: OUTPUT.into(),
            scale: 1.5,
            hdr: false,
            color: OutputColorState::SDR,
        };
        Ok((env, path))
    }

    /// Physical pixels of `logical` ones.
    fn px(&self, logical: f64) -> i32 {
        (logical * self.scale).round() as i32
    }

    /// A rectangle of logical coordinates in physical pixels.
    fn rect(&self, x: f64, y: f64, w: f64, h: f64) -> Rectangle<i32, Physical> {
        Rectangle::new((self.px(x), self.px(y)).into(), (self.px(w), self.px(h)).into())
    }

    /// The output in logical pixels.
    fn logical(&self) -> (f64, f64) {
        (f64::from(self.size.w) / self.scale, f64::from(self.size.h) / self.scale)
    }

    fn full(&self) -> Rectangle<i32, Physical> {
        Rectangle::from_size(self.size)
    }

    fn configure(&mut self, hdr: bool, scale: f64) {
        self.hdr = hdr;
        self.scale = scale;
        self.color = if hdr {
            OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22)
        } else {
            OutputColorState::SDR
        };
        self.renderer.set_output_color(self.color);
    }

    /// The format the output's frames are rendered in.
    fn target_format(&self) -> Fourcc {
        if self.hdr {
            Fourcc::Abgr16161616f
        } else if self.renderer.offscreen_formats().contains(&Fourcc::Xrgb8888) {
            Fourcc::Xrgb8888
        } else {
            Fourcc::Argb8888
        }
    }
}

/// Where a client's pixels live.
enum Backing {
    /// A GPU client's dma-buf (a game, a browser): rendered into by the client, sampled by us with
    /// the queue-family ownership transfers of a foreign buffer.
    Dmabuf(Dmabuf),
    /// A CPU client's pool (terminals, the bar): the compositor uploads the damage.
    Shm(Vec<u8>),
    /// A texture of the renderer's own (no dma-buf could be made).
    Texture,
}

/// A client's buffer.
struct Client {
    id: Id,
    texture: VulkanTexture,
    backing: Backing,
    size: Size<i32, BufferCoord>,
    damage: DamageBag<i32, BufferCoord>,
    /// The alpha of its content (premultiplied).
    alpha: f32,
}

impl Client {
    fn new(
        env: &mut Env,
        size: Size<i32, Physical>,
        fourcc: Fourcc,
        shm: bool,
        alpha: f32,
    ) -> Result<Client, Box<dyn Error>> {
        let size: Size<i32, BufferCoord> = (size.w, size.h).into();
        let (texture, backing) = if shm {
            let bytes = vec![0u8; size.w as usize * size.h as usize * 4];
            (
                env.renderer.import_memory(&bytes, fourcc, size, false)?,
                Backing::Shm(bytes),
            )
        } else if let Some(dmabuf) = allocate_dmabuf(env, size, fourcc) {
            (env.renderer.import_dmabuf(&dmabuf, None)?, Backing::Dmabuf(dmabuf))
        } else {
            (env.renderer.create_buffer(fourcc, size)?, Backing::Texture)
        };
        let mut client = Client {
            id: Id::new(),
            texture,
            backing,
            size,
            damage: DamageBag::new(8),
            alpha,
        };
        client.paint(env, Rectangle::from_size(size), 0)?;
        Ok(client)
    }

    /// Changes `region` of the content, as the client's next frame; the colour follows `phase`.
    /// Returns the CPU time of the compositor's upload (shm clients).
    fn paint(
        &mut self,
        env: &mut Env,
        region: Rectangle<i32, BufferCoord>,
        phase: u32,
    ) -> Result<Duration, Box<dyn Error>> {
        let shade = |k: u32| 0.15 + 0.7 * (((phase.wrapping_mul(7) + k * 37) % 100) as f32 / 100.0);
        let a = self.alpha;
        let color = Color32F::new(shade(1) * a, shade(2) * a, shade(3) * a, a);
        let rect = Rectangle::<i32, Physical>::new(
            (region.loc.x, region.loc.y).into(),
            (region.size.w, region.size.h).into(),
        );
        let size: Size<i32, Physical> = (self.size.w, self.size.h).into();
        let mut upload = Duration::ZERO;
        match &mut self.backing {
            Backing::Shm(pool) => {
                // The pool is the client's whole buffer; the damage is written into it.
                let stride = self.size.w as usize * 4;
                let b = |c: f32| (c * 255.0) as u8;
                let px = [b(color.b()), b(color.g()), b(color.r()), b(color.a())];
                for y in region.loc.y..region.loc.y + region.size.h {
                    let row = y as usize * stride + region.loc.x as usize * 4;
                    for chunk in pool[row..row + region.size.w as usize * 4].chunks_exact_mut(4) {
                        chunk.copy_from_slice(&px);
                    }
                }
                let started = Instant::now();
                env.renderer.update_memory(&self.texture, pool, region)?;
                upload = started.elapsed();
            }
            backing => {
                let sync = {
                    let mut target = match backing {
                        Backing::Dmabuf(dmabuf) => env.renderer.bind(dmabuf)?,
                        _ => env.renderer.bind(&mut self.texture)?,
                    };
                    let mut frame = env.renderer.render(&mut target, size, Transform::Normal)?;
                    frame.clear(color, &[rect])?;
                    // Some structure, so the pixels are not one flat value.
                    let bar = Rectangle::<i32, Physical>::new(
                        (rect.loc.x + rect.size.w / 4, rect.loc.y + rect.size.h / 4).into(),
                        (rect.size.w / 2, (rect.size.h / 8).max(1)).into(),
                    );
                    frame.clear(Color32F::new(0.9 * a, 0.9 * a, 0.9 * a, a), &[bar])?;
                    frame.finish()?
                };
                sync.wait().ok();
            }
        }
        self.damage.add([region]);
        Ok(upload)
    }

    fn element(&self, env: &Env, rect: Rectangle<i32, Physical>, opaque: bool) -> PhysicalTexture {
        PhysicalTexture::new(
            self.id.clone(),
            env.renderer.context_id(),
            self.texture.clone(),
            rect,
            opaque,
        )
        .with_damage(self.damage.snapshot())
    }
}

fn allocate_dmabuf(env: &mut Env, size: Size<i32, BufferCoord>, fourcc: Fourcc) -> Option<Dmabuf> {
    let renders = env.renderer.render_formats();
    let samples = env.renderer.dmabuf_formats();
    let modifiers: Vec<Modifier> = renders
        .iter()
        .filter(|f| f.code == fourcc && samples.iter().any(|s| s.code == fourcc && s.modifier == f.modifier))
        .map(|f| f.modifier)
        .collect();
    if modifiers.is_empty() {
        return None;
    }
    let mut allocator = GbmAllocator::new(env.gbm.clone(), GbmBufferFlags::RENDERING);
    let buffer = allocator
        .create_buffer(size.w as u32, size.h as u32, fourcc, &modifiers)
        .ok()?;
    smithay::backend::allocator::dmabuf::AsDmabuf::export(&buffer).ok()
}

// ---- scenes -------------------------------------------------------------------------------

/// Which render a list is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum For {
    Display,
    Capture,
}

/// One surface of a scene: a window, the bar, the wallpaper.
struct Layer {
    client: Client,
    rect: Rectangle<i32, Physical>,
    desc: ImageDescription,
    opaque: bool,
    radius: f32,
    shadow: bool,
    blur: Option<BlurJob>,
    shadow_id: Id,
}

/// The blur of one surface: the images, the plan and the state the display's element draws.
struct BlurJob {
    images: BlurImages,
    plan: BlurPlan,
    region: Rectangle<i32, Physical>,
    state: Rc<RefCell<BackdropState>>,
    id: Id,
    owner: Id,
    fresh: bool,
}

impl BlurJob {
    fn new(env: &mut Env, shape: Rectangle<i32, Physical>) -> Result<BlurJob, Box<dyn Error>> {
        let plan = BlurPlan::new(12.0, 3, env.scale);
        let region = plan
            .input_region(shape, env.full())
            .ok_or("blur region off the output")?;
        let images = env.renderer.blur_images(region.size, plan.levels)?;
        Ok(BlurJob {
            images,
            plan,
            region,
            state: Rc::new(RefCell::new(BackdropState::default())),
            id: Id::new(),
            owner: Id::new(),
            fresh: true,
        })
    }

    fn params() -> BlurParams {
        BlurParams {
            size: 12.0,
            passes: 3,
            noise: 0.0117,
            brightness: 0.8172,
            contrast: 0.8916,
            vibrancy: 0.1696,
            vibrancy_darkness: 0.0,
            xray: false,
            radius: None,
        }
    }

    /// Paints what is beneath into `S` (only `dirty`), runs the chain and publishes the picture:
    /// what the blur context does for a job.
    fn run(
        &mut self,
        env: &mut Env,
        shape: Rectangle<i32, Physical>,
        beneath: &[Layer],
        dirty: &[Rectangle<i32, Physical>],
    ) -> Result<(), Box<dyn Error>> {
        let region = self.region;
        let relative: Vec<Rectangle<i32, Physical>> = if self.fresh {
            vec![Rectangle::from_size(self.images.size())]
        } else {
            dirty
                .iter()
                .filter_map(|rect| rect.intersection(region))
                .map(|rect| Rectangle::new(rect.loc - region.loc, rect.size))
                .collect()
        };
        let alloc = self.images.size();
        env.renderer.set_output_color(blur::working_state(&env.color));
        let painted = (|| -> Result<(), Box<dyn Error>> {
            let mut target = env.renderer.bind(self.images.scene_mut())?;
            let mut frame = env.renderer.render(&mut target, alloc, Transform::Normal)?;
            frame.clear(Color32F::new(0.1, 0.1, 0.12, 1.0), &relative)?;
            for layer in beneath.iter().rev() {
                let Some(part) = layer.rect.intersection(region) else {
                    continue;
                };
                let src = Rectangle::<f64, BufferCoord>::new(
                    (
                        (part.loc.x - layer.rect.loc.x) as f64,
                        (part.loc.y - layer.rect.loc.y) as f64,
                    )
                        .into(),
                    (f64::from(part.size.w), f64::from(part.size.h)).into(),
                );
                let dst = Rectangle::new(part.loc - region.loc, part.size);
                let damage: Vec<_> = relative
                    .iter()
                    .filter_map(|rect| rect.intersection(dst))
                    .map(|rect| Rectangle::new(rect.loc - dst.loc, rect.size))
                    .collect();
                if damage.is_empty() {
                    continue;
                }
                frame.set_source_color(layer.desc);
                frame.render_texture_from_to(&layer.client.texture, src, dst, &damage, &[], Transform::Normal, 1.0)?;
            }
            let _ = frame.finish()?;
            Ok(())
        })();
        env.renderer.set_output_color(env.color);
        painted?;
        env.renderer.blur_chain(&self.images, &self.plan, region.size)?;
        let mut state = self.state.borrow_mut();
        let reach = self.plan.reach as i32;
        if self.fresh {
            state.reset_damage();
            state.add_damage([shape]);
        } else {
            let grown: Vec<_> = dirty
                .iter()
                .map(|rect| {
                    Rectangle::new(
                        rect.loc - pt(reach, reach),
                        (rect.size.w + 2 * reach, rect.size.h + 2 * reach).into(),
                    )
                })
                .filter_map(|rect| rect.intersection(shape))
                .collect();
            state.add_damage(grown);
        }
        state.publish(Some(self.images.backdrop().clone()), region.loc);
        self.fresh = false;
        Ok(())
    }
}

/// What changes from frame to frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    /// The topmost window changes completely (a game).
    Game,
    /// A video in the browser and a blinking cursor in a terminal.
    Typical,
    /// Every window changes completely, and the output is redrawn from scratch.
    Redraw,
    Cursor,
    Idle,
    /// The fullscreen video window changes completely.
    Video,
    /// The popup's hover highlight moves.
    Popup,
    /// Every window changes completely.
    Worst,
    /// The switcher's selection moves.
    Switcher,
    /// Four windows move through animation maps (scale, fade, slide), every frame.
    Animated,
}

struct Scene {
    activity: Activity,
    /// Front to back.
    layers: Vec<Layer>,
    /// The cursor, drawn over everything (composited), when the scenario has one.
    cursor: Option<Client>,
    /// Layers over the windows (the popup, the switcher's cards and thumbnails), front to back.
    overlay: Vec<Layer>,
    /// The switcher's dimming of the desktop.
    dim: Option<Id>,
    /// The switcher's selection frame.
    highlight: Id,
    /// Client changes of this frame, as (index into `layers`, output rectangle).
    changed: Vec<(usize, Rectangle<i32, Physical>)>,
    clear: Color32F,
    frame: usize,
    commit: CommitCounter,
}

#[allow(clippy::too_many_arguments)]
fn layer(
    env: &mut Env,
    rect: Rectangle<i32, Physical>,
    fourcc: Fourcc,
    shm: bool,
    alpha: f32,
    radius: f64,
    shadow: bool,
    blur: bool,
) -> Result<Layer, Box<dyn Error>> {
    let client = Client::new(env, rect.size, fourcc, shm, alpha)?;
    let blur = if blur { Some(BlurJob::new(env, rect)?) } else { None };
    Ok(Layer {
        client,
        rect,
        desc: ImageDescription::SDR_SRGB,
        opaque: alpha >= 1.0,
        radius: (radius * env.scale) as f32,
        shadow,
        blur,
        shadow_id: Id::new(),
    })
}

const XRGB: Fourcc = Fourcc::Xrgb8888;
const ARGB: Fourcc = Fourcc::Argb8888;
const FP16: Fourcc = Fourcc::Abgr16161616f;

impl Scene {
    fn empty(activity: Activity) -> Scene {
        Scene {
            activity,
            layers: Vec::new(),
            cursor: None,
            overlay: Vec::new(),
            dim: None,
            highlight: Id::new(),
            changed: Vec::new(),
            clear: Color32F::new(0.1, 0.1, 0.12, 1.0),
            frame: 0,
            commit: CommitCounter::default(),
        }
    }

    fn with_cursor(mut self, env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        self.cursor = Some(Client::new(env, (env.px(24.0), env.px(24.0)).into(), ARGB, true, 1.0)?);
        Ok(self)
    }

    fn bar(env: &mut Env, blur: bool) -> Result<Layer, Box<dyn Error>> {
        let (w, _) = env.logical();
        let rect = env.rect(8.0, 6.0, w - 16.0, 36.0);
        layer(env, rect, ARGB, true, 0.7, 12.0, true, blur)
    }

    /// Scenario a: the game in a window under the floating bar.
    fn game(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let (w, h) = env.logical();
        let mut scene = Scene::empty(Activity::Game);
        scene.clear = Color32F::BLACK;
        scene.layers.push(Scene::bar(env, true)?);
        let rect = env.rect(0.0, 48.0, w, h - 48.0);
        scene
            .layers
            .push(layer(env, rect, XRGB, false, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// Scenario k: a browser that paints into a shared-memory pool, a window of 2400x1522 pixels
    /// that changes completely every frame: its bytes are copied to the GPU each time.
    fn browser_shm(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let mut scene = Scene::empty(Activity::Game);
        scene.clear = Color32F::BLACK;
        scene.layers.push(Scene::bar(env, true)?);
        let rect = Rectangle::new((env.px(100.0), env.px(60.0)).into(), (2400, 1522).into());
        scene
            .layers
            .push(layer(env, rect, XRGB, true, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// The desktop of scenario b: the bar, six windows (two translucent kitty with blur), the
    /// wallpaper.
    fn desktop(env: &mut Env, activity: Activity, blur: bool) -> Result<Scene, Box<dyn Error>> {
        let (w, h) = env.logical();
        let mut scene = Scene::empty(activity);
        scene.layers.push(Scene::bar(env, blur)?);
        // x, y, width, height, shm, alpha, blurred
        let specs: [(f64, f64, f64, f64, bool, f32, bool); 6] = [
            (40.0, 90.0, 900.0, 700.0, true, 0.85, true),
            (520.0, 330.0, 900.0, 700.0, true, 0.85, true),
            (700.0, 110.0, 1400.0, 900.0, false, 1.0, false),
            (200.0, 420.0, 1000.0, 700.0, false, 1.0, false),
            (900.0, 520.0, 1200.0, 800.0, true, 1.0, false),
            (1500.0, 700.0, 800.0, 600.0, false, 1.0, false),
        ];
        for (x, y, ww, wh, shm, alpha, blurred) in specs {
            let rect = env.rect(x, y, ww.min(w - x), wh.min(h - y));
            let fourcc = if alpha < 1.0 { ARGB } else { XRGB };
            scene
                .layers
                .push(layer(env, rect, fourcc, shm, alpha, 12.0, true, blur && blurred)?);
        }
        let wall = env.full();
        scene
            .layers
            .push(layer(env, wall, XRGB, false, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// Scenario l: four windows with shadows, all animating (no blur: a blurred window is
    /// drawn without its backdrop meanwhile).
    fn animated(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let mut scene = Scene::empty(Activity::Animated);
        let specs: [(f64, f64, f64, f64); 4] = [
            (100.0, 100.0, 900.0, 700.0),
            (700.0, 200.0, 900.0, 700.0),
            (1300.0, 100.0, 900.0, 700.0),
            (300.0, 700.0, 1000.0, 700.0),
        ];
        for (x, y, w, h) in specs {
            let rect = env.rect(x, y, w, h);
            scene.layers.push(layer(env, rect, XRGB, false, 1.0, 12.0, true, false)?);
        }
        let wall = env.full();
        scene.layers.push(layer(env, wall, XRGB, false, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// Scenario e: a blurred window and the bar over a fullscreen video.
    fn blur_video(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let (w, h) = env.logical();
        let mut scene = Scene::empty(Activity::Video);
        scene.layers.push(Scene::bar(env, true)?);
        let rect = env.rect(w / 2.0 - 500.0, h / 2.0 - 350.0, 1000.0, 700.0);
        scene.layers.push(layer(env, rect, ARGB, true, 0.85, 12.0, true, true)?);
        let rect = env.rect(0.0, 48.0, w, h - 48.0);
        scene
            .layers
            .push(layer(env, rect, XRGB, false, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// Scenario f: HDR and SDR clients on one output.
    fn hdr_mix(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let mut scene = Scene::empty(Activity::Worst);
        scene.layers.push(Scene::bar(env, false)?);
        let pq = env.rect(60.0, 90.0, 1100.0, 620.0);
        let mut pq = layer(env, pq, FP16, false, 1.0, 12.0, true, false)?;
        pq.desc = ImageDescription::HDR_PQ_BT2020;
        scene.layers.push(pq);
        let scrgb = env.rect(700.0, 300.0, 1100.0, 620.0);
        let mut scrgb = layer(env, scrgb, FP16, false, 1.0, 12.0, true, false)?;
        scrgb.desc = ImageDescription::WINDOWS_SCRGB;
        scene.layers.push(scrgb);
        let sdr = env.rect(300.0, 600.0, 900.0, 600.0);
        scene.layers.push(layer(env, sdr, XRGB, false, 1.0, 12.0, true, false)?);
        let sdr = env.rect(1300.0, 150.0, 800.0, 500.0);
        scene.layers.push(layer(env, sdr, ARGB, true, 0.85, 12.0, true, false)?);
        let wall = env.full();
        scene
            .layers
            .push(layer(env, wall, XRGB, false, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// Scenario g: the desktop and a popup of the panel over it.
    fn popup(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let (w, _) = env.logical();
        let mut scene = Scene::desktop(env, Activity::Popup, true)?;
        let rect = env.rect(w - 420.0, 52.0, 360.0, 460.0);
        scene
            .overlay
            .push(layer(env, rect, ARGB, true, 0.95, 14.0, true, false)?);
        scene.with_cursor(env)
    }

    /// Scenario h: eight windows, each changing completely every frame.
    fn worst(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let (w, h) = env.logical();
        let mut scene = Scene::empty(Activity::Worst);
        for i in 0..8 {
            let (x, y) = (60.0 * i as f64, 40.0 * i as f64);
            let rect = env.rect(x, y + 40.0, (w - 500.0).max(800.0), (h - 400.0).max(600.0));
            let translucent = i < 3;
            scene.layers.push(layer(
                env,
                rect,
                if translucent { ARGB } else { XRGB },
                false,
                if translucent { 0.9 } else { 1.0 },
                12.0,
                true,
                false,
            )?);
        }
        let wall = env.full();
        scene
            .layers
            .push(layer(env, wall, XRGB, false, 1.0, 0.0, false, false)?);
        Ok(scene)
    }

    /// Scenario i: the switcher over the dimmed desktop.
    fn switcher(env: &mut Env) -> Result<Scene, Box<dyn Error>> {
        let (w, h) = env.logical();
        let mut scene = Scene::desktop(env, Activity::Switcher, true)?;
        scene.dim = Some(Id::new());
        let (cols, rows, cell_w, cell_h) = (5, 4, 340.0, 220.0);
        let (x0, y0) = ((w - cols as f64 * cell_w) / 2.0, (h - rows as f64 * cell_h) / 2.0);
        // Thumbnails are the switcher's offscreen textures; the card is under them.
        for i in 0..cols * rows {
            let (c, r) = ((i % cols) as f64, (i / cols) as f64);
            let rect = env.rect(
                x0 + c * cell_w + 12.0,
                y0 + r * cell_h + 12.0,
                cell_w - 24.0,
                cell_h - 24.0,
            );
            scene
                .overlay
                .push(layer(env, rect, XRGB, false, 1.0, 8.0, false, false)?);
        }
        let card = env.rect(
            x0 - 16.0,
            y0 - 16.0,
            cols as f64 * cell_w + 32.0,
            rows as f64 * cell_h + 32.0,
        );
        scene
            .overlay
            .push(layer(env, card, ARGB, true, 0.9, 20.0, true, false)?);
        Ok(scene)
    }

    /// Lets the clients draw their frame `frame`; returns the CPU time of the compositor's uploads.
    fn prepare(&mut self, env: &mut Env, frame: usize) -> Result<Duration, Box<dyn Error>> {
        self.frame = frame;
        self.changed.clear();
        let phase = frame as u32 + 1;
        let mut upload = Duration::ZERO;
        let buffer_rect = |rect: Rectangle<i32, Physical>| {
            Rectangle::<i32, BufferCoord>::from_size((rect.size.w, rect.size.h).into())
        };
        let count = self.layers.len();
        match self.activity {
            Activity::Game | Activity::Video => {
                // The game / the video: the last layer of these scenes.
                let index = count - 1;
                let rect = self.layers[index].rect;
                upload += self.layers[index].client.paint(env, buffer_rect(rect), phase)?;
                self.changed.push((index, rect));
            }
            Activity::Typical => {
                // The video in the browser (index 3) and the cursor of the second kitty (index 2).
                let browser = &mut self.layers[3];
                let region = Rectangle::<i32, BufferCoord>::new(
                    (env.px(500.0), env.px(40.0)).into(),
                    (env.px(640.0), env.px(360.0)).into(),
                );
                upload += browser.client.paint(env, region, phase)?;
                let rect = Rectangle::new(
                    browser.rect.loc + pt(region.loc.x, region.loc.y),
                    (region.size.w, region.size.h).into(),
                );
                self.changed.push((3, rect));
                let kitty = &mut self.layers[2];
                let region = Rectangle::<i32, BufferCoord>::new(
                    (env.px(120.0), env.px(200.0)).into(),
                    (env.px(10.0), env.px(20.0)).into(),
                );
                upload += kitty.client.paint(env, region, phase)?;
                let rect = Rectangle::new(
                    kitty.rect.loc + pt(region.loc.x, region.loc.y),
                    (region.size.w, region.size.h).into(),
                );
                self.changed.push((2, rect));
            }
            Activity::Redraw | Activity::Worst => {
                for index in 0..count {
                    let rect = self.layers[index].rect;
                    upload += self.layers[index].client.paint(env, buffer_rect(rect), phase)?;
                    self.changed.push((index, rect));
                }
            }
            Activity::Popup => {
                // The hover highlight of one row of the popup.
                let popup = &mut self.overlay[0];
                let row = (frame % 12) as f64;
                let region = Rectangle::<i32, BufferCoord>::new(
                    (env.px(10.0), env.px(10.0 + row * 36.0)).into(),
                    (env.px(340.0), env.px(32.0)).into(),
                );
                upload += popup.client.paint(env, region, phase)?;
                let rect = Rectangle::new(
                    popup.rect.loc + pt(region.loc.x, region.loc.y),
                    (region.size.w, region.size.h).into(),
                );
                // Over the windows: nothing beneath a blur changes.
                let _ = rect;
            }
            Activity::Cursor | Activity::Idle | Activity::Switcher | Activity::Animated => {}
        }
        Ok(upload)
    }

    /// The element list of the frame, front to back, running the blur jobs whose pictures went
    /// stale (display only: a capture session shares the display's).
    fn elements(
        &mut self,
        env: &mut Env,
        color: &OutputColorState,
        target: For,
    ) -> Result<Vec<SkarnRenderElement>, Box<dyn Error>> {
        let mut list: Vec<SkarnRenderElement> = Vec::new();
        if let Some(cursor) = &self.cursor {
            let (x, y) = if self.activity == Activity::Cursor {
                ((self.frame * 17 % 3600) as i32, (self.frame * 11 % 2000) as i32)
            } else {
                (env.px(1200.0) + (self.frame % 400) as i32, env.px(500.0))
            };
            let rect = Rectangle::new((x, y).into(), (cursor.size.w, cursor.size.h).into());
            let element = ColorManaged::new(cursor.element(env, rect, false), ImageDescription::SDR_SRGB, color);
            list.push(element.into());
        }
        let overlay = std::mem::take(&mut self.overlay);
        if self.activity == Activity::Switcher && overlay.len() > 1 {
            // The selection: a translucent tint over the thumbnail, in front of everything.
            let thumb = overlay[self.frame % (overlay.len() - 1)].rect;
            self.commit.increment();
            let tint = SolidColorRenderElement::new(
                self.highlight.clone(),
                thumb,
                self.commit,
                Color32F::new(0.1, 0.2, 0.4, 0.4),
                Kind::Unspecified,
            );
            list.push(ColorManaged::new(tint, ImageDescription::SDR_SRGB, color).into());
        }
        for item in &overlay {
            self.push_layer(env, color, target, item, &mut list);
        }
        self.overlay = overlay;
        if let Some(dim) = &self.dim {
            let element = SolidColorRenderElement::new(
                dim.clone(),
                env.full(),
                CommitCounter::default(),
                Color32F::new(0.0, 0.0, 0.0, 0.5),
                Kind::Unspecified,
            );
            list.push(ColorManaged::new(element, ImageDescription::SDR_SRGB, color).into());
        }
        let mut layers = std::mem::take(&mut self.layers);
        for index in 0..layers.len() {
            if target == For::Display && layers[index].blur.is_some() {
                self.refresh_blur(env, &mut layers, index)?;
            }
            let start = list.len();
            self.push_layer(env, color, target, &layers[index], &mut list);
            if self.activity == Activity::Animated {
                // Each window goes through its own map: open (scale + fade), close, slide, grow.
                let rect = layers[index].rect;
                let (w, h) = (f64::from(rect.size.w), f64::from(rect.size.h));
                let src = Rectangle::<f64, Physical>::new((f64::from(rect.loc.x), f64::from(rect.loc.y)).into(), (w, h).into());
                let t = ((self.frame + index * 7) % 30) as f64 / 30.0;
                let xf = match index % 4 {
                    0 => {
                        let s = 0.9 + 0.1 * t;
                        Xf::new(src, Rectangle::new((src.loc.x + w * (1.0 - s) / 2.0, src.loc.y + h * (1.0 - s) / 2.0).into(), (w * s, h * s).into()), t as f32)
                    }
                    1 => {
                        let s = 1.0 - 0.1 * t;
                        Xf::new(src, Rectangle::new((src.loc.x + w * (1.0 - s) / 2.0, src.loc.y + h * (1.0 - s) / 2.0).into(), (w * s, h * s).into()), (1.0 - t) as f32)
                    }
                    2 => Xf::shift(src, (-w * t, 0.0).into(), 1.0),
                    _ => Xf::new(src, Rectangle::new(src.loc, (w * (0.6 + 0.4 * t), h * (0.6 + 0.4 * t)).into()), 1.0),
                };
                let frame = self.frame;
                let wrapped: Vec<SkarnRenderElement> = list
                    .drain(start..)
                    .map(|element| SkarnRenderElement::Animated(AnimatedElement::new(Rc::new(element), xf, frame)))
                    .collect();
                list.extend(wrapped);
            }
        }
        self.layers = layers;
        Ok(list)
    }

    /// Brings the blurred picture of `layers[index]` up to date when something beneath changed.
    fn refresh_blur(&mut self, env: &mut Env, layers: &mut [Layer], index: usize) -> Result<(), Box<dyn Error>> {
        let (before, rest) = layers.split_at_mut(index + 1);
        let item = &mut before[index];
        let Some(mut job) = item.blur.take() else { return Ok(()) };
        let dirty: Vec<Rectangle<i32, Physical>> = self
            .changed
            .iter()
            .filter(|(changed, rect)| *changed > index && rect.overlaps(job.region))
            .map(|(_, rect)| *rect)
            .collect();
        if job.fresh || !dirty.is_empty() {
            job.run(env, item.rect, rest, &dirty)?;
        }
        item.blur = Some(job);
        Ok(())
    }

    fn push_layer(
        &self,
        env: &Env,
        color: &OutputColorState,
        target: For,
        item: &Layer,
        list: &mut Vec<SkarnRenderElement>,
    ) {
        let corner = Some(CornerClip::uniform(item.rect, item.radius));
        let window =
            ColorManaged::new(item.client.element(env, item.rect, item.opaque), item.desc, color).with_corner(corner);
        list.push(window.into());
        if target == For::Display {
            if let Some(job) = &item.blur {
                let request = BackdropRequest {
                    owner: job.owner.clone(),
                    shape: vec![item.rect],
                    params: BlurJob::params(),
                    alpha: 1.0,
                };
                let working = blur::working_state(&env.color).description;
                let element = BackdropElement::new(job.id.clone(), request, job.plan, working, job.state.clone());
                list.push(ColorManaged::new(element, working, color).with_corner(corner).into());
            }
        }
        if item.shadow {
            let sigma = 15.0 * env.scale as f32;
            let reach = ShadowParams::reach(sigma);
            let offset = env.px(8.0);
            let shifted = Rectangle::new(item.rect.loc + pt(0, offset), item.rect.size);
            let geometry = Rectangle::new(
                shifted.loc - pt(reach, reach),
                (shifted.size.w + 2 * reach, shifted.size.h + 2 * reach).into(),
            );
            let params = ShadowParams {
                rect: Rectangle::new((reach, reach).into(), shifted.size),
                radii: [item.radius; 4],
                sigma,
                color: Color32F::new(0.0, 0.0, 0.0, 0.45),
                hole: None,
            };
            let element = ShadowElement::new(item.shadow_id.clone(), CommitCounter::default(), geometry, params);
            list.push(ColorManaged::new(element, ImageDescription::SDR_SRGB, color).into());
        }
    }
}

/// The scene of a scenario.
fn build(env: &mut Env, name: &str) -> Result<Scene, Box<dyn Error>> {
    Ok(match name {
        "a-game-windowed" | "j-capture-a" => Scene::game(env)?,
        "k-browser-shm" => Scene::browser_shm(env)?,
        "b-desktop" => Scene::desktop(env, Activity::Typical, true)?.with_cursor(env)?,
        "b-desktop-full" => Scene::desktop(env, Activity::Redraw, true)?,
        "j-capture-b" => Scene::desktop(env, Activity::Typical, false)?.with_cursor(env)?,
        "c-cursor" => Scene::desktop(env, Activity::Cursor, true)?.with_cursor(env)?,
        "d-idle" => Scene::desktop(env, Activity::Idle, true)?,
        "e-blur-video" => Scene::blur_video(env)?,
        "f-hdr-mix" => Scene::hdr_mix(env)?,
        "g-popup" => Scene::popup(env)?,
        "h-worst" => Scene::worst(env)?,
        "i-switcher" => Scene::switcher(env)?,
        "l-animated" => Scene::animated(env)?,
        other => return Err(format!("no scenario {other}").into()),
    })
}

// ---- running ------------------------------------------------------------------------------

/// Renders `options.frames` frames of `name` and collects the figures.
fn run_scenario(env: &mut Env, name: &str, options: &Options) -> Result<Measured, Box<dyn Error>> {
    let mut scene = build(env, name)?;
    let format = env.target_format();
    let mut target = env.renderer.create_buffer(format, (env.size.w, env.size.h).into())?;
    let mut tracker = OutputDamageTracker::new(env.size, Scale::from(env.scale), Transform::Normal);
    // The capture session: an 8-bit sRGB buffer of the output and a tracker of its own.
    let capture = name.starts_with("j-");
    let mut capture_target = if capture {
        Some(
            env.renderer
                .create_buffer(Fourcc::Argb8888, (env.size.w, env.size.h).into())?,
        )
    } else {
        None
    };
    let mut capture_tracker = OutputDamageTracker::new(env.size, Scale::from(env.scale), Transform::Normal);
    let redraw = scene.activity == Activity::Redraw;
    let mut result = Measured {
        scenario: name.to_owned(),
        hdr: env.hdr,
        scale: env.scale,
        ..Measured::default()
    };
    let mut pass_sum = [0u64; 6];
    let mut pass_frames = 0u64;
    let (mut draws, mut pixels, mut chains) = (0u64, 0u64, 0u64);
    let mut age = 0usize;
    for frame in 0..options.warmup + options.frames {
        let measured = frame >= options.warmup;
        let upload = scene.prepare(env, frame)?;
        env.renderer.wait_timeline(env.renderer.last_submitted)?;
        let _ = env.renderer.take_gpu_samples();
        let _ = env.renderer.take_gpu_chains();
        let _ = env.renderer.take_stats();

        let (submits_before, created_before) = (env.renderer.last_submitted, env.renderer.objects_created());
        let started = Instant::now();
        let elements = scene.elements(env, &env.color.clone(), For::Display)?;
        let built = Instant::now();
        let element_count = elements.len();
        let allocations_before = allocations();
        let allocated;
        let drew = {
            let mut framebuffer = env.renderer.bind(&mut target)?;
            let output = tracker.render_output(
                &mut env.renderer,
                &mut framebuffer,
                if redraw { 0 } else { age },
                &elements,
                scene.clear,
            )?;
            let drew = output.damage.is_some();
            let rendered = Instant::now();
            allocated = allocations() - allocations_before;
            output.sync.wait().ok();
            (drew, rendered, Instant::now())
        };
        age = 1;
        let (drew, rendered, done) = drew;
        if frame == 0 {
            result.first_ns = (done - started).as_nanos() as u64;
        }
        drop(elements);

        let (submits, created) = (
            env.renderer.last_submitted - submits_before,
            env.renderer.objects_created() - created_before,
        );
        let samples = env.renderer.take_gpu_samples();
        let chain_times = env.renderer.take_gpu_chains();
        let stats = env.renderer.take_stats();
        let gpu: u64 = samples.iter().map(|s| s.total_ns).sum::<u64>() + chain_times.iter().sum::<u64>();

        if let Some(capture_target) = capture_target.as_mut() {
            // The capture pass: the scene again, in sRGB, into the session's buffer.
            env.renderer.set_output_color(OutputColorState::SDR);
            let list = scene.elements(env, &OutputColorState::SDR, For::Capture)?;
            let mut framebuffer = env.renderer.bind(capture_target)?;
            let output = capture_tracker.render_output(
                &mut env.renderer,
                &mut framebuffer,
                if frame == 0 { 0 } else { 1 },
                &list,
                scene.clear,
            )?;
            output.sync.wait().ok();
            drop(framebuffer);
            drop(list);
            env.renderer.set_output_color(env.color);
            let extra: u64 = env.renderer.take_gpu_samples().iter().map(|s| s.total_ns).sum();
            if measured {
                result.capture_ns.push(extra);
            }
        }

        if measured {
            if std::env::var("SKARN_BENCH_SLOW").is_ok() && (rendered - started) > Duration::from_micros(800) {
                eprintln!(
                    "slow frame {frame}: build {:?} render {:?} wait {:?}",
                    built - started,
                    rendered - built,
                    done - rendered
                );
            }
            result.frames += 1;
            result.submits += submits;
            result.created += created;
            result.elements_max = result.elements_max.max(element_count);
            result.allocations += allocated;
            result.drawn += usize::from(drew);
            result.gpu_ns.push(gpu);
            result.build_ns.push((built - started).as_nanos() as u64);
            result.render_ns.push((rendered - built).as_nanos() as u64);
            result.wait_ns.push((done - rendered).as_nanos() as u64);
            result.latency_ns.push((done - started).as_nanos() as u64);
            result.upload_ns.push(upload.as_nanos() as u64);
            let total = stats.total();
            draws += total.draws;
            pixels += total.area;
            chains += chain_times.len() as u64;
            if options.passes && !samples.is_empty() {
                // The display frame's split (the last sample: the frame after its scene passes).
                let mut sum = [0u64; 6];
                for s in &samples {
                    sum[0] += s.setup_ns;
                    for pass in 0..5 {
                        sum[pass + 1] += s.pass_ns[pass];
                    }
                }
                for (total, part) in pass_sum.iter_mut().zip(sum) {
                    *total += part;
                }
                pass_frames += 1;
            }
        }
    }
    let n = result.frames.max(1) as f64;
    result.draws = draws as f64 / n;
    result.megapixels = pixels as f64 / n / 1e6;
    result.chains = chains as f64 / n;
    if pass_frames > 0 {
        result.pass_ns = Some(pass_sum.map(|ns| ns / pass_frames));
    }
    Ok(result)
}

// ---- budgets ------------------------------------------------------------------------------

/// `tests/perf/budgets.toml`: the 95th percentiles a scenario must stay under.
#[derive(Debug, Deserialize)]
struct Budgets {
    budget: std::collections::BTreeMap<String, Budget>,
}

#[derive(Debug, Deserialize)]
struct Budget {
    gpu_p95_ms: Option<f64>,
    cpu_p95_ms: Option<f64>,
    latency_p95_ms: Option<f64>,
}

/// The lines naming budgets the results break; empty when all hold.
fn violations(results: &[Measured], budgets: &Budgets) -> Vec<String> {
    // `SKARN_PERF_SLACK=3` for a GPU or CPU slower than the reference machine's.
    let slack = std::env::var("SKARN_PERF_SLACK")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|slack| *slack > 0.0)
        .unwrap_or(1.0);
    let mut lines = Vec::new();
    for result in results {
        let Some(budget) = budgets.budget.get(&result.key()) else {
            continue;
        };
        let checks = [
            ("gpu", quantiles(&result.gpu_ns).p95, budget.gpu_p95_ms),
            ("cpu", quantiles(&result.cpu_ns()).p95, budget.cpu_p95_ms),
            ("latency", quantiles(&result.latency_ns).p95, budget.latency_p95_ms),
        ];
        for (what, got, limit) in checks {
            if let Some(limit) = limit.map(|limit| limit * slack).filter(|limit| got > *limit) {
                lines.push(format!(
                    "{}: {what} p95 {got:.3} ms is over the budget of {limit:.3} ms",
                    result.key()
                ));
            }
        }
    }
    lines
}

/// `skarn --bench-renderer`.
/// The load of `--hog`: 4K blur chains (six passes, a 128 px radius) submitted one after the other
/// for `seconds`, with no wait for any of them but the ring of frame slots filling up. Prints how
/// many it got through: the share of the GPU the process had.
fn hog(env: &mut Env, seconds: f64) -> Result<(), Box<dyn Error>> {
    env.configure(true, 1.5);
    env.renderer.set_gpu_timing(GpuTiming::Off);
    let plan = BlurPlan::new(128.0, 6, env.scale);
    let region = plan.input_region(env.full(), env.full()).ok_or("blur region off the output")?;
    let mut images = env.renderer.blur_images(region.size, plan.levels)?;
    env.renderer.set_output_color(blur::working_state(&env.color));
    {
        let mut target = env.renderer.bind(images.scene_mut())?;
        let mut frame = env.renderer.render(&mut target, region.size, Transform::Normal)?;
        frame.clear(Color32F::new(0.1, 0.1, 0.12, 1.0), &[Rectangle::from_size(region.size)])?;
        let _ = frame.finish()?;
    }
    println!("hog: 4K blur chains of {}x{}, {} levels, for {seconds} s", region.size.w, region.size.h, plan.levels);
    let start = Instant::now();
    let mut chains = 0u64;
    while start.elapsed().as_secs_f64() < seconds {
        env.renderer.blur_chain(&images, &plan, region.size)?;
        chains += 1;
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!("hog: {chains} chains in {elapsed:.1} s = {:.0} per second", chains as f64 / elapsed);
    Ok(())
}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let Some(options) = parse(args)? else {
        return Ok(());
    };
    let (mut env, path) = Env::open(options.node.as_deref())?;
    if let Some(seconds) = options.hog {
        return hog(&mut env, seconds);
    }
    env.renderer.set_gpu_timing(match (options.cpu_only, options.passes) {
        (true, _) => GpuTiming::Off,
        (false, true) => GpuTiming::Passes,
        (false, false) => GpuTiming::Total,
    });
    println!(
        "renderer benchmark on {} ({}), queue priority {}",
        env.renderer.device_name(),
        path.display(),
        env.renderer.global_priority()
    );
    println!(
        "{} frames after {} of warm-up, one frame at a time; ms per frame (gpu: everything the compositor submitted; cpu: build + render; lat: build + render + wait)",
        options.frames, options.warmup
    );
    let mut results = Vec::new();
    print_header();
    for &scale in &options.scales {
        for &hdr in &options.formats {
            for name in &options.scenarios {
                env.configure(hdr, scale);
                let result = run_scenario(&mut env, name, &options)?;
                print_row(&result);
                if !result.capture_ns.is_empty() {
                    let q = quantiles(&result.capture_ns);
                    println!(
                        "{:<28}   capture pass added: p50 {:.3} p95 {:.3} p99 {:.3} max {:.3} ms",
                        "", q.p50, q.p95, q.p99, q.max
                    );
                }
                results.push(result);
            }
        }
    }
    if let Some(path) = &options.json {
        let rows: Vec<_> = results.iter().map(Measured::json).collect();
        let doc = serde_json::json!({"device": env.renderer.device_name(), "frames": options.frames, "results": rows});
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
    }
    if let Some(path) = &options.check {
        let budgets: Budgets = toml::from_str(&std::fs::read_to_string(path)?)?;
        let broken = violations(&results, &budgets);
        for line in &broken {
            eprintln!("BUDGET {line}");
        }
        if !broken.is_empty() {
            return Err(format!("{} budget(s) broken", broken.len()).into());
        }
        println!("all budgets of {} hold", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    }

    /// The system allocator, counting the allocations of each thread: what a frame costs the heap.
    struct Counting;

    // SAFETY: every call is the system allocator's; the counter is a plain thread-local cell.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|count| count.set(count.get() + 1));
            System.alloc(layout)
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            System.dealloc(ptr, layout)
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            ALLOCATIONS.with(|count| count.set(count.get() + 1));
            System.realloc(ptr, layout, new_size)
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    pub(super) fn allocations_made() -> u64 {
        ALLOCATIONS.with(Cell::get)
    }

    /// Options for a short run of the tests: no output.
    fn quick(frames: usize) -> Options {
        Options {
            scenarios: Vec::new(),
            frames,
            warmup: 40,
            scales: vec![1.5],
            formats: vec![true],
            passes: false,
            cpu_only: false,
            json: None,
            check: None,
            node: None,
            hog: None,
        }
    }

    fn measure(name: &str, hdr: bool, frames: usize) -> Measured {
        let (mut env, _) = Env::open(None).expect("a Vulkan device on a render node");
        env.renderer.set_gpu_timing(GpuTiming::Total);
        env.configure(hdr, 1.5);
        run_scenario(&mut env, name, &quick(frames)).expect("the scenario runs")
    }

    #[test]
    fn an_idle_frame_draws_nothing_and_submits_nothing() {
        for hdr in [true, false] {
            let result = measure("d-idle", hdr, 30);
            assert_eq!(result.drawn, 0, "an idle frame had damage");
            assert_eq!(result.submits, 0, "an idle frame reached the GPU");
            assert_eq!(result.created, 0, "an idle frame created Vulkan objects");
            assert_eq!(result.draws, 0.0);
        }
    }

    #[test]
    fn a_cursor_only_frame_is_a_few_small_quads_in_one_submit() {
        let result = measure("c-cursor", true, 60);
        assert_eq!(result.drawn, result.frames);
        // One submit per frame: the frame; nothing else (no scene pass, no chain, no upload).
        assert_eq!(
            result.submits, result.frames as u64,
            "more than the frame itself was submitted"
        );
        assert_eq!(result.chains, 0.0, "a blur chain ran for a cursor");
        // The old and the new place of a 24 px pointer, redrawn through the windows under them:
        // a handful of quads covering a tiny part of the output.
        assert!(result.draws <= 24.0, "{} draws for a cursor", result.draws);
        assert!(result.megapixels < 0.02, "{} Mpx for a cursor", result.megapixels);
    }

    #[test]
    fn steady_state_frames_create_no_vulkan_objects() {
        // A typical desktop frame (shm uploads, a dma-buf client, two blur chains) and a game.
        for name in ["b-desktop", "a-game-windowed", "g-popup"] {
            let result = measure(name, true, 60);
            assert_eq!(result.created, 0, "{name} created Vulkan objects in steady state");
        }
    }

    #[test]
    fn the_element_lists_stay_bounded() {
        // The padding grows the lists to a size that only increases; the desktop of six windows,
        // a bar and a pointer must not need more than a few dozen elements.
        let result = measure("b-desktop", false, 30);
        assert!(result.elements_max <= 40, "{} elements", result.elements_max);
        let result = measure("i-switcher", false, 30);
        assert!(result.elements_max <= 80, "{} elements", result.elements_max);
    }

    #[test]
    fn a_frame_allocates_on_the_heap_a_bounded_number_of_times() {
        // The damage tracker and the renderer, per frame (the scene's own element list is not counted).
        for (name, bound) in [("d-idle", 20.0), ("c-cursor", 40.0), ("b-desktop", 80.0)] {
            let result = measure(name, true, 40);
            let per_frame = result.allocations as f64 / result.frames as f64;
            eprintln!("{name}: {per_frame:.1} heap allocations a frame");
            assert!(per_frame <= bound, "{name}: {per_frame} allocations a frame");
        }
    }

    #[test]
    fn a_blurred_desktop_runs_two_chains_per_typical_frame_and_no_more() {
        let result = measure("b-desktop", true, 60);
        assert!(result.chains <= 2.0 + 1e-9, "{} chains per frame", result.chains);
    }

    #[test]
    fn the_budgets_file_names_scenarios_that_exist() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/perf/budgets.toml"))
            .expect("tests/perf/budgets.toml");
        let budgets: Budgets = toml::from_str(&text).expect("a valid budgets file");
        assert!(!budgets.budget.is_empty());
        for key in budgets.budget.keys() {
            let parts: Vec<&str> = key.split('/').collect();
            assert_eq!(parts.len(), 3, "{key}: scenario/format/scale");
            assert!(
                SCENARIOS.iter().any(|(name, _)| *name == parts[0]),
                "{key}: no such scenario"
            );
            assert!(matches!(parts[1], "hdr" | "sdr"), "{key}: format");
            assert!(parts[2].parse::<f64>().is_ok(), "{key}: scale");
        }
    }

    /// `cargo test --release -- --ignored perf_`: every scenario of the budgets file against its
    /// 95th percentiles. Budgets are generous (several times the numbers of the reference GPU), so
    /// only a real regression, not a busy machine, breaks them.
    #[test]
    #[ignore = "timing: run with --release -- --ignored perf_"]
    fn perf_scenarios_stay_inside_their_budgets() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/perf/budgets.toml")).unwrap();
        let budgets: Budgets = toml::from_str(&text).unwrap();
        let (mut env, _) = Env::open(None).expect("a Vulkan device on a render node");
        env.renderer.set_gpu_timing(GpuTiming::Total);
        let options = quick(300);
        let mut results = Vec::new();
        for key in budgets.budget.keys() {
            let parts: Vec<&str> = key.split('/').collect();
            env.configure(parts[1] == "hdr", parts[2].parse().unwrap());
            results.push(run_scenario(&mut env, parts[0], &options).unwrap());
        }
        let broken = violations(&results, &budgets);
        assert!(broken.is_empty(), "{}", broken.join("\n"));
    }
}
