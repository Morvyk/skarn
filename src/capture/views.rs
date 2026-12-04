//! Views: offscreen images that keep showing a scene, the mirrors the all-outputs source is composed of,
//! and the live thumbnails the compositor's own dialogs show.
//!
//! A [`SceneView`] is a texture a damage tracker keeps up to date with an element list: each
//! update redraws only what changed since the last one, and records that change as the texture's
//! damage. Whatever draws the texture in its turn (through [`SceneView::element`]) therefore sees
//! exactly the part of it that changed, the way it sees a client surface's damage: a damage
//! tracker drawing the view redraws, and reports, no more than that. The view keeps the damage of
//! its last [`DAMAGE_HISTORY`] updates ([`ViewTexture`]), so this holds for trackers that draw it
//! less often than it is updated too: a 30 fps capture of the all-outputs source while an output repaints
//! at 144 Hz, a 15 fps thumbnail of a 240 Hz output.
//!
//! # Mirrors
//!
//! The all-outputs source, the portal's "All monitors", is every output at once in the global layout.
//! It is composed of one mirror per output ([`Mirrors`]): a view of the output's scene at the
//! output's own resolution and scale, upright and in sRGB like every capture, without the
//! pointer. The all-outputs capture draws each mirror where its output is in the layout, at the
//! all-outputs scale, over opaque black, and the pointer in front ([`all_outputs_scene`]).
//!
//! Drawing the outputs' element lists straight into the all-outputs source instead would go wrong where
//! the outputs do not simply tile the layout. A window spanning two outputs is in both lists:
//! drawn from both, a translucent window would be blended twice where the outputs meet or
//! overlap. And a window hanging into the gap between differently sized outputs would show there,
//! although no screen shows it. A mirror is exactly what one screen shows, cut at that screen's
//! edges, for one extra damage-only draw per repaint of the output.
//!
//! A mirror is brought up to date whenever its output repaints while a session captures all
//! outputs ([`Skarn::capture_after_output_render`]), whether an all-outputs frame is pending or
//! not: an output that goes idle afterwards would otherwise keep a stale mirror, and the
//! all-outputs source would show the stale content for as long as nothing changes on that output. The
//! all-outputs frames themselves are drawn in the capture pass ([`Skarn::capture_all_outputs`]),
//! when a mirror changed or the pointer moved. A frame drawn while an output has no mirror yet
//! (the all-outputs capture just began, or the output was just plugged in) waits for it for
//! [`MIRROR_WAIT`] at most, and the output is asked to repaint; an output that still has none
//! by then is black in the frame. Mirrors go with their output, and all of them once neither a
//! all-outputs session nor a thumbnail needs them: each holds a whole output's worth of video
//! memory.
//!
//! # Thumbnails
//!
//! The screencast picker shows every source it offers as a live thumbnail
//! ([`CaptureState::thumbnail_create`]): a small image of the source, aspect-fitted into the
//! tile, sRGB SDR like every capture, which never shows Skarn's overlays (the picker itself
//! included, so an output's thumbnail is no hall of mirrors) and, unless asked, not the pointer.
//!
//! A thumbnail is drawn in two steps. The source is first drawn into a view twice the
//! thumbnail's size ([`ThumbnailSizes`]; the source's own size when that is smaller), and the
//! view is then drawn into the thumbnail at half its size. At exactly 2:1, bilinear sampling
//! averages each 2 × 2 block of the view, a box filter: every pixel of the thumbnail is the
//! average of four samples of the source rather than one, so fine detail (text, thin lines)
//! breaks up and flickers far less than in a single step, without the mipmaps the renderer does
//! not have. Both steps go through damage trackers, so a small change of the source redraws a
//! small part of either image, and reaches the thumbnail's consumer as that part's damage.
//!
//! * A **window** is drawn into its view from its scene ([`window_scene`]): its client area,
//!   without Skarn's decorations, like a window capture: raw pixels, with no rule opacity and no
//!   blur (contract §3.5).
//! * An **output** is drawn from its mirror, a view at the output's native resolution. Drawing
//!   the output's scene at the view's scale instead would draw its windows' decorations at that
//!   scale too, and the decorations keep each window's title at one scale only: the display and
//!   the thumbnail would take turns rendering it again. The mirror holds what the screen shows,
//!   blur and rule opacity included: the output hook runs the scene's blur jobs before it updates
//!   the mirror.
//! * **All outputs** are composed of the mirrors of every output, as its captures are.
//!
//! Mirrors exist while a thumbnail of an output or of the all-outputs source does, and are brought up to
//! date whenever their output repaints, as for all-outputs sessions; the thumbnails themselves are
//! drawn in the capture pass ([`Skarn::capture_thumbnails`]). A thumbnail is looked at only when
//! its source may have changed: its output's mirror (any mirror, for the all-outputs source) drew
//! something, its window's client committed, its source moved or changed size, or the pointer
//! moved for one that paints it. It is then drawn at most [`MAX_THUMBNAIL_FPS`] times a second
//! (its [`ThumbnailSpec::max_fps`] may ask for fewer); the capture pass runs again when one it
//! held back is due. An idle screen thus costs its thumbnails nothing. A thumbnail that was drawn
//! is announced through [`Skarn::on_capture_thumbnails_updated`], whose consumers repaint where
//! they show it. A window the display shows nowhere gets its frame callbacks from the updates of
//! its thumbnails, whether they drew something or not, at their rate
//! ([`Skarn::thumbnail_frame_callbacks`]).
//!
//! `SKARN_DEBUG_THUMBNAILS=1` ([`debug_thumbnails`]) gives every output, every listed window and
//! the all-outputs source a thumbnail, and shows every thumbnail in a strip at the top-left corner of
//! every output ([`overlay_elements`]), to check thumbnails without the picker.
//!
//! [`all_outputs_scene`]: super::scene::all_outputs_scene
//! [`window_scene`]: super::scene::window_scene
//! [`Skarn::capture_after_output_render`]: crate::state::Skarn::capture_after_output_render
//! [`Skarn::capture_all_outputs`]: crate::state::Skarn::capture_all_outputs
//! [`Skarn::capture_thumbnails`]: crate::state::Skarn::capture_thumbnails
//! [`Skarn::on_capture_thumbnails_updated`]: crate::state::Skarn::on_capture_thumbnails_updated
//! [`Skarn::thumbnail_frame_callbacks`]: crate::state::Skarn::thumbnail_frame_callbacks
//! [`CaptureState::thumbnail_create`]: super::CaptureState::thumbnail_create
//! [`overlay_elements`]: crate::backend::overlay::overlay_elements

use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap, HashSet},
    os::fd::OwnedFd,
    rc::Rc,
    sync::OnceLock,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::{texture::TextureRenderElement, Id, Kind, RenderElement},
            sync::SyncPoint,
            utils::DamageBag,
            Bind, Color32F, ContextId, Offscreen, Renderer,
        },
    },
    desktop::Window,
    input::pointer::CursorImageStatus,
    output::{Output, WeakOutput},
    reexports::wayland_server::{backend::ClientId, Resource},
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::seat::WaylandFocus,
};
use tracing::{debug, info, trace, warn};

use super::{
    geometry::SourceGeometry,
    render::{fence_fd, CallbackPace},
    scene::{self, CapturePointer, CaptureScene},
    source::CaptureSource,
    toplevels::ToplevelId,
    WindowPlace,
};
use crate::{
    color::OutputColorState,
    render::{VulkanError, VulkanRenderer, VulkanTexture},
    state::Skarn,
};

/// How long an all-outputs frame waits for the mirrors of outputs that have none yet: long enough
/// for every output to repaint once, short enough to go unnoticed when one cannot.
pub const MIRROR_WAIT: Duration = Duration::from_millis(100);

/// How many updates of a view its damage history holds (see the module documentation). An
/// element made from the view before more updates than this is drawn whole again, and reported
/// whole as damage. Smithay's `TextureRenderBuffer` keeps 4, fewer than a mirror is updated
/// between two frames of a 30 fps all-outputs capture while its output repaints at 144 Hz: every
/// such frame would redraw the whole output, and a capture into shared memory read it back
/// whole. 32 covers a 240 Hz output drawn 7.5 times a second, while the history stays a few
/// rectangles per update.
pub const DAMAGE_HISTORY: usize = 32;

/// The texture of a view with the damage of its updates, which the elements made from it carry:
/// what smithay's `TextureRenderBuffer` is, with a deeper history ([`DAMAGE_HISTORY`]). Its
/// buffer scale is 1 and it is upright, so its logical space is its pixel space.
#[derive(Debug)]
pub struct ViewTexture {
    /// The id of every element made from it: a damage tracker takes them for one element, whose
    /// damage since it last drew it the history answers.
    id: Id,
    /// The renderer the texture belongs to.
    context_id: ContextId<VulkanTexture>,
    texture: VulkanTexture,
    /// The damage of its last updates, in its pixels.
    damage: DamageBag<i32, Buffer>,
}

impl ViewTexture {
    /// `texture`, of `renderer`, as it is: elements made from it before an update carry no
    /// damage, and a tracker that never drew it draws it whole.
    pub fn new(renderer: &VulkanRenderer, texture: VulkanTexture) -> Self {
        ViewTexture {
            id: Id::new(),
            context_id: renderer.context_id(),
            texture,
            damage: DamageBag::new(DAMAGE_HISTORY),
        }
    }

    /// The texture.
    // Read back by the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn texture(&self) -> &VulkanTexture {
        &self.texture
    }

    /// The texture as an element whose top-left corner is at `location` (physical, in the
    /// target), showing `src` of it (in its pixels; `None` for all of it) drawn at `size`
    /// (logical, scaled by the target's scale; `None` for the size of `src`), with `alpha`
    /// (`None` for opaque). It carries the texture's damage: a damage tracker that drew an
    /// element of it before gets only what the updates since then changed, as long as there
    /// were at most [`DAMAGE_HISTORY`] of them. Untagged, so drawn as sRGB SDR.
    pub fn element(
        &self,
        location: Point<f64, Physical>,
        alpha: Option<f32>,
        src: Option<Rectangle<f64, Logical>>,
        size: Option<Size<i32, Logical>>,
    ) -> TextureRenderElement<VulkanTexture> {
        TextureRenderElement::from_texture_with_damage(
            self.id.clone(),
            self.context_id.clone(),
            location,
            self.texture.clone(),
            1,
            Transform::Normal,
            alpha,
            src,
            size,
            None,
            self.damage.snapshot(),
            Kind::Unspecified,
        )
    }
}

/// An offscreen texture that a damage tracker keeps showing an element list (see the module
/// documentation).
#[derive(Debug)]
pub(crate) struct SceneView {
    /// The texture's size in pixels, and the size of the tracker's output.
    size: Size<i32, Physical>,
    /// The scale the elements it shows are built at.
    scale: Scale<f64>,
    /// Draws the elements into the texture, damage only once it holds a frame.
    tracker: OutputDamageTracker,
    /// The texture with the damage of every update, which elements made from it carry.
    texture: ViewTexture,
    /// Whether an update has drawn into the texture: until then it has no content, and the
    /// first update draws it whole.
    drawn: bool,
}

impl SceneView {
    /// A view of `size` pixels showing elements built at `scale`, with nothing drawn yet.
    pub fn new(
        renderer: &mut VulkanRenderer,
        size: Size<i32, Physical>,
        scale: Scale<f64>,
    ) -> Result<Self, VulkanError> {
        let texture = renderer.create_buffer(Fourcc::Argb8888, (size.w, size.h).into())?;
        Ok(SceneView {
            size,
            scale,
            tracker: OutputDamageTracker::new(size, scale, Transform::Normal),
            texture: ViewTexture::new(renderer, texture),
            drawn: false,
        })
    }

    /// Whether this view has `size` pixels and shows elements built at `scale`.
    pub fn fits(&self, size: Size<i32, Physical>, scale: Scale<f64>) -> bool {
        self.size == size && self.scale == scale
    }

    /// Whether the texture holds a frame.
    pub fn is_drawn(&self) -> bool {
        self.drawn
    }

    /// The texture's size in pixels.
    pub fn size(&self) -> Size<i32, Physical> {
        self.size
    }

    /// The texture with the damage of every update, for elements that show only part of it.
    pub fn texture(&self) -> &ViewTexture {
        &self.texture
    }

    /// Draws what changed in `elements` (front to back, on `clear`) since the last update into
    /// the texture, and adds it to the texture's damage. Returns the render's sync point, or
    /// `None` when nothing changed and nothing was drawn. After a failure the next update draws
    /// the whole texture again.
    pub fn update<E: RenderElement<VulkanRenderer>>(
        &mut self,
        renderer: &mut VulkanRenderer,
        elements: &[E],
        clear: Color32F,
    ) -> Result<Option<SyncPoint>, VulkanError> {
        // Age 1: the texture holds the tracker's last frame, as nothing else draws into it.
        let age = usize::from(self.drawn);
        let tracker = &mut self.tracker;
        let rendered = renderer.bind(&mut self.texture.texture).and_then(|mut target| {
            match tracker.render_output(renderer, &mut target, age, elements, clear) {
                Ok(result) => Ok(result),
                Err(DamageError::Rendering(err)) => Err(err),
                Err(DamageError::OutputNoMode(_)) => Err(VulkanError::Other("view tracker without a mode".into())),
            }
        });
        let result = match rendered {
            Ok(result) => result,
            Err(err) => {
                self.tracker = OutputDamageTracker::new(self.size, self.scale, Transform::Normal);
                self.drawn = false;
                return Err(err);
            }
        };
        let Some(damage) = result.damage else {
            return Ok(None);
        };
        // Upright, with the origin at the top-left corner: the tracker's physical coordinates are
        // the texture's pixels.
        self.texture.damage.add(
            damage
                .iter()
                .map(|rect| Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())),
        );
        self.drawn = true;
        Ok(Some(result.sync))
    }

    /// The whole view as an element whose top-left corner is at `location` (physical, in the
    /// target) and which is drawn at `size` (logical, scaled by the target's scale). It carries
    /// the view's damage: a damage tracker that drew an element of this view before gets only
    /// what the updates since then changed. Untagged, so drawn as sRGB SDR, which a view drawn
    /// in [`OutputColorState::SDR`](crate::color::OutputColorState::SDR) holds.
    pub fn element(
        &self,
        location: Point<f64, Physical>,
        size: Size<i32, Logical>,
    ) -> TextureRenderElement<VulkanTexture> {
        let src = Rectangle::from_size((f64::from(self.size.w), f64::from(self.size.h)).into());
        self.texture.element(location, None, Some(src), Some(size))
    }
}

/// The mirrors of the outputs, while a session captures the all-outputs source (see the module
/// documentation).
#[derive(Debug, Default)]
pub struct Mirrors {
    /// Each output's mirror, by output.
    views: HashMap<WeakOutput, SceneView>,
    /// A mirror was drawn since the capture pass last looked.
    changed: bool,
}

impl Mirrors {
    /// Brings the mirror of `output` up to date with `elements` (the output's scene without the
    /// pointer, built at `scale`, on `clear`), for an output of `size` pixels; makes the mirror
    /// first when the output has none of that size and scale. Returns the render's sync point,
    /// or `None` when nothing changed. A mirror that failed is dropped: the output's next repaint
    /// makes it again.
    pub(crate) fn update<E: RenderElement<VulkanRenderer>>(
        &mut self,
        renderer: &mut VulkanRenderer,
        output: &Output,
        size: Size<i32, Physical>,
        scale: Scale<f64>,
        elements: &[E],
        clear: Color32F,
    ) -> Result<Option<SyncPoint>, VulkanError> {
        let key = output.downgrade();
        let view = match self.views.entry(key.clone()) {
            Entry::Occupied(entry) if entry.get().fits(size, scale) => entry.into_mut(),
            Entry::Occupied(mut entry) => {
                // A new mode, scale or transform: the all-outputs source draws the new mirror whole.
                entry.insert(SceneView::new(renderer, size, scale)?);
                entry.into_mut()
            }
            Entry::Vacant(entry) => entry.insert(SceneView::new(renderer, size, scale)?),
        };
        match view.update(renderer, elements, clear) {
            Ok(sync) => {
                self.changed |= sync.is_some();
                Ok(sync)
            }
            Err(err) => {
                self.views.remove(&key);
                Err(err)
            }
        }
    }

    /// The mirror of `output`, once it holds a frame.
    pub(crate) fn get(&self, output: &Output) -> Option<&SceneView> {
        self.views.get(&output.downgrade()).filter(|view| view.is_drawn())
    }

    /// Whether a mirror was drawn since this was last asked.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// `output` is going away: so does its mirror.
    pub fn remove(&mut self, output: &Output) {
        self.views.remove(&output.downgrade());
    }

    /// Drops the mirrors of outputs not in `outputs` (the outputs the layout still has).
    pub fn retain(&mut self, outputs: &[Output]) {
        self.views
            .retain(|mirrored, _| outputs.iter().any(|output| output == mirrored));
    }

    /// Drops the mirrors of the outputs `keep` refuses (no session captures the all-outputs source any
    /// more; thumbnails may still need some), and forgets whether a mirror changed: an all-outputs
    /// session that begins later draws its first frame whole anyway.
    pub fn retain_where(&mut self, keep: impl Fn(&WeakOutput) -> bool) {
        self.views.retain(|mirrored, _| keep(mirrored));
        self.changed = false;
    }

    /// Whether there are no mirrors.
    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
}

/*
 * Thumbnails.
 */

/// The most times a second a thumbnail is drawn: the panel's hover previews play at this rate
/// (03 C15). A picker full of thumbnails asks for fewer ([`crate::ui::thumbs::PICKER_FPS`]).
pub const MAX_THUMBNAIL_FPS: u32 = 30;

/// The box the thumbnails `SKARN_DEBUG_THUMBNAILS` makes fit into, in pixels.
const DEBUG_THUMBNAIL_SIZE: (i32, i32) = (256, 160);

/// Whether `SKARN_DEBUG_THUMBNAILS=1` was set when Skarn started: every output, every listed
/// window and the all-outputs source then have a thumbnail, and every thumbnail is shown in a strip on
/// every output (see the module documentation). Read once.
pub fn debug_thumbnails() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| {
        let debug = std::env::var_os("SKARN_DEBUG_THUMBNAILS").is_some_and(|value| value == "1");
        if debug {
            info!("SKARN_DEBUG_THUMBNAILS=1: every output and window has a thumbnail, shown on every output");
        }
        debug
    })
}

/// Identifies a thumbnail. Ids are never reused, and order thumbnails by when they were made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ThumbnailId(u64);

/// What a thumbnail shows, how large and how often.
#[derive(Clone, Debug)]
pub struct ThumbnailSpec {
    /// An output, a window of the toplevel list or the all-outputs source. An invalid source never shows
    /// anything.
    pub source: CaptureSource,
    /// The box the thumbnail fits into, in pixels of the output that shows it. The source keeps
    /// its aspect, and is never drawn larger than it is.
    pub max_size: Size<i32, Physical>,
    /// How many times a second it is drawn at most, [`MAX_THUMBNAIL_FPS`] at the most; 0 draws
    /// it once, a snapshot.
    pub max_fps: u32,
    /// Whether the pointer shows in it where it is over the source.
    pub paint_cursor: bool,
    /// Whether a window marked "no screen cast" is black in it ([`super::shield`]): the share
    /// dialog's thumbnails, which show what would be sent. The hover previews and the window
    /// switcher are the user's own view of their windows and show them. An output's thumbnail is
    /// drawn from its mirror, which is a capture and has such windows black either way.
    pub shield: bool,
}

/// A thumbnail's image, as [`CaptureState::thumbnail_view`](super::CaptureState::thumbnail_view)
/// hands it out.
#[derive(Debug)]
pub struct ThumbnailView<'a> {
    /// The image's size in pixels: the source aspect-fitted into the thumbnail's `max_size`.
    pub size: Size<i32, Physical>,
    /// Whether the source still exists. The image of a source that went away keeps what it last
    /// showed.
    pub source_alive: bool,
    texture: &'a ViewTexture,
}

impl<'a> ThumbnailView<'a> {
    /// The image with its damage, for callers that make their element themselves.
    pub fn texture(&self) -> &'a ViewTexture {
        self.texture
    }

    /// The image as an element whose top-left corner is at `location` (physical, relative to the
    /// output), showing `src` of it (in its pixels; `None` for all of it) drawn at `size`
    /// (logical, scaled by the output's scale), with `alpha`. It carries the image's damage: a
    /// damage tracker that drew it before redraws only what changed since. Untagged: the image is
    /// sRGB SDR, which callers say by wrapping it in
    /// `ColorManaged::new(.., ImageDescription::SDR_SRGB, output_color)`.
    pub fn element(
        &self,
        location: Point<f64, Physical>,
        src: Option<Rectangle<f64, Logical>>,
        size: Size<i32, Logical>,
        alpha: f32,
    ) -> TextureRenderElement<VulkanTexture> {
        // Without a `src`, the element would take `size` for the part of the image it shows.
        let whole = Rectangle::from_size((f64::from(self.size.w), f64::from(self.size.h)).into());
        self.texture
            .element(location, Some(alpha), Some(src.unwrap_or(whole)), Some(size))
    }
}

/// The sizes a thumbnail is drawn at (see the module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThumbnailSizes {
    /// The thumbnail: the source aspect-fitted into the maximum size, never larger than the
    /// source.
    pub image: Size<i32, Physical>,
    /// What the source is drawn into first: twice the thumbnail, or the source's own size when
    /// that is smaller.
    pub view: Size<i32, Physical>,
}

impl ThumbnailSizes {
    /// The sizes of a thumbnail that fits into `max` pixels, of a source that is `source` pixels
    /// at its own scale.
    pub fn new(source: Size<i32, Physical>, max: Size<i32, Physical>) -> Self {
        let source = Size::<i32, Physical>::from((source.w.max(1), source.h.max(1)));
        let max = Size::<i32, Physical>::from((max.w.max(1), max.h.max(1)));
        let factor = (f64::from(max.w) / f64::from(source.w))
            .min(f64::from(max.h) / f64::from(source.h))
            .min(1.0);
        let fitted = |side: i32, limit: i32| ((f64::from(side) * factor).round() as i32).clamp(1, limit);
        let image = Size::from((fitted(source.w, max.w), fitted(source.h, max.h)));
        let double = image.upscale(2);
        let view = if double.w <= source.w && double.h <= source.h {
            double
        } else {
            source
        };
        ThumbnailSizes { image, view }
    }
}

/// How a source whose area in the global layout is `area` is drawn into a view of `view` pixels:
/// stretched to fill it exactly. The view has the area's aspect up to the rounding of its sides,
/// so the two directions' scales differ by far less than a pixel over the view; one scale for
/// both would leave a line of the clear colour at the right or bottom edge, or cut one off.
pub(crate) fn view_geometry(area: Rectangle<i32, Logical>, view: Size<i32, Physical>) -> SourceGeometry {
    let scale = Scale {
        x: f64::from(view.w) / f64::from(area.size.w.max(1)),
        y: f64::from(view.h) / f64::from(area.size.h.max(1)),
    };
    SourceGeometry {
        size: view,
        scale,
        origin: area.loc.to_f64(),
        fit: None,
    }
}

/// When a thumbnail is drawn: once its source may have changed, and no sooner after the last
/// time than its rate allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Throttle {
    /// The shortest time between two updates; `None` for a snapshot, drawn once.
    interval: Option<Duration>,
    /// When it was last brought up to date, or tried to be.
    last: Option<Instant>,
    /// The source may show something the thumbnail does not.
    dirty: bool,
    /// The snapshot was taken, with nothing missing.
    taken: bool,
}

/// When a thumbnail is brought up to date next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Due {
    Now,
    /// When its rate allows.
    At(Instant),
    /// Once its source changes.
    Idle,
}

impl Throttle {
    /// A thumbnail drawn `max_fps` times a second at most (0: once), whose first image is due.
    pub fn new(max_fps: u32) -> Self {
        let interval = (max_fps > 0).then(|| Duration::from_secs(1) / max_fps.min(MAX_THUMBNAIL_FPS));
        Throttle {
            interval,
            last: None,
            dirty: true,
            taken: false,
        }
    }

    /// The source may have changed.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// When the thumbnail is to be brought up to date, at `now`.
    pub fn due(&self, now: Instant) -> Due {
        if !self.dirty || self.taken {
            return Due::Idle;
        }
        match (self.interval, self.last) {
            (Some(interval), Some(last)) if last + interval > now => Due::At(last + interval),
            _ => Due::Now,
        }
    }

    /// The thumbnail was brought up to date at `now`, whether that drew anything or not;
    /// `complete` when nothing it is drawn from was missing (an output without a mirror yet,
    /// whose mirror marks it dirty once it comes).
    pub fn updated(&mut self, now: Instant, complete: bool) {
        self.last = Some(now);
        self.dirty = false;
        self.taken = self.interval.is_none() && complete;
    }

    /// Bringing the thumbnail up to date failed at `now`: it is tried again once its rate
    /// allows.
    pub fn failed(&mut self, now: Instant) {
        self.last = Some(now);
    }
}

/// A thumbnail and what it is drawn from.
#[derive(Debug)]
pub(crate) struct Thumbnail {
    spec: ThumbnailSpec,
    throttle: Throttle,
    /// How its view was drawn the last time: a source that moved or changed its size or scale
    /// may look different.
    geometry: Option<SourceGeometry>,
    /// The source, at twice the thumbnail's size.
    view: Option<SceneView>,
    /// The thumbnail itself, drawn from the view.
    image: Option<SceneView>,
    /// Whether the source existed at the last capture pass.
    alive: bool,
    /// The last update failed: another failure is not worth another warning.
    failing: bool,
}

impl Thumbnail {
    fn new(spec: ThumbnailSpec) -> Self {
        Thumbnail {
            throttle: Throttle::new(spec.max_fps),
            spec,
            geometry: None,
            view: None,
            image: None,
            alive: true,
            failing: false,
        }
    }

    /// Draws what changed in `elements` (the source's scene, front to back, over `clear`, built
    /// for `geometry`, the view's) into the view, and what that changed into the thumbnail, of
    /// `sizes`. Returns the sync point of the last render, `None` when nothing changed. A view of
    /// another size or scale is made anew and drawn whole; a thumbnail of a new size replaces the
    /// old one once it is drawn, so the old one shows until then. After a failure both are drawn
    /// whole the next time.
    fn update<E: RenderElement<VulkanRenderer>>(
        &mut self,
        renderer: &mut VulkanRenderer,
        sizes: ThumbnailSizes,
        geometry: &SourceGeometry,
        elements: &[E],
        clear: Color32F,
    ) -> Result<Option<SyncPoint>, VulkanError> {
        let mut view = match self.view.take() {
            Some(view) if view.fits(geometry.size, geometry.scale) => view,
            _ => SceneView::new(renderer, geometry.size, geometry.scale)?,
        };
        // A view that failed is dropped here.
        let Some(view_sync) = view.update(renderer, elements, clear)? else {
            self.view = Some(view);
            return Ok(None);
        };
        let unscaled = Scale::from(1.0);
        let mut replacement = None;
        let image = match self.image.as_mut() {
            Some(image) if image.fits(sizes.image, unscaled) => image,
            _ => replacement.insert(SceneView::new(renderer, sizes.image, unscaled)?),
        };
        // The whole view at the thumbnail's size. At exactly 2:1 every pixel of the thumbnail is
        // sampled where four pixels of the view meet, and bilinear filtering takes their average.
        let element = view.element(Point::default(), (sizes.image.w, sizes.image.h).into());
        // When this fails the view is dropped too: what it drew never reached the thumbnail.
        let drawn = image.update(renderer, &[element], Color32F::TRANSPARENT)?;
        if let Some(image) = replacement {
            self.image = Some(image);
        }
        self.view = Some(view);
        Ok(drawn.or(Some(view_sync)))
    }

    /// The thumbnail was brought up to date at `now` from its source as `geometry` draws it;
    /// `complete` when nothing it is drawn from was missing.
    pub fn updated(&mut self, now: Instant, geometry: SourceGeometry, complete: bool) {
        self.throttle.updated(now, complete);
        self.geometry = Some(geometry);
        self.failing = false;
    }

    /// Bringing the thumbnail up to date failed at `now` with `err`.
    fn failed(&mut self, now: Instant, err: &VulkanError) {
        if self.failing {
            debug!(source = %self.spec.source, "cannot draw a thumbnail: {err}");
        } else {
            warn!(source = %self.spec.source, "cannot draw a thumbnail: {err}");
        }
        self.failing = true;
        self.throttle.failed(now);
    }
}

/// The pointer as the capture pass saw it: where it was and what it showed.
type PointerState = (Point<f64, Logical>, CursorImageStatus);

/// How a thumbnail's source looks at a capture pass.
#[derive(Debug)]
pub(crate) struct SourceState<P> {
    /// Its area in the global layout.
    pub area: Rectangle<i32, Logical>,
    /// Its size in pixels at its own scale, as a capture of it has.
    pub native: Size<i32, Physical>,
    /// The client whose commits change what it shows: a window's.
    pub client: Option<ClientId>,
    /// What the capture pass draws it from.
    pub place: P,
}

/// A thumbnail to bring up to date now.
#[derive(Debug)]
pub(crate) struct ThumbnailWork<P> {
    pub id: ThumbnailId,
    /// Its source's area in the global layout.
    pub area: Rectangle<i32, Logical>,
    pub sizes: ThumbnailSizes,
    /// How the source is drawn into the view.
    pub geometry: SourceGeometry,
    pub paint_cursor: bool,
    /// [`ThumbnailSpec::shield`].
    pub shield: bool,
    pub place: P,
}

/// What a capture pass does with the thumbnails ([`Thumbnails::schedule`]).
#[derive(Debug)]
pub(crate) struct Schedule<P> {
    /// The thumbnails to bring up to date now.
    pub due: Vec<ThumbnailWork<P>>,
    /// When the pass has to run again for the thumbnails their rate held back.
    pub wake: Option<Instant>,
}

/// Every thumbnail, and what decides when each is drawn (see the module documentation).
#[derive(Debug, Default)]
pub struct Thumbnails {
    /// By id, so in the order they were made.
    thumbnails: BTreeMap<ThumbnailId, Thumbnail>,
    /// The last id given to a thumbnail.
    last_id: u64,
    /// The clients that committed a surface since the last pass, while there are thumbnails of
    /// windows.
    committed: HashSet<ClientId>,
    /// The pointer at the last pass, while a thumbnail paints it.
    pointer: Option<PointerState>,
    /// The outputs asked to repaint for a mirror they did not have, until they have one.
    requested: HashSet<WeakOutput>,
    /// When the thumbnails last sent each window they show its frame callbacks while the display
    /// showed it nowhere, by the window's identifier. The thumbnails of one window share it: a
    /// window two dialogs show gets its callbacks no more often than one of them would send them.
    callbacks: HashMap<ToplevelId, CallbackPace>,
    /// The thumbnails `SKARN_DEBUG_THUMBNAILS` made, with their sources.
    debug: Vec<(CaptureSource, ThumbnailId)>,
}

impl Thumbnails {
    /// Makes a thumbnail of `spec`, due at the next capture pass.
    pub fn create(&mut self, spec: ThumbnailSpec) -> ThumbnailId {
        self.last_id += 1;
        let id = ThumbnailId(self.last_id);
        debug!(
            thumbnail = id.0,
            source = %spec.source,
            width = spec.max_size.w,
            height = spec.max_size.h,
            "thumbnail created"
        );
        self.thumbnails.insert(id, Thumbnail::new(spec));
        id
    }

    /// Drops the thumbnail `id` and its images.
    pub fn destroy(&mut self, id: ThumbnailId) {
        if self.thumbnails.remove(&id).is_some() {
            debug!(thumbnail = id.0, "thumbnail destroyed");
        }
        self.debug.retain(|(_, debug)| *debug != id);
        let thumbnails = &self.thumbnails;
        self.callbacks.retain(|window, _| {
            thumbnails
                .values()
                .any(|thumbnail| matches!(&thumbnail.spec.source, CaptureSource::Toplevel(shown) if shown == window))
        });
    }

    /// The image of thumbnail `id`, once it was drawn.
    pub fn view(&self, id: ThumbnailId) -> Option<ThumbnailView<'_>> {
        let thumbnail = self.thumbnails.get(&id)?;
        let image = thumbnail.image.as_ref().filter(|image| image.is_drawn())?;
        Some(ThumbnailView {
            size: image.size(),
            source_alive: thumbnail.alive,
            texture: image.texture(),
        })
    }

    /// Every thumbnail, in the order they were made.
    pub fn ids(&self) -> impl Iterator<Item = ThumbnailId> + '_ {
        self.thumbnails.keys().copied()
    }

    /// Whether there is no thumbnail.
    pub fn is_empty(&self) -> bool {
        self.thumbnails.is_empty()
    }

    /// Forgets what the passes kept for thumbnails, once there are none.
    pub fn forget(&mut self) {
        self.committed.clear();
        self.pointer = None;
        self.requested.clear();
        self.callbacks.clear();
    }

    /// Whether a thumbnail is drawn from the mirror of `output`: one of that output, or of all
    /// outputs.
    pub fn needs_mirror(&self, output: &WeakOutput) -> bool {
        self.thumbnails.values().any(|thumbnail| match &thumbnail.spec.source {
            CaptureSource::Output(source) => source == output,
            CaptureSource::AllOutputs => true,
            CaptureSource::Toplevel(_) | CaptureSource::Invalid => false,
        })
    }

    /// The mirror of `output` drew something: the thumbnails drawn from it may show something
    /// new.
    pub fn mirror_changed(&mut self, output: &Output) {
        self.requested.remove(&output.downgrade());
        for thumbnail in self.thumbnails.values_mut() {
            let shows = match &thumbnail.spec.source {
                CaptureSource::Output(source) => source == output,
                CaptureSource::AllOutputs => true,
                CaptureSource::Toplevel(_) | CaptureSource::Invalid => false,
            };
            if shows {
                thumbnail.throttle.mark_dirty();
            }
        }
    }

    /// Whether `output`, which has no mirror, is to be asked to repaint to make one: once, until
    /// the mirror is drawn. An output that cannot repaint (its session is paused, it failed)
    /// would otherwise be asked again by every pass.
    pub fn request_mirror(&mut self, output: &Output) -> bool {
        self.requested.insert(output.downgrade())
    }

    /// `output` is going away.
    pub fn output_removed(&mut self, output: &Output) {
        self.requested.remove(&output.downgrade());
    }

    /// `client` committed a surface: while there are thumbnails of windows, the next pass looks
    /// at those of that client's windows.
    pub fn client_committed(&mut self, client: &ClientId) {
        let windows = self
            .thumbnails
            .values()
            .any(|thumbnail| matches!(thumbnail.spec.source, CaptureSource::Toplevel(_)));
        if windows {
            self.committed.insert(client.clone());
        }
    }

    /// Whether a thumbnail paints the pointer.
    pub fn paints_cursor(&self) -> bool {
        self.thumbnails.values().any(|thumbnail| thumbnail.spec.paint_cursor)
    }

    /// Every thumbnail's source.
    pub fn sources(&self) -> impl Iterator<Item = (ThumbnailId, &CaptureSource)> + '_ {
        self.thumbnails
            .iter()
            .map(|(id, thumbnail)| (*id, &thumbnail.spec.source))
    }

    /// The thumbnail `id`.
    pub(crate) fn get_mut(&mut self, id: ThumbnailId) -> Option<&mut Thumbnail> {
        self.thumbnails.get_mut(&id)
    }

    /// The thumbnail `id`, of a window the display shows nowhere, was brought up to date at
    /// `now`, and `drawn` says whether that drew something: whether the window gets its frame
    /// callbacks now ([`Skarn::thumbnail_frame_callbacks`]). After a drawn image it always does,
    /// as the thumbnail's rate paces those. After an update that drew nothing (its client may
    /// have committed only to ask for its next callback) it does at most once per the
    /// thumbnail's interval since the window's thumbnails last sent it any; `Err` holds when it
    /// may, and the thumbnail is due again, so that a pass then looks at it once more. A
    /// thumbnail that is gone, or of no window, paces nothing.
    pub(crate) fn frame_callbacks(&mut self, id: ThumbnailId, now: Instant, drawn: bool) -> Result<(), Instant> {
        let Some(thumbnail) = self.thumbnails.get_mut(&id) else {
            return Ok(());
        };
        let CaptureSource::Toplevel(window) = &thumbnail.spec.source else {
            return Ok(());
        };
        let pace = self.callbacks.entry(window.clone()).or_default();
        if drawn {
            pace.sent(now);
            return Ok(());
        }
        // A snapshot has no rate of its own (it is drawn whole, once): the fastest one.
        let interval = thumbnail
            .throttle
            .interval
            .unwrap_or(Duration::from_secs(1) / MAX_THUMBNAIL_FPS);
        let paced = pace.try_send(now, interval);
        if paced.is_err() {
            thumbnail.throttle.mark_dirty();
        }
        paced
    }

    /// Brings every thumbnail in step with its source, `sources` saying how each one's looks now
    /// (`None`: it is gone) and `pointer` where the pointer is (while a thumbnail paints it), and
    /// returns what the pass does: the thumbnails to draw now, and when to run again for those
    /// their rate held back. A thumbnail whose source did not change is neither.
    pub(crate) fn schedule<P>(
        &mut self,
        now: Instant,
        pointer: Option<PointerState>,
        sources: impl IntoIterator<Item = (ThumbnailId, Option<SourceState<P>>)>,
    ) -> Schedule<P> {
        let pointer_moved = std::mem::replace(&mut self.pointer, pointer.clone()) != pointer;
        let committed = std::mem::take(&mut self.committed);
        let mut schedule = Schedule {
            due: Vec::new(),
            wake: None,
        };
        for (id, state) in sources {
            let Some(thumbnail) = self.thumbnails.get_mut(&id) else {
                continue;
            };
            thumbnail.alive = state.is_some();
            let Some(state) = state else {
                continue;
            };
            let sizes = ThumbnailSizes::new(state.native, thumbnail.spec.max_size);
            let geometry = view_geometry(state.area, sizes.view);
            let committed = state.client.as_ref().is_some_and(|client| committed.contains(client));
            let pointer_moved = pointer_moved && thumbnail.spec.paint_cursor;
            if committed || pointer_moved || thumbnail.geometry != Some(geometry) {
                thumbnail.throttle.mark_dirty();
            }
            match thumbnail.throttle.due(now) {
                Due::Now => schedule.due.push(ThumbnailWork {
                    id,
                    area: state.area,
                    sizes,
                    geometry,
                    paint_cursor: thumbnail.spec.paint_cursor,
                    shield: thumbnail.spec.shield,
                    place: state.place,
                }),
                Due::At(at) => schedule.wake = Some(schedule.wake.map_or(at, |wake| wake.min(at))),
                Due::Idle => {}
            }
        }
        schedule
    }

    /// What `SKARN_DEBUG_THUMBNAILS` changes when the sources it shows are `wanted`: the sources
    /// to make a thumbnail of, and its thumbnails of sources that are gone.
    fn debug_changes(&self, wanted: &[CaptureSource]) -> (Vec<CaptureSource>, Vec<ThumbnailId>) {
        let create = wanted
            .iter()
            .filter(|source| !self.debug.iter().any(|(shown, _)| shown == *source))
            .cloned()
            .collect();
        let destroy = self
            .debug
            .iter()
            .filter(|(shown, _)| !wanted.contains(shown))
            .map(|(_, id)| *id)
            .collect();
        (create, destroy)
    }
}

/// What a thumbnail is drawn from, as the capture pass found its source.
#[derive(Debug)]
enum ThumbnailPlace {
    /// An output, from its mirror.
    Output(Output),
    /// A window, from its scene.
    Window(WindowPlace),
    /// All outputs, from the mirrors of every output.
    AllOutputs,
}

impl Skarn {
    /// The thumbnail part of the capture pass (see the module documentation): makes and drops
    /// the thumbnails of `SKARN_DEBUG_THUMBNAILS`, and draws the thumbnails whose source may have
    /// changed and whose rate allows it. Returns at once without thumbnails.
    pub(super) fn capture_thumbnails(&mut self) {
        if debug_thumbnails() {
            self.sync_debug_thumbnails();
        }
        if self.capture.thumbnails.is_empty() {
            self.capture.thumbnails.forget();
            return;
        }
        // Nothing is drawn while the session is paused (another VT has the GPU); what changes
        // meanwhile is still recorded when it becomes active again, and the outputs repaint.
        if !self.backend.is_active() {
            return;
        }
        let now = Instant::now();
        let pointer = self
            .capture
            .thumbnails
            .paints_cursor()
            .then(|| (self.pointer.current_location(), self.cursor_status.clone()));
        let sources: Vec<(ThumbnailId, Option<SourceState<ThumbnailPlace>>)> = self
            .capture
            .thumbnails
            .sources()
            .map(|(id, source)| (id, self.thumbnail_source(source)))
            .collect();
        let schedule = self.capture.thumbnails.schedule(now, pointer, sources);
        if let Some(wake) = schedule.wake {
            self.capture_wake_at(wake);
        }
        if !schedule.due.is_empty() {
            self.draw_thumbnails(schedule.due, now);
        }
    }

    /// How `source` looks now, for its thumbnails; `None` when it is gone.
    fn thumbnail_source(&self, source: &CaptureSource) -> Option<SourceState<ThumbnailPlace>> {
        let native = self.capture_geometry(source)?.size;
        match source {
            CaptureSource::Output(output) => {
                let output = output.upgrade()?;
                Some(SourceState {
                    area: self.space.output_geometry(&output)?,
                    native,
                    client: None,
                    place: ThumbnailPlace::Output(output),
                })
            }
            CaptureSource::Toplevel(identifier) => {
                let place = self.window_place(identifier)?;
                let client = place
                    .window
                    .wl_surface()
                    .and_then(|surface| surface.client())
                    .map(|client| client.id());
                Some(SourceState {
                    area: place.area,
                    native,
                    client,
                    place: ThumbnailPlace::Window(place),
                })
            }
            CaptureSource::AllOutputs => Some(SourceState {
                area: self
                    .space
                    .outputs()
                    .filter_map(|output| self.space.output_geometry(output))
                    .reduce(Rectangle::merge)?,
                native,
                client: None,
                place: ThumbnailPlace::AllOutputs,
            }),
            CaptureSource::Invalid => None,
        }
    }

    /// Draws the thumbnails of `work` on the primary GPU at `now`, and tells
    /// [`Skarn::on_capture_thumbnails_updated`] when any of them changed. A thumbnail drawn from
    /// a mirror its output does not have yet waits for it, and the output is asked to repaint.
    fn draw_thumbnails(&mut self, work: Vec<ThumbnailWork<ThumbnailPlace>>, now: Instant) {
        let node = self.backend.primary_node;
        let outputs: Vec<(Output, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|output| Some((output.clone(), self.space.output_geometry(output)?)))
            .collect();
        let pointer = CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            // A dragged icon belongs to the screen: it is in the mirrors, and over no window.
            dnd_icon: None,
            now: self.clock.now().into(),
        };
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let renderer = &mut device.renderer;
        // Thumbnails are sRGB SDR whatever an output shows; the next output render sets its own
        // state again, but nothing else should find the renderer changed behind its back.
        let display_color = renderer.output_color();
        renderer.set_output_color(OutputColorState::SDR);
        // The scenes of the thumbnails drawn, kept until the GPU is done with them; the outputs
        // whose mirror is missing; the windows whose thumbnail was brought up to date, with the
        // thumbnail and whether that drew something.
        let mut kept: Vec<(Option<OwnedFd>, Rc<CaptureScene>)> = Vec::new();
        let mut unmirrored: Vec<Output> = Vec::new();
        let mut windows: Vec<(ThumbnailId, Window, bool)> = Vec::new();
        for ThumbnailWork {
            id,
            area,
            sizes,
            geometry,
            paint_cursor,
            shield,
            place,
        } in work
        {
            let painted = paint_cursor.then_some(&pointer);
            let (scene, complete) = match &place {
                ThumbnailPlace::Output(output) => {
                    let Some(mirror) = self.capture.mirrors.get(output) else {
                        unmirrored.push(output.clone());
                        continue;
                    };
                    (
                        scene::all_outputs_scene(renderer, &[(area, mirror)], &geometry, painted),
                        true,
                    )
                }
                ThumbnailPlace::AllOutputs => {
                    let mut mirrors = Vec::with_capacity(outputs.len());
                    for (output, area) in &outputs {
                        match self.capture.mirrors.get(output) {
                            Some(mirror) => mirrors.push((*area, mirror)),
                            None => unmirrored.push(output.clone()),
                        }
                    }
                    if mirrors.is_empty() {
                        continue;
                    }
                    // An output without a mirror is black until it has one.
                    let complete = mirrors.len() == outputs.len();
                    (
                        scene::all_outputs_scene(renderer, &mirrors, &geometry, painted),
                        complete,
                    )
                }
                ThumbnailPlace::Window(place) => {
                    // Nothing overlaps a window off screen, and the pointer is never over it.
                    let companions = if place.on_screen() {
                        scene::companions(&self.space, &place.window, place.area)
                    } else {
                        Vec::new()
                    };
                    let painted = painted.filter(|_| place.on_screen());
                    // The share dialog offers what would be sent: black for a shielded window.
                    let scene = if shield && crate::window::shielded(&place.window) {
                        scene::shielded_window_scene()
                    } else {
                        scene::window_scene(renderer, &place.window, place.area, &companions, &geometry, painted)
                    };
                    (scene, true)
                }
            };
            let Some(thumbnail) = self.capture.thumbnails.get_mut(id) else {
                continue;
            };
            let scene = Rc::new(scene);
            match thumbnail.update(renderer, sizes, &geometry, &scene.elements(paint_cursor), scene.clear()) {
                Ok(drawn) => {
                    thumbnail.updated(now, geometry, complete);
                    if let Some(sync) = &drawn {
                        trace!(thumbnail = id.0, source = %thumbnail.spec.source, "thumbnail drawn");
                        kept.push((fence_fd(sync), scene.clone()));
                    }
                    if let ThumbnailPlace::Window(place) = place {
                        windows.push((id, place.window, drawn.is_some()));
                    }
                }
                Err(err) => thumbnail.failed(now, &err),
            }
        }
        renderer.set_output_color(display_color);
        let updated = !kept.is_empty();
        // A window's scene holds its client buffers, whose release points must not fire before
        // the GPU is done with them.
        for (fence, scene) in kept {
            self.capture_keep(fence, &scene);
        }
        for output in unmirrored {
            if self.capture.thumbnails.request_mirror(&output) {
                self.schedule_repaint_output(&output);
            }
        }
        for (id, window, drawn) in windows {
            self.thumbnail_frame_callbacks(id, &window, drawn, now);
        }
        if updated {
            self.on_capture_thumbnails_updated();
        }
    }

    /// The thumbnail `id` of `window` was brought up to date at `now`, and `drawn` says whether
    /// that drew something: when the display shows the window nowhere (it is covered or
    /// off-screen), the window gets its frame callbacks from here, as from a window capture.
    /// The display sends such a window its callbacks once a second, and its thumbnail would be
    /// anything but live; this way the thumbnail's rate paces it. An update that drew nothing
    /// sends them too, at that rate at most ([`Thumbnails::frame_callbacks`]): its client may
    /// have committed only to ask for its next callback, and would otherwise wait for the
    /// display's; when they come too early, the pass runs again once they may be sent. A window
    /// on a hidden workspace gets them as well (a thumbnail keeps it from being suspended,
    /// 01 §3.14). A minimized window gets none: it is suspended.
    fn thumbnail_frame_callbacks(&mut self, id: ThumbnailId, window: &Window, drawn: bool, now: Instant) {
        let Some(output) = self.hidden_window_output(window) else {
            return;
        };
        if let Err(next) = self.capture.thumbnails.frame_callbacks(id, now, drawn) {
            self.capture_wake_at(next);
            return;
        }
        window.send_frame(&output, self.clock.now(), None, |_, _| Some(output.clone()));
    }

    /// Gives every output, every listed window and the all-outputs source a thumbnail for the debug strip
    /// (`SKARN_DEBUG_THUMBNAILS`), and drops those of sources that are gone.
    fn sync_debug_thumbnails(&mut self) {
        let mut wanted = vec![CaptureSource::AllOutputs];
        wanted.extend(
            self.space
                .outputs()
                .map(|output| CaptureSource::Output(output.downgrade())),
        );
        wanted.extend(
            self.capture
                .toplevels()
                .map(|toplevel| CaptureSource::Toplevel(toplevel.identifier.clone())),
        );
        let (create, destroy) = self.capture.thumbnails.debug_changes(&wanted);
        for id in destroy {
            self.capture.thumbnail_destroy(id);
        }
        for source in create {
            let spec = ThumbnailSpec {
                source: source.clone(),
                max_size: DEBUG_THUMBNAIL_SIZE.into(),
                max_fps: MAX_THUMBNAIL_FPS,
                paint_cursor: false,
                shield: false,
            };
            let id = self.capture.thumbnail_create(spec);
            self.capture.thumbnails.debug.push((source, id));
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::{
        backend::renderer::{
            element::{solid::SolidColorRenderElement, Element, Id},
            utils::CommitCounter,
            ExportMem, Texture,
        },
        output::{PhysicalProperties, Subpixel},
        reexports::wayland_server::Client,
    };

    use super::*;
    use crate::{
        backend::render_elements::{ColorManaged, SkarnRenderElement},
        capture::{
            geometry::SourceGeometry,
            pipeline::{PaintElement, ScenePipeline},
            scene::all_outputs_scene,
        },
        color::{ImageDescription, OutputColorState},
    };

    /// A renderer on any Vulkan device, drawing sRGB as captures do. With `SKARN_VK_VALIDATION=1`
    /// the validation layer's messages are printed (`--nocapture`).
    fn renderer() -> VulkanRenderer {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        renderer
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A solid element, `color` (premultiplied) over `area`.
    fn solid(id: &Id, area: Rectangle<i32, Physical>, color: Color32F) -> SkarnRenderElement {
        let element =
            SolidColorRenderElement::new(id.clone(), area, CommitCounter::default(), color, Kind::Unspecified);
        SkarnRenderElement::Solid(ColorManaged::new(
            element,
            ImageDescription::SDR_SRGB,
            &OutputColorState::SDR,
        ))
    }

    fn paint_list(elements: &[SkarnRenderElement]) -> Vec<PaintElement<'_>> {
        elements.iter().map(PaintElement::Scene).collect()
    }

    /// The pixels of `texture`, top-down rows, 4 bytes per pixel in memory order B, G, R, A.
    fn read(renderer: &mut VulkanRenderer, texture: &VulkanTexture) -> Vec<u8> {
        let mapping = renderer
            .copy_texture(texture, Rectangle::from_size(texture.size()), Fourcc::Argb8888)
            .unwrap();
        renderer.map_texture(&mapping).unwrap().to_vec()
    }

    /// The pixel at (`x`, `y`) of `pixels` read from a texture `width` pixels wide.
    fn pixel(pixels: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
        let at = (y * width + x) as usize * 4;
        pixels[at..at + 4].try_into().unwrap()
    }

    /// Whether two pixels differ by at most one step per channel (sampling may round).
    fn close(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1)
    }

    const RED: [u8; 4] = [0, 0, 255, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    /// A view redraws only what changed, and hands exactly that on as the damage of the
    /// elements made from it.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn a_view_draws_what_changed_and_hands_it_on_as_damage() {
        let mut renderer = renderer();
        let size = (64, 48).into();
        let mut view = SceneView::new(&mut renderer, size, Scale::from(1.0)).unwrap();
        assert!(!view.is_drawn());
        let clear = Color32F::BLACK;
        let (square, background) = (Id::new(), Id::new());
        let scene = |x, y| {
            vec![
                solid(&square, rect(x, y, 10, 10), Color32F::new(1.0, 0.0, 0.0, 1.0)),
                solid(&background, rect(0, 0, 64, 48), Color32F::new(0.0, 0.0, 1.0, 1.0)),
            ]
        };

        let first = scene(10, 10);
        assert!(view
            .update(&mut renderer, &paint_list(&first), clear)
            .unwrap()
            .is_some());
        assert!(view.is_drawn());
        let pixels = read(&mut renderer, view.texture().texture());
        assert_eq!(pixel(&pixels, 64, 12, 12), RED);
        assert_eq!(pixel(&pixels, 64, 40, 30), BLUE);
        let seen = view.element(Point::default(), (64, 48).into()).current_commit();

        // Nothing changed: nothing is drawn, and the elements carry no new damage.
        assert!(view
            .update(&mut renderer, &paint_list(&first), clear)
            .unwrap()
            .is_none());
        assert_eq!(view.element(Point::default(), (64, 48).into()).current_commit(), seen);

        // The square moved: the old and the new place, and nothing else.
        let moved = scene(40, 20);
        assert!(view
            .update(&mut renderer, &paint_list(&moved), clear)
            .unwrap()
            .is_some());
        let element = view.element(Point::default(), (64, 48).into());
        assert_ne!(element.current_commit(), seen);
        let damage = Element::damage_since(&element, Scale::from(1.0), Some(seen));
        for place in [rect(10, 10, 10, 10), rect(40, 20, 10, 10)] {
            assert!(
                damage.iter().any(|rect| rect.contains_rect(place)),
                "{place:?} in {damage:?}"
            );
        }
        let area: i32 = damage.iter().map(|rect| rect.size.w * rect.size.h).sum();
        assert!(area < 64 * 48 / 2, "only what changed: {damage:?}");
        let pixels = read(&mut renderer, view.texture().texture());
        assert_eq!(pixel(&pixels, 64, 12, 12), BLUE, "the old place is redrawn");
        assert_eq!(pixel(&pixels, 64, 45, 25), RED);
    }

    fn output(name: &str) -> Output {
        let properties = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
            serial_number: String::new(),
        };
        Output::new(name.into(), properties)
    }

    /// Two outputs, A (64 × 48 at scale 1, at the origin) and B (logical 32 × 24 at scale 2,
    /// right of A and 16 lower), composed into the all-outputs source at scale 2 (192 × 96 pixels) from
    /// their mirrors: each output shows once, what its mirror shows (a translucent window
    /// spanning both is blended once on either side of their edge), and the gaps above and below
    /// B are black, also where a window hangs into them.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_all_outputs_shows_every_output_once_and_black_gaps() {
        let mut renderer = renderer();
        let (a, b) = (output("A"), output("B"));
        let area_a = Rectangle::<i32, Logical>::new((0, 0).into(), (64, 48).into());
        let area_b = Rectangle::<i32, Logical>::new((64, 16).into(), (32, 24).into());
        let geometry = SourceGeometry::all_outputs([(area_a, 1.0), (area_b, 2.0)]).unwrap();
        assert_eq!(geometry.size, (192, 96).into());

        // A translucent red window over global logical (48, 24) 32 × 8, and a white one over
        // (72, 8) 16 × 16, half of it above B: in each output's scene as the output has it, in
        // its own pixels (B's at scale 2).
        let (window, hanging, background) = (Id::new(), Id::new(), Id::new());
        let translucent = Color32F::new(0.5, 0.0, 0.0, 0.5);
        let scene_a = vec![
            solid(&window, rect(48, 24, 32, 8), translucent),
            solid(&background, rect(0, 0, 64, 48), Color32F::new(0.5, 0.5, 0.5, 1.0)),
        ];
        let scene_b = vec![
            solid(&hanging, rect(16, -16, 32, 32), Color32F::new(1.0, 1.0, 1.0, 1.0)),
            solid(&window, rect(-32, 16, 64, 16), translucent),
            solid(&background, rect(0, 0, 64, 48), Color32F::new(0.0, 0.25, 0.0, 1.0)),
        ];
        let (size, clear) = (Size::from((64, 48)), Color32F::BLACK);
        let (scale_a, scale_b) = (Scale::from(1.0), Scale::from(2.0));
        let mut mirrors = Mirrors::default();
        let drawn = mirrors.update(&mut renderer, &a, size, scale_a, &paint_list(&scene_a), clear);
        assert!(drawn.unwrap().is_some());
        let drawn = mirrors.update(&mut renderer, &b, size, scale_b, &paint_list(&scene_b), clear);
        assert!(drawn.unwrap().is_some());
        assert!(mirrors.take_changed());

        // The all-outputs frame, drawn as a session's first frame into a texture of its size.
        let placed = [(area_a, mirrors.get(&a).unwrap()), (area_b, mirrors.get(&b).unwrap())];
        let scene = all_outputs_scene(&mut renderer, &placed, &geometry, None);
        let mut pipeline = ScenePipeline::new(geometry.size, geometry.scale);
        let elements = scene.elements(false);
        let whole = vec![Rectangle::from_size(geometry.size)];
        assert_eq!(pipeline.probe(&elements, scene.clear()), Some(whole.clone()));
        let mut frame = renderer.create_buffer(Fourcc::Argb8888, (192, 96).into()).unwrap();
        {
            let mut target = renderer.bind(&mut frame).unwrap();
            let _ = pipeline
                .paint(&mut renderer, &mut target, &elements, scene.clear(), whole)
                .unwrap();
        }
        let all_outputs = read(&mut renderer, &frame);
        let mirror_a = read(&mut renderer, mirrors.get(&a).unwrap().texture().texture());
        let mirror_b = read(&mut renderer, mirrors.get(&b).unwrap().texture().texture());
        let at = |x, y| pixel(&all_outputs, 192, x, y);

        // A at twice its size, B at its own: exactly what the mirrors hold.
        for (x, y, mirror, mx, my) in [
            (20, 20, &mirror_a, 10, 10),  // A's background
            (110, 56, &mirror_a, 55, 28), // the window over A
            (126, 56, &mirror_a, 63, 28), // the window at A's right edge
            (129, 56, &mirror_b, 1, 24),  // the window at B's left edge
            (150, 56, &mirror_b, 22, 24), // the window over B
            (180, 70, &mirror_b, 52, 38), // B's background
        ] {
            let expected = pixel(mirror, 64, mx, my);
            assert!(
                close(at(x, y), expected),
                "({x}, {y}) is {:?}, its mirror {expected:?}",
                at(x, y)
            );
        }
        // Blended once on each side of the edge: the window is lighter than black, and B's side
        // differs from B's background by the window's one blend.
        assert_ne!(at(150, 56), at(180, 70));
        assert_ne!(at(150, 56), BLACK);
        // The gaps above and below B, where the hanging window's upper half is too.
        for (x, y) in [(150, 10), (191, 0), (160, 24), (140, 90), (191, 95)] {
            assert_eq!(at(x, y), BLACK, "gap at ({x}, {y})");
        }
        assert_eq!(at(160, 40), WHITE, "the hanging window's lower half, on B");

        // A small change on A reaches the all-outputs source as damage on A's place only.
        let square = Id::new();
        let mut changed_a = vec![solid(&square, rect(8, 8, 4, 4), Color32F::new(0.0, 0.0, 1.0, 1.0))];
        changed_a.extend(scene_a);
        let drawn = mirrors.update(&mut renderer, &a, size, scale_a, &paint_list(&changed_a), clear);
        assert!(drawn.unwrap().is_some());
        let drawn = mirrors.update(&mut renderer, &b, size, scale_b, &paint_list(&scene_b), clear);
        assert!(drawn.unwrap().is_none(), "nothing changed on B");
        let placed = [(area_a, mirrors.get(&a).unwrap()), (area_b, mirrors.get(&b).unwrap())];
        let scene = all_outputs_scene(&mut renderer, &placed, &geometry, None);
        let damage = pipeline
            .probe(&scene.elements(false), scene.clear())
            .expect("A changed");
        assert!(
            damage.iter().any(|damaged| damaged.contains_rect(rect(16, 16, 8, 8))),
            "{damage:?}"
        );
        let place_a = rect(0, 0, 128, 96);
        assert!(
            damage.iter().all(|damaged| place_a.contains_rect(*damaged)),
            "only A's place: {damage:?}"
        );
        assert_eq!(
            pipeline.probe(&scene.elements(false), scene.clear()),
            None,
            "reported once"
        );
    }

    /// A mirror updated many times between two frames of the all-outputs source (a 144 Hz output under a
    /// 30 fps capture, a 240 Hz one under a 15 fps thumbnail) hands the all-outputs source what those
    /// updates changed, not the whole output, as far back as its damage history reaches; beyond
    /// that, the whole mirror.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn a_mirror_read_less_often_than_it_is_updated_hands_on_only_what_changed() {
        let mut renderer = renderer();
        let a = output("A");
        let screen = Rectangle::<i32, Logical>::from_size((256, 128).into());
        let (size, clear) = (Size::from((256, 128)), Color32F::BLACK);
        let geometry = SourceGeometry::all_outputs([(screen, 1.0)]).unwrap();
        // A white 4 × 4 square over grey, moved a pixel to the right by every update.
        let (square, background) = (Id::new(), Id::new());
        let scene = |x| {
            vec![
                solid(&square, rect(x, 8, 4, 4), Color32F::new(1.0, 1.0, 1.0, 1.0)),
                solid(&background, rect(0, 0, 256, 128), Color32F::new(0.5, 0.5, 0.5, 1.0)),
            ]
        };
        let mut mirrors = Mirrors::default();
        let update = |renderer: &mut VulkanRenderer, mirrors: &mut Mirrors, x: i32| {
            let elements = scene(x);
            let drawn = mirrors.update(renderer, &a, size, Scale::from(1.0), &paint_list(&elements), clear);
            assert!(drawn.unwrap().is_some(), "update {x} drew");
        };
        let mut pipeline = ScenePipeline::new(geometry.size, geometry.scale);
        let mut frame = |renderer: &mut VulkanRenderer, mirrors: &Mirrors| {
            let scene = all_outputs_scene(renderer, &[(screen, mirrors.get(&a).unwrap())], &geometry, None);
            pipeline
                .probe(&scene.elements(false), scene.clear())
                .expect("the mirror changed")
        };
        update(&mut renderer, &mut mirrors, 0);
        let whole = rect(0, 0, 256, 128);
        assert_eq!(frame(&mut renderer, &mirrors), vec![whole], "the first frame is whole");

        // As many updates as the history holds: only the square's way.
        let history = DAMAGE_HISTORY as i32;
        for x in 1..=history {
            update(&mut renderer, &mut mirrors, x);
        }
        let damage = frame(&mut renderer, &mirrors);
        let way = rect(0, 8, history + 4, 4);
        assert!(
            damage.iter().all(|damaged| way.contains_rect(*damaged)),
            "only where the square was: {damage:?}"
        );
        let now = rect(history, 8, 4, 4);
        assert!(
            damage.iter().any(|damaged| damaged.contains_rect(now)),
            "where it is now: {damage:?}"
        );

        // One more than it holds: the whole mirror.
        for x in history + 1..=history * 2 + 1 {
            update(&mut renderer, &mut mirrors, x);
        }
        let damage = frame(&mut renderer, &mirrors);
        assert!(damage.iter().any(|damaged| damaged.contains_rect(whole)), "{damage:?}");
    }

    /*
     * Thumbnails.
     */

    const GREEN: [u8; 4] = [0, 255, 0, 255];

    fn physical(w: i32, h: i32) -> Size<i32, Physical> {
        (w, h).into()
    }

    fn area(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn a_thumbnail_is_its_source_fitted_into_its_box_and_its_view_twice_that() {
        // A 4K output into a 384 × 216 tile: the same aspect, exactly.
        let sizes = ThumbnailSizes::new(physical(3840, 2160), physical(384, 216));
        assert_eq!(sizes.image, physical(384, 216));
        assert_eq!(sizes.view, physical(768, 432));
        // A 1080p window into a 196 × 124 tile: limited by the width, the height rounded.
        let sizes = ThumbnailSizes::new(physical(1920, 1080), physical(196, 124));
        assert_eq!(sizes.image, physical(196, 110));
        assert_eq!(sizes.view, physical(392, 220));
        // A portrait output, limited by the height.
        let sizes = ThumbnailSizes::new(physical(1080, 1920), physical(232, 130));
        assert_eq!(sizes.image, physical(73, 130));
        assert_eq!(sizes.view, physical(146, 260));
    }

    #[test]
    fn a_small_source_is_never_scaled_up() {
        // Smaller than the tile: the thumbnail is the source, copied 1:1.
        let sizes = ThumbnailSizes::new(physical(100, 50), physical(384, 216));
        assert_eq!(sizes.image, physical(100, 50));
        assert_eq!(sizes.view, physical(100, 50));
        // Less than twice the tile: the view is the source at its own size, less than 2:1 away
        // from the thumbnail.
        let sizes = ThumbnailSizes::new(physical(500, 300), physical(300, 300));
        assert_eq!(sizes.image, physical(300, 180));
        assert_eq!(sizes.view, physical(500, 300));
    }

    #[test]
    fn a_degenerate_thumbnail_still_has_a_pixel() {
        assert_eq!(
            ThumbnailSizes::new(physical(0, 0), physical(384, 216)).image,
            physical(1, 1)
        );
        let sizes = ThumbnailSizes::new(physical(1920, 1080), physical(0, 0));
        assert_eq!(sizes.image, physical(1, 1));
        assert_eq!(sizes.view, physical(2, 2));
        // A sliver of a window keeps a pixel across.
        let sizes = ThumbnailSizes::new(physical(4000, 10), physical(200, 200));
        assert_eq!(sizes.image, physical(200, 1));
        assert_eq!(sizes.view, physical(400, 2));
    }

    #[test]
    fn the_view_shows_the_source_area_to_the_pixel() {
        // An output of 1920 × 1080 at (1920, 0) in the global layout, in a 392 × 220 view: its
        // corners land on the view's corners, although 392 / 220 is not 1920 / 1080.
        let geometry = view_geometry(area(1920, 0, 1920, 1080), physical(392, 220));
        assert_eq!(geometry.size, physical(392, 220));
        assert_eq!(geometry.origin, Point::from((1920.0, 0.0)));
        assert_eq!(geometry.fit, None);
        assert_eq!(geometry.map_point((1920.0, 0.0).into()), Point::from((0, 0)));
        assert_eq!(geometry.map_point((3840.0, 1080.0).into()), Point::from((392, 220)));
        // The two directions' scales differ by less than a pixel over the view.
        assert!((geometry.scale.x - geometry.scale.y).abs() * 1920.0 < 1.0);
        // An empty area does not divide by zero.
        let empty = view_geometry(area(0, 0, 0, 0), physical(1, 1));
        assert_eq!(empty.scale, Scale::from(1.0));
    }

    #[test]
    fn a_thumbnail_is_drawn_when_its_source_changed_and_its_rate_allows() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / 15;
        let mut throttle = Throttle::new(15);
        assert_eq!(throttle.due(start), Due::Now, "the first image at once");
        throttle.updated(start, true);
        assert_eq!(
            throttle.due(start + Duration::from_secs(10)),
            Due::Idle,
            "nothing changed: never"
        );
        // A change right after the last update waits for the rate.
        throttle.mark_dirty();
        assert_eq!(throttle.due(start + interval / 2), Due::At(start + interval));
        assert_eq!(throttle.due(start + interval), Due::Now);
        // A change long after comes at once.
        throttle.updated(start + interval, true);
        throttle.mark_dirty();
        assert_eq!(throttle.due(start + interval * 10), Due::Now);
    }

    #[test]
    fn a_thumbnail_is_drawn_thirty_times_a_second_at_most() {
        let start = Instant::now();
        let mut fast = Throttle::new(60);
        fast.updated(start, true);
        fast.mark_dirty();
        assert_eq!(
            fast.due(start),
            Due::At(start + Duration::from_secs(1) / MAX_THUMBNAIL_FPS)
        );
        let mut slow = Throttle::new(5);
        slow.updated(start, true);
        slow.mark_dirty();
        assert_eq!(slow.due(start), Due::At(start + Duration::from_millis(200)));
    }

    #[test]
    fn a_snapshot_is_taken_once_nothing_is_missing() {
        let start = Instant::now();
        let mut snapshot = Throttle::new(0);
        assert_eq!(snapshot.due(start), Due::Now);
        // Drawn while a mirror was missing: drawn again once the source changes (the mirror
        // came), at once, as a snapshot has no rate.
        snapshot.updated(start, false);
        assert_eq!(snapshot.due(start), Due::Idle);
        snapshot.mark_dirty();
        assert_eq!(snapshot.due(start), Due::Now);
        snapshot.updated(start, true);
        snapshot.mark_dirty();
        assert_eq!(snapshot.due(start + Duration::from_secs(1)), Due::Idle, "taken");
    }

    #[test]
    fn a_failed_update_is_tried_again_once_the_rate_allows() {
        let start = Instant::now();
        let mut throttle = Throttle::new(15);
        throttle.failed(start);
        assert_eq!(throttle.due(start), Due::At(start + Duration::from_secs(1) / 15));
        assert_eq!(throttle.due(start + Duration::from_secs(1)), Due::Now);
    }

    fn spec(source: CaptureSource) -> ThumbnailSpec {
        ThumbnailSpec {
            source,
            max_size: physical(384, 216),
            max_fps: MAX_THUMBNAIL_FPS,
            paint_cursor: false,
            shield: false,
        }
    }

    /// A source over `area`, as large in pixels as in logical pixels, changed by `client`.
    fn state(area: Rectangle<i32, Logical>, client: Option<&Client>) -> Option<SourceState<()>> {
        Some(SourceState {
            area,
            native: physical(area.size.w, area.size.h),
            client: client.map(|client| client.id()),
            place: (),
        })
    }

    /// A capture pass at `now` over `sources`, bringing up to date every thumbnail that is due as
    /// the pass does: the thumbnails it drew, in order, and when it asked to run again.
    fn pass(
        thumbnails: &mut Thumbnails,
        now: Instant,
        pointer: Option<PointerState>,
        sources: Vec<(ThumbnailId, Option<SourceState<()>>)>,
    ) -> (Vec<ThumbnailId>, Option<Instant>) {
        let schedule = thumbnails.schedule(now, pointer, sources);
        let drawn = schedule
            .due
            .into_iter()
            .map(|work| {
                thumbnails.get_mut(work.id).unwrap().updated(now, work.geometry, true);
                work.id
            })
            .collect();
        (drawn, schedule.wake)
    }

    #[test]
    fn an_idle_screen_costs_the_thumbnails_nothing() {
        let a = output("A");
        let mut thumbnails = Thumbnails::default();
        let of_a = thumbnails.create(spec(CaptureSource::Output(a.downgrade())));
        let all_outputs = thumbnails.create(spec(CaptureSource::AllOutputs));
        let screen = area(0, 0, 1920, 1080);
        let sources = || vec![(of_a, state(screen, None)), (all_outputs, state(screen, None))];
        let start = Instant::now();
        assert_eq!(
            pass(&mut thumbnails, start, None, sources()),
            (vec![of_a, all_outputs], None)
        );
        // Pass after pass, nothing changes: nothing is drawn, and no pass is asked for.
        for step in 1..50 {
            let now = start + Duration::from_millis(step * 7);
            assert_eq!(pass(&mut thumbnails, now, None, sources()), (Vec::new(), None));
        }
    }

    #[test]
    fn a_mirror_that_drew_reaches_the_thumbnails_drawn_from_it() {
        let (a, b) = (output("A"), output("B"));
        let mut thumbnails = Thumbnails::default();
        let of_a = thumbnails.create(spec(CaptureSource::Output(a.downgrade())));
        let of_b = thumbnails.create(spec(CaptureSource::Output(b.downgrade())));
        let all_outputs = thumbnails.create(spec(CaptureSource::AllOutputs));
        let window = thumbnails.create(spec(CaptureSource::Toplevel("window".into())));
        let screen = area(0, 0, 1920, 1080);
        let sources = || {
            [of_a, of_b, all_outputs, window]
                .into_iter()
                .map(|id| (id, state(screen, None)))
                .collect::<Vec<_>>()
        };
        let start = Instant::now();
        let (drawn, _) = pass(&mut thumbnails, start, None, sources());
        assert_eq!(drawn.len(), 4);

        // A's mirror drew, shortly after: A's thumbnail and the all-outputs source's wait for their rate.
        thumbnails.mirror_changed(&a);
        let due = start + Duration::from_secs(1) / MAX_THUMBNAIL_FPS;
        let soon = start + Duration::from_millis(10);
        assert_eq!(pass(&mut thumbnails, soon, None, sources()), (Vec::new(), Some(due)));
        assert_eq!(
            pass(&mut thumbnails, due, None, sources()),
            (vec![of_a, all_outputs], None)
        );

        // Who needs which mirror.
        assert!(thumbnails.needs_mirror(&a.downgrade()));
        assert!(thumbnails.needs_mirror(&b.downgrade()));
        thumbnails.destroy(all_outputs);
        thumbnails.destroy(of_b);
        assert!(thumbnails.needs_mirror(&a.downgrade()));
        assert!(!thumbnails.needs_mirror(&b.downgrade()), "only a window and A are left");
    }

    #[test]
    fn an_output_without_a_mirror_is_asked_to_repaint_once() {
        let a = output("A");
        let mut thumbnails = Thumbnails::default();
        assert!(thumbnails.request_mirror(&a));
        assert!(!thumbnails.request_mirror(&a), "asked already");
        // Once it drew its mirror, a later lack of one is asked about again.
        thumbnails.mirror_changed(&a);
        assert!(thumbnails.request_mirror(&a));
        thumbnails.output_removed(&a);
        assert!(thumbnails.request_mirror(&a));
    }

    #[test]
    fn a_commit_reaches_the_thumbnails_of_its_clients_windows() {
        use smithay::reexports::wayland_server::Display;

        use crate::client::{test_client, ClientState};

        let display = Display::<Skarn>::new().unwrap();
        let (first, _first_stream) = test_client(&display, ClientState::default());
        let (second, _second_stream) = test_client(&display, ClientState::default());
        let mut thumbnails = Thumbnails::default();

        // Without thumbnails of windows, commits are not even recorded.
        let a = output("A");
        let of_a = thumbnails.create(spec(CaptureSource::Output(a.downgrade())));
        thumbnails.client_committed(&first.id());
        assert!(thumbnails.committed.is_empty());

        let one = thumbnails.create(spec(CaptureSource::Toplevel("one".into())));
        let two = thumbnails.create(spec(CaptureSource::Toplevel("two".into())));
        let screen = area(0, 0, 1920, 1080);
        let (window_one, window_two) = (area(100, 100, 800, 600), area(200, 200, 640, 480));
        let sources = || {
            vec![
                (of_a, state(screen, None)),
                (one, state(window_one, Some(&first))),
                (two, state(window_two, Some(&second))),
            ]
        };
        let start = Instant::now();
        assert_eq!(pass(&mut thumbnails, start, None, sources()).0, vec![of_a, one, two]);

        // The first client committed: only its window's thumbnail is drawn.
        thumbnails.client_committed(&first.id());
        let later = start + Duration::from_secs(1);
        assert_eq!(pass(&mut thumbnails, later, None, sources()), (vec![one], None));
        let later = later + Duration::from_secs(1);
        assert_eq!(pass(&mut thumbnails, later, None, sources()), (Vec::new(), None));
    }

    /// The thumbnails a pass brought up to date, each with whether its window got its frame
    /// callbacks (`Err`: when it may), and when the pass asked to run again.
    type WindowPass = (Vec<(ThumbnailId, Result<(), Instant>)>, Option<Instant>);

    /// A capture pass at `now` over `sources`, windows the display shows nowhere, bringing up to
    /// date every thumbnail that is due as the pass does, those in `drawing` drawing something
    /// and the others nothing.
    fn window_pass(
        thumbnails: &mut Thumbnails,
        now: Instant,
        sources: Vec<(ThumbnailId, Option<SourceState<()>>)>,
        drawing: &[ThumbnailId],
    ) -> WindowPass {
        let schedule = thumbnails.schedule(now, None, sources);
        let callbacks = schedule
            .due
            .into_iter()
            .map(|work| {
                thumbnails.get_mut(work.id).unwrap().updated(now, work.geometry, true);
                let drawn = drawing.contains(&work.id);
                (work.id, thumbnails.frame_callbacks(work.id, now, drawn))
            })
            .collect();
        (callbacks, schedule.wake)
    }

    /// A window the display shows nowhere gets its frame callbacks from its thumbnail also after
    /// an update that drew nothing: its client may have committed only to ask for its next
    /// callback, which the display would send it a second later. They come at the thumbnail's
    /// rate at most, however many thumbnails show the window.
    #[test]
    fn a_hidden_window_gets_its_callbacks_from_its_thumbnails_at_their_rate() {
        use smithay::reexports::wayland_server::Display;

        use crate::client::{test_client, ClientState};

        let display = Display::<Skarn>::new().unwrap();
        let (client, _stream) = test_client(&display, ClientState::default());
        let mut thumbnails = Thumbnails::default();
        let one = thumbnails.create(spec(CaptureSource::Toplevel("window".into())));
        let window = area(100, 100, 800, 600);
        let sources = |ids: &[ThumbnailId]| {
            ids.iter()
                .map(|id| (*id, state(window, Some(&client))))
                .collect::<Vec<_>>()
        };
        let interval = Duration::from_secs(1) / MAX_THUMBNAIL_FPS;
        let start = Instant::now();

        // The first image is drawn, and the window gets its callbacks.
        assert_eq!(
            window_pass(&mut thumbnails, start, sources(&[one]), &[one]),
            (vec![(one, Ok(()))], None)
        );
        // Its client asks for its next callback with a commit that brings nothing new: the
        // thumbnail is looked at once its rate allows, draws nothing, and the window gets its
        // callbacks all the same.
        thumbnails.client_committed(&client.id());
        let soon = start + Duration::from_millis(5);
        assert_eq!(
            window_pass(&mut thumbnails, soon, sources(&[one]), &[]),
            (Vec::new(), Some(start + interval))
        );
        let due = start + interval;
        assert_eq!(
            window_pass(&mut thumbnails, due, sources(&[one]), &[]),
            (vec![(one, Ok(()))], None)
        );
        // Nothing changes any more: nothing is looked at, and no pass is asked for.
        let idle = due + Duration::from_secs(1);
        assert_eq!(
            window_pass(&mut thumbnails, idle, sources(&[one]), &[]),
            (Vec::new(), None)
        );

        // A second dialog shows the window: its first image sends the window its callbacks.
        let two = thumbnails.create(spec(CaptureSource::Toplevel("window".into())));
        let later = idle + Duration::from_secs(1);
        let both = || sources(&[one, two]);
        assert_eq!(
            window_pass(&mut thumbnails, later, both(), &[two]),
            (vec![(two, Ok(()))], None)
        );
        // The client asks again. The first thumbnail is looked at at once, draws nothing, and
        // sends nothing that soon after the second one did: it is due again, and looked at once
        // its rate allows.
        thumbnails.client_committed(&client.id());
        let soon = later + interval / 2;
        assert_eq!(
            window_pass(&mut thumbnails, soon, both(), &[]),
            (vec![(one, Err(later + interval))], Some(later + interval))
        );
        // The second one's rate allows it first: it draws nothing, and sends the callbacks.
        let due = later + interval;
        assert_eq!(
            window_pass(&mut thumbnails, due, both(), &[]),
            (vec![(two, Ok(()))], Some(soon + interval))
        );
        // The first one, looked at again, is held back by those until an interval after them.
        // The pass then, which it asked for, finds it due once its own rate allows, and it sends
        // the callbacks then; after that, nothing is looked at any more.
        assert_eq!(
            window_pass(&mut thumbnails, soon + interval, both(), &[]),
            (vec![(one, Err(due + interval))], None)
        );
        assert_eq!(
            window_pass(&mut thumbnails, due + interval, both(), &[]),
            (Vec::new(), Some(soon + interval * 2))
        );
        assert_eq!(
            window_pass(&mut thumbnails, soon + interval * 2, both(), &[]),
            (vec![(one, Ok(()))], None)
        );
        assert_eq!(
            window_pass(&mut thumbnails, idle + Duration::from_secs(10), both(), &[]),
            (Vec::new(), None)
        );

        // The thumbnails go: so does what paced their window.
        thumbnails.destroy(one);
        assert_eq!(thumbnails.callbacks.len(), 1, "the second one still shows it");
        thumbnails.destroy(two);
        assert!(thumbnails.callbacks.is_empty());
    }

    #[test]
    fn a_source_that_moved_or_changed_size_is_drawn_again() {
        let mut thumbnails = Thumbnails::default();
        let window = thumbnails.create(spec(CaptureSource::Toplevel("window".into())));
        let start = Instant::now();
        let at = |x, w| vec![(window, state(area(x, 100, w, 600), None))];
        assert_eq!(pass(&mut thumbnails, start, None, at(100, 800)).0, vec![window]);
        let later = start + Duration::from_secs(1);
        assert_eq!(pass(&mut thumbnails, later, None, at(100, 800)).0, Vec::new());
        // Moved: drawn again (the view's damage tracker then finds whether it looks different).
        assert_eq!(pass(&mut thumbnails, later, None, at(300, 800)).0, vec![window]);
        // Resized: drawn again, at a new size.
        let later = later + Duration::from_secs(1);
        let schedule = thumbnails.schedule(later, None, at(300, 1000));
        assert_eq!(schedule.due.len(), 1);
        assert_eq!(schedule.due[0].sizes.image, physical(360, 216));
    }

    #[test]
    fn the_pointer_reaches_only_the_thumbnails_that_paint_it() {
        let mut thumbnails = Thumbnails::default();
        let plain = thumbnails.create(spec(CaptureSource::AllOutputs));
        let painted = thumbnails.create(ThumbnailSpec {
            paint_cursor: true,
            ..spec(CaptureSource::AllOutputs)
        });
        assert!(thumbnails.paints_cursor());
        let screen = area(0, 0, 1920, 1080);
        let sources = || vec![(plain, state(screen, None)), (painted, state(screen, None))];
        let pointer = |x: f64| Some((Point::from((x, 10.0)), CursorImageStatus::default_named()));
        let start = Instant::now();
        assert_eq!(
            pass(&mut thumbnails, start, pointer(10.0), sources()).0,
            vec![plain, painted]
        );
        let later = start + Duration::from_secs(1);
        assert_eq!(pass(&mut thumbnails, later, pointer(10.0), sources()).0, Vec::new());
        assert_eq!(pass(&mut thumbnails, later, pointer(20.0), sources()).0, vec![painted]);
    }

    #[test]
    fn a_thumbnail_whose_source_went_away_says_so_and_is_not_drawn() {
        let a = output("A");
        let mut thumbnails = Thumbnails::default();
        let of_a = thumbnails.create(spec(CaptureSource::Output(a.downgrade())));
        assert!(thumbnails.thumbnails[&of_a].alive);
        let start = Instant::now();
        assert_eq!(
            pass(&mut thumbnails, start, None, vec![(of_a, None)]),
            (Vec::new(), None)
        );
        assert!(!thumbnails.thumbnails[&of_a].alive);
        // It comes back (an output enabled again): drawn once more.
        let screen = area(0, 0, 1920, 1080);
        assert_eq!(
            pass(&mut thumbnails, start, None, vec![(of_a, state(screen, None))]).0,
            vec![of_a]
        );
        assert!(thumbnails.thumbnails[&of_a].alive);
        // Destroyed: gone for good, whatever a pass is told about it.
        thumbnails.destroy(of_a);
        assert!(thumbnails.is_empty());
        assert!(thumbnails.view(of_a).is_none());
        let told = vec![(of_a, state(screen, None))];
        assert_eq!(pass(&mut thumbnails, start, None, told), (Vec::new(), None));
    }

    #[test]
    fn thumbnail_ids_are_never_reused() {
        let mut thumbnails = Thumbnails::default();
        let first = thumbnails.create(spec(CaptureSource::AllOutputs));
        thumbnails.destroy(first);
        let second = thumbnails.create(spec(CaptureSource::AllOutputs));
        let third = thumbnails.create(spec(CaptureSource::Invalid));
        assert!(first < second && second < third);
        assert_eq!(thumbnails.ids().collect::<Vec<_>>(), vec![second, third]);
        assert!(thumbnails.view(second).is_none(), "nothing before the first image");
    }

    #[test]
    fn the_debug_thumbnails_follow_the_sources() {
        let (a, b) = (output("A"), output("B"));
        let mut thumbnails = Thumbnails::default();
        let wanted = vec![CaptureSource::AllOutputs, CaptureSource::Output(a.downgrade())];
        let (create, destroy) = thumbnails.debug_changes(&wanted);
        assert_eq!(create, wanted);
        assert!(destroy.is_empty());
        for source in create {
            let id = thumbnails.create(spec(source.clone()));
            thumbnails.debug.push((source, id));
        }
        let of_a = thumbnails.debug[1].1;

        // A was unplugged and B plugged in: B gets one, A's goes.
        let wanted = vec![CaptureSource::AllOutputs, CaptureSource::Output(b.downgrade())];
        let (create, destroy) = thumbnails.debug_changes(&wanted);
        assert_eq!(create, vec![CaptureSource::Output(b.downgrade())]);
        assert_eq!(destroy, vec![of_a]);
        thumbnails.destroy(of_a);
        assert_eq!(thumbnails.debug.len(), 1, "destroying one forgets it");
    }

    /// The downscale averages every 2 × 2 block of the view: a checkerboard of single red and
    /// blue pixels comes out as their mix, not as either (as nearest sampling, or bilinear
    /// sampling anywhere but where four pixels meet, would give), and a plain area keeps its
    /// colour exactly.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_downscale_averages_every_two_by_two_block() {
        let mut renderer = renderer();
        // An 8 × 4 source into a 4 × 2 thumbnail: the view is the source at its own scale.
        let sizes = ThumbnailSizes::new(physical(8, 4), physical(4, 2));
        assert_eq!((sizes.image, sizes.view), (physical(4, 2), physical(8, 4)));
        let geometry = view_geometry(area(0, 0, 8, 4), sizes.view);
        assert_eq!(geometry.scale, Scale::from(1.0));
        let (red, blue) = (Color32F::new(1.0, 0.0, 0.0, 1.0), Color32F::new(0.0, 0.0, 1.0, 1.0));
        let ids: Vec<Id> = (0..17).map(|_| Id::new()).collect();
        // The left half a checkerboard of pixels, the right half plain green.
        let mut scene = Vec::new();
        for y in 0..4 {
            for x in 0..4 {
                let color = if (x + y) % 2 == 0 { red } else { blue };
                scene.push(solid(&ids[(y * 4 + x) as usize], rect(x, y, 1, 1), color));
            }
        }
        scene.push(solid(&ids[16], rect(4, 0, 4, 4), Color32F::new(0.0, 1.0, 0.0, 1.0)));

        let mut thumbnail = Thumbnail::new(spec(CaptureSource::AllOutputs));
        let drawn = thumbnail.update(
            &mut renderer,
            sizes,
            &geometry,
            &paint_list(&scene),
            Color32F::TRANSPARENT,
        );
        assert!(drawn.unwrap().is_some());
        let image = thumbnail.image.as_ref().expect("the thumbnail");
        assert_eq!(image.size(), physical(4, 2));
        let pixels = read(&mut renderer, image.texture().texture());
        let mixed = [128, 0, 128, 255];
        for y in 0..2 {
            for x in 0..2 {
                let got = pixel(&pixels, 4, x, y);
                assert!(
                    close(got, mixed),
                    "({x}, {y}) is {got:?}, the mix of red and blue {mixed:?}"
                );
            }
            for x in 2..4 {
                assert_eq!(pixel(&pixels, 4, x, y), GREEN, "({x}, {y})");
            }
        }
    }

    /// A thumbnail of an output, drawn from the output's mirror as the capture pass draws it:
    /// it shows the output, nothing is drawn when nothing changed, and a small change of the
    /// output reaches the thumbnail's consumer as the damage of a small part of it.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn an_output_thumbnail_follows_its_mirror_damage_only() {
        let mut renderer = renderer();
        let a = output("A");
        let screen = area(0, 0, 64, 48);
        let (size, clear) = (physical(64, 48), Color32F::BLACK);
        // A green 4 × 4 square over red on the left and blue on the right.
        let (square, left, right) = (Id::new(), Id::new(), Id::new());
        let scene = |x, y| {
            vec![
                solid(&square, rect(x, y, 4, 4), Color32F::new(0.0, 1.0, 0.0, 1.0)),
                solid(&left, rect(0, 0, 32, 48), Color32F::new(1.0, 0.0, 0.0, 1.0)),
                solid(&right, rect(32, 0, 32, 48), Color32F::new(0.0, 0.0, 1.0, 1.0)),
            ]
        };
        let mut mirrors = Mirrors::default();
        let drawn = mirrors.update(
            &mut renderer,
            &a,
            size,
            Scale::from(1.0),
            &paint_list(&scene(40, 32)),
            clear,
        );
        assert!(drawn.unwrap().is_some());

        let mut thumbnails = Thumbnails::default();
        let id = thumbnails.create(ThumbnailSpec {
            max_size: physical(16, 16),
            ..spec(CaptureSource::Output(a.downgrade()))
        });
        assert!(thumbnails.view(id).is_none(), "nothing before the first image");
        let sizes = ThumbnailSizes::new(size, physical(16, 16));
        assert_eq!((sizes.image, sizes.view), (physical(16, 12), physical(32, 24)));
        let geometry = view_geometry(screen, sizes.view);
        let draw = |renderer: &mut VulkanRenderer, mirrors: &Mirrors, thumbnails: &mut Thumbnails| {
            let scene = all_outputs_scene(renderer, &[(screen, mirrors.get(&a).unwrap())], &geometry, None);
            let thumbnail = thumbnails.get_mut(id).unwrap();
            thumbnail
                .update(renderer, sizes, &geometry, &scene.elements(false), scene.clear())
                .unwrap()
        };
        let image = |renderer: &mut VulkanRenderer, thumbnails: &Thumbnails| {
            read(
                renderer,
                thumbnails.thumbnails[&id].image.as_ref().unwrap().texture().texture(),
            )
        };

        assert!(draw(&mut renderer, &mirrors, &mut thumbnails).is_some());
        let view = thumbnails.view(id).expect("drawn");
        assert_eq!(view.size, physical(16, 12));
        assert!(view.source_alive);
        // The element shows the whole image unless told otherwise, whatever size it is drawn at.
        let whole = view.element(Point::default(), None, (32, 24).into(), 1.0);
        assert_eq!(Element::src(&whole), Rectangle::from_size((16.0, 12.0).into()));
        let part = Rectangle::new((8.0, 0.0).into(), (8.0, 12.0).into());
        let cropped = view.element(Point::default(), Some(part), (8, 12).into(), 1.0);
        assert_eq!(
            Element::src(&cropped),
            Rectangle::new((8.0, 0.0).into(), (8.0, 12.0).into())
        );
        let seen = whole.current_commit();
        let pixels = image(&mut renderer, &thumbnails);
        // Either side of the edge between red and blue, which falls between two pixels, and
        // the square, which covers one.
        assert_eq!(pixel(&pixels, 16, 7, 6), RED);
        assert_eq!(pixel(&pixels, 16, 8, 6), BLUE);
        assert_eq!(pixel(&pixels, 16, 10, 8), GREEN);

        // Nothing changed: nothing is drawn.
        assert!(draw(&mut renderer, &mirrors, &mut thumbnails).is_none());

        // The square moves to (4, 4): pixels (10, 8) and (1, 1) of the thumbnail change, and
        // little else.
        let drawn = mirrors.update(
            &mut renderer,
            &a,
            size,
            Scale::from(1.0),
            &paint_list(&scene(4, 4)),
            clear,
        );
        assert!(drawn.unwrap().is_some());
        assert!(draw(&mut renderer, &mirrors, &mut thumbnails).is_some());
        let element = thumbnails
            .view(id)
            .unwrap()
            .element(Point::default(), None, (16, 12).into(), 1.0);
        let damage = Element::damage_since(&element, Scale::from(1.0), Some(seen));
        for moved in [rect(1, 1, 1, 1), rect(10, 8, 1, 1)] {
            let covered = damage.iter().any(|damaged| damaged.contains_rect(moved));
            assert!(covered, "{moved:?} in {damage:?}");
        }
        let damaged: i32 = damage.iter().map(|damaged| damaged.size.w * damaged.size.h).sum();
        assert!(damaged <= 16, "only where the square was and is: {damage:?}");
        let pixels = image(&mut renderer, &thumbnails);
        assert_eq!(pixel(&pixels, 16, 1, 1), GREEN);
        assert_eq!(pixel(&pixels, 16, 3, 3), RED);
        assert_eq!(pixel(&pixels, 16, 10, 8), BLUE);
    }
}
