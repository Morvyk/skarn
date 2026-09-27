//! Cursor sessions: the pointer over a capture source, for clients that draw it themselves (the
//! portal's `Metadata` cursor mode, where the pointer travels next to the video instead of in
//! it).
//!
//! A cursor session (`create_pointer_cursor_session`) tells its client where the pointer is over
//! its source and what it looks like:
//!
//! * `enter` once the pointer's image comes to intersect the source's buffer, `leave` once it no
//!   longer does, once the pointer is hidden, and while it is over a window off screen (minimized
//!   or on a hidden workspace), which is on no output. The protocol counts the image, not the
//!   hotspot: an arrow whose tip is just left of an output reaches into it.
//! * `position` while it is inside, at most once per capture pass: where the hotspot is in the
//!   buffer coordinates of the source, as an image session's buffers show it
//!   ([`SourceGeometry::map_point`]): the output's native pixels, the window letterboxed into
//!   the buffers its sessions have while they wait for its new size, the all-outputs source at its scale.
//!   It lies outside the buffer when only part of the image reaches into the source.
//! * The pointer's image, through the capture session `get_capture_session` hands out: ARGB8888
//!   frames, in shm buffers or dma-bufs of the renderer, as large as the image at the source's
//!   scale. A named cursor is the image the display picks for that scale, pixel for pixel; a
//!   client's cursor surface is drawn at that scale. An image larger than [`MAX_POINTER_SIZE`]
//!   logical pixels a side at the source's scale is scaled down to that, keeping its aspect (a
//!   client's cursor surface can be as large as it likes, and the portal allocates what the
//!   constraints say). The constraints follow the image's size; a hidden pointer keeps them. A captured frame is drawn once the pointer is inside and shows an
//!   image the session has not got yet (an animated cursor a new one at every step, a client's
//!   cursor surface at every commit), and waits until then, as the protocol allows ("the
//!   compositor may pause the session").
//! * `hotspot`: where the hotspot is in that image. It is sent right before the `ready` of the
//!   first frame showing an image whose hotspot the client does not know yet; a frame that
//!   became ready while the pointer was outside has its hotspot sent with the next `enter`.
//!
//! Like an image session, a cursor session ends for good when its source goes away, when its
//! client may no longer capture (`[capture] clients`) and when all screen sharing is stopped: it
//! sends `leave` if the pointer was inside, never reports again, and its capture session stops.
//! One opened later on a source object whose sharing was stopped is ended from the start
//! ([`CaptureState::stop_holds`]).
//! So does a cursor session's capture session when the client destroys the cursor session.
//!
//! Every capture pass brings the cursor sessions up to date ([`refresh_cursors`]); what the
//! pointer looks like from a source is the compositor's to say
//! ([`CaptureHandler::capture_cursor`]). Skarn's side of that, and the image its frames are drawn
//! from, is at the end of this module; [`Skarn::capture_cursors`] draws the frames.

use std::time::Duration;

use smithay::{
    backend::renderer::utils::{CommitCounter, RendererSurfaceStateUserData},
    desktop::utils::bbox_from_surface_tree,
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    reexports::{
        wayland_protocols::ext::{
            image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            image_copy_capture::v1::server::ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
        },
        wayland_server::{backend::ObjectId, protocol::wl_surface::WlSurface, Resource},
    },
    utils::{Buffer, IsAlive, Logical, Physical, Point, Rectangle, Scale, Size},
    wayland::compositor::{with_states, with_surface_tree_downward, TraversalAction},
};
use tracing::debug;

use super::{
    geometry::SourceGeometry,
    protocol::CaptureHandler,
    session::{CursorSessionId, FrameId, SessionId},
    source::CaptureSource,
    CaptureState,
};
use crate::{cursor::CursorFrame, state::Skarn};

/// The most a side of the pointer's image measures in a cursor session's frames, in logical
/// pixels of the source (so `256 × scale` pixels): a larger image is scaled down to fit. Cursor
/// themes stop at 256, and consumers of the portal's cursor metadata get no more than that.
pub const MAX_POINTER_SIZE: i32 = 256;

/// The factor an image of `size` pixels for a source drawn at `scale` is scaled by to fit
/// [`MAX_POINTER_SIZE`]: 1 when it fits.
fn pointer_shrink(size: Size<i32, Buffer>, scale: f64) -> f64 {
    let limit = (f64::from(MAX_POINTER_SIZE) * scale).ceil().max(1.0);
    let largest = f64::from(size.w.max(size.h));
    if largest <= limit {
        1.0
    } else {
        limit / largest
    }
}

/// The pointer as the cursor sessions of one source see it.
#[derive(Clone, Debug, PartialEq)]
pub struct CursorView {
    /// Where the pointer's hotspot is, in the buffer coordinates of the source.
    pub position: Point<i32, Buffer>,
    /// The pointer's image at the source's scale; `None` while it shows nothing over the source
    /// (hidden, or over a window off screen).
    pub image: Option<CursorImage>,
    /// The size of the source's buffers: the captured area.
    pub area: Size<i32, Buffer>,
}

impl CursorView {
    /// The pointer at the global `pointer` showing `image` over a source drawn as `geometry` says.
    pub fn new(geometry: &SourceGeometry, pointer: Point<f64, Logical>, image: Option<CursorImage>) -> Self {
        CursorView {
            position: geometry.map_point(pointer),
            image,
            area: geometry.buffer_size(),
        }
    }

    /// Whether the pointer's image intersects the captured area (touching its edge is not
    /// enough, and an empty image intersects nothing).
    pub fn inside(&self) -> bool {
        self.image.as_ref().is_some_and(|image| {
            let placed = Rectangle::new(self.position - image.hotspot, image.size);
            !placed.is_empty() && placed.overlaps(Rectangle::from_size(self.area))
        })
    }
}

/// The pointer's image as the capture session of a cursor session shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorImage {
    /// Its size in pixels, which is the buffer size of the capture session.
    pub size: Size<i32, Buffer>,
    /// Where the hotspot is in it.
    pub hotspot: Point<i32, Buffer>,
    /// Which image it is: another one needs a new frame.
    pub key: CursorKey,
}

/// What tells two images of the pointer apart without looking at their pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CursorKey {
    /// An image of the compositor's own cursor: its [`crate::cursor::Cursor::generation`] and
    /// [`CursorFrame::index`], unique across every shape, size and animation step, and the size
    /// it is drawn at (smaller when it was scaled down).
    Named {
        generation: u64,
        index: usize,
        size: Size<i32, Buffer>,
    },
    /// A client's cursor surface tree drawn at a scale (the bits of the `f64`): each of its
    /// surfaces with the commit it shows, and the hotspot.
    Surface {
        surfaces: Vec<(ObjectId, CommitCounter)>,
        hotspot: Point<i32, Logical>,
        scale: u64,
    },
}

/// An `ext_image_copy_capture_cursor_session_v1`.
#[derive(Debug)]
pub struct CursorSession {
    /// The protocol object.
    resource: ExtImageCopyCaptureCursorSessionV1,
    /// The source whose pointer it reports.
    pub(super) source: CaptureSource,
    /// The source object it was opened on, which [`CaptureState::stop_all`] holds stopped.
    pub(super) origin: ExtImageCaptureSourceV1,
    /// Its capture session, once the client asked for it (only once).
    pub(super) capture_session: Option<SessionId>,
    /// It reports nothing any more: its source went away, its client may no longer capture, or
    /// screen sharing was stopped.
    pub(super) ended: bool,
    /// `enter` was sent, and `leave` not since.
    inside: bool,
    /// The last `position` sent since `enter`.
    position: Option<Point<i32, Buffer>>,
    /// The last `hotspot` sent.
    hotspot: Option<Point<i32, Buffer>>,
    /// The pointer's image as the last capture pass saw it, while it is inside: what a frame of
    /// the capture session shows when it is drawn now.
    image: Option<CursorImage>,
    /// The frame of the capture session the GPU draws, with the hotspot of its image.
    drawing: Option<(FrameId, Point<i32, Buffer>)>,
    /// The hotspot of the image of the last frame the capture session delivered.
    delivered: Option<Point<i32, Buffer>>,
}

impl CursorSession {
    /// A cursor session the client just created on `source`, the source object `origin`. An
    /// `ended` one never reports.
    pub(super) fn new(
        resource: ExtImageCopyCaptureCursorSessionV1,
        source: CaptureSource,
        origin: ExtImageCaptureSourceV1,
        ended: bool,
    ) -> Self {
        CursorSession {
            resource,
            source,
            origin,
            capture_session: None,
            ended,
            inside: false,
            position: None,
            hotspot: None,
            image: None,
            drawing: None,
            delivered: None,
        }
    }

    /// The pointer's image while it is inside the source: what a frame drawn now shows.
    pub(super) fn image(&self) -> Option<&CursorImage> {
        self.image.as_ref().filter(|_| self.inside)
    }

    /// Tells the client about the pointer as `view` shows it: `enter`, `position` and the
    /// hotspot of the image it holds when the pointer came in, a new `position` when it moved,
    /// `leave` when it went out.
    fn update(&mut self, view: &CursorView) {
        if !view.inside() {
            self.go_out();
            return;
        }
        let entered = !self.inside;
        if entered {
            self.resource.enter();
            self.inside = true;
        }
        if self.position != Some(view.position) {
            self.resource.position(view.position.x, view.position.y);
            self.position = Some(view.position);
        }
        // A frame that became ready while the pointer was outside left its hotspot unsent.
        if entered {
            self.send_hotspot();
        }
        self.image = view.image.clone();
    }

    /// Sends `leave` if the pointer was inside.
    fn go_out(&mut self) {
        if self.inside {
            self.resource.leave();
        }
        self.inside = false;
        self.position = None;
        self.image = None;
    }

    /// Ends the session for good.
    fn end(&mut self) {
        self.go_out();
        self.ended = true;
    }

    /// Sends the hotspot of the delivered image, if the client does not know it.
    fn send_hotspot(&mut self) {
        if let Some(hotspot) = self.delivered.filter(|hotspot| self.hotspot != Some(*hotspot)) {
            self.resource.hotspot(hotspot.x, hotspot.y);
            self.hotspot = Some(hotspot);
        }
    }

    /// The GPU draws `frame` of the capture session: it shows the image the pointer showed in
    /// the capture pass that drew it.
    pub(super) fn frame_in_flight(&mut self, frame: FrameId) {
        self.drawing = self.image().map(|image| (frame, image.hotspot));
    }

    /// `frame` of the capture session is about to be `ready`: its image's hotspot goes first when
    /// the client does not know it, unless the pointer is outside (then it goes with `enter`).
    pub(super) fn frame_ready(&mut self, frame: FrameId) {
        let Some((_, hotspot)) = self.drawing.take_if(|(drawing, _)| *drawing == frame) else {
            return;
        };
        self.delivered = Some(hotspot);
        if self.inside {
            self.send_hotspot();
        }
    }
}

/// Brings every cursor session up to date with the pointer (see the module documentation). Skarn
/// runs it in every capture pass while cursor sessions exist, after the constraints were brought
/// up to date. A session whose source is gone or whose client may no longer capture ends, and so
/// does its capture session.
pub fn refresh_cursors<D: CaptureHandler>(state: &mut D) {
    let capture = state.capture_state();
    let sessions: Vec<(CursorSessionId, CaptureSource, bool)> = capture
        .cursor_sessions
        .iter()
        .filter(|(_, cursor)| !cursor.ended)
        .map(|(id, cursor)| {
            let allowed = cursor.resource.client().is_some_and(|client| capture.may_capture(&client));
            (*id, cursor.source.clone(), allowed)
        })
        .collect();
    // Sources are usually shared by a few sessions (the portal's streams): each is looked at once.
    let mut views: Vec<(CaptureSource, Option<CursorView>)> = Vec::new();
    for (id, source, allowed) in sessions {
        let view = if !allowed || matches!(source, CaptureSource::Invalid) {
            None
        } else if let Some((_, view)) = views.iter().find(|(seen, _)| *seen == source) {
            view.clone()
        } else {
            let view = state.capture_cursor(&source);
            views.push((source.clone(), view.clone()));
            view
        };
        let capture = state.capture_state();
        let Some(cursor) = capture.cursor_sessions.get_mut(&id) else {
            continue;
        };
        match view {
            Some(view) => cursor.update(&view),
            None => {
                debug!(cursor_session = id.0, %source, allowed, "cursor session ended");
                cursor.end();
                if let Some(session) = cursor.capture_session {
                    capture.stop_session(session);
                }
            }
        }
    }
}

impl CaptureState {
    /// Whether cursor sessions exist (ended ones included: their capture sessions may still
    /// have to be stopped).
    pub(super) fn has_cursor_sessions(&self) -> bool {
        !self.cursor_sessions.is_empty()
    }

    /// The buffer size the capture session of cursor session `cursor` has; `None` before it has
    /// constraints, and once it stopped.
    pub(super) fn cursor_buffer_size(&self, cursor: CursorSessionId) -> Option<Size<i32, Buffer>> {
        let session = self.cursor_sessions.get(&cursor)?.capture_session?;
        Some(self.sessions.get(&session)?.constraints.as_ref()?.size)
    }

    /// Ends every cursor session and stops their capture sessions (the user ends all screen
    /// sharing: nothing reports the pointer any more either).
    pub(super) fn end_cursor_sessions(&mut self) {
        let mut stopped = Vec::new();
        for cursor in self.cursor_sessions.values_mut().filter(|cursor| !cursor.ended) {
            cursor.end();
            stopped.extend(cursor.capture_session);
        }
        for session in stopped {
            self.stop_session(session);
        }
    }
}

/*
 * Skarn's side: the pointer over a source, and the image its frames are drawn from.
 */

/// The pointer's image as Skarn draws it into a cursor session's frames.
#[derive(Clone, Debug)]
pub(crate) struct PointerImage {
    /// Its size, hotspot and identity.
    pub image: CursorImage,
    /// What it is drawn from.
    pub source: PointerSource,
}

/// What the pointer's image is drawn from.
#[derive(Clone, Debug)]
pub(crate) enum PointerSource {
    /// An image of the compositor's cursor, picked for the source's scale and drawn pixel for
    /// pixel with its top-left corner at the image's, or scaled down to the image's size.
    Named(CursorFrame),
    /// A client's cursor surface tree, drawn at `scale` with its root surface at `location`
    /// (physical, relative to the image's top-left corner, which is the tree's bounding box's).
    Surface {
        surface: WlSurface,
        location: Point<i32, Physical>,
        scale: Scale<f64>,
    },
}

impl PointerImage {
    /// The scale the image's elements are built at, and its captures tracked at: 1 for the
    /// compositor's images, which are drawn pixel for pixel, the source's for a surface tree.
    pub fn scale(&self) -> Scale<f64> {
        match &self.source {
            PointerSource::Named(_) => Scale::from(1.0),
            PointerSource::Surface { scale, .. } => *scale,
        }
    }

    /// The image of the compositor's cursor `frame` for a source drawn at `scale`: pixel for
    /// pixel, or scaled down to [`MAX_POINTER_SIZE`] when it is larger.
    pub(super) fn named(frame: CursorFrame, scale: Scale<f64>) -> Self {
        let full: Size<i32, Buffer> = (frame.width as i32, frame.height as i32).into();
        let shrink = pointer_shrink(full, scale.x);
        let scaled = |value: i32| (f64::from(value) * shrink).round() as i32;
        let size: Size<i32, Buffer> = (scaled(full.w).max(1), scaled(full.h).max(1)).into();
        let hotspot = |value: i32, side: i32| ((f64::from(value) * shrink) as i32).clamp(0, side - 1);
        let image = CursorImage {
            size,
            hotspot: (hotspot(frame.hotspot.x, size.w), hotspot(frame.hotspot.y, size.h)).into(),
            key: CursorKey::Named {
                generation: frame.generation,
                index: frame.index,
                size,
            },
        };
        PointerImage {
            image,
            source: PointerSource::Named(frame),
        }
    }

    /// The image of the client cursor `surface` drawn at `scale`; `None` while it shows nothing
    /// (no buffer, or gone).
    fn surface(surface: &WlSurface, scale: Scale<f64>) -> Option<Self> {
        if !surface.alive() {
            return None;
        }
        let bbox = bbox_from_surface_tree(surface, (0, 0));
        if bbox.is_empty() {
            return None;
        }
        let hotspot = with_states(surface, |states| {
            states
                .data_map
                .get::<CursorImageSurfaceData>()
                .and_then(|attributes| attributes.lock().ok().map(|attributes| attributes.hotspot))
                .unwrap_or_default()
        });
        let (scale, (origin, size, image_hotspot)) = bounded_placement(bbox, hotspot, scale);
        let image = CursorImage {
            size,
            hotspot: image_hotspot,
            key: CursorKey::Surface {
                surfaces: tree_commits(surface),
                hotspot,
                scale: scale.x.to_bits(),
            },
        };
        Some(PointerImage {
            image,
            source: PointerSource::Surface {
                surface: surface.clone(),
                location: Point::default() - origin,
                scale,
            },
        })
    }
}

/// Where a cursor surface tree lands in its image: the image's origin relative to the root
/// surface (physical), the image's size, and the hotspot in the image.
type Placement = (Point<i32, Physical>, Size<i32, Buffer>, Point<i32, Buffer>);

/// Where a cursor surface tree whose bounding box is `bbox` (logical, relative to the root
/// surface) and whose hotspot is `hotspot` (the same) lands in an image drawn at `scale`: the
/// bounding box's top-left corner in physical pixels relative to the root surface, which is the
/// image's origin, the image's size, and the hotspot in the image. Edges are rounded as the
/// display rounds them, and an image is never empty.
fn surface_placement(
    bbox: Rectangle<i32, Logical>,
    hotspot: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Placement {
    let physical = |point: Point<i32, Logical>| point.to_f64().to_physical(scale).to_i32_round::<i32>();
    let origin = physical(bbox.loc);
    let end = physical(bbox.loc + bbox.size.to_point());
    let size = ((end.x - origin.x).max(1), (end.y - origin.y).max(1));
    let hotspot = physical(hotspot) - origin;
    (origin, size.into(), (hotspot.x, hotspot.y).into())
}

/// [`surface_placement`] at `scale`, or at the smaller scale that brings the image down to
/// [`MAX_POINTER_SIZE`] when it is larger, with the scale it is drawn at. Rounding at the smaller
/// scale may leave the image a pixel over the limit: it is cut to it.
fn bounded_placement(
    bbox: Rectangle<i32, Logical>,
    hotspot: Point<i32, Logical>,
    scale: Scale<f64>,
) -> (Scale<f64>, Placement) {
    let placement = surface_placement(bbox, hotspot, scale);
    let shrink = pointer_shrink(placement.1, scale.x);
    if shrink >= 1.0 {
        return (scale, placement);
    }
    let limit = (f64::from(MAX_POINTER_SIZE) * scale.x).ceil() as i32;
    let smaller = Scale::from((scale.x * shrink, scale.y * shrink));
    let (origin, size, hotspot) = surface_placement(bbox, hotspot, smaller);
    let size = (size.w.min(limit), size.h.min(limit)).into();
    (smaller, (origin, size, hotspot))
}

/// Every surface of the tree of `surface` with the commit it shows: a commit to any of them
/// may change the image.
fn tree_commits(surface: &WlSurface) -> Vec<(ObjectId, CommitCounter)> {
    let mut commits = Vec::new();
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, states, _| {
            let commit = states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .and_then(|state| state.lock().ok().map(|state| state.current_commit()))
                .unwrap_or_default();
            commits.push((surface.id(), commit));
        },
        |_, _, _| true,
    );
    commits
}

impl Skarn {
    /// The pointer as the cursor sessions of `source` see it
    /// ([`CaptureHandler::capture_cursor`]); `None` when the source is gone.
    pub(super) fn cursor_view(&mut self, source: &CaptureSource) -> Option<CursorView> {
        let (geometry, shown) = match source {
            CaptureSource::Toplevel(identifier) => {
                let place = self.window_place(identifier)?;
                // As its sessions' buffers show it: letterboxed while they wait for its new size.
                let size = self.window_buffer_size(identifier)?;
                let geometry = self.capture_geometry(source)?.letterboxed((size.w, size.h).into());
                // A window off screen (minimized, or on a hidden workspace) is on no output: the
                // pointer is never over it.
                (geometry, place.on_screen())
            }
            source => (self.capture_geometry(source)?, true),
        };
        let image = self
            .pointer_image(geometry.scale)
            .filter(|_| shown)
            .map(|pointer| pointer.image);
        Some(CursorView::new(&geometry, self.pointer.current_location(), image))
    }

    /// The pointer's image for a source drawn at `scale`; `None` while the pointer is hidden or
    /// its client surface shows nothing. A named cursor is the image the display picks for that
    /// scale, at the animation step the display shows now. Either is no larger than
    /// [`MAX_POINTER_SIZE`] at that scale.
    pub(super) fn pointer_image(&self, scale: Scale<f64>) -> Option<PointerImage> {
        match &self.cursor_status {
            CursorImageStatus::Hidden => None,
            CursorImageStatus::Named(icon) => {
                let frame = self.backend.cursor.icon(*icon, scale.x, self.clock.now().into());
                Some(PointerImage::named(frame, scale))
            }
            CursorImageStatus::Surface(surface) => PointerImage::surface(surface, scale),
        }
    }

    /// How long until the named pointer image at `scale` makes its next animation step; `None`
    /// for a still image, a client surface and a hidden pointer.
    pub(super) fn pointer_animation(&self, scale: Scale<f64>) -> Option<Duration> {
        let CursorImageStatus::Named(icon) = &self.cursor_status else {
            return None;
        };
        self.backend.cursor.next_frame_delay(*icon, scale.x, self.clock.now().into())
    }

    /// The buffer size of the capture session of cursor session `cursor` on a source drawn at
    /// `scale`: the pointer's image's. A hidden pointer keeps the size the session has (a game
    /// hiding and showing the pointer would otherwise make its client reallocate each time), and
    /// a new session gets the arrow's.
    pub(super) fn cursor_size(&self, cursor: CursorSessionId, scale: Scale<f64>) -> Size<i32, Buffer> {
        if let Some(pointer) = self.pointer_image(scale) {
            return pointer.image.size;
        }
        self.capture.cursor_buffer_size(cursor).unwrap_or_else(|| {
            let arrow = self.backend.cursor.icon(CursorIcon::Default, scale.x, self.clock.now().into());
            PointerImage::named(arrow, scale).image.size
        })
    }
}

#[cfg(test)]
mod tests {
    use smithay::utils::Transform;

    use super::*;
    use crate::cursor::Cursor;

    /// A 24 × 24 image with its hotspot at (4, 6).
    fn arrow() -> CursorImage {
        CursorImage {
            size: (24, 24).into(),
            hotspot: (4, 6).into(),
            key: CursorKey::Named {
                generation: 1,
                index: 0,
                size: (24, 24).into(),
            },
        }
    }

    fn output(location: (i32, i32), mode: (i32, i32), scale: f64) -> SourceGeometry {
        SourceGeometry::output(location.into(), mode.into(), Transform::Normal, scale)
    }

    #[test]
    fn the_image_counts_not_the_hotspot() {
        let geometry = output((0, 0), (1920, 1080), 1.0);
        let view = |x: f64, y: f64| CursorView::new(&geometry, (x, y).into(), Some(arrow()));
        assert!(view(0.0, 0.0).inside());
        assert!(view(1919.0, 1079.0).inside());
        // Left of the output, the image reaches 20 pixels into it.
        let beside = view(-4.0, 100.0);
        assert!(beside.inside());
        assert_eq!(beside.position, Point::from((-4, 100)));
        // Its right edge touching the output's left edge is not enough.
        assert!(!view(-20.0, 100.0).inside());
        assert!(view(-19.0, 100.0).inside());
        // Right of it, the image starts 4 pixels left of the hotspot.
        assert!(view(1923.0, 100.0).inside());
        assert!(!view(1924.0, 100.0).inside());
        // Above and below.
        assert!(!view(100.0, -18.0).inside());
        assert!(!view(100.0, 1086.0).inside());
        assert!(view(100.0, 1085.0).inside());
    }

    #[test]
    fn a_hidden_pointer_is_never_inside() {
        let geometry = output((0, 0), (1920, 1080), 1.0);
        let view = CursorView::new(&geometry, (100.0, 100.0).into(), None);
        assert!(!view.inside());
        assert_eq!(view.position, Point::from((100, 100)), "the position is still known");
        // Nor is an empty image.
        let empty = CursorImage {
            size: (0, 0).into(),
            ..arrow()
        };
        assert!(!CursorView::new(&geometry, (100.0, 100.0).into(), Some(empty)).inside());
    }

    #[test]
    fn positions_are_in_the_buffer_coordinates_of_the_source() {
        // An output of scale 1.5 right of another one.
        let scaled = output((1920, 0), (2880, 1620), 1.5);
        let view = CursorView::new(&scaled, (2020.0, 100.0).into(), Some(arrow()));
        assert_eq!((view.position, view.area), (Point::from((150, 150)), Size::from((2880, 1620))));

        // A window at (100, 100), 1000 × 500 at scale 1, letterboxed into 800 × 800 buffers.
        let window = SourceGeometry::toplevel(Rectangle::new((100, 100).into(), (1000, 500).into()), 1.0, 16384)
            .letterboxed((800, 800).into());
        let view = CursorView::new(&window, (600.0, 350.0).into(), Some(arrow()));
        assert_eq!((view.position, view.area), (Point::from((400, 400)), Size::from((800, 800))));
        // Over a bar of the letterbox, outside the window, the image is still in the buffer.
        assert!(CursorView::new(&window, (600.0, 90.0).into(), Some(arrow())).inside());

        // The all-outputs source: 1920 × 1080 at scale 1 left of a logical 1280 × 720 at scale 2.
        let outputs = [
            (Rectangle::new((0, 0).into(), (1920, 1080).into()), 1.0),
            (Rectangle::new((1920, 0).into(), (1280, 720).into()), 2.0),
        ];
        let all_outputs = SourceGeometry::all_outputs(outputs).unwrap();
        let view = CursorView::new(&all_outputs, (2000.0, 100.0).into(), Some(arrow()));
        assert_eq!((view.position, view.area), (Point::from((4000, 200)), Size::from((6400, 2160))));
    }

    #[test]
    fn named_images_are_the_cursor_frames() {
        let cursor = Cursor::fallback();
        let frame = cursor.frame(1.0, Duration::ZERO);
        let pointer = PointerImage::named(frame.clone(), Scale::from(1.0));
        assert_eq!(pointer.image.size, Size::from((24, 24)));
        assert_eq!(pointer.image.hotspot, Point::from((0, 0)));
        assert_eq!(pointer.scale(), Scale::from(1.0), "drawn pixel for pixel");
        assert_eq!(
            pointer.image.key,
            CursorKey::Named {
                generation: cursor.generation(),
                index: frame.index,
                size: (24, 24).into(),
            }
        );
        // Another cursor (a reloaded theme) is another image, even with the same pixels.
        let reloaded = Cursor::fallback();
        let other = PointerImage::named(reloaded.frame(1.0, Duration::ZERO), Scale::from(1.0));
        assert_ne!(other.image.key, pointer.image.key);
    }

    /// An image larger than [`MAX_POINTER_SIZE`] logical pixels a side at the source's scale is
    /// scaled down to that, its aspect and its hotspot with it; one that fits is left alone.
    #[test]
    fn oversized_named_images_are_scaled_down() {
        let frame = |width: u32, height: u32, hotspot: (i32, i32)| CursorFrame {
            width,
            height,
            hotspot: hotspot.into(),
            ..Cursor::fallback().frame(1.0, Duration::ZERO)
        };
        let huge = PointerImage::named(frame(1024, 512, (512, 100)), Scale::from(1.0));
        assert_eq!(huge.image.size, Size::from((256, 128)));
        assert_eq!(huge.image.hotspot, Point::from((128, 25)));
        assert!(matches!(huge.image.key, CursorKey::Named { size, .. } if size == Size::from((256, 128))));
        // At scale 2 the limit is 512 pixels: a 512 x 512 image fits, a 600 x 30 one does not.
        let fits = PointerImage::named(frame(512, 512, (0, 0)), Scale::from(2.0));
        assert_eq!(fits.image.size, Size::from((512, 512)));
        let wide = PointerImage::named(frame(600, 30, (599, 29)), Scale::from(2.0));
        assert_eq!(wide.image.size, Size::from((512, 26)));
        assert_eq!(wide.image.hotspot, Point::from((511, 24)), "inside the image");
        // A fractional scale rounds the limit up: 256 x 1.25 = 320.
        let fractional = PointerImage::named(frame(640, 640, (0, 0)), Scale::from(1.25));
        assert_eq!(fractional.image.size, Size::from((320, 320)));
        assert_eq!(pointer_shrink((320, 1).into(), 1.25), 1.0);
    }

    #[test]
    fn surface_trees_are_placed_by_their_bounding_box() {
        let rect = |x, y, w, h| Rectangle::<i32, Logical>::new((x, y).into(), (w, h).into());
        // A 32 × 32 surface with its hotspot at (8, 8): at scale 1 the image is the surface.
        let (origin, size, hotspot) = surface_placement(rect(0, 0, 32, 32), (8, 8).into(), Scale::from(1.0));
        assert_eq!((origin, size, hotspot), ((0, 0).into(), (32, 32).into(), (8, 8).into()));
        // At scale 2 everything doubles.
        let (origin, size, hotspot) = surface_placement(rect(0, 0, 32, 32), (8, 8).into(), Scale::from(2.0));
        assert_eq!((origin, size, hotspot), ((0, 0).into(), (64, 64).into(), (16, 16).into()));
        // A subsurface reaching 4 pixels left of and above the root: the image starts there,
        // and the hotspot moves with it.
        let (origin, size, hotspot) = surface_placement(rect(-4, -4, 36, 36), (8, 8).into(), Scale::from(1.5));
        assert_eq!((origin, size, hotspot), ((-6, -6).into(), (54, 54).into(), (18, 18).into()));
        // Fractional edges round as the display rounds them.
        let (_, size, hotspot) = surface_placement(rect(0, 0, 25, 25), (3, 3).into(), Scale::from(1.25));
        assert_eq!((size, hotspot), ((31, 31).into(), (4, 4).into()));
    }

    /// A client's cursor surface tree larger than [`MAX_POINTER_SIZE`] logical pixels a side is
    /// drawn at a smaller scale, which brings it down to the limit; one that fits is drawn at the
    /// source's.
    #[test]
    fn oversized_surface_trees_are_drawn_smaller() {
        let rect = |x, y, w, h| Rectangle::<i32, Logical>::new((x, y).into(), (w, h).into());
        let (scale, placement) = bounded_placement(rect(0, 0, 32, 32), (8, 8).into(), Scale::from(2.0));
        assert_eq!(scale, Scale::from(2.0));
        assert_eq!(placement, ((0, 0).into(), (64, 64).into(), (16, 16).into()));
        // 4096 x 1024 logical at scale 1: drawn at a sixteenth, 256 x 64 pixels.
        let (scale, (origin, size, hotspot)) =
            bounded_placement(rect(0, 0, 4096, 1024), (2048, 512).into(), Scale::from(1.0));
        assert_eq!(scale, Scale::from(0.0625));
        assert_eq!(
            (origin, size, hotspot),
            ((0, 0).into(), (256, 64).into(), (128, 32).into())
        );
        // At a fractional scale, with a subsurface left of the root: within 256 x 1.5 = 384.
        let (scale, (origin, size, _)) = bounded_placement(rect(-100, 0, 1000, 700), (0, 0).into(), Scale::from(1.5));
        assert!(scale.x < 1.5);
        assert!(size.w <= 384 && size.h <= 384, "{size:?}");
        assert!(size.w >= 383, "as large as the limit allows: {size:?}");
        assert!(origin.x < 0, "the subsurface still reaches left");
    }
}
