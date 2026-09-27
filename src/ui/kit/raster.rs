//! The `skarn-ui-raster` thread (02 §2.2, §5.3, §10.4; contract §1.1): the work the kit's
//! painters would otherwise do on the compositor's thread that blocks on the file system or
//! takes longer than a frame can spare — theme icon lookups and their decoding, bundled SVGs
//! rasterised at a slot's size, box-filter downscales of helper images drawn far below their
//! size, and the local time offsets (`chrono`'s `Local` stats `/etc/localtime`).
//!
//! The thread is lazy and cheap: it is spawned by the first job ([`Raster::submit`]), runs at
//! nice +5 so it never competes with the compositor, takes its jobs from an unbounded queue (the
//! main thread never waits to hand one over) and hands its results to a sink, which in Skarn is a
//! calloop channel (`Skarn::enable_ui_raster`). It is never joined: dropping the handle closes
//! the queue and it ends after the job it is on. A job that panics answers with nothing (a miss),
//! so its requester is never left waiting.
//!
//! Requests are deduplicated while they are in flight ([`Raster`] keeps their [`PendingKey`]s),
//! so a painter that finds an icon still pending on every frame asks for it once.
//!
//! Without a sink (the previews, the unit tests), or once the thread could not start or died,
//! nothing is queued and the callers fall back to doing the work where they are, as S1 did, so
//! those stay deterministic ([`Raster::usable`]).

use std::{
    collections::HashSet,
    io,
    panic::AssertUnwindSafe,
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc,
    },
};

use tracing::warn;

use super::image::{Fit, ImageKey, Pixels};
use crate::decor::{
    icons::{self, SvgFit},
    Image,
};

/// The thread's name, which the tests look for.
pub const THREAD_NAME: &str = "skarn-ui-raster";

/// The thread's niceness, relative to Skarn's.
const NICE: i32 = 5;

/// A theme icon larger than this many times its slot is scaled down on the thread, so the GPU
/// always samples it about 1:1 (02 §5.3).
const ICON_DOWNSCALE_OVER: f64 = 1.5;

/// One piece of work for the thread.
#[derive(Debug)]
pub enum RasterJob {
    /// Look up and decode the icon `name` (a theme name or an absolute path) for `px` pixels in
    /// `theme`. `epoch` is the icon cache the answer is for ([`RasterDone::Icon`]).
    Icon {
        name: String,
        px: u32,
        theme: String,
        epoch: u64,
    },
    /// Rasterise a bundled SVG at `size` pixels, fitted as `fit` says.
    Svg {
        key: ImageKey,
        bytes: &'static [u8],
        size: (u32, u32),
        fit: Fit,
    },
    /// Scale a picture of `width` x `height` pixels (rows `stride` bytes apart) down to `to` with
    /// a box filter.
    Downscale {
        key: ImageKey,
        pixels: Pixels,
        width: u32,
        height: u32,
        stride: u32,
        to: (u32, u32),
    },
    /// The local time zone's offsets from UTC at each of these Unix times (seconds).
    LocalOffsets { at: Vec<i64> },
}

/// What the thread answers, one per job.
#[derive(Debug)]
pub enum RasterDone {
    /// `None`: the icon does not exist or cannot be decoded (a real miss, cached as one).
    Icon {
        name: String,
        px: u32,
        epoch: u64,
        image: Option<Arc<Image>>,
    },
    Svg {
        key: ImageKey,
        size: (u32, u32),
        fit: Fit,
        image: Option<Arc<Image>>,
    },
    Downscale {
        key: ImageKey,
        to: (u32, u32),
        image: Option<Arc<Image>>,
    },
    /// (Unix time, seconds east of UTC), for every time asked about that the zone could answer.
    LocalOffsets(Vec<(i64, i32)>),
}

/// What a request is, for deduplicating the ones in flight.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PendingKey {
    Icon { name: String, px: u32, epoch: u64 },
    Svg { key: ImageKey, size: (u32, u32), fit: Fit },
    Downscale { key: ImageKey, to: (u32, u32) },
    LocalOffsets,
}

impl RasterJob {
    /// The request this job answers.
    fn pending_key(&self) -> PendingKey {
        match self {
            RasterJob::Icon { name, px, epoch, .. } => PendingKey::Icon {
                name: name.clone(),
                px: *px,
                epoch: *epoch,
            },
            RasterJob::Svg { key, size, fit, .. } => PendingKey::Svg {
                key: *key,
                size: *size,
                fit: *fit,
            },
            RasterJob::Downscale { key, to, .. } => PendingKey::Downscale { key: *key, to: *to },
            RasterJob::LocalOffsets { .. } => PendingKey::LocalOffsets,
        }
    }

    /// The answer of a job that failed (panicked): nothing.
    fn nothing(key: PendingKey) -> RasterDone {
        match key {
            PendingKey::Icon { name, px, epoch } => RasterDone::Icon {
                name,
                px,
                epoch,
                image: None,
            },
            PendingKey::Svg { key, size, fit } => RasterDone::Svg {
                key,
                size,
                fit,
                image: None,
            },
            PendingKey::Downscale { key, to } => RasterDone::Downscale { key, to, image: None },
            PendingKey::LocalOffsets => RasterDone::LocalOffsets(Vec::new()),
        }
    }
}

impl RasterDone {
    /// The request this answers.
    pub fn pending_key(&self) -> PendingKey {
        match self {
            RasterDone::Icon { name, px, epoch, .. } => PendingKey::Icon {
                name: name.clone(),
                px: *px,
                epoch: *epoch,
            },
            RasterDone::Svg { key, size, fit, .. } => PendingKey::Svg {
                key: *key,
                size: *size,
                fit: *fit,
            },
            RasterDone::Downscale { key, to, .. } => PendingKey::Downscale { key: *key, to: *to },
            RasterDone::LocalOffsets(_) => PendingKey::LocalOffsets,
        }
    }
}

/// What a painter finds when it asks for something the thread makes (an icon, an SVG).
#[derive(Clone, Debug)]
pub enum Lookup {
    Ready(Arc<Image>),
    /// Asked for: it arrives in a later frame (the slot stays empty meanwhile, and the lookup is
    /// made again next time, never cached as a miss).
    Pending,
    /// There is none (a real miss, cached as one).
    Missing,
}

/// Where the thread's answers go (in Skarn, a calloop channel into the main loop).
pub type Sink = Box<dyn FnMut(RasterDone) + Send>;

/// The running thread: its job queue.
#[derive(Debug)]
struct Worker {
    jobs: Sender<RasterJob>,
}

impl Worker {
    /// Spawns the thread, which hands its answers to `sink`.
    fn spawn(sink: Sink) -> io::Result<Worker> {
        let (jobs, queue) = mpsc::channel();
        std::thread::Builder::new()
            .name(THREAD_NAME.into())
            .spawn(move || body(queue, sink))?;
        Ok(Worker { jobs })
    }
}

/// The thread: one job at a time, in order, until the queue closes.
fn body(queue: Receiver<RasterJob>, mut sink: Sink) {
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    // SAFETY: setpriority on this thread's own id (Linux keeps a niceness per thread).
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, NICE) } != 0 {
        warn!(
            "cannot lower the UI raster thread's priority: {}",
            io::Error::last_os_error()
        );
    }
    while let Ok(job) = queue.recv() {
        let key = job.pending_key();
        let done = std::panic::catch_unwind(AssertUnwindSafe(|| run(job))).unwrap_or_else(|_| {
            warn!(?key, "a UI raster job failed");
            RasterJob::nothing(key)
        });
        sink(done);
    }
}

/// The thread's state, as the main thread sees it.
enum State {
    /// No sink: every caller does its work itself (previews, unit tests).
    Off,
    /// A sink, and no thread until the first job.
    Ready(Sink),
    Running(Worker),
    /// The thread could not start, or died: the callers do their work themselves from now on.
    Failed,
}

/// The main thread's handle on `skarn-ui-raster`: starts it on demand, queues jobs without ever
/// waiting, and remembers what is in flight.
pub struct Raster {
    state: State,
    pending: HashSet<PendingKey>,
}

impl Default for Raster {
    fn default() -> Raster {
        Raster {
            state: State::Off,
            pending: HashSet::new(),
        }
    }
}

impl std::fmt::Debug for Raster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.state {
            State::Off => "off",
            State::Ready(_) => "ready",
            State::Running(_) => "running",
            State::Failed => "failed",
        };
        f.debug_struct("Raster")
            .field("state", &state)
            .field("pending", &self.pending.len())
            .finish()
    }
}

/// What [`Raster::submit`] did with a job.
#[derive(Debug)]
pub enum Submitted {
    /// Queued: its answer comes through the sink.
    Queued,
    /// The same request is in flight already.
    InFlight,
    /// There is no thread to run it (see [`Raster::usable`]): the caller runs it itself, with
    /// [`run`].
    Unavailable(RasterJob),
}

impl Raster {
    /// From now on jobs go to the thread, started by the first one, which answers through
    /// `sink`.
    pub fn enable(&mut self, sink: Sink) {
        if matches!(self.state, State::Off) {
            self.state = State::Ready(sink);
        }
    }

    /// Whether jobs go to the thread: false without a sink, and once it failed.
    pub fn usable(&self) -> bool {
        matches!(self.state, State::Ready(_) | State::Running(_))
    }

    /// Whether the request `key` is in flight.
    pub fn in_flight(&self, key: &PendingKey) -> bool {
        self.pending.contains(key)
    }

    /// Hands `job` to the thread, starting it if need be; never waits.
    pub fn submit(&mut self, job: RasterJob) -> Submitted {
        let key = job.pending_key();
        if self.pending.contains(&key) && self.usable() {
            return Submitted::InFlight;
        }
        if let State::Ready(_) = self.state {
            let State::Ready(sink) = std::mem::replace(&mut self.state, State::Failed) else {
                unreachable!()
            };
            match Worker::spawn(sink) {
                Ok(worker) => self.state = State::Running(worker),
                Err(err) => warn!("cannot start the UI raster thread ({err}); icons are looked up on the main thread"),
            }
        }
        let State::Running(worker) = &self.state else {
            return Submitted::Unavailable(job);
        };
        match worker.jobs.send(job) {
            Ok(()) => {
                self.pending.insert(key);
                Submitted::Queued
            }
            Err(mpsc::SendError(job)) => {
                warn!("the UI raster thread is gone; icons are looked up on the main thread from now on");
                self.state = State::Failed;
                self.pending.clear();
                Submitted::Unavailable(job)
            }
        }
    }

    /// The thread answered `done`: its request is no longer in flight.
    pub fn answered(&mut self, done: &RasterDone) {
        self.pending.remove(&done.pending_key());
    }

    /// Forgets every icon request in flight for another epoch than `epoch` (the icon cache was
    /// dropped: their answers will be thrown away, and a new lookup must not wait for them).
    pub fn forget_icons_before(&mut self, epoch: u64) {
        self.pending
            .retain(|key| !matches!(key, PendingKey::Icon { epoch: e, .. } if *e != epoch));
    }
}

/// Does `job` where it is called: on the thread, or on the caller's when there is none.
pub fn run(job: RasterJob) -> RasterDone {
    match job {
        RasterJob::Icon { name, px, theme, epoch } => {
            let image = load_icon(&name, px, &theme).map(Arc::new);
            RasterDone::Icon { name, px, epoch, image }
        }
        RasterJob::Svg { key, bytes, size, fit } => {
            let image = match icons::render_svg_fit(bytes, size.0, size.1, svg_fit(fit)) {
                Ok(image) => Some(Arc::new(image)),
                Err(err) => {
                    warn!(?key, err, "cannot rasterise a bundled SVG");
                    None
                }
            };
            RasterDone::Svg { key, size, fit, image }
        }
        RasterJob::Downscale {
            key,
            pixels,
            width,
            height,
            stride,
            to,
        } => {
            let image = box_downscale(pixels.bytes(), width, height, stride as usize, to.0, to.1).map(Arc::new);
            RasterDone::Downscale { key, to, image }
        }
        RasterJob::LocalOffsets { at } => RasterDone::LocalOffsets(local_offsets(&at)),
    }
}

/// The kit's fit as the SVG rasteriser's.
fn svg_fit(fit: Fit) -> SvgFit {
    match fit {
        Fit::Cover => SvgFit::Cover,
        Fit::Contain => SvgFit::Contain,
        Fit::Stretch => SvgFit::Stretch,
    }
}

/// The icon `name` for `px` pixels in `theme`, decoded, and scaled down on the CPU when it is
/// more than [`ICON_DOWNSCALE_OVER`] times the slot (a 256 px PNG for a 24 px slot), so the GPU
/// samples it about 1:1. Blocks on the file system.
pub fn load_icon(name: &str, px: u32, theme: &str) -> Option<Image> {
    let image = icons::find_icon(name, px, theme).and_then(|path| icons::load_file(&path, px))?;
    let limit = f64::from(px.max(1)) * ICON_DOWNSCALE_OVER;
    if f64::from(image.width.max(image.height)) <= limit {
        return Some(image);
    }
    let fit = f64::from(px.max(1)) / f64::from(image.width.max(image.height));
    let to = |len: u32| ((f64::from(len) * fit).round() as u32).max(1);
    box_downscale(
        &image.pixels,
        image.width,
        image.height,
        image.width as usize * 4,
        to(image.width),
        to(image.height),
    )
    .or(Some(image))
}

/// `width` x `height` premultiplied pixels (rows `stride` bytes apart) scaled down to
/// `to_width` x `to_height` with a box filter: every pixel of the result is the mean of the
/// block of source pixels it covers, which is what a downscale by any factor needs to show no
/// aliasing (a texture without mipmaps aliases once drawn below half its size, 02 §5.2).
/// Premultiplied pixels average correctly, alpha included. `None` when the sizes do not make
/// sense (a result larger than the source, or pixels missing).
pub fn box_downscale(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    to_width: u32,
    to_height: u32,
) -> Option<Image> {
    let (w, h, tw, th) = (width as usize, height as usize, to_width as usize, to_height as usize);
    if tw == 0 || th == 0 || tw > w || th > h || stride < w * 4 || pixels.len() < (h - 1) * stride + w * 4 {
        return None;
    }
    // The source columns and rows each target pixel covers: [start, end), never empty.
    let span = |t: usize, from: usize, to: usize| (t * from / to, ((t + 1) * from / to).max(t * from / to + 1));
    let columns: Vec<(usize, usize)> = (0..tw).map(|x| span(x, w, tw)).collect();
    let mut out = Image::new(to_width, to_height);
    let mut sums = vec![[0u32; 4]; tw];
    for ty in 0..th {
        let (y0, y1) = span(ty, h, th);
        sums.iter_mut().for_each(|sum| *sum = [0; 4]);
        for y in y0..y1 {
            let row = &pixels[y * stride..y * stride + w * 4];
            for (sum, &(x0, x1)) in sums.iter_mut().zip(&columns) {
                for pixel in row[x0 * 4..x1 * 4].chunks_exact(4) {
                    for (s, &c) in sum.iter_mut().zip(pixel) {
                        *s += u32::from(c);
                    }
                }
            }
        }
        let rows = (y1 - y0) as u32;
        for (tx, (sum, &(x0, x1))) in sums.iter().zip(&columns).enumerate() {
            let count = rows * (x1 - x0) as u32;
            let at = out.offset(tx as u32, ty as u32);
            for (o, s) in out.pixels[at..at + 4].iter_mut().zip(sum) {
                *o = ((s + count / 2) / count) as u8;
            }
        }
    }
    Some(out)
}

/// The local time zone's offset from UTC at each Unix time of `at` (02 §10.4). Reads
/// `/etc/localtime` (through `chrono`), so it runs on the thread.
pub fn local_offsets(at: &[i64]) -> Vec<(i64, i32)> {
    use chrono::{DateTime, Offset, TimeZone};
    at.iter()
        .filter_map(|&unix_s| {
            let utc = DateTime::from_timestamp(unix_s, 0)?.naive_utc();
            let offset = chrono::Local.offset_from_utc_datetime(&utc).fix().local_minus_utc();
            Some((unix_s, offset))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A `w` x `h` image whose every pixel is `pixel` (B, G, R, A).
    fn solid(w: u32, h: u32, pixel: [u8; 4]) -> Image {
        let mut image = Image::new(w, h);
        for p in image.pixels.chunks_exact_mut(4) {
            p.copy_from_slice(&pixel);
        }
        image
    }

    #[test]
    fn a_box_filter_averages_premultiplied_blocks() {
        // 4 x 2 → 2 x 1: each target pixel is the mean of a 2 x 2 block.
        let mut image = Image::new(4, 2);
        let block = |x: u32| if x < 2 { [200, 100, 0, 200] } else { [0, 0, 0, 0] };
        for y in 0..2 {
            for x in 0..4 {
                let at = image.offset(x, y);
                image.pixels[at..at + 4].copy_from_slice(&block(x));
            }
        }
        let out = box_downscale(&image.pixels, 4, 2, 16, 2, 1).unwrap();
        assert_eq!(out.pixels, vec![200, 100, 0, 200, 0, 0, 0, 0]);

        // Half transparent over half opaque: premultiplied means stay premultiplied.
        let mut image = solid(2, 1, [255, 255, 255, 255]);
        image.pixels[4..8].copy_from_slice(&[0, 0, 0, 0]);
        let out = box_downscale(&image.pixels, 2, 1, 8, 1, 1).unwrap();
        assert_eq!(out.pixels, vec![128, 128, 128, 128]);

        // A padded stride is skipped; a factor that does not divide still covers everything.
        let mut padded = vec![9u8; 7 * 3 * 4 + 3 * 8];
        for y in 0..3 {
            padded[y * 36..y * 36 + 28].copy_from_slice(&[10, 20, 30, 255].repeat(7));
        }
        let out = box_downscale(&padded, 7, 3, 36, 3, 2).unwrap();
        assert!(
            out.pixels.chunks_exact(4).all(|p| p == [10, 20, 30, 255]),
            "{:?}",
            out.pixels
        );

        // Nothing larger than the source, nothing from too few bytes.
        assert!(box_downscale(&image.pixels, 2, 1, 8, 3, 1).is_none());
        assert!(box_downscale(&image.pixels[..4], 2, 1, 8, 1, 1).is_none());
        assert!(
            box_downscale(&image.pixels, 2, 1, 4, 1, 1).is_none(),
            "a stride shorter than a row"
        );
    }

    #[test]
    fn svgs_are_rasterised_at_the_slot_with_their_fit() {
        // A 2:1 drawing, one colour.
        static SVG: &[u8] =
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="#ff0000"/></svg>"##;
        let key = ImageKey::bundled("test/rect");
        let pixel = |image: &Image, x: u32, y: u32| {
            let at = image.offset(x, y);
            image.pixels[at..at + 4].to_vec()
        };
        let raster = |fit| match run(RasterJob::Svg {
            key,
            bytes: SVG,
            size: (40, 40),
            fit,
        }) {
            RasterDone::Svg { image, size, .. } => {
                assert_eq!(size, (40, 40));
                image.unwrap()
            }
            other => panic!("{other:?}"),
        };
        let contain = raster(Fit::Contain);
        assert_eq!((contain.width, contain.height), (40, 40));
        assert_eq!(
            pixel(&contain, 20, 20),
            vec![0, 0, 255, 255],
            "the drawing in the middle"
        );
        assert_eq!(pixel(&contain, 20, 2), vec![0, 0, 0, 0], "transparent above it");
        let cover = raster(Fit::Cover);
        assert_eq!(pixel(&cover, 20, 2), vec![0, 0, 255, 255], "covers the slot");
        let stretch = raster(Fit::Stretch);
        assert_eq!(pixel(&stretch, 1, 1), vec![0, 0, 255, 255]);
        // Not an SVG: nothing, never a panic.
        let broken = run(RasterJob::Svg {
            key,
            bytes: b"<svg",
            size: (8, 8),
            fit: Fit::Cover,
        });
        assert!(matches!(broken, RasterDone::Svg { image: None, .. }));
    }

    #[test]
    fn offsets_answer_each_time_asked() {
        let offsets = local_offsets(&[0, 1_700_000_000, i64::MAX]);
        assert_eq!(offsets.len(), 2, "a time chrono cannot represent is left out");
        assert!(offsets.iter().all(|(_, offset)| offset.abs() <= 18 * 3600));
    }

    #[test]
    fn jobs_run_on_the_named_thread_once_while_in_flight() {
        let (sender, answers) = mpsc::channel();
        let mut raster = Raster::default();
        assert!(!raster.usable(), "no sink: callers work themselves");
        let job = || RasterJob::LocalOffsets { at: vec![0] };
        assert!(matches!(raster.submit(job()), Submitted::Unavailable(_)));

        raster.enable(Box::new(move |done| {
            let thread = std::thread::current().name().map(str::to_owned);
            let _ = sender.send((done, thread));
        }));
        assert!(raster.usable());
        assert!(matches!(raster.submit(job()), Submitted::Queued));
        assert!(raster.in_flight(&PendingKey::LocalOffsets));
        assert!(matches!(raster.submit(job()), Submitted::InFlight), "asked once");
        let (done, thread) = answers.recv_timeout(Duration::from_secs(10)).expect("an answer");
        assert_eq!(thread.as_deref(), Some(THREAD_NAME));
        assert!(matches!(&done, RasterDone::LocalOffsets(offsets) if offsets.len() == 1));
        raster.answered(&done);
        assert!(!raster.in_flight(&PendingKey::LocalOffsets));
        assert!(answers.try_recv().is_err(), "the second request was never queued");

        // Icons of an old epoch are forgotten, the current one's kept.
        for epoch in [1, 2] {
            raster.pending.insert(PendingKey::Icon {
                name: "x".into(),
                px: 1,
                epoch,
            });
        }
        raster.forget_icons_before(2);
        assert_eq!(raster.pending.len(), 1);
    }
}
