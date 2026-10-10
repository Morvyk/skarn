//! The images' glue (01 §5.6, contract A8, A23): the protocol side of the pictures the panel
//! helper decodes. The store itself is the kit's ([`ImageStore`], KIT.3), which validates each
//! sealed memfd, maps it read-only and uploads it in bands; this module is what surrounds it.
//!
//! * **Images in.** `ToSkarn::Image` goes into the store with the limit of its use
//!   ([`limit`]); a memfd the store refuses (unsealed, of the wrong length, too large) is a
//!   protocol error, which restarts the helper. `ImageGone` answers an id Skarn wanted back that
//!   the helper cannot make any more.
//! * **What Skarn holds.** Every helper image the store keeps is in the held set: the next
//!   helper's `Hello` lists it (`held_images`), so a restarted helper does not send again what
//!   Skarn has. The store's evictions ([`ImageStore::take_releases`]) and the wallpapers this
//!   module forgets go to the helper as `ImageRelease`; an evicted picture that becomes visible
//!   again is asked for with [`Skarn::panel_want_images`] (`ImageWanted`).
//! * **Sizes.** The helper decodes at [`ImageSizes`]: the logical size of each slot times the
//!   largest output scale, sent in the `Hello` and again (`Sizes`) whenever that scale changes.
//! * **Wallpapers** (A23). Per distinct output size (physical, after the transform), two
//!   `WallpaperDecode`s of `Prefs.wallpaper` with `[panel.wallpaper] fill`: the sharp one at the
//!   output's size for the wallpaper band, and a blurred one at an eighth of it for the lock
//!   screen (the blur hides the upscale). They are sent when the choice, the fill or an output's
//!   size changes; the pictures they bring are held apart from the store's LRU, handed out by
//!   [`Skarn::panel_wallpaper`], and the ones they replace are forgotten (and released) once the
//!   cross-fade to the new ones is over.
//! * **`skarn-panel-img`.** Clipboard-restore memfds (CORE.4) are copied into the
//!   `Arc<[u8]>` an owned selection holds: inline up to [`INLINE_COPY`] bytes, on this thread,
//!   started on first use, above that ([`Skarn::panel_copy_memfds`]), so the main thread never
//!   copies a large picture.
//!
//! Nothing here runs while the panel is off.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    os::fd::OwnedFd,
    ptr::NonNull,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

use rustix::{
    fs::{fcntl_get_seals, fstat, SealFlags},
    io::Errno,
    mm::{mmap, munmap, MapFlags, ProtFlags},
};
use skarn_panel_proto::{
    common::bounds,
    panel::{
        Answer, Domain, Failure as ReqFailure, ImageDef, ImageId, ImageSizes, ImageUse, Req, ToHelper, WallpaperFill,
    },
};
use smithay::{
    output::Output,
    reexports::calloop::channel::{self, Event},
};
use tracing::{debug, warn};

use super::{ProtocolError, ReplyTarget};
use crate::{
    panel::config::PanelConfigDiff,
    state::Skarn,
    ui::kit::image::{ImageError, ImageKey, ImageLimit, ImageStore},
};

/// The logical size, in pixels, of the slot each use is drawn in (03's layouts): the helper
/// decodes at these times the largest output scale.
mod slot {
    /// A tray item's icon (03 §6.5).
    pub const TRAY: u32 = 20;
    /// A notification's app icon (03 §6.6).
    pub const NOTIF_ICON: u32 = 32;
    /// A notification's image (03 §6.6).
    pub const NOTIF_IMAGE: u32 = 48;
    /// An icon in a tray menu (03 §6.5).
    pub const MENU_ICON: u32 = 16;
    /// Album art: the player rows' 48 px and the media card's 64 px blurred background.
    pub const ART: u32 = 64;
    /// A picture in the clipboard manager, fit to its 440 px card's width.
    pub const CLIP_THUMB: u32 = 416;
    /// A cell of the wallpaper picker (16:9).
    pub const WALL_THUMB: (u32, u32) = (320, 180);
}

/// Clipboard-restore memfds of at most this many bytes in all are copied on the main thread
/// (≤ 1 ms); larger ones on `skarn-panel-img` (contract A8).
// The clipboard restore (CORE.4) uses it.
#[cfg_attr(not(test), allow(dead_code))]
pub const INLINE_COPY: u64 = 4 << 20;

/// How long a replaced wallpaper is kept after the cross-fade's `transition_ms`: the new one is
/// uploaded in bands before the fade starts (a 4K picture takes some eight frames).
pub const FADE_GRACE: Duration = Duration::from_secs(1);

/// The most ids remembered as gone: past it the set starts again (a picture asked for once more
/// costs one `ImageWanted`).
const MAX_GONE: usize = 4096;

/// The store's key of the helper's `id` (contract A8).
pub fn key(id: ImageId) -> ImageKey {
    ImageKey(u128::from_le_bytes(id.0))
}

/// The helper's id of the store's `key`.
pub fn id(key: ImageKey) -> ImageId {
    ImageId(key.0.to_le_bytes())
}

/// The store's limits for an image of `usage` (01 §5.6's table).
pub fn limit(usage: ImageUse) -> ImageLimit {
    match usage {
        ImageUse::TrayIcon | ImageUse::MenuIcon | ImageUse::NotifIcon => ImageLimit::Icon,
        ImageUse::NotifImage
        | ImageUse::Art
        | ImageUse::ArtBlurred
        | ImageUse::ClipThumb
        | ImageUse::FileThumb
        | ImageUse::WallThumb => ImageLimit::Picture,
        ImageUse::Wallpaper | ImageUse::WallpaperBlurred => ImageLimit::Wallpaper,
    }
}

/// Validates the helper's image `def` with its memfd `fd` and adopts it into `store` under
/// [`key`] of its id: every check of 01 §5.6 is the store's.
pub fn define(store: &mut ImageStore, def: &ImageDef, fd: OwnedFd) -> Result<ImageKey, ImageError> {
    let key = key(def.id);
    store.define(key, fd, def.width, def.height, def.stride, limit(def.usage))?;
    Ok(key)
}

/// The sizes the helper decodes at on outputs whose largest scale is `scale`: each slot's
/// logical size in physical pixels, rounded up, within its use's limit.
pub fn image_sizes(scale: f64) -> ImageSizes {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let px = |logical: u32, usage: ImageUse| -> u32 {
        let size = (f64::from(logical) * scale).ceil();
        (size.min(f64::from(u32::MAX)) as u32).clamp(1, usage.limit().0)
    };
    ImageSizes {
        tray: px(slot::TRAY, ImageUse::TrayIcon),
        notif_icon: px(slot::NOTIF_ICON, ImageUse::NotifIcon),
        notif_image: px(slot::NOTIF_IMAGE, ImageUse::NotifImage),
        menu_icon: px(slot::MENU_ICON, ImageUse::MenuIcon),
        art: px(slot::ART, ImageUse::Art),
        clip_thumb: px(slot::CLIP_THUMB, ImageUse::ClipThumb),
        wall_thumb: (
            px(slot::WALL_THUMB.0, ImageUse::WallThumb),
            px(slot::WALL_THUMB.1, ImageUse::WallThumb),
        ),
    }
}

/// The blurred wallpaper's size for an output of `size`: an eighth in each direction (03
/// §6.13.1), at least one pixel.
pub fn blurred_size(size: (u32, u32)) -> (u32, u32) {
    (size.0.div_ceil(8).max(1), size.1.div_ceil(8).max(1))
}

/// An output's wallpaper pictures (contract A23): what the wallpaper band (`sharp`, CMP.13) and
/// the lock screen (`blurred`, CMP.14) draw. `None` until the helper decoded it, and while no
/// wallpaper is chosen: then `panel_desktop` shows. A picture replaced by a new one stays in the
/// store for the cross-fade (`transition_ms`) and a little longer, so the band can fade from the
/// one it drew last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WallpaperImages {
    pub sharp: Option<ImageId>,
    pub blurred: Option<ImageId>,
}

/// The chosen wallpaper as it is decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Choice {
    path: String,
    fill: WallpaperFill,
}

/// The wallpaper of every output of one physical size.
#[derive(Debug, Default)]
struct SizeWallpaper {
    images: WallpaperImages,
    /// The choice's generation whose decodes were sent for this size.
    requested: Option<u64>,
}

/// A `WallpaperDecode` in flight.
#[derive(Clone, Copy, Debug)]
struct Decode {
    size: (u32, u32),
    blurred: bool,
    generation: u64,
}

/// What the images need to know of an output.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OutputFacts {
    /// Physical, after the transform.
    size: (u32, u32),
    scale: f64,
}

/// The facts of `output`, or `None` while it has no mode.
fn output_facts(output: &Output) -> Option<OutputFacts> {
    let mode = output.current_mode()?;
    let size = output.current_transform().transform_size(mode.size);
    Some(OutputFacts {
        size: (size.w.max(1) as u32, size.h.max(1) as u32),
        scale: output.current_scale().fractional_scale(),
    })
}

/// Why a memfd could not be copied.
// The clipboard restore (CORE.4) uses it.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CopyError {
    /// It lacks one of the shrink, grow, write and seal seals (or is no memfd): mapping it could
    /// fault when its owner shrinks it.
    #[error("the memfd is not sealed")]
    NotSealed,
    /// Longer than the caller allows.
    #[error("the memfd is larger than {0} bytes")]
    TooLarge(u64),
    #[error("cannot map the memfd: {0}")]
    Map(Errno),
    /// `skarn-panel-img` could not be started.
    #[error("the copy thread is not running")]
    NoWorker,
}

/// Copies all of the sealed memfd `fd`, at most `max_bytes` long.
// The clipboard restore (CORE.4) uses it.
#[cfg_attr(not(test), allow(dead_code))]
pub fn copy_memfd(fd: &OwnedFd, max_bytes: u64) -> Result<Arc<[u8]>, CopyError> {
    let seals = SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL;
    let sealed = fcntl_get_seals(fd).map_err(|_| CopyError::NotSealed)?;
    if !sealed.contains(seals) {
        return Err(CopyError::NotSealed);
    }
    let len = u64::try_from(fstat(fd).map_err(CopyError::Map)?.st_size).map_err(|_| CopyError::Map(Errno::INVAL))?;
    if len > max_bytes {
        return Err(CopyError::TooLarge(max_bytes));
    }
    if len == 0 {
        return Ok(Arc::from(&[][..]));
    }
    let len = usize::try_from(len).map_err(|_| CopyError::TooLarge(max_bytes))?;
    // SAFETY: a new read-only mapping chosen by the kernel of a file `len` bytes long, sealed so
    // it can neither shrink nor be written while mapped.
    let ptr =
        unsafe { mmap(std::ptr::null_mut(), len, ProtFlags::READ, MapFlags::SHARED, fd, 0) }.map_err(CopyError::Map)?;
    let Some(ptr) = NonNull::new(ptr.cast::<u8>()) else {
        return Err(CopyError::Map(Errno::INVAL));
    };
    // SAFETY: `len` readable bytes at `ptr`, mapped above and unmapped only below.
    let bytes = Arc::from(unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len) });
    // SAFETY: exactly the range mapped above, unmapped once.
    if let Err(err) = unsafe { munmap(ptr.as_ptr().cast(), len) } {
        warn!("cannot unmap a copied memfd: {err}");
    }
    Ok(bytes)
}

/// Copies each of `fds` ([`copy_memfd`]), in order.
#[cfg_attr(not(test), allow(dead_code))]
fn copy_all(fds: &[OwnedFd], max_bytes: u64) -> Result<Vec<Arc<[u8]>>, CopyError> {
    fds.iter().map(|fd| copy_memfd(fd, max_bytes)).collect()
}

/// What [`Skarn::panel_copy_memfds`] hands back.
pub type Copied = Result<Vec<Arc<[u8]>>, CopyError>;

/// Who waits for a copy.
type CopyDoneFn = Box<dyn FnOnce(&mut Skarn, Copied)>;

/// A copy for `skarn-panel-img`.
#[cfg_attr(not(test), allow(dead_code))]
struct CopyJob {
    id: u64,
    fds: Vec<OwnedFd>,
    max_bytes: u64,
}

/// A copy `skarn-panel-img` finished.
#[cfg_attr(not(test), allow(dead_code))]
struct CopyDone {
    id: u64,
    result: Copied,
    /// The thread that copied, for the tests.
    thread: Option<String>,
}

/// The handle to `skarn-panel-img`: its job queue.
#[cfg_attr(not(test), allow(dead_code))]
struct Copier {
    jobs: mpsc::Sender<CopyJob>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Copier {
    /// The thread's name.
    const THREAD: &'static str = "skarn-panel-img";

    /// Starts the thread, whose results come back to `state` through a calloop channel.
    fn start(state: &Skarn) -> std::io::Result<Copier> {
        let (sender, results) = channel::channel::<CopyDone>();
        let token = state
            .handle
            .insert_source(results, |event, _, state: &mut Skarn| {
                if let Event::Msg(done) = event {
                    state.panel_copy_done(done);
                }
            })
            .map_err(|err| std::io::Error::other(format!("cannot watch {}: {}", Copier::THREAD, err.error)))?;
        let (jobs, queue) = mpsc::channel::<CopyJob>();
        let spawned = std::thread::Builder::new().name(Copier::THREAD.into()).spawn(move || {
            while let Ok(job) = queue.recv() {
                let result = copy_all(&job.fds, job.max_bytes);
                drop(job.fds);
                let thread = std::thread::current().name().map(str::to_owned);
                // The main loop is gone only when Skarn is exiting.
                if sender
                    .send(CopyDone {
                        id: job.id,
                        result,
                        thread,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        match spawned {
            Ok(_) => Ok(Copier { jobs }),
            Err(err) => {
                state.handle.remove(token);
                Err(err)
            }
        }
    }
}

/// The panel's side of the helper's images (see the module documentation): the `images` of
/// [`super::PanelCore`].
#[derive(Default)]
pub struct PanelImages {
    /// Helper images the store keeps: the next helper's `held_images`.
    held: BTreeSet<ImageId>,
    /// Asked for with `ImageWanted` and not answered yet.
    wanted: BTreeSet<ImageId>,
    /// Answered `ImageGone` by the running helper: not asked for again.
    gone: BTreeSet<ImageId>,
    /// To send as `ImageRelease` and `ImageWanted`.
    releases: Vec<ImageId>,
    wants: Vec<ImageId>,
    /// The outputs as last seen, by name.
    outputs: BTreeMap<String, OutputFacts>,
    /// The sizes the running helper was last told.
    pub(super) sizes_sent: Option<ImageSizes>,
    /// The wallpaper decoded, and its generation (bumped at each new choice).
    choice: Option<Choice>,
    generation: u64,
    by_size: BTreeMap<(u32, u32), SizeWallpaper>,
    /// Decodes in flight by their serial (the `generation` of their `ReplyTarget::Wallpaper`).
    decodes: BTreeMap<u64, Decode>,
    next_decode: u64,
    /// Decodes answered (or failed) since the last refresh, in order.
    pub(super) answers: Vec<(u64, Result<Answer, ReqFailure>)>,
    /// Replaced wallpapers and when they may go.
    fading: Vec<(ImageId, Instant)>,
    /// The wallpaper pictures the store holds (outside its LRU: forgotten by this module).
    wallpapers: BTreeSet<ImageId>,
    /// The wallpapers are to be looked at again: the choice, the config, an output, the link.
    pub(super) wallpaper_dirty: bool,
    /// The generation whose failure was logged.
    warned: Option<u64>,
    copier: Option<Copier>,
    copies: HashMap<u64, CopyDoneFn>,
    next_copy: u64,
    /// The thread each finished worker copy ran on.
    #[cfg(test)]
    pub(crate) copy_threads: Vec<String>,
}

impl fmt::Debug for PanelImages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PanelImages")
            .field("held", &self.held.len())
            .field("wanted", &self.wanted.len())
            .field("gone", &self.gone.len())
            .field("outputs", &self.outputs)
            .field("choice", &self.choice)
            .field("generation", &self.generation)
            .field("by_size", &self.by_size)
            .field("decodes", &self.decodes)
            .field("fading", &self.fading)
            .field("copier", &self.copier.is_some())
            .field("copies", &self.copies.len())
            .finish_non_exhaustive()
    }
}

impl PanelImages {
    /// The ids for the next `Hello`'s `held_images`, as many as its bound takes.
    pub fn held_images(&self) -> Vec<ImageId> {
        self.held.iter().take(bounds::HELD_IMAGES).copied().collect()
    }

    /// When the next replaced wallpaper may go.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.fading.iter().map(|(_, at)| *at).min()
    }

    /// Whether `id` is shown or fading on some output.
    fn wallpaper_in_use(&self, id: ImageId) -> bool {
        self.by_size
            .values()
            .any(|size| size.images.sharp == Some(id) || size.images.blurred == Some(id))
            || self.fading.iter().any(|(fading, _)| *fading == id)
    }

    /// The pictures of `images` fade out until `until`.
    fn retire(&mut self, images: WallpaperImages, until: Instant) {
        for id in [images.sharp, images.blurred].into_iter().flatten() {
            self.fading.push((id, until));
        }
    }
}

impl Skarn {
    /// The sizes the helper decodes at for the outputs as they are now.
    pub(super) fn panel_image_sizes(&self) -> ImageSizes {
        let scale = self
            .space
            .outputs()
            .map(|output| output.current_scale().fractional_scale())
            .fold(None, |max: Option<f64>, scale| {
                Some(max.map_or(scale, |max| max.max(scale)))
            });
        image_sizes(scale.unwrap_or(1.0))
    }

    /// `output`'s wallpaper pictures (contract A23): the sharp one for the wallpaper band, the
    /// blurred one for the lock screen.
    pub fn panel_wallpaper(&self, output: &Output) -> WallpaperImages {
        let images = &self.panel.core.images;
        images
            .outputs
            .get(&output.name())
            .and_then(|facts| images.by_size.get(&facts.size))
            .map(|size| size.images)
            .unwrap_or_default()
    }

    /// The UI draws objects naming `ids`, which the store does not have (evicted): the helper
    /// is asked for them again and answers each with `Image` or `ImageGone`. An id already
    /// asked for, held, or gone is not asked for again, so the UI may call this every frame.
    pub fn panel_want_images(&mut self, ids: &[ImageId]) {
        if !self.panel.enabled || !self.panel.core.connected() {
            return;
        }
        let store = self.decorations.images();
        let images = &mut self.panel.core.images;
        for &id in ids {
            if store.get(key(id)).is_some() || images.gone.contains(&id) || !images.wanted.insert(id) {
                continue;
            }
            images.wants.push(id);
        }
        if !images.wants.is_empty() {
            self.panel.core.dirty = true;
        }
    }

    /// The bodies of `on_output_added` (`removed: None`) and `on_output_removed` (the output
    /// about to go): the image sizes follow the largest scale, and outputs of a new size get
    /// their wallpaper decoded.
    pub(crate) fn panel_outputs_changed(&mut self, removed: Option<&Output>) {
        if !self.panel.enabled {
            return;
        }
        let outputs: BTreeMap<String, OutputFacts> = self
            .space
            .outputs()
            .filter(|output| Some(*output) != removed)
            .filter_map(|output| Some((output.name(), output_facts(output)?)))
            .collect();
        self.panel_outputs_seen(outputs);
    }

    /// The outputs are now `outputs`: sizes and wallpapers follow when that is a change.
    fn panel_outputs_seen(&mut self, outputs: BTreeMap<String, OutputFacts>) {
        let images = &mut self.panel.core.images;
        if images.outputs == outputs {
            return;
        }
        images.outputs = outputs;
        images.wallpaper_dirty = true;
        self.panel.core.dirty = true;
    }

    /// The body of `on_panel_config_changed` for the images: switched off, every helper picture
    /// goes; `[panel.wallpaper]` changed, the wallpapers are looked at again.
    pub(crate) fn panel_images_config_changed(&mut self, diff: &PanelConfigDiff) {
        if diff.enabled == Some(false) {
            self.panel_images_reset();
            return;
        }
        if diff.enabled.is_some() || diff.layout || diff.components {
            self.panel.core.images.wallpaper_dirty = true;
            self.panel.core.dirty = true;
        }
    }

    /// The panel was switched off: the helper's pictures leave the store and the images start
    /// over (the copies in flight still finish).
    fn panel_images_reset(&mut self) {
        let images = &mut self.panel.core.images;
        let store = self.decorations.images_mut();
        for id in std::mem::take(&mut images.held) {
            store.forget(key(id));
        }
        // What the store evicted is gone already.
        store.take_releases();
        let copier = images.copier.take();
        let copies = std::mem::take(&mut images.copies);
        let next_copy = images.next_copy;
        *images = PanelImages {
            copier,
            copies,
            next_copy,
            ..PanelImages::default()
        };
    }

    /// The link is gone: what was asked of that helper is forgotten; the next one hears the
    /// sizes and the held images in its `Hello` and gets the wallpapers' decodes again. Its
    /// decodes were failed with `HelperGone` (the requests' end).
    pub(super) fn panel_images_link_down(&mut self) {
        let images = &mut self.panel.core.images;
        images.wanted.clear();
        images.gone.clear();
        images.wants.clear();
        // The next helper learns what Skarn holds from its `Hello`.
        images.releases.clear();
        images.sizes_sent = None;
        images.wallpaper_dirty = true;
    }

    /// At the start of each turn's step while the panel is on (before `panel_refresh` looks at
    /// whether it has anything to do: neither of these marks the core dirty by itself): the
    /// store's evictions, which drawing makes, and the outputs' sizes and scales, which change
    /// without a hook (a mode, scale or transform set by a reload or `configure-output`). Then
    /// what the helper is to hear of it is queued.
    pub(super) fn panel_images_poll(&mut self) {
        for key in self.decorations.images_mut().take_releases() {
            let images = &mut self.panel.core.images;
            if images.held.remove(&id(key)) {
                images.releases.push(id(key));
            }
        }
        let images = &self.panel.core.images;
        let mut changed = self.space.outputs().count() != images.outputs.len();
        if !changed {
            changed = self
                .space
                .outputs()
                .any(|output| images.outputs.get(&output.name()).copied() != output_facts(output));
        }
        if changed {
            self.panel_outputs_changed(None);
        }
        self.panel_images_send();
    }

    /// Queues the releases, the wants and new sizes for a connected helper; without one the
    /// releases are dropped (the next `Hello` lists what is held) and the rest waits.
    fn panel_images_send(&mut self) {
        let connected = self.panel.core.connected();
        let images = &mut self.panel.core.images;
        if !connected {
            images.releases.clear();
            return;
        }
        let releases = std::mem::take(&mut images.releases);
        let wants = std::mem::take(&mut images.wants);
        for ids in releases.chunks(bounds::IMAGE_IDS) {
            self.panel_queue(ToHelper::ImageRelease { ids: ids.to_vec() });
        }
        for ids in wants.chunks(bounds::IMAGE_IDS) {
            self.panel_queue(ToHelper::ImageWanted { ids: ids.to_vec() });
        }
        let sizes = self.panel_image_sizes();
        if self.panel.core.images.sizes_sent != Some(sizes) {
            self.panel.core.images.sizes_sent = Some(sizes);
            self.panel_queue(ToHelper::Sizes(sizes));
        }
    }

    /// `ToSkarn::Image`: `def` and its one memfd into the store. A memfd the store refuses is a
    /// protocol error.
    pub(super) fn panel_image_defined(&mut self, def: ImageDef, fds: Vec<OwnedFd>) -> Result<(), ProtocolError> {
        // The wire checked there is exactly one.
        let fd = fds
            .into_iter()
            .next()
            .ok_or(ProtocolError::Image(ImageError::NotSealed))?;
        define(self.decorations.images_mut(), &def, fd).map_err(ProtocolError::Image)?;
        let images = &mut self.panel.core.images;
        images.held.insert(def.id);
        images.wanted.remove(&def.id);
        images.gone.remove(&def.id);
        if limit(def.usage).held_apart() {
            images.wallpapers.insert(def.id);
        }
        // A placeholder can show its picture now.
        self.panel.core.news = true;
        Ok(())
    }

    /// `ToSkarn::ImageGone`: the helper cannot make `id` again; its slots keep their
    /// placeholder.
    pub(super) fn panel_image_gone(&mut self, id: ImageId) {
        let images = &mut self.panel.core.images;
        images.wanted.remove(&id);
        if images.gone.len() >= MAX_GONE {
            images.gone.clear();
        }
        images.gone.insert(id);
    }

    /// The wallpaper step of `panel_refresh`: the decodes' answers, the replaced pictures whose
    /// fade is over, and, when something they depend on changed, the decodes the outputs need.
    pub(super) fn panel_wallpaper_refresh(&mut self) {
        let now = self.panel.core.clock.now();
        for (serial, result) in std::mem::take(&mut self.panel.core.images.answers) {
            self.panel_wallpaper_answered(serial, result, now);
        }
        let images = &mut self.panel.core.images;
        let (over, fading): (Vec<_>, Vec<_>) = std::mem::take(&mut images.fading)
            .into_iter()
            .partition(|(_, until)| *until <= now);
        images.fading = fading;
        for (id, _) in over {
            self.panel_forget_wallpaper(id);
        }
        if std::mem::take(&mut self.panel.core.images.wallpaper_dirty) {
            self.panel_wallpaper_decodes(now);
        }
        self.panel_sweep_wallpapers();
    }

    /// The wallpaper as the config and the helper's `Prefs` choose it: `None` while the `Prefs`
    /// replica is stale or not synced yet (the helper is starting: nothing changes until it has
    /// said), `Some(None)` for no wallpaper.
    fn panel_wallpaper_choice(&self) -> Option<Option<Choice>> {
        let config = &self.panel.config.wallpaper;
        if !self.panel.enabled || !config.enable {
            return Some(None);
        }
        let model = &self.panel.core.model;
        let replica = model.domain(Domain::Prefs);
        if replica.stale || !replica.synced {
            return None;
        }
        let path = model.prefs().and_then(|prefs| prefs.wallpaper.clone());
        Some(path.map(|path| Choice {
            path,
            fill: config.fill.into(),
        }))
    }

    /// Sends the decodes each output size needs for the current choice, and lets go of the
    /// pictures of sizes no output has any more.
    fn panel_wallpaper_decodes(&mut self, now: Instant) {
        let fade = Duration::from_millis(u64::from(self.panel.config.wallpaper.transition_ms)) + FADE_GRACE;
        let known = self.panel_wallpaper_choice();
        let connected = self.panel.core.connected();
        let images = &mut self.panel.core.images;
        if let Some(choice) = &known {
            if *choice != images.choice {
                images.choice = choice.clone();
                images.generation += 1;
            }
        }
        let sizes: BTreeSet<(u32, u32)> = images.outputs.values().map(|facts| facts.size).collect();
        let unused: Vec<(u32, u32)> = images
            .by_size
            .keys()
            .filter(|size| images.choice.is_none() || !sizes.contains(size))
            .copied()
            .collect();
        for size in unused {
            if let Some(wallpaper) = images.by_size.remove(&size) {
                images.retire(wallpaper.images, now + fade);
            }
        }
        // Nothing new goes out before the helper said what is chosen.
        let Some(choice) = images.choice.clone().filter(|_| known.is_some() && connected) else {
            return;
        };
        let generation = images.generation;
        let mut wanted = Vec::new();
        for size in sizes {
            let wallpaper = images.by_size.entry(size).or_default();
            if wallpaper.requested != Some(generation) {
                wallpaper.requested = Some(generation);
                wanted.push(size);
            }
        }
        for size in wanted {
            let output = self
                .panel
                .core
                .images
                .outputs
                .iter()
                .find(|(_, facts)| facts.size == size)
                .map(|(name, _)| name.clone())
                .unwrap_or_default();
            for blurred in [false, true] {
                let (width, height) = if blurred { blurred_size(size) } else { size };
                let images = &mut self.panel.core.images;
                let serial = images.next_decode;
                images.next_decode += 1;
                images.decodes.insert(
                    serial,
                    Decode {
                        size,
                        blurred,
                        generation,
                    },
                );
                let body = Req::WallpaperDecode {
                    path: choice.path.clone(),
                    width,
                    height,
                    blurred,
                    fill: choice.fill,
                };
                let target = ReplyTarget::Wallpaper {
                    output: output.clone(),
                    generation: serial,
                };
                if self.panel_request(body, target).is_err() {
                    self.panel.core.images.decodes.remove(&serial);
                }
            }
        }
    }

    /// The answer to the decode `serial`: a picture for the outputs of its size, if it is still
    /// what they want, the one it replaces fading out; a failure is logged once per choice, and
    /// a helper gone has the decode sent again to the next one.
    fn panel_wallpaper_answered(&mut self, serial: u64, result: Result<Answer, ReqFailure>, now: Instant) {
        let fade = Duration::from_millis(u64::from(self.panel.config.wallpaper.transition_ms)) + FADE_GRACE;
        let images = &mut self.panel.core.images;
        let Some(decode) = images.decodes.remove(&serial) else {
            return;
        };
        let current = decode.generation == images.generation;
        match result {
            Ok(Answer::Image(id)) => {
                let stored = self.decorations.images().get(key(id)).is_some();
                let images = &mut self.panel.core.images;
                let Some(wallpaper) = images
                    .by_size
                    .get_mut(&decode.size)
                    .filter(|wallpaper| current && wallpaper.requested == Some(decode.generation))
                else {
                    // Outdated: the sweep lets go of its picture.
                    return;
                };
                if !stored {
                    warn!("the panel helper answered a wallpaper decode with a picture it did not send");
                    return;
                }
                let slot = match decode.blurred {
                    true => &mut wallpaper.images.blurred,
                    false => &mut wallpaper.images.sharp,
                };
                if *slot == Some(id) {
                    return;
                }
                if let Some(old) = slot.replace(id) {
                    images.fading.push((old, now + fade));
                }
                // Uploaded ahead, so the cross-fade can start as soon as it is complete.
                self.decorations.images_mut().prefetch(key(id));
                self.panel.core.news = true;
            }
            Err(ReqFailure::HelperGone) => {
                if let Some(wallpaper) = images.by_size.get_mut(&decode.size) {
                    if wallpaper.requested == Some(decode.generation) {
                        wallpaper.requested = None;
                    }
                }
                images.wallpaper_dirty = true;
            }
            other => {
                if current && images.warned != Some(decode.generation) {
                    images.warned = Some(decode.generation);
                    let path = images.choice.as_ref().map(|choice| choice.path.as_str()).unwrap_or("");
                    match other {
                        Err(failure) => warn!(path, "cannot show the wallpaper: {failure:?}"),
                        Ok(answer) => warn!(path, ?answer, "the panel helper answered a wallpaper decode oddly"),
                    }
                }
            }
        }
    }

    /// Lets go of the wallpaper picture `id` unless an output still shows it or fades from it:
    /// out of the store, and released to the helper.
    fn panel_forget_wallpaper(&mut self, id: ImageId) {
        let images = &mut self.panel.core.images;
        if images.wallpaper_in_use(id) || !images.wallpapers.remove(&id) {
            return;
        }
        images.held.remove(&id);
        images.releases.push(id);
        self.decorations.images_mut().forget(key(id));
        debug!(?id, "a wallpaper picture let go");
    }

    /// Lets go of the wallpaper pictures nobody uses: outdated answers, a helper's extra. Not
    /// while decodes are in flight, whose pictures may have come before their answers.
    fn panel_sweep_wallpapers(&mut self) {
        let images = &self.panel.core.images;
        if !images.decodes.is_empty() {
            return;
        }
        let unused: Vec<ImageId> = images
            .wallpapers
            .iter()
            .filter(|id| !images.wallpaper_in_use(**id))
            .copied()
            .collect();
        for id in unused {
            self.panel_forget_wallpaper(id);
        }
    }

    /// Copies the sealed memfds `fds` (a clipboard restore's entries, CORE.4), each at most
    /// `max_bytes` long, and hands the bytes to `done`, in order: at once when they are at most
    /// [`INLINE_COPY`] bytes in all, else from `skarn-panel-img` in a later turn. A memfd that
    /// is not sealed, too long or cannot be mapped fails the whole copy.
    // The clipboard restore (CORE.4) calls it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn panel_copy_memfds(
        &mut self,
        fds: Vec<OwnedFd>,
        max_bytes: u64,
        done: impl FnOnce(&mut Skarn, Copied) + 'static,
    ) {
        let mut total = 0u64;
        for fd in &fds {
            match fstat(fd) {
                Ok(stat) => total = total.saturating_add(u64::try_from(stat.st_size).unwrap_or(u64::MAX)),
                Err(err) => return done(self, Err(CopyError::Map(err))),
            }
        }
        if total <= INLINE_COPY {
            let result = copy_all(&fds, max_bytes);
            drop(fds);
            return done(self, result);
        }
        if self.panel.core.images.copier.is_none() {
            match Copier::start(self) {
                Ok(copier) => self.panel.core.images.copier = Some(copier),
                Err(err) => {
                    warn!("cannot start {}: {err}", Copier::THREAD);
                    return done(self, Err(CopyError::NoWorker));
                }
            }
        }
        let images = &mut self.panel.core.images;
        let id = images.next_copy;
        images.next_copy += 1;
        let job = CopyJob { id, fds, max_bytes };
        let sent = images.copier.as_ref().map(|copier| copier.jobs.send(job));
        if !matches!(sent, Some(Ok(()))) {
            // The thread is gone: the next copy starts another.
            images.copier = None;
            return done(self, Err(CopyError::NoWorker));
        }
        images.copies.insert(id, Box::new(done));
    }

    /// `skarn-panel-img` finished a copy.
    #[cfg_attr(not(test), allow(dead_code))]
    fn panel_copy_done(&mut self, done: CopyDone) {
        #[cfg(test)]
        self.panel
            .core
            .images
            .copy_threads
            .push(done.thread.clone().unwrap_or_default());
        if let Some(callback) = self.panel.core.images.copies.remove(&done.id) {
            callback(self, done.result);
        }
    }
}

#[cfg(test)]
mod tests {
    //! In process, as the core's own tests (01 §13.2): a whole compositor with a test's peer in
    //! the helper's place.

    use std::time::{Duration, Instant};

    use skarn_panel_proto::{
        panel::{
            Answer, Domain, HelperHello, ImageDef, ImageId, ImageUse, Object, Prefs, Req, ReqId, Service, SkarnHello,
            ToHelper, ToSkarn, WallpaperFill,
        },
        testing::{sealed_memfd, Peer},
        BUILD_ID,
    };
    use smithay::output::{Mode, Output, Scale};

    use super::*;
    use crate::{input::seat_tests::Harness, ui::kit::image::ImageStore};

    /// One main-loop turn as the backend runs it.
    fn turn(h: &mut Harness) {
        h.dispatch();
        h.state.panel_refresh();
    }

    /// Turns until `done` holds, for at most 20 s.
    fn turn_until(h: &mut Harness, what: &str, done: impl Fn(&Skarn) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(&h.state) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            h.event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut h.state)
                .expect("the event loop dispatches");
            h.state.panel_refresh();
        }
    }

    /// Attaches a peer in the helper's place: Skarn's `Hello`, not answered yet.
    fn attach(h: &mut Harness) -> (Peer, SkarnHello) {
        h.state.config.general.panel = true;
        let (mut peer, fd) = Peer::pair().unwrap();
        peer.set_timeout(Duration::from_secs(5));
        h.state.attach_for_test(fd, None);
        match peer.recv::<ToHelper>().unwrap() {
            (ToHelper::Hello(hello), _) => (peer, hello),
            (other, _) => panic!("{other:?} before the hello"),
        }
    }

    /// A peer attached and past the handshake.
    fn connected(h: &mut Harness) -> Peer {
        let (peer, _) = attach(h);
        let hello = ToSkarn::Hello(HelperHello {
            build: BUILD_ID,
            pid: 4242,
            version: "0.1.0 (test)".into(),
            services: vec![Service::Apps],
        });
        peer.send(&hello, Vec::new()).unwrap();
        turn_until(h, "the handshake", |state| state.panel.core.connected());
        peer
    }

    /// Turns until the peer receives a message `pick` takes, skipping the others.
    fn expect<T>(h: &mut Harness, peer: &mut Peer, what: &str, mut pick: impl FnMut(ToHelper) -> Option<T>) -> T {
        peer.set_timeout(Duration::from_millis(20));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            turn(h);
            while let Ok((message, _)) = peer.recv::<ToHelper>() {
                if let Some(found) = pick(message) {
                    return found;
                }
            }
        }
    }

    /// Everything the peer receives within a few turns.
    fn drain(h: &mut Harness, peer: &mut Peer) -> Vec<ToHelper> {
        peer.set_timeout(Duration::from_millis(20));
        let mut got = Vec::new();
        for _ in 0..5 {
            turn(h);
            while let Ok((message, _)) = peer.recv::<ToHelper>() {
                got.push(message);
            }
        }
        got
    }

    /// A wallpaper decode as sent: its request, width, height, `blurred`, path and fill.
    type Sent = (ReqId, u32, u32, bool, String, WallpaperFill);

    /// The wallpaper decodes among `messages`.
    fn decodes(messages: &[ToHelper]) -> Vec<Sent> {
        messages
            .iter()
            .filter_map(|message| match message {
                ToHelper::Request {
                    req,
                    body:
                        Req::WallpaperDecode {
                            path,
                            width,
                            height,
                            blurred,
                            fill,
                        },
                } => Some((*req, *width, *height, *blurred, path.clone(), *fill)),
                _ => None,
            })
            .collect()
    }

    /// Sends a `side` × `side` picture of `usage` as the helper does; its id.
    fn image(peer: &Peer, id: u8, usage: ImageUse, side: u32) -> ImageId {
        let id = ImageId([id; 16]);
        let def = ImageDef {
            id,
            usage,
            width: side,
            height: side,
            stride: side * 4,
        };
        let fd = sealed_memfd(&vec![0x80; (side * side * 4) as usize]).unwrap();
        peer.send(&ToSkarn::Image(def), vec![fd]).unwrap();
        id
    }

    /// The helper's `Prefs` choose `path`, in the batch `seq`.
    fn set_wallpaper(peer: &Peer, seq: u64, path: &str) {
        for message in [
            ToSkarn::Snapshot { domain: Domain::Prefs },
            ToSkarn::Upsert(Object::Prefs(Prefs {
                dnd: false,
                wallpaper: Some(path.into()),
                launcher_size: None,
                pinned: Vec::new(),
            })),
            ToSkarn::Done { seq },
        ] {
            peer.send(&message, Vec::new()).unwrap();
        }
    }

    /// Answers the decode `req` with the picture `id`.
    fn answer(peer: &Peer, req: ReqId, id: ImageId) {
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::Image(id)),
        };
        peer.send(&reply, Vec::new()).unwrap();
    }

    fn resize(output: &Output, size: (i32, i32)) {
        let mode = Mode {
            size: size.into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, None);
    }

    #[test]
    fn sizes_follow_the_largest_scale() {
        assert_eq!(image_sizes(1.0).tray, slot::TRAY);
        let sizes = image_sizes(1.5);
        assert_eq!(sizes.tray, 30);
        assert_eq!(sizes.clip_thumb, 624);
        assert_eq!(sizes.wall_thumb, (480, 270));
        // Within each use's limit, however large the scale.
        let huge = image_sizes(100.0);
        assert_eq!(huge.tray, 256);
        assert_eq!(huge.wall_thumb, (1024, 1024));
        assert_eq!(image_sizes(f64::NAN), image_sizes(1.0));
        assert_eq!(blurred_size((1920, 1080)), (240, 135));
        assert_eq!(blurred_size((3, 3)), (1, 1));

        let Some(mut h) = Harness::new() else {
            return;
        };
        h.add_output("A", (1920, 1080), (0, 0));
        let (_, hello) = attach(&mut h);
        assert_eq!(hello.sizes, image_sizes(1.0), "the hello's sizes");
        let mut peer = connected(&mut h);
        let big = h.add_output("B", (3840, 2160), (1920, 0));
        big.change_current_state(None, None, Some(Scale::Fractional(2.0)), None);
        let sizes = expect(&mut h, &mut peer, "the sizes at scale 2", |message| match message {
            ToHelper::Sizes(sizes) => Some(sizes),
            _ => None,
        });
        assert_eq!(sizes, image_sizes(2.0));
        // Only the largest scale counts, and a scale changed without a hook is seen too.
        big.change_current_state(None, None, Some(Scale::Fractional(1.5)), None);
        let sizes = expect(&mut h, &mut peer, "the sizes at scale 1.5", |message| match message {
            ToHelper::Sizes(sizes) => Some(sizes),
            _ => None,
        });
        assert_eq!(sizes, image_sizes(1.5));
        let more = drain(&mut h, &mut peer);
        assert!(
            !more.iter().any(|message| matches!(message, ToHelper::Sizes(_))),
            "sent once per change: {more:?}"
        );
    }

    #[test]
    fn an_invalid_memfd_is_a_protocol_error() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let def = |width, height, stride| ImageDef {
            id: ImageId([9; 16]),
            usage: ImageUse::TrayIcon,
            width,
            height,
            stride,
        };
        let unsealed = rustix::fs::memfd_create("skarn-image", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&unsealed, 16).unwrap();
        let cases: Vec<(&str, ImageDef, OwnedFd)> = vec![
            ("an unsealed memfd", def(2, 2, 8), unsealed),
            (
                "a memfd shorter than its rows",
                def(2, 2, 8),
                sealed_memfd(&[0; 12]).unwrap(),
            ),
            (
                "a memfd longer than its rows",
                def(2, 2, 8),
                sealed_memfd(&[0; 20]).unwrap(),
            ),
        ];
        for (why, def, fd) in cases {
            h.state.panel.core.helper.policy.reset();
            let mut peer = connected(&mut h);
            peer.send(&ToSkarn::Image(def), vec![fd]).unwrap();
            turn(&mut h);
            peer.set_timeout(Duration::from_secs(5));
            assert!(peer.wait_closed().is_ok(), "{why}: the link is closed");
            assert!(
                h.state.panel.core.helper.is_backing_off(),
                "{why}: restarted by the policy"
            );
            assert!(
                h.state.decorations.images().get(key(ImageId([9; 16]))).is_none(),
                "{why}"
            );
            assert!(h.state.panel.core.images.held_images().is_empty(), "{why}");
        }

        // A good one is stored, and held for the next helper's hello.
        let peer = connected(&mut h);
        let id = image(&peer, 3, ImageUse::TrayIcon, 4);
        turn_until(&mut h, "the image", |state| {
            state.decorations.images().get(key(id)).is_some()
        });
        assert_eq!(h.state.panel.core.images.held_images(), vec![id]);
        assert!(h.state.panel.core.connected());
    }

    #[test]
    fn evictions_are_released_and_held_images_go_in_the_next_hello() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        // Room for two 64 × 64 pictures (16 KiB each).
        *h.state.decorations.images_mut() = ImageStore::with_budget(40 << 10);
        let mut peer = connected(&mut h);
        let first = image(&peer, 1, ImageUse::Art, 64);
        let second = image(&peer, 2, ImageUse::Art, 64);
        let third = image(&peer, 3, ImageUse::Art, 64);
        turn_until(&mut h, "the images", |state| {
            state.decorations.images().get(key(third)).is_some()
        });
        let released = expect(&mut h, &mut peer, "the release", |message| match message {
            ToHelper::ImageRelease { ids } => Some(ids),
            _ => None,
        });
        assert_eq!(released, vec![first], "the least recently used one");
        assert_eq!(h.state.panel.core.images.held_images(), vec![second, third]);

        // Wanted again: asked for once, however often the UI asks.
        h.state.panel_want_images(&[first, second]);
        h.state.panel_want_images(&[first]);
        let wanted = expect(&mut h, &mut peer, "the want", |message| match message {
            ToHelper::ImageWanted { ids } => Some(ids),
            _ => None,
        });
        assert_eq!(wanted, vec![first]);
        peer.send(&ToSkarn::ImageGone { id: first }, Vec::new()).unwrap();
        turn(&mut h);
        h.state.panel_want_images(&[first]);
        let more = drain(&mut h, &mut peer);
        assert!(
            !more
                .iter()
                .any(|message| matches!(message, ToHelper::ImageWanted { .. })),
            "a gone image is not asked for again: {more:?}"
        );

        // The next helper hears what Skarn holds.
        let (_, hello) = attach(&mut h);
        assert_eq!(hello.held_images, vec![second, third]);
    }

    #[test]
    fn a_large_copy_runs_on_skarn_panel_img() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let copied = std::rc::Rc::new(std::cell::RefCell::new(None));
        let into = copied.clone();
        h.state
            .panel_copy_memfds(vec![sealed_memfd(b"hello").unwrap()], 1 << 30, move |_, result| {
                *into.borrow_mut() = Some(result);
            });
        let small = copied.borrow_mut().take().expect("copied at once");
        assert_eq!(&*small.unwrap()[0], b"hello");
        assert!(h.state.panel.core.images.copy_threads.is_empty(), "inline");

        let mut bytes = vec![0u8; 64 << 20];
        bytes[12345] = 7;
        let big = sealed_memfd(&bytes).unwrap();
        drop(bytes);
        let into = copied.clone();
        h.state.panel_copy_memfds(vec![big], 1 << 30, move |_, result| {
            *into.borrow_mut() = Some(result);
        });
        assert!(copied.borrow().is_none(), "not on the main thread");
        let deadline = Instant::now() + Duration::from_secs(20);
        while copied.borrow().is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for the copy");
            turn(&mut h);
        }
        let big = copied.borrow_mut().take().unwrap().unwrap();
        assert_eq!(big[0].len(), 64 << 20);
        assert_eq!(big[0][12345], 7);
        assert_eq!(
            h.state.panel.core.images.copy_threads,
            vec!["skarn-panel-img".to_owned()]
        );

        // An unsealed memfd or one over the limit fails.
        let unsealed = rustix::fs::memfd_create("skarn-clip", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        assert_eq!(copy_memfd(&unsealed, 1 << 20).unwrap_err(), CopyError::NotSealed);
        let long = sealed_memfd(&[1; 100]).unwrap();
        assert_eq!(copy_memfd(&long, 99).unwrap_err(), CopyError::TooLarge(99));
        assert_eq!(copy_memfd(&sealed_memfd(&[]).unwrap(), 0).unwrap().len(), 0);
    }

    #[test]
    fn the_wallpaper_is_decoded_per_output_size_and_replaced_after_the_fade() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let a = h.add_output("A", (1920, 1080), (0, 0));
        let mut peer = connected(&mut h);
        h.state.panel.config.wallpaper.fill = crate::panel::config::WallpaperFill::Contain;
        assert!(
            decodes(&drain(&mut h, &mut peer)).is_empty(),
            "nothing before the helper's Prefs"
        );

        // Chosen: the sharp and the blurred picture, with the fill.
        set_wallpaper(&peer, 1, "/w/one.png");
        let sent = decodes(&drain(&mut h, &mut peer));
        let shape: Vec<_> = sent.iter().map(|d| (d.1, d.2, d.3, d.4.as_str(), d.5)).collect();
        assert_eq!(
            shape,
            vec![
                (1920, 1080, false, "/w/one.png", WallpaperFill::Contain),
                (240, 135, true, "/w/one.png", WallpaperFill::Contain),
            ]
        );
        // Another output of the same size needs no decode of its own.
        let b = h.add_output("B", (1920, 1080), (1920, 0));
        assert!(decodes(&drain(&mut h, &mut peer)).is_empty(), "one decode per size");

        // The answers.
        let sharp = image(&peer, 10, ImageUse::Wallpaper, 4);
        let blurred = image(&peer, 11, ImageUse::WallpaperBlurred, 2);
        answer(&peer, sent[0].0, sharp);
        answer(&peer, sent[1].0, blurred);
        turn_until(&mut h, "the wallpaper", |state| {
            state.panel_wallpaper(&a).blurred.is_some()
        });
        let shown = WallpaperImages {
            sharp: Some(sharp),
            blurred: Some(blurred),
        };
        assert_eq!(h.state.panel_wallpaper(&a), shown);
        assert_eq!(h.state.panel_wallpaper(&b), shown);

        // A resize asks for both again, at the new size.
        resize(&a, (2560, 1440));
        let sent = decodes(&drain(&mut h, &mut peer));
        let shape: Vec<_> = sent.iter().map(|d| (d.1, d.2, d.3)).collect();
        assert_eq!(shape, vec![(2560, 1440, false), (320, 180, true)]);
        assert_eq!(
            h.state.panel_wallpaper(&a),
            WallpaperImages::default(),
            "not decoded yet"
        );
        assert_eq!(h.state.panel_wallpaper(&b), shown);
        let big = image(&peer, 12, ImageUse::Wallpaper, 4);
        answer(&peer, sent[0].0, big);
        turn_until(&mut h, "the resized wallpaper", |state| {
            state.panel_wallpaper(&a).sharp == Some(big)
        });

        // A new choice: new pictures, and the old ones released once the fade is over.
        set_wallpaper(&peer, 2, "/w/two.png");
        let sent = decodes(&drain(&mut h, &mut peer));
        let at_b: Vec<&Sent> = sent.iter().filter(|d| d.1 == 1920 || d.1 == 240).collect();
        assert_eq!(at_b.len(), 2, "{sent:?}");
        assert!(at_b.iter().all(|d| d.4 == "/w/two.png"), "{sent:?}");
        let new_sharp = image(&peer, 20, ImageUse::Wallpaper, 4);
        let new_blurred = image(&peer, 21, ImageUse::WallpaperBlurred, 2);
        for sent in at_b {
            answer(&peer, sent.0, if sent.3 { new_blurred } else { new_sharp });
        }
        turn_until(&mut h, "the new wallpaper", |state| {
            state.panel_wallpaper(&b).blurred == Some(new_blurred)
        });
        assert_eq!(h.state.panel_wallpaper(&b).sharp, Some(new_sharp));
        // During the fade the old pictures are still there.
        let store = h.state.decorations.images();
        assert!(store.get(key(sharp)).is_some() && store.get(key(blurred)).is_some());
        let more = drain(&mut h, &mut peer);
        assert!(
            !more
                .iter()
                .any(|message| matches!(message, ToHelper::ImageRelease { .. })),
            "{more:?}"
        );
        h.state
            .panel
            .core
            .clock
            .advance(Duration::from_millis(400) + FADE_GRACE);
        h.state.panel.core.dirty = true;
        let mut released = expect(&mut h, &mut peer, "the release", |message| match message {
            ToHelper::ImageRelease { ids } => Some(ids),
            _ => None,
        });
        released.sort();
        assert_eq!(released, vec![sharp, blurred]);
        let store = h.state.decorations.images();
        assert!(store.get(key(sharp)).is_none() && store.get(key(blurred)).is_none());
        assert!(store.get(key(new_sharp)).is_some(), "the one shown stays");
        assert!(store.get(key(big)).is_some(), "shown until its size's new one comes");
    }

    #[test]
    fn a_wallpaper_decode_goes_again_to_the_next_helper() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let a = h.add_output("A", (1280, 720), (0, 0));
        let mut peer = connected(&mut h);
        set_wallpaper(&peer, 1, "/w/one.png");
        assert_eq!(decodes(&drain(&mut h, &mut peer)).len(), 2);
        // The helper goes away before answering.
        drop(peer);
        turn_until(&mut h, "the link's end", |state| !state.panel.core.connected());
        let mut peer = connected(&mut h);
        assert!(decodes(&drain(&mut h, &mut peer)).is_empty(), "the Prefs are stale");
        set_wallpaper(&peer, 1, "/w/one.png");
        let sent = decodes(&drain(&mut h, &mut peer));
        assert_eq!(sent.len(), 2, "sent again once the Prefs came: {sent:?}");
        assert_eq!(h.state.panel_wallpaper(&a), WallpaperImages::default());
    }
}
