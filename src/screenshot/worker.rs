//! The `skarn-screenshot` thread (03 §9, contract §1.1): everything a screenshot needs after its
//! pixels are read back that may take long or block — the annotations at export resolution,
//! PNG encoding, the file and fd writes, OCR and the notification thumbnail.
//!
//! The main loop hands it [`Job`]s through a bounded queue (a full queue is `busy`, never a
//! wait) and gets [`WorkerEvent`]s back through a calloop channel. The thread is started on the
//! first screenshot, runs at nice +5 so a 4K encode does not compete with the compositor, and is
//! never joined: dropping the [`Worker`] closes its queue and it ends after the job it is on.
//!
//! A job checks its cancel flag between steps. Once its file has been renamed into place it is
//! not undone: a cancel after that point is ignored and the job completes (03 §3.7).

use std::{
    fs, io,
    os::{fd::OwnedFd, unix::fs::DirBuilderExt},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc,
    },
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Local};
use resvg::tiny_skia::PixmapMut;
use skarn_ipc::ErrorCode;
use smithay::reexports::calloop::{
    channel::{self, Event},
    LoopHandle,
};
use tracing::warn;

use crate::{
    decor::text::TextRenderer,
    screenshot::{
        annotate::{self, Annotation, FontSpecTemplate, NoText, Shape, TextRaster, ToPixels},
        config::{PathTemplate, PngCompression},
        ocr::{self, OcrError, OcrPlan},
        png::{self, HdrImage, RgbaImage},
        request::{ScreenshotError, ScreenshotId},
        save::{self, PathEnv, Staged},
    },
};

/// Jobs waiting at most; one more is `busy` (03 §2.2).
pub const QUEUE: usize = 4;

/// How long an fd's reader may take nothing before the write fails (`fd-write-failed`).
pub const FD_STALL: Duration = Duration::from_secs(10);

/// The notification thumbnail's longest side, in pixels.
pub const THUMBNAIL_SIDE: u32 = 256;

/// The worker thread's niceness, relative to Skarn's.
const NICE: i32 = 5;

/// Where a job's PNG is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SavePlan {
    /// `[screenshot] path`, formatted on the worker for the moment the screenshot was taken,
    /// never overwriting ([`save::write_new`]).
    Template {
        template: PathTemplate,
        taken: SystemTime,
        env: PathEnv,
    },
    /// Exactly this path (IPC): replaced only with `overwrite`.
    Path { path: PathBuf, overwrite: bool },
}

/// One screenshot's work after readback (03 §9.1).
#[derive(Debug)]
pub(crate) struct Job {
    pub id: ScreenshotId,
    pub image: RgbaImage,
    /// The same picture as the screen in HDR mode showed it (`[screenshot] hdr`): saved next to
    /// the file, when there is one.
    pub hdr: Option<HdrImage>,
    /// Empty for OCR (SH-28): the text read, and the file saved with it, are never annotated.
    pub annotations: Vec<Annotation>,
    /// Global logical coordinates to `image`'s pixels.
    pub map: ToPixels,
    /// The family and weight of text boxes; each has its own size.
    pub text_font: FontSpecTemplate,
    /// Encode the fast PNG for the clipboard first, and send it at once.
    pub clipboard_png: bool,
    pub save: Option<SavePlan>,
    pub fd: Option<OwnedFd>,
    /// The saved file's (and the fd's) compression.
    pub compression: PngCompression,
    pub ocr: Option<OcrPlan>,
    /// The notification's image, when no file is saved and a notification is wanted.
    pub thumbnail: Option<PathBuf>,
    pub cancel: Arc<AtomicBool>,
}

/// What the worker tells the main loop.
#[derive(Debug)]
pub(crate) enum WorkerEvent {
    /// The clipboard's PNG, as soon as it exists (before the slower file encode).
    ClipboardPng { id: ScreenshotId, png: Arc<[u8]> },
    /// The job is over, one way or the other.
    Done {
        id: ScreenshotId,
        result: Result<WorkerOutput, ScreenshotError>,
    },
}

/// What a finished job made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkerOutput {
    /// Where the PNG was saved.
    pub path: Option<PathBuf>,
    /// Where the HDR picture was saved, next to it.
    pub hdr_path: Option<PathBuf>,
    /// The size of the PNG written to the file or the fd (0 when neither was asked for).
    pub bytes: u64,
    /// The OCR text, tidied.
    pub text: Option<String>,
    /// The notification thumbnail, when one was asked for and could be written.
    pub thumbnail: Option<PathBuf>,
}

/// The handle to the thread: its job queue.
#[derive(Debug)]
pub(crate) struct Worker {
    jobs: SyncSender<Job>,
}

impl Worker {
    /// Spawns the thread `skarn-screenshot` and inserts the calloop channel whose events
    /// `on_event` handles on the main loop (`Skarn::screenshot_worker_event`).
    pub fn start<D: 'static>(
        handle: &LoopHandle<'static, D>,
        mut on_event: impl FnMut(WorkerEvent, &mut D) + 'static,
    ) -> io::Result<Worker> {
        let (sender, receiver) = channel::channel();
        let token = handle
            .insert_source(receiver, move |event, _, data| {
                if let Event::Msg(event) = event {
                    on_event(event, data);
                }
            })
            .map_err(|err| io::Error::other(format!("cannot watch the screenshot worker: {err}")))?;
        Worker::spawn(move |event| {
            // The main loop is gone only when Skarn is exiting.
            let _ = sender.send(event);
        })
        .inspect_err(|_| handle.remove(token))
    }

    /// Spawns the thread, which hands its events to `sink`.
    pub fn spawn(sink: impl FnMut(WorkerEvent) + Send + 'static) -> io::Result<Worker> {
        let (jobs, queue) = mpsc::sync_channel(QUEUE);
        std::thread::Builder::new()
            .name("skarn-screenshot".into())
            .spawn(move || body(queue, sink))?;
        Ok(Worker { jobs })
    }

    /// Queues `job`; gives it back when [`QUEUE`] jobs are waiting (`busy`), or when the thread
    /// is gone.
    #[allow(clippy::result_large_err)] // The job is handed back, not boxed: it is moved either way.
    pub fn submit(&self, job: Job) -> Result<(), Job> {
        self.jobs.try_send(job).map_err(|err| match err {
            TrySendError::Full(job) | TrySendError::Disconnected(job) => job,
        })
    }
}

/// The thread: one job at a time, in order, until the queue closes.
fn body(queue: Receiver<Job>, mut sink: impl FnMut(WorkerEvent)) {
    // SAFETY: setpriority on this thread's own id (Linux keeps a niceness per thread).
    let tid = unsafe { libc::gettid() };
    // SAFETY: plain syscall with integer arguments.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, NICE) } != 0 {
        warn!(
            "cannot lower the screenshot worker's priority: {}",
            io::Error::last_os_error()
        );
    }
    // Loaded on the first job with text (10 ms or more), then kept.
    let mut fonts: Option<TextRenderer> = None;
    while let Ok(job) = queue.recv() {
        let id = job.id;
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| run(job, &mut fonts, &mut sink)));
        let result = result.unwrap_or_else(|_| {
            // The renderer may be in any state after a panic inside it; the next job loads anew.
            fonts = None;
            Err(error(ErrorCode::EncodeFailed, "the screenshot worker failed"))
        });
        sink(WorkerEvent::Done { id, result });
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> ScreenshotError {
    ScreenshotError {
        code,
        message: message.into(),
    }
}

fn cancelled() -> ScreenshotError {
    error(ErrorCode::Cancelled, "the screenshot was cancelled")
}

fn encode_failed(err: ::png::EncodingError) -> ScreenshotError {
    error(ErrorCode::EncodeFailed, format!("cannot encode the PNG: {err}"))
}

/// A save error: `file-exists` for an IPC path that exists, else `write-failed` (the message
/// names the path, [`save`]).
fn save_failed(err: io::Error) -> ScreenshotError {
    let code = if err.kind() == io::ErrorKind::AlreadyExists {
        ErrorCode::FileExists
    } else {
        ErrorCode::WriteFailed
    };
    error(code, err.to_string())
}

/// One job, in the order of 03 §9.2.
fn run(
    job: Job,
    fonts: &mut Option<TextRenderer>,
    sink: &mut dyn FnMut(WorkerEvent),
) -> Result<WorkerOutput, ScreenshotError> {
    let Job {
        id,
        mut image,
        hdr,
        annotations,
        map,
        text_font,
        clipboard_png,
        save,
        fd,
        compression,
        ocr,
        thumbnail,
        cancel,
    } = job;
    let check = || {
        if cancel.load(Ordering::Relaxed) {
            Err(cancelled())
        } else {
            Ok(())
        }
    };
    #[cfg(test)]
    hooks::before_job(id);

    // 1. Annotations, into the image itself.
    if !annotations.is_empty() {
        check()?;
        let (width, height) = (image.width, image.height);
        draw_annotations(&annotations, map, &text_font, fonts, &mut image.pixels, width, height)?;
    }
    // Where the HDR picture goes is the file's place; whether it may replace one is the file's rule.
    let hdr_overwrite = matches!(&save, Some(SavePlan::Path { overwrite: true, .. }));
    let hdr_numbered = matches!(&save, Some(SavePlan::Template { .. }));

    // 2. The clipboard's PNG, sent at once.
    let mut fast: Option<Arc<[u8]>> = None;
    if clipboard_png {
        check()?;
        let bytes: Arc<[u8]> = png::encode_to_vec(&image, PngCompression::Fast)
            .map_err(encode_failed)?
            .into();
        sink(WorkerEvent::ClipboardPng { id, png: bytes.clone() });
        fast = Some(bytes);
    }

    // 3. The file's PNG (the clipboard's bytes when both are fast).
    let file_png: Option<Arc<[u8]>> = if save.is_some() || fd.is_some() {
        check()?;
        match (&fast, compression) {
            (Some(bytes), PngCompression::Fast) => Some(bytes.clone()),
            _ => Some(png::encode_to_vec(&image, compression).map_err(encode_failed)?.into()),
        }
    } else {
        None
    };

    // 4. The file and the fd: a failure of one does not skip the other; the first is reported.
    let mut output = WorkerOutput::default();
    let mut failure: Option<ScreenshotError> = None;
    if let (Some(plan), Some(bytes)) = (save, &file_png) {
        check()?;
        match write_file(plan, bytes, &cancel, id)? {
            Ok(path) => output.path = Some(path),
            Err(err) => failure = Some(err),
        }
    }
    if let (Some(fd), Some(bytes)) = (fd, &file_png) {
        // After the file is in place the job completes whatever happens (03 §3.7).
        if output.path.is_none() {
            check()?;
        }
        if let Err(err) = save::write_fd(fd, bytes, FD_STALL) {
            failure.get_or_insert_with(|| {
                error(
                    ErrorCode::FdWriteFailed,
                    format!("cannot write the PNG to the fd: {err}"),
                )
            });
        } else {
            output.bytes = bytes.len() as u64;
        }
    }
    if output.path.is_some() {
        output.bytes = file_png.as_ref().map_or(0, |bytes| bytes.len() as u64);
    }
    if let Some(failure) = failure {
        return Err(failure);
    }

    // 5. OCR, of the image as captured.
    if let Some(plan) = ocr {
        let committed = AtomicBool::new(false);
        let flag = if output.path.is_some() {
            &committed
        } else {
            check()?;
            &*cancel
        };
        let pgm = ocr::pgm(&ocr::preprocess(&image));
        let text = ocr::run(&plan, &pgm, flag).map_err(|err| match err {
            OcrError::Unavailable(message) => error(ErrorCode::OcrUnavailable, message),
            OcrError::Failed(message) => error(ErrorCode::OcrFailed, message),
            OcrError::Cancelled => cancelled(),
        })?;
        output.text = Some(ocr::tidy(&text));
    }

    // 6. The notification's thumbnail: a failure costs only the image.
    if let Some(path) = thumbnail {
        match write_thumbnail(&image, &path) {
            Ok(()) => output.thumbnail = Some(path),
            Err(err) => warn!(path = %path.display(), "cannot write the screenshot thumbnail: {err}"),
        }
    }

    // 7. The HDR picture, next to the file. The file is in place and the screenshot is delivered
    //    whether or not this one could be written: a failure costs only the picture.
    if let (Some(hdr), Some(path)) = (hdr, &output.path) {
        let target = save::hdr_path(path);
        let written = hdr_png(&hdr, &annotations, map, &text_font, fonts, compression).and_then(|bytes| {
            if hdr_numbered {
                save::write_new(&target, &bytes).map_err(|err| err.to_string())
            } else {
                save::write_path(&target, &bytes, hdr_overwrite)
                    .map(|()| target.clone())
                    .map_err(|err| err.to_string())
            }
        });
        match written {
            Ok(path) => output.hdr_path = Some(path),
            Err(err) => warn!(path = %target.display(), "cannot save the screenshot's HDR picture: {err}"),
        }
    }
    Ok(output)
}

/// Draws `annotations` into `pixels`, premultiplied RGBA8 of `width` × `height`, over what is
/// there.
fn draw_annotations(
    annotations: &[Annotation],
    map: ToPixels,
    text_font: &FontSpecTemplate,
    fonts: &mut Option<TextRenderer>,
    pixels: &mut [u8],
    width: u32,
    height: u32,
) -> Result<(), ScreenshotError> {
    let mut target = PixmapMut::from_bytes(pixels, width, height).ok_or_else(|| {
        error(
            ErrorCode::EncodeFailed,
            format!("cannot annotate a {width}×{height} image"),
        )
    })?;
    let has_text = annotations.iter().any(|a| matches!(a.shape, Shape::Text { .. }));
    let raster: &mut dyn TextRaster = if has_text {
        fonts.get_or_insert_with(TextRenderer::new)
    } else {
        &mut NoText
    };
    annotate::rasterise(annotations, map, (0, 0), &mut target, raster, text_font);
    Ok(())
}

/// The PNG of a screenshot's HDR picture ([`png::encode_hdr`]), with what the editor drew laid
/// over it: the annotations are drawn once more, on nothing, and that drawing is converted to
/// the picture's encoding where it covers it.
fn hdr_png(
    hdr: &HdrImage,
    annotations: &[Annotation],
    map: ToPixels,
    text_font: &FontSpecTemplate,
    fonts: &mut Option<TextRenderer>,
    compression: PngCompression,
) -> Result<Vec<u8>, String> {
    let overlay = if annotations.is_empty() {
        None
    } else {
        let mut drawn = vec![0u8; hdr.width as usize * hdr.height as usize * 4];
        draw_annotations(annotations, map, text_font, fonts, &mut drawn, hdr.width, hdr.height)
            .map_err(|err| err.message)?;
        Some(drawn)
    };
    let mut out = Vec::new();
    png::encode_hdr(hdr, overlay.as_deref(), compression, &mut out).map_err(|err| err.to_string())?;
    Ok(out)
}

/// Saves `bytes` per `plan`. The outer error is a cancel (the job ends); the inner one the
/// save's own failure (the fd is still written).
#[allow(unused_variables)] // `id` names the job for the test hooks.
fn write_file(
    plan: SavePlan,
    bytes: &[u8],
    cancel: &AtomicBool,
    id: ScreenshotId,
) -> Result<Result<PathBuf, ScreenshotError>, ScreenshotError> {
    match plan {
        SavePlan::Template { template, taken, env } => {
            let time: DateTime<Local> = taken.into();
            let path = match template.render(&time, &env) {
                Ok(path) => path,
                Err(err) => return Ok(Err(error(ErrorCode::WriteFailed, err))),
            };
            let staged = match Staged::write(&path, bytes) {
                Ok(staged) => staged,
                Err(err) => return Ok(Err(save_failed(err))),
            };
            #[cfg(test)]
            hooks::staged(id, cancel);
            if cancel.load(Ordering::Relaxed) {
                // Dropping `staged` removes the temporary file.
                return Err(cancelled());
            }
            Ok(staged.commit().map_err(save_failed))
        }
        SavePlan::Path { path, overwrite } => Ok(save::write_path(&path, bytes, overwrite)
            .map(|()| path)
            .map_err(save_failed)),
    }
}

/// Writes `image` scaled down to at most [`THUMBNAIL_SIDE`] on its long side (box filter) as a
/// fast PNG, making the directory (0700: it lives under `$XDG_RUNTIME_DIR/skarn/`), then deletes
/// the thumbnails there but the newest [`KEEP_THUMBNAILS`](super::notify::KEEP_THUMBNAILS).
fn write_thumbnail(image: &RgbaImage, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let small = thumbnail(image);
    let bytes = png::encode_to_vec(&small, PngCompression::Fast).map_err(io::Error::other)?;
    fs::write(path, bytes)?;
    // Only the last few are kept (03 §13.1); failing to delete the others costs nothing now.
    if let Some(dir) = path.parent() {
        if let Err(err) = super::notify::prune_thumbnails(dir, super::notify::KEEP_THUMBNAILS) {
            warn!(dir = %dir.display(), "cannot delete old screenshot thumbnails: {err}");
        }
    }
    Ok(())
}

/// `image` shrunk by the smallest whole factor that brings its long side to at most
/// [`THUMBNAIL_SIDE`], each pixel the mean of its box (partial boxes at the edges average what
/// they hold). Premultiplied values average correctly.
fn thumbnail(image: &RgbaImage) -> RgbaImage {
    let long = image.width.max(image.height);
    let factor = long.div_ceil(THUMBNAIL_SIDE).max(1);
    if factor == 1 {
        return image.clone();
    }
    let (width, height) = (image.width.div_ceil(factor), image.height.div_ceil(factor));
    let mut out = RgbaImage::new(width, height, image.opaque);
    for oy in 0..height {
        for ox in 0..width {
            let mut sum = [0u32; 4];
            let mut count = 0;
            for y in oy * factor..((oy + 1) * factor).min(image.height) {
                let row = y as usize * image.stride();
                for x in ox * factor..((ox + 1) * factor).min(image.width) {
                    let at = row + x as usize * 4;
                    for (total, &value) in sum.iter_mut().zip(&image.pixels[at..at + 4]) {
                        *total += u32::from(value);
                    }
                    count += 1;
                }
            }
            let at = (oy as usize * width as usize + ox as usize) * 4;
            for (pixel, total) in out.pixels[at..at + 4].iter_mut().zip(sum) {
                *pixel = ((total + count / 2) / count) as u8;
            }
        }
    }
    out
}

/// Test hooks, keyed by job id so tests running at once do not see each other's.
#[cfg(test)]
mod hooks {
    use std::{collections::HashSet, sync::Mutex};

    use super::*;

    static PANIC: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
    static CANCEL_WHEN_STAGED: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

    fn has(set: &Mutex<Option<HashSet<u64>>>, id: ScreenshotId) -> bool {
        set.lock().unwrap().as_ref().is_some_and(|ids| ids.contains(&id.0))
    }

    fn add(set: &Mutex<Option<HashSet<u64>>>, id: ScreenshotId) {
        set.lock().unwrap().get_or_insert_with(HashSet::new).insert(id.0);
    }

    /// Job `id` panics when it starts.
    pub fn panic_in(id: ScreenshotId) {
        add(&PANIC, id);
    }

    /// Job `id` is cancelled between writing its temporary file and renaming it.
    pub fn cancel_when_staged(id: ScreenshotId) {
        add(&CANCEL_WHEN_STAGED, id);
    }

    pub(super) fn before_job(id: ScreenshotId) {
        if has(&PANIC, id) {
            panic!("test hook: job {id} panics");
        }
    }

    pub(super) fn staged(id: ScreenshotId, cancel: &AtomicBool) {
        if has(&CANCEL_WHEN_STAGED, id) {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicU64, time::Instant};

    use smithay::utils::Point;

    use super::*;
    use crate::screenshot::annotate::tests::{assert_matches, golden_pixels, golden_shapes, read_golden, BACKGROUND};

    /// Ids unique across the tests of this process (the hooks are keyed by them).
    fn next_id() -> ScreenshotId {
        static NEXT: AtomicU64 = AtomicU64::new(1_000_000);
        ScreenshotId(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("skarn-worker-{name}-{}-{}", std::process::id(), next_id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn names(&self) -> Vec<String> {
            names(&self.0)
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn background(width: u32, height: u32) -> RgbaImage {
        let mut image = RgbaImage::new(width, height, true);
        for pixel in image.pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&BACKGROUND);
        }
        image
    }

    fn job(id: ScreenshotId, image: RgbaImage) -> Job {
        Job {
            id,
            image,
            hdr: None,
            annotations: Vec::new(),
            map: ToPixels {
                origin: Point::from((0.0, 0.0)),
                scale: 1.0,
            },
            text_font: FontSpecTemplate::default(),
            clipboard_png: false,
            save: None,
            fd: None,
            compression: PngCompression::Balanced,
            ocr: None,
            thumbnail: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn template(dir: &Path) -> SavePlan {
        SavePlan::Template {
            template: PathTemplate::try_from("$XDG_PICTURES_DIR/Shots/Screenshot_%Y%m%d.png".to_owned()).unwrap(),
            taken: SystemTime::now(),
            env: PathEnv {
                home: dir.to_owned(),
                pictures: dir.to_owned(),
                ..PathEnv::sample()
            },
        }
    }

    /// A started worker whose events arrive on a channel.
    fn worker() -> (Worker, mpsc::Receiver<WorkerEvent>) {
        let (sender, events) = mpsc::channel();
        let worker = Worker::spawn(move |event| {
            let _ = sender.send(event);
        })
        .unwrap();
        (worker, events)
    }

    fn next(events: &mpsc::Receiver<WorkerEvent>) -> WorkerEvent {
        events
            .recv_timeout(Duration::from_secs(30))
            .expect("the worker answers")
    }

    fn done(events: &mpsc::Receiver<WorkerEvent>, id: ScreenshotId) -> Result<WorkerOutput, ScreenshotError> {
        match next(events) {
            WorkerEvent::Done { id: done, result } => {
                assert_eq!(done, id);
                result
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    fn decode(bytes: &[u8]) -> Vec<u8> {
        let mut reader = ::png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        assert_eq!(frame.color_type, ::png::ColorType::Rgb);
        buf[..frame.buffer_size()]
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
    }

    /// An HDR picture of `width` × `height`: one PQ signal everywhere.
    fn hdr_picture(width: u32, height: u32) -> HdrImage {
        // 0.5 as a half float, and 1.0 for alpha.
        let texel: Vec<u8> = [0x3800u16, 0x3800, 0x3800, 0x3c00].iter().flat_map(|half| half.to_le_bytes()).collect();
        HdrImage {
            width,
            height,
            pixels: texel.repeat((width * height) as usize),
            opaque: true,
            sdr: crate::color::math::conversion(
                &crate::color::ImageDescription::SDR_SRGB,
                &crate::color::OutputColorState::hdr(None, None, None, 203.0, crate::color::SdrTransfer::Gamma22),
            ),
        }
    }

    /// The samples of a 16-bit RGB PNG.
    fn decode16(bytes: &[u8]) -> Vec<u16> {
        let mut reader = ::png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        assert_eq!((frame.color_type, frame.bit_depth), (::png::ColorType::Rgb, ::png::BitDepth::Sixteen));
        assert!(reader.info().coding_independent_code_points.is_some());
        buf[..frame.buffer_size()]
            .chunks_exact(2)
            .map(|sample| u16::from_be_bytes([sample[0], sample[1]]))
            .collect()
    }

    /// A job with an HDR picture saves it next to the file, under the file's name with `-hdr`,
    /// by the file's rule for what is there already; a job that saves no file saves no picture,
    /// and a picture that cannot be saved costs only itself.
    #[test]
    fn the_hdr_picture_is_saved_next_to_the_file() {
        let dir = TempDir::new("hdr");
        let (worker, events) = worker();
        let run = |save: Option<SavePlan>, annotated: bool| {
            let id = next_id();
            let mut job = job(id, background(64, 48));
            job.hdr = Some(hdr_picture(64, 48));
            job.save = save;
            job.clipboard_png = job.save.is_none();
            if annotated {
                job.annotations = golden_shapes();
                job.map = golden_pixels();
            }
            worker.submit(job).unwrap();
            loop {
                match next(&events) {
                    WorkerEvent::ClipboardPng { .. } => {}
                    WorkerEvent::Done { id: done, result } => {
                        assert_eq!(done, id);
                        break result;
                    }
                }
            }
        };
        let at = |path: &Path, overwrite: bool| {
            Some(SavePlan::Path {
                path: path.to_owned(),
                overwrite,
            })
        };

        // A path of the caller's: the picture beside it.
        let file = dir.0.join("shot.png");
        let output = run(at(&file, false), false).unwrap();
        assert_eq!(output.path.as_deref(), Some(file.as_path()));
        let picture = dir.0.join("shot-hdr.png");
        assert_eq!(output.hdr_path.as_deref(), Some(picture.as_path()));
        let plain = decode16(&fs::read(&picture).unwrap());
        assert_eq!(plain.len(), 64 * 48 * 3);
        assert!(plain.iter().all(|sample| *sample == 32768), "the picture's own signal");
        assert_eq!(output.bytes, fs::read(&file).unwrap().len() as u64, "the file's size, not the picture's");
        assert_eq!(decode(&fs::read(&file).unwrap()), background(64, 48).pixels, "the file is as without");

        // Replaced when the file may be, and with what the editor drew over it.
        let output = run(at(&file, true), true).unwrap();
        assert_eq!(output.hdr_path.as_deref(), Some(picture.as_path()));
        let drawn = decode16(&fs::read(&picture).unwrap());
        assert_ne!(drawn, plain, "the drawing is on the picture");
        assert!(drawn.contains(&32768), "and the picture is under it");

        // A picture that is there and may not be replaced: the file is saved, the picture is not.
        let other = dir.0.join("other.png");
        let taken = dir.0.join("other-hdr.png");
        fs::write(&taken, b"mine").unwrap();
        let output = run(at(&other, false), false).unwrap();
        assert_eq!(output.path.as_deref(), Some(other.as_path()));
        assert_eq!(output.hdr_path, None);
        assert_eq!(fs::read(&taken).unwrap(), b"mine");

        // By the template: each file's picture has its name, number included.
        let first = run(Some(template(&dir.0)), false).unwrap();
        let second = run(Some(template(&dir.0)), false).unwrap();
        for output in [&first, &second] {
            let file = output.path.clone().unwrap();
            assert_eq!(output.hdr_path.clone().unwrap(), save::hdr_path(&file));
            assert!(output.hdr_path.as_ref().unwrap().exists());
        }
        assert_ne!(first.path, second.path);
        assert!(second.path.unwrap().to_string_lossy().ends_with("-2.png"));

        // No file: no picture.
        let output = run(None, false).unwrap();
        assert_eq!((output.path, output.hdr_path), (None, None));
    }

    /// The pattern with every shape but text (fonts differ between machines), saved: the file
    /// decodes to the golden the rasteriser's own test checks, and the clipboard's PNG comes
    /// first with the same pixels.
    #[test]
    fn a_whole_job() {
        let dir = TempDir::new("job");
        let (worker, events) = worker();
        let id = next_id();
        let mut job = job(id, background(64, 48));
        job.annotations = golden_shapes();
        job.map = golden_pixels();
        job.clipboard_png = true;
        job.save = Some(template(&dir.0));
        job.thumbnail = Some(dir.0.join("thumbnails/1.png"));
        worker.submit(job).unwrap();

        let WorkerEvent::ClipboardPng {
            id: clip_id,
            png: clipboard,
        } = next(&events)
        else {
            panic!("the clipboard's PNG comes first");
        };
        assert_eq!(clip_id, id);
        let output = done(&events, id).unwrap();
        let path = output.path.clone().unwrap();
        assert!(path.starts_with(dir.0.join("Shots")), "{path:?}");
        let file = fs::read(&path).unwrap();
        assert_eq!(output.bytes, file.len() as u64);
        let pixels = decode(&file);
        assert_eq!(decode(&clipboard), pixels);
        let golden = read_golden("all", 1.5);
        assert_matches(&pixels, &golden, "the worker's file");
        // The thumbnail is the image itself (small enough), in a 0700 directory.
        assert_eq!(
            output.thumbnail.as_deref(),
            Some(dir.0.join("thumbnails/1.png").as_path())
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.0.join("thumbnails")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // No temporary file is left.
        assert_eq!(names(&dir.0.join("Shots")).len(), 1);
    }

    #[test]
    fn a_cancel_between_steps_removes_the_temporary_file() {
        let dir = TempDir::new("cancel");
        let (worker, events) = worker();
        let id = next_id();
        hooks::cancel_when_staged(id);
        let mut job = job(id, background(8, 8));
        job.clipboard_png = true;
        job.save = Some(template(&dir.0));
        worker.submit(job).unwrap();
        assert!(matches!(next(&events), WorkerEvent::ClipboardPng { .. }));
        assert_eq!(done(&events, id).unwrap_err().code, ErrorCode::Cancelled);
        // The directory was made; nothing is left in it.
        assert!(fs::read_dir(dir.0.join("Shots")).unwrap().next().is_none());
    }

    #[test]
    fn a_cancelled_job_does_nothing() {
        let dir = TempDir::new("cancelled");
        let (worker, events) = worker();
        let id = next_id();
        let mut job = job(id, background(8, 8));
        job.clipboard_png = true;
        job.save = Some(template(&dir.0));
        job.cancel.store(true, Ordering::Relaxed);
        worker.submit(job).unwrap();
        // No clipboard PNG: Done comes first.
        assert_eq!(done(&events, id).unwrap_err().code, ErrorCode::Cancelled);
        assert!(dir.names().is_empty());
    }

    #[test]
    fn a_full_queue_returns_the_job() {
        // A queue nobody reads: the thread is not needed to see the bound.
        let (jobs, _queue) = mpsc::sync_channel(QUEUE);
        let worker = Worker { jobs };
        for _ in 0..QUEUE {
            worker.submit(job(next_id(), background(1, 1))).unwrap();
        }
        let id = next_id();
        let refused = worker.submit(job(id, background(1, 1))).unwrap_err();
        assert_eq!(refused.id, id);
        // A queue whose thread is gone gives the job back too.
        drop(_queue);
        assert!(worker.submit(job(next_id(), background(1, 1))).is_err());
    }

    #[test]
    fn a_panicking_job_fails_and_the_next_one_runs() {
        let (worker, events) = worker();
        let bad = next_id();
        hooks::panic_in(bad);
        worker.submit(job(bad, background(1, 1))).unwrap();
        let good = next_id();
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let mut job = job(good, background(2, 2));
        job.fd = Some(writer);
        worker.submit(job).unwrap();
        let err = done(&events, bad).unwrap_err();
        assert_eq!(err.code, ErrorCode::EncodeFailed);
        assert_eq!(err.message, "the screenshot worker failed");
        let output = done(&events, good).unwrap();
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut fs::File::from(reader), &mut bytes).unwrap();
        assert_eq!(output.bytes, bytes.len() as u64);
        assert_eq!(decode(&bytes).len(), 2 * 2 * 4);
    }

    #[test]
    fn save_errors_have_codes() {
        let dir = TempDir::new("errors");
        let (worker, events) = worker();
        let existing = dir.0.join("taken.png");
        fs::write(&existing, b"keep").unwrap();
        let id = next_id();
        let mut job = self::job(id, background(2, 2));
        job.save = Some(SavePlan::Path {
            path: existing.clone(),
            overwrite: false,
        });
        // The fd is still written after the save failed.
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        job.fd = Some(writer);
        worker.submit(job).unwrap();
        let err = done(&events, id).unwrap_err();
        assert_eq!(err.code, ErrorCode::FileExists);
        assert!(err.message.contains("taken.png"), "{}", err.message);
        assert_eq!(fs::read(&existing).unwrap(), b"keep");
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut fs::File::from(reader), &mut bytes).unwrap();
        assert!(bytes.starts_with(b"\x89PNG"));

        let id = next_id();
        let mut job = self::job(id, background(2, 2));
        job.save = Some(SavePlan::Path {
            path: dir.0.join("no/such/dir.png"),
            overwrite: false,
        });
        worker.submit(job).unwrap();
        assert_eq!(done(&events, id).unwrap_err().code, ErrorCode::WriteFailed);

        // A closed fd's reader: fd-write-failed.
        let id = next_id();
        let mut job = self::job(id, background(2, 2));
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        drop(reader);
        job.fd = Some(writer);
        worker.submit(job).unwrap();
        assert_eq!(done(&events, id).unwrap_err().code, ErrorCode::FdWriteFailed);
    }

    #[test]
    fn ocr_reads_the_image() {
        let (worker, events) = worker();
        let id = next_id();
        let mut job = job(id, background(3, 2));
        job.ocr = Some(OcrPlan {
            command: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/screenshot/testdata/fake-tesseract.sh")
                .to_string_lossy()
                .into_owned(),
            language: "eng".into(),
            dpi: ocr::dpi(1.5),
            timeout: Duration::from_secs(10),
            env: vec![("SKARN_OCR_TEST", "set".into())],
            cwd: std::env::temp_dir(),
        });
        worker.submit(job).unwrap();
        let output = done(&events, id).unwrap();
        assert_eq!(output.text.as_deref(), Some("Hello from tesseract\nsecond line"));
        assert_eq!((output.path, output.bytes), (None, 0));

        let id = next_id();
        let mut job = self::job(id, background(3, 2));
        job.ocr = Some(OcrPlan {
            command: "skarn-no-such-ocr-command".into(),
            language: "eng".into(),
            dpi: 96,
            timeout: Duration::from_secs(1),
            env: Vec::new(),
            cwd: std::env::temp_dir(),
        });
        worker.submit(job).unwrap();
        assert_eq!(done(&events, id).unwrap_err().code, ErrorCode::OcrUnavailable);
    }

    #[test]
    fn the_worker_is_started_from_the_loop() {
        let mut event_loop = smithay::reexports::calloop::EventLoop::<Vec<ScreenshotId>>::try_new().unwrap();
        let worker = Worker::start(&event_loop.handle(), |event, seen: &mut Vec<ScreenshotId>| {
            if let WorkerEvent::Done { id, .. } = event {
                seen.push(id);
            }
        })
        .unwrap();
        let id = next_id();
        worker.submit(job(id, background(1, 1))).unwrap();
        let mut seen = Vec::new();
        let start = Instant::now();
        while seen.is_empty() && start.elapsed() < Duration::from_secs(30) {
            event_loop.dispatch(Some(Duration::from_millis(50)), &mut seen).unwrap();
        }
        assert_eq!(seen, [id]);
    }

    #[test]
    fn thumbnails_fit_the_long_side() {
        let mut image = RgbaImage::new(1000, 300, true);
        for (i, pixel) in image.pixels.chunks_exact_mut(4).enumerate() {
            let v = if (i % 1000) < 500 { 0 } else { 200 };
            pixel.copy_from_slice(&[v, v, v, 255]);
        }
        let small = thumbnail(&image);
        // 1000 / 4 = 250 ≤ 256; 300 / 4 = 75.
        assert_eq!((small.width, small.height), (250, 75));
        assert_eq!(&small.pixels[0..4], [0, 0, 0, 255]);
        assert_eq!(&small.pixels[249 * 4..250 * 4], [200, 200, 200, 255]);
        // Partial boxes average what they hold.
        let odd = RgbaImage {
            width: 257,
            height: 1,
            pixels: (0..257)
                .flat_map(|i| if i == 256 { [100, 100, 100, 255] } else { [0, 0, 0, 255] })
                .collect(),
            opaque: true,
        };
        let small = thumbnail(&odd);
        assert_eq!((small.width, small.height), (129, 1));
        assert_eq!(&small.pixels[128 * 4..], [100, 100, 100, 255]);
        // Small images stay as they are.
        assert_eq!(thumbnail(&background(20, 10)), background(20, 10));
    }
}
